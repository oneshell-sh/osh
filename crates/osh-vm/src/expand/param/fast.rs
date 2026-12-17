//! Zero-clone fast paths for common named parameter expansions (`${#var}`, `${(k)assoc}`, `${(v)assoc}`).

use osh_core::SmallBytes;
use osh_hir::{ParamExpand, ParamOp, ParamTarget, ZshParamFlag};
use osh_state::Value;
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::expand::param::slice_ops::active_str_indexing;
use crate::expand::var_format::FORMAT_FLAGS;
use crate::expand::zsh_flags::ParamVal;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Evaluates `${#var}` and `${(k)assoc}` / `${(v)assoc}` / `${(@k)assoc}` directly from a
/// borrowed `VarSlot` without cloning the underlying `Value` or associative hash map.
pub(super) fn try_eval_zero_clone_named<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    param: &ParamExpand,
) -> Result<Option<ParamVal>, VmError> {
    if param.subscript.is_some() || !param.modifiers.is_empty() || param.exists_test {
        return Ok(None);
    }
    let ParamTarget::Named(sym) = param.target else {
        return Ok(None);
    };
    let mode = ctx.state.policy.scope_mode;
    let Some(slot) = ctx.state.scopes.try_get(sym, mode)? else {
        return Ok(None);
    };
    if slot.flags.intersects(FORMAT_FLAGS) {
        return Ok(None);
    }
    if matches!(slot.value, Some(Value::AssocArray(_)))
        && ctx.state.interner.try_resolve(sym) == Some(b"sysparams")
    {
        return Ok(None);
    }

    // O(1) zero-clone fast path for `${#var}` (`ParamOp::Length`, no subscript/flags/modifiers).
    if matches!(param.op, ParamOp::Length) && param.zsh_flags.is_empty() {
        let len = match slot.value.as_ref() {
            None => 0,
            Some(Value::Scalar(s)) => {
                if active_str_indexing(ctx).is_utf8() {
                    s.as_str().map_or_else(|_| s.len(), |t| t.chars().count())
                } else {
                    s.len()
                }
            }
            Some(Value::DenseArray(v)) => v.len(),
            Some(Value::SparseArray(m)) => m.len(),
            Some(Value::AssocArray(m)) => m.len(),
            Some(Value::Integer(_) | Value::Float(_)) => return Ok(None),
        };
        return Ok(Some(ParamVal::Scalar(SmallBytes::from(len.to_string()))));
    }

    // Zero-clone fast path for `${(k)assoc}`, `${(v)assoc}`, `${(@k)assoc}`, `${(@v)assoc}`:
    // borrows `FxHashMap` directly and collects only keys or only values without cloning the map.
    if matches!(param.op, ParamOp::None)
        && !param.zsh_flags.is_empty()
        && let Some(Value::AssocArray(map)) = slot.value.as_ref()
    {
        let mut wants_k = false;
        let mut wants_v = false;
        for flag in &param.zsh_flags {
            match flag {
                ZshParamFlag::Keys => wants_k = true,
                ZshParamFlag::Values => wants_v = true,
                ZshParamFlag::Raw(r) if r.as_bytes() == b"@" => {}
                _ => return Ok(None),
            }
        }
        if wants_k || wants_v {
            let out = if wants_k && wants_v {
                let mut interleaved = Vec::with_capacity(map.len() * 2);
                for (k, v) in map.iter() {
                    interleaved.push(k.clone());
                    interleaved.push(v.clone());
                }
                interleaved
            } else if wants_k {
                map.keys().cloned().collect()
            } else {
                map.values().cloned().collect()
            };
            return Ok(Some(ParamVal::Array(out)));
        }
    }

    Ok(None)
}
