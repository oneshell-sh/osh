//! Array and associative-array initializer evaluation (`a=(...)`, `a+=(...)`, `[k]=v`, `[k]+=v`).

use osh_core::{ArrayBase, SmallBytes};
use osh_hir::{ArrayInitItem, AssignScope, HirUnit};
use osh_state::{Value, strip_nul_bytes};
use osh_sys::OsWorld;
use rustc_hash::FxHashMap;

use crate::arith::coerce_scalar_to_arith;
use crate::error::VmError;
use crate::expand::subscript::expand_assoc_key_word;
use crate::expand::{expand_word_fields, expand_word_scalar};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Validated associative-array initializer delta evaluated before mutating the target slot.
pub(super) enum AssocInitDelta {
    /// Positional `k1 v1 k2 v2 ...` pairs (guaranteed even length).
    Pairs(Vec<SmallBytes>),
    /// Keyed `[k]=v` or `[k]+=v` entries.
    Keyed(Vec<(SmallBytes, SmallBytes, bool)>),
}

/// One element operation inside a keyed indexed-array initializer (`([k]=v ...)`).
pub(super) enum IndexedInitOp {
    Push(SmallBytes),
    Keyed {
        idx: i64,
        val: SmallBytes,
        append: bool,
    },
}

/// Validated indexed-array initializer delta evaluated before mutating the target slot.
pub(super) enum IndexedInitDelta {
    /// Positional elements only (`a+=(x y z)`).
    Values(Vec<SmallBytes>),
    /// Mixed or keyed elements (`a+=([2]=x [3]+=y)`).
    Ops(Vec<IndexedInitOp>),
}

/// Evaluates a non-append `AssignRhs::Array(items)` into a fresh [`Value`].
pub(crate) fn eval_array_init_fresh<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    items: &[ArrayInitItem],
    scope: AssignScope,
    existing_is_assoc: bool,
) -> Result<Value, VmError> {
    let is_assoc =
        scope == AssignScope::Assoc || (scope != AssignScope::Array && existing_is_assoc);
    if is_assoc {
        let delta = eval_assoc_array_delta(ctx, unit, items)?;
        let cap = match &delta {
            AssocInitDelta::Pairs(flat) => flat.len() / 2,
            AssocInitDelta::Keyed(ops) => ops.len(),
        };
        let mut map = FxHashMap::with_capacity_and_hasher(cap, Default::default());
        apply_assoc_delta(&mut map, delta, false);
        Ok(Value::AssocArray(Box::new(map)))
    } else {
        let delta = eval_indexed_array_delta(ctx, unit, items)?;
        let base = ctx.state.policy.array_base;
        let elems = match delta {
            IndexedInitDelta::Values(v) => v,
            IndexedInitDelta::Ops(ops) => {
                let mut v = Vec::with_capacity(ops.len());
                apply_indexed_ops(&mut v, ops, base, false);
                v
            }
        };
        Ok(Value::DenseArray(elems))
    }
}

/// Evaluates an associative-array initializer without mutating or cloning any existing map.
pub(super) fn eval_assoc_array_delta<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    items: &[ArrayInitItem],
) -> Result<AssocInitDelta, VmError> {
    let has_keyed = items
        .iter()
        .any(|it| matches!(it, ArrayInitItem::Keyed { .. }));
    let has_positional = items.iter().any(|it| matches!(it, ArrayInitItem::Value(_)));
    if has_keyed && has_positional {
        return Err(VmError::Runtime(
            "bad [key]=value syntax for associative array".to_owned(),
        ));
    }
    if has_keyed {
        let mut ops = Vec::with_capacity(items.len());
        for item in items {
            if let ArrayInitItem::Keyed { key, value, append } = item {
                let k = expand_assoc_key_word(ctx, unit, *key)?;
                let v = expand_word_scalar(ctx, unit, *value)?;
                ops.push((k, v, *append));
            }
        }
        return Ok(AssocInitDelta::Keyed(ops));
    }
    let mut flat = Vec::with_capacity(items.len());
    for item in items {
        if let ArrayInitItem::Value(w) = item {
            flat.extend(expand_word_fields(ctx, unit, *w)?);
        }
    }
    if !flat.len().is_multiple_of(2) {
        return Err(VmError::Runtime(
            "bad set of key/value pairs for associative array".to_owned(),
        ));
    }
    Ok(AssocInitDelta::Pairs(flat))
}

/// Applies an [`AssocInitDelta`] directly into `map` in place.
pub(super) fn apply_assoc_delta(
    map: &mut FxHashMap<SmallBytes, SmallBytes>,
    delta: AssocInitDelta,
    strip_nuls: bool,
) {
    match delta {
        AssocInitDelta::Pairs(flat) => {
            map.reserve(flat.len() / 2);
            let mut iter = flat.into_iter();
            while let (Some(k), Some(v)) = (iter.next(), iter.next()) {
                let k = if strip_nuls { strip_nul_bytes(k) } else { k };
                let v = if strip_nuls { strip_nul_bytes(v) } else { v };
                map.insert(k, v);
            }
        }
        AssocInitDelta::Keyed(ops) => {
            map.reserve(ops.len());
            for (k, v, append) in ops {
                let k = if strip_nuls { strip_nul_bytes(k) } else { k };
                let v = if strip_nuls { strip_nul_bytes(v) } else { v };
                if append {
                    if let Some(existing) = map.get_mut(&k) {
                        let mut buf = Vec::with_capacity(existing.len() + v.len());
                        buf.extend_from_slice(existing.as_bytes());
                        buf.extend_from_slice(v.as_bytes());
                        *existing = SmallBytes::from(buf);
                    } else {
                        map.insert(k, v);
                    }
                } else {
                    map.insert(k, v);
                }
            }
        }
    }
}

/// Evaluates an indexed-array initializer without mutating or cloning any existing array.
pub(super) fn eval_indexed_array_delta<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    items: &[ArrayInitItem],
) -> Result<IndexedInitDelta, VmError> {
    let has_keyed = items
        .iter()
        .any(|it| matches!(it, ArrayInitItem::Keyed { .. }));
    if !has_keyed {
        let mut values = Vec::with_capacity(items.len());
        for item in items {
            if let ArrayInitItem::Value(w) = item {
                values.extend(expand_word_fields(ctx, unit, *w)?);
            }
        }
        return Ok(IndexedInitDelta::Values(values));
    }
    let mut ops = Vec::with_capacity(items.len());
    for item in items {
        match item {
            ArrayInitItem::Value(w) => {
                for field in expand_word_fields(ctx, unit, *w)? {
                    ops.push(IndexedInitOp::Push(field));
                }
            }
            ArrayInitItem::Keyed { key, value, append } => {
                let k_str = expand_word_scalar(ctx, unit, *key)?;
                let idx = coerce_scalar_to_arith(ctx, k_str.as_bytes(), 0)?.to_int();
                let val = expand_word_scalar(ctx, unit, *value)?;
                ops.push(IndexedInitOp::Keyed {
                    idx,
                    val,
                    append: *append,
                });
            }
        }
    }
    Ok(IndexedInitDelta::Ops(ops))
}

/// Applies an [`IndexedInitDelta`] directly to `elems` in place.
pub(super) fn apply_indexed_delta(
    elems: &mut Vec<SmallBytes>,
    delta: IndexedInitDelta,
    base: ArrayBase,
    strip_nuls: bool,
) {
    match delta {
        IndexedInitDelta::Values(values) => {
            if strip_nuls {
                elems.extend(values.into_iter().map(strip_nul_bytes));
            } else {
                elems.extend(values);
            }
        }
        IndexedInitDelta::Ops(ops) => apply_indexed_ops(elems, ops, base, strip_nuls),
    }
}

fn apply_indexed_ops(
    elems: &mut Vec<SmallBytes>,
    ops: Vec<IndexedInitOp>,
    base: ArrayBase,
    strip_nuls: bool,
) {
    let mut next_pos = elems.len();
    for op in ops {
        match op {
            IndexedInitOp::Push(field) => {
                let field = if strip_nuls {
                    strip_nul_bytes(field)
                } else {
                    field
                };
                if next_pos >= elems.len() {
                    elems.resize(next_pos + 1, SmallBytes::empty());
                }
                elems[next_pos] = field;
                next_pos += 1;
            }
            IndexedInitOp::Keyed { idx, val, append } => {
                let val = if strip_nuls {
                    strip_nul_bytes(val)
                } else {
                    val
                };
                let pos = if idx < 0 {
                    elems.len().saturating_sub(idx.unsigned_abs() as usize)
                } else if base == ArrayBase::OneBased {
                    idx.saturating_sub(1).max(0) as usize
                } else {
                    idx as usize
                };
                if pos >= elems.len() {
                    elems.resize(pos + 1, SmallBytes::empty());
                }
                if append {
                    let mut buf = Vec::with_capacity(elems[pos].len() + val.len());
                    buf.extend_from_slice(elems[pos].as_bytes());
                    buf.extend_from_slice(val.as_bytes());
                    elems[pos] = SmallBytes::from(buf);
                } else {
                    elems[pos] = val;
                }
                next_pos = pos + 1;
            }
        }
    }
}

/// Materializes an existing non-`DenseArray` value into a `Vec<SmallBytes>` for `a+=(...)` fallback.
pub(super) fn promote_existing_to_dense(existing: Option<&Value>) -> (Vec<SmallBytes>, bool) {
    match existing {
        Some(Value::DenseArray(old)) => (old.clone(), false),
        Some(Value::Scalar(s)) => (vec![s.clone()], false),
        Some(Value::Integer(n)) => (vec![SmallBytes::from(n.to_string())], true),
        Some(Value::Float(f)) => (vec![SmallBytes::from(format!("{f}"))], true),
        Some(Value::SparseArray(map)) => {
            let max_idx = map.keys().copied().max().unwrap_or(0);
            let mut v = vec![SmallBytes::empty(); max_idx];
            for (&k, val) in map.iter() {
                if k > 0 {
                    v[k - 1] = val.clone();
                }
            }
            (v, false)
        }
        _ => (Vec::new(), false),
    }
}
