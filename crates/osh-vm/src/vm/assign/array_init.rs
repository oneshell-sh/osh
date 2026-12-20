//! Array and associative-array initializer evaluation (`a=(...)`, `a+=(...)`, `[k]=v`, `[k]+=v`).

use std::collections::BTreeMap;
use std::sync::Arc;

use osh_core::{ArrayBase, DialectId, SmallBytes};
use osh_hir::{ArrayInitItem, AssignScope, HirUnit};
use osh_state::{Value, check_dense_subscript, resolve_sparse_index, strip_nul_bytes};
use osh_sys::OsWorld;
use rustc_hash::FxHashMap;

use crate::arith::coerce_scalar_to_arith;
use crate::error::VmError;
use crate::expand::subscript::expand_assoc_key_word;
use crate::expand::{expand_word_fields, expand_word_scalar};
use crate::store_attr::StoreAttr;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::assign::slice::concat_bytes;
use crate::vm::xtrace::{self, Element};

#[inline]
fn maybe_strip(s: SmallBytes, strip_nuls: bool) -> SmallBytes {
    if strip_nuls { strip_nul_bytes(s) } else { s }
}

/// Validated associative-array initializer delta evaluated before mutating the target slot.
pub(crate) enum AssocInitDelta {
    /// Positional `k1 v1 k2 v2 ...` pairs (guaranteed even length).
    Pairs(Vec<SmallBytes>),
    /// Keyed `[k]=v` or `[k]+=v` entries.
    Keyed(Vec<(SmallBytes, SmallBytes, bool)>),
}

/// One element operation inside a keyed indexed-array initializer (`([k]=v ...)`).
pub(crate) enum IndexedInitOp {
    Push(SmallBytes),
    Keyed {
        idx: i64,
        val: SmallBytes,
        append: bool,
    },
}

/// Validated indexed-array initializer delta evaluated before mutating the target slot.
pub(crate) enum IndexedInitDelta {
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
    attr: StoreAttr,
) -> Result<Value, VmError> {
    let is_assoc =
        scope == AssignScope::Assoc || (scope != AssignScope::Array && existing_is_assoc);
    if is_assoc {
        let delta = eval_assoc_array_delta(ctx, unit, items)?.convert(ctx, attr)?;
        let cap = match &delta {
            AssocInitDelta::Pairs(flat) => flat.len() / 2,
            AssocInitDelta::Keyed(ops) => ops.len(),
        };
        let mut map = FxHashMap::with_capacity_and_hasher(cap, Default::default());
        apply_assoc_delta(&mut map, delta, attr, false);
        Ok(Value::AssocArray(Arc::new(map)))
    } else {
        let delta = eval_indexed_array_delta(ctx, unit, items)?.convert(ctx, attr)?;
        if ctx.state.core.options.dialect == DialectId::Bash {
            let mut map = BTreeMap::new();
            apply_sparse_delta(&mut map, delta, attr, false).map_err(VmError::Runtime)?;
            return Ok(Value::SparseArray(Box::new(map)));
        }
        let base = ctx.state.core.options.array_base();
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

impl AssocInitDelta {
    /// Converts the values as the attributes of the array ask.
    pub(crate) fn convert<W: OsWorld, B: BuiltinDispatcher<W>>(
        mut self,
        ctx: &mut ExecCtx<'_, W, B>,
        attr: StoreAttr,
    ) -> Result<Self, VmError> {
        match &mut self {
            _ if attr == StoreAttr::Plain => {}
            Self::Pairs(flat) => convert_all(ctx, attr, flat.iter_mut().skip(1).step_by(2))?,
            Self::Keyed(ops) => convert_all(ctx, attr, ops.iter_mut().map(|(_, val, _)| val))?,
        }
        Ok(self)
    }
}

impl IndexedInitDelta {
    /// Converts the values as the attributes of the array ask.
    pub(crate) fn convert<W: OsWorld, B: BuiltinDispatcher<W>>(
        mut self,
        ctx: &mut ExecCtx<'_, W, B>,
        attr: StoreAttr,
    ) -> Result<Self, VmError> {
        match &mut self {
            _ if attr == StoreAttr::Plain => {}
            Self::Values(values) => convert_all(ctx, attr, values.iter_mut())?,
            Self::Ops(ops) => convert_all(
                ctx,
                attr,
                ops.iter_mut().map(|op| match op {
                    IndexedInitOp::Push(val) | IndexedInitOp::Keyed { val, .. } => val,
                }),
            )?,
        }
        Ok(self)
    }
}

fn convert_all<'v, W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    attr: StoreAttr,
    values: impl Iterator<Item = &'v mut SmallBytes>,
) -> Result<(), VmError> {
    for val in values {
        *val = attr.element(std::mem::take(val), |raw| {
            coerce_scalar_to_arith(ctx, raw, 0)
        })?;
    }
    Ok(())
}

/// Evaluates an associative-array initializer without mutating or cloning any existing map.
pub(crate) fn eval_assoc_array_delta<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    items: &[ArrayInitItem],
) -> Result<AssocInitDelta, VmError> {
    let delta = expand_assoc_items(ctx, unit, items)?;
    if !xtrace::is_recording(ctx) {
        return Ok(delta);
    }
    match &delta {
        AssocInitDelta::Pairs(flat) if ctx.state.core.options.dialect == DialectId::Zsh => {
            let elements = flat.iter().map(|text| Element::plain(text.as_bytes()));
            xtrace::record_array(ctx, elements);
        }
        AssocInitDelta::Pairs(flat) => {
            let elements = flat.as_chunks().0.iter().map(|[key, value]| Element {
                key: Some(key.as_bytes()),
                append: false,
                value: value.as_bytes(),
            });
            xtrace::record_array(ctx, elements);
        }
        AssocInitDelta::Keyed(ops) => {
            let elements = ops.iter().map(|(key, value, append)| Element {
                key: Some(key.as_bytes()),
                append: *append,
                value: value.as_bytes(),
            });
            xtrace::record_array(ctx, elements);
        }
    }
    Ok(delta)
}

fn expand_assoc_items<W: OsWorld, B: BuiltinDispatcher<W>>(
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
    if ctx.state.core.options.dialect == DialectId::Bash {
        let mut raw = Vec::with_capacity(items.len());
        for item in items {
            if let ArrayInitItem::Value(w) = item {
                raw.push(expand_word_scalar(ctx, unit, *w)?);
            }
        }
        let mut flat = Vec::with_capacity(raw.len() + 1);
        let mut iter = raw.into_iter();
        while let Some(k) = iter.next() {
            let v = iter.next().unwrap_or_default();
            if k.is_empty() {
                crate::vm::diag::write_diag_stderr(
                    ctx.state,
                    ctx.world,
                    None,
                    br#""": bad array subscript"#,
                );
                continue;
            }
            flat.push(k);
            flat.push(v);
        }
        return Ok(AssocInitDelta::Pairs(flat));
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
pub(crate) fn apply_assoc_delta(
    map: &mut FxHashMap<SmallBytes, SmallBytes>,
    delta: AssocInitDelta,
    attr: StoreAttr,
    strip_nuls: bool,
) {
    match delta {
        AssocInitDelta::Pairs(flat) => {
            map.reserve(flat.len() / 2);
            let mut iter = flat.into_iter();
            while let (Some(k), Some(v)) = (iter.next(), iter.next()) {
                map.insert(maybe_strip(k, strip_nuls), maybe_strip(v, strip_nuls));
            }
        }
        AssocInitDelta::Keyed(ops) => {
            map.reserve(ops.len());
            for (k, v, append) in ops {
                let (k, v) = (maybe_strip(k, strip_nuls), maybe_strip(v, strip_nuls));
                if append && let Some(existing) = map.get_mut(&k) {
                    *existing = attr.append(existing, &v);
                } else {
                    map.insert(k, v);
                }
            }
        }
    }
}

/// Evaluates an indexed-array initializer without mutating or cloning any existing array.
pub(crate) fn eval_indexed_array_delta<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    items: &[ArrayInitItem],
) -> Result<IndexedInitDelta, VmError> {
    let delta = expand_indexed_items(ctx, unit, items)?;
    if !xtrace::is_recording(ctx) {
        return Ok(delta);
    }
    match &delta {
        IndexedInitDelta::Values(values) => {
            let elements = values.iter().map(|value| Element::plain(value.as_bytes()));
            xtrace::record_array(ctx, elements);
        }
        IndexedInitDelta::Ops(ops) => {
            let keys: Vec<Option<String>> = ops
                .iter()
                .map(|op| match op {
                    IndexedInitOp::Push(_) => None,
                    IndexedInitOp::Keyed { idx, .. } => Some(idx.to_string()),
                })
                .collect();
            let elements = ops.iter().zip(&keys).map(|(op, key)| match op {
                IndexedInitOp::Push(value) => Element::plain(value.as_bytes()),
                IndexedInitOp::Keyed { val, append, .. } => Element {
                    key: key.as_ref().map(String::as_bytes),
                    append: *append,
                    value: val.as_bytes(),
                },
            });
            xtrace::record_array(ctx, elements);
        }
    }
    Ok(delta)
}

fn expand_indexed_items<W: OsWorld, B: BuiltinDispatcher<W>>(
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
                let val = expand_word_scalar(ctx, unit, *value)?;
                if ctx.state.core.options.dialect == DialectId::Bash {
                    if k_str.is_empty() {
                        return Err(VmError::Runtime(format!(
                            "[]={}: bad array subscript",
                            String::from_utf8_lossy(val.as_bytes())
                        )));
                    }
                    if matches!(k_str.as_bytes(), b"*" | b"@") {
                        return Err(VmError::Runtime(format!(
                            "[{}]={}: cannot assign to non-numeric index",
                            String::from_utf8_lossy(k_str.as_bytes()),
                            String::from_utf8_lossy(val.as_bytes())
                        )));
                    }
                    if ctx.state.get_bash_shopt("array_expand_once") == Some(true)
                        && (k_str.as_bytes().windows(2).any(|w| w == b"$(")
                            || k_str.as_bytes().contains(&b'`'))
                    {
                        let tok = String::from_utf8_lossy(k_str.as_bytes());
                        return Err(VmError::Arith(format!(
                            "{tok}: arithmetic syntax error: operand expected (error token is \"{tok}\")"
                        )));
                    }
                }
                let idx = coerce_scalar_to_arith(ctx, k_str.as_bytes(), 0)?.to_int();
                if !ctx.state.core.options.sparse_arrays() {
                    check_dense_subscript(idx)?;
                }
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
        let (pos, val, append) = match op {
            IndexedInitOp::Push(field) => (next_pos, maybe_strip(field, strip_nuls), false),
            IndexedInitOp::Keyed { idx, val, append } => {
                let pos = if idx < 0 {
                    elems.len().saturating_sub(idx.unsigned_abs() as usize)
                } else if base == ArrayBase::OneBased {
                    idx.saturating_sub(1).max(0) as usize
                } else {
                    idx as usize
                };
                (pos, maybe_strip(val, strip_nuls), append)
            }
        };
        if pos >= elems.len() {
            elems.resize(pos + 1, SmallBytes::empty());
        }
        elems[pos] = if append {
            concat_bytes(elems[pos].as_bytes(), val.as_bytes())
        } else {
            val
        };
        next_pos = pos + 1;
    }
}

/// Applies an [`IndexedInitDelta`] directly into a Bash sparse array map in place.
///
/// Returns `Err` with a `"bad array subscript"` diagnostic if a negative keyed subscript
/// underflows past index `0`.
pub(crate) fn apply_sparse_delta(
    map: &mut BTreeMap<usize, SmallBytes>,
    delta: IndexedInitDelta,
    attr: StoreAttr,
    strip_nuls: bool,
) -> Result<(), String> {
    let mut next_key = map.keys().next_back().map_or(0, |&k| k.saturating_add(1));
    match delta {
        IndexedInitDelta::Values(values) => {
            for v in values {
                map.insert(next_key, maybe_strip(v, strip_nuls));
                next_key = next_key.saturating_add(1);
            }
        }
        IndexedInitDelta::Ops(ops) => {
            for op in ops {
                let (key, val, append) = match op {
                    IndexedInitOp::Push(field) => (next_key, maybe_strip(field, strip_nuls), false),
                    IndexedInitOp::Keyed { idx, val, append } => {
                        let Some(k) = resolve_sparse_index(idx, map, ArrayBase::ZeroBased) else {
                            let val = String::from_utf8_lossy(val.as_bytes());
                            return Err(format!("[{idx}]={val}: bad array subscript"));
                        };
                        (k, maybe_strip(val, strip_nuls), append)
                    }
                };
                if append && let Some(existing) = map.get_mut(&key) {
                    *existing = attr.append(existing, &val);
                } else {
                    map.insert(key, val);
                }
                next_key = key.saturating_add(1);
            }
        }
    }
    Ok(())
}

/// Builds a Bash `Value::SparseArray` from a `DeclCmd` payload, optionally appending to `existing`.
pub(crate) fn build_bash_sparse_decl(
    existing: Option<&Value>,
    append: bool,
    delta: IndexedInitDelta,
    attr: StoreAttr,
) -> Result<Value, String> {
    let mut map = if append {
        promote_existing_to_sparse(existing).0
    } else {
        BTreeMap::new()
    };
    apply_sparse_delta(&mut map, delta, attr, false)?;
    Ok(Value::SparseArray(Box::new(map)))
}

/// Materializes an existing value into a `BTreeMap<usize, SmallBytes>` for Bash `a+=(...)` fallback.
pub(crate) fn promote_existing_to_sparse(
    existing: Option<&Value>,
) -> (BTreeMap<usize, SmallBytes>, bool) {
    match existing {
        Some(Value::SparseArray(old)) => ((**old).clone(), false),
        Some(Value::DenseArray(old)) => (old.iter().cloned().enumerate().collect(), false),
        Some(Value::Scalar(s)) => (BTreeMap::from([(0, s.clone())]), false),
        Some(Value::Integer(n)) => (BTreeMap::from([(0, SmallBytes::from(n.to_string()))]), true),
        Some(Value::Float(f)) => (
            BTreeMap::from([(0, SmallBytes::from(format!("{f}")))]),
            true,
        ),
        _ => (BTreeMap::new(), false),
    }
}

/// Materializes an existing non-`DenseArray` value into a `Vec<SmallBytes>` for `a+=(...)` fallback.
pub(crate) fn promote_existing_to_dense(existing: Option<&Value>) -> (Vec<SmallBytes>, bool) {
    match existing {
        Some(Value::DenseArray(old)) => (old.clone(), false),
        Some(Value::SparseArray(old)) => (old.values().cloned().collect(), false),
        Some(Value::Scalar(s)) => (vec![s.clone()], false),
        Some(Value::Integer(n)) => (vec![SmallBytes::from(n.to_string())], true),
        Some(Value::Float(f)) => (vec![SmallBytes::from(format!("{f}"))], true),
        _ => (Vec::new(), false),
    }
}
