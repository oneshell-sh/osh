//! Array and associative-array initializer evaluation (`a=(...)`, `a+=(...)`, `[k]=v`, `[k]+=v`).

use osh_core::SmallBytes;
use osh_hir::{ArrayInitItem, AssignScope, HirUnit};
use osh_state::Value;
use osh_sys::OsWorld;
use rustc_hash::FxHashMap;

use crate::arith::coerce_scalar_to_arith;
use crate::error::VmError;
use crate::expand::subscript::expand_assoc_key_word;
use crate::expand::{expand_word_fields, expand_word_scalar};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Evaluates an `AssignRhs::Array(items)` into `(value, demoted_numeric, already_appended)`.
pub(crate) fn eval_array_init<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    items: &[ArrayInitItem],
    scope: AssignScope,
    existing_is_assoc: bool,
    is_append: bool,
    existing_val: Option<&Value>,
) -> Result<(Value, bool, bool), VmError> {
    let is_assoc =
        scope == AssignScope::Assoc || (scope != AssignScope::Array && existing_is_assoc);
    if is_assoc {
        eval_assoc_array_init(ctx, unit, items, is_append, existing_val)
    } else {
        eval_indexed_array_init(ctx, unit, items, is_append, existing_val)
    }
}

fn eval_assoc_array_init<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    items: &[ArrayInitItem],
    is_append: bool,
    existing_val: Option<&Value>,
) -> Result<(Value, bool, bool), VmError> {
    let has_keyed = items
        .iter()
        .any(|it| matches!(it, ArrayInitItem::Keyed { .. }));
    let has_positional = items.iter().any(|it| matches!(it, ArrayInitItem::Value(_)));
    if has_keyed && has_positional {
        return Err(VmError::Runtime(
            "bad [key]=value syntax for associative array".to_owned(),
        ));
    }
    let mut map: FxHashMap<SmallBytes, SmallBytes> =
        if is_append && let Some(Value::AssocArray(old_map)) = existing_val {
            old_map.clone()
        } else {
            FxHashMap::default()
        };
    let mut flat: Vec<SmallBytes> = Vec::new();
    for item in items {
        match item {
            ArrayInitItem::Keyed { key, value, append } => {
                let k = expand_assoc_key_word(ctx, unit, *key)?;
                let v = expand_word_scalar(ctx, unit, *value)?;
                if *append {
                    let mut buf = map
                        .get(&k)
                        .map(|old| old.as_bytes().to_vec())
                        .unwrap_or_default();
                    buf.extend_from_slice(v.as_bytes());
                    map.insert(k, SmallBytes::from(buf));
                } else {
                    map.insert(k, v);
                }
            }
            ArrayInitItem::Value(w) => {
                flat.extend(expand_word_fields(ctx, unit, *w)?);
            }
        }
    }
    if !flat.len().is_multiple_of(2) {
        return Err(VmError::Runtime(
            "bad set of key/value pairs for associative array".to_owned(),
        ));
    }
    for [k, v] in flat.as_chunks::<2>().0 {
        map.insert(k.clone(), v.clone());
    }
    Ok((Value::AssocArray(map), false, is_append))
}

fn eval_indexed_array_init<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    items: &[ArrayInitItem],
    is_append: bool,
    existing_val: Option<&Value>,
) -> Result<(Value, bool, bool), VmError> {
    let (mut elems, demoted) = if is_append {
        match existing_val {
            Some(Value::DenseArray(old)) => (old.clone(), false),
            Some(Value::Scalar(s)) => (vec![s.clone()], false),
            Some(Value::Integer(n)) => (vec![SmallBytes::from(n.to_string())], true),
            Some(Value::Float(f)) => (vec![SmallBytes::from(format!("{f}"))], true),
            Some(Value::SparseArray(map)) => {
                let max_idx = map.keys().copied().max().unwrap_or(0);
                let mut v = vec![SmallBytes::empty(); max_idx];
                for (&k, val) in map {
                    if k > 0 {
                        v[k - 1] = val.clone();
                    }
                }
                (v, false)
            }
            _ => (Vec::with_capacity(items.len()), false),
        }
    } else {
        (Vec::with_capacity(items.len()), false)
    };
    let mut next_pos = elems.len();
    let base = ctx.state.policy.array_base;
    for item in items {
        match item {
            ArrayInitItem::Value(w) => {
                for field in expand_word_fields(ctx, unit, *w)? {
                    if next_pos >= elems.len() {
                        elems.resize(next_pos + 1, SmallBytes::empty());
                    }
                    elems[next_pos] = field;
                    next_pos += 1;
                }
            }
            ArrayInitItem::Keyed { key, value, append } => {
                let k_str = expand_word_scalar(ctx, unit, *key)?;
                let idx = coerce_scalar_to_arith(ctx, k_str.as_bytes(), 0)?.to_int();
                let v = expand_word_scalar(ctx, unit, *value)?;
                let pos = if idx < 0 {
                    elems.len().saturating_sub(idx.unsigned_abs() as usize)
                } else if base == osh_core::ArrayBase::OneBased {
                    idx.saturating_sub(1).max(0) as usize
                } else {
                    idx as usize
                };
                if pos >= elems.len() {
                    elems.resize(pos + 1, SmallBytes::empty());
                }
                if *append {
                    let mut buf = elems[pos].as_bytes().to_vec();
                    buf.extend_from_slice(v.as_bytes());
                    elems[pos] = SmallBytes::from(buf);
                } else {
                    elems[pos] = v;
                }
                next_pos = pos + 1;
            }
        }
    }
    Ok((Value::DenseArray(elems), demoted, is_append))
}
