//! `unset 'name[subscript]'`.

use osh_core::{DialectId, Symbol};
use osh_hir::AssignScope;
use osh_state::{ShellState, Value, resolve_sparse_index};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};
use std::sync::Arc;

use super::opts::report_unset_err;
use crate::util::{eval_arith_int_arg, write_builtin_stderr};

/// Runs `unset 'name[key]'`. Returns `false` if it fails, and reports it.
pub(super) fn unset_array_element<W: OsWorld>(
    sym: Symbol,
    key: &[u8],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<bool, VmError> {
    if state.policy.dialect == DialectId::Bash && matches!(key, b"@" | b"*") {
        return unset_whole(sym, state, world);
    }
    let Some(mut val) = state
        .scopes
        .get(sym, state.policy.scope_mode)
        .and_then(|s| s.value.clone())
    else {
        return Ok(true);
    };
    let changed = match &mut val {
        Value::AssocArray(map) => {
            Arc::make_mut(map).remove(key);
            true
        }
        Value::SparseArray(_) | Value::DenseArray(_) => {
            let idx = eval_arith_int_arg(key, state, world, host)?;
            if let Value::SparseArray(map) = &val
                && resolve_sparse_index(idx, map, state.policy.array_base).is_none()
            {
                let key = String::from_utf8_lossy(key);
                let message = format!("[{key}]: bad array subscript");
                write_builtin_stderr(state, world, "unset", &message);
                return Ok(false);
            }
            val.unset_indexed(idx, state.policy.array_base);
            true
        }
        // A scalar is element 0 of an array in Bash.
        _ if state.policy.dialect == DialectId::Bash => {
            if eval_arith_int_arg(key, state, world, host)? == 0 {
                return unset_whole(sym, state, world);
            }
            let name = String::from_utf8_lossy(state.interner.resolve_small(sym).as_bytes());
            let message = format!("{name}: not an array variable");
            write_builtin_stderr(state, world, "unset", &message);
            return Ok(false);
        }
        _ => false,
    };
    if changed {
        let policy = state.policy.clone();
        if let Err(err) = state
            .scopes
            .set_var(sym, val, AssignScope::Default, &policy)
        {
            report_unset_err(state, world, "unset", &err);
            return Ok(false);
        }
    }
    Ok(true)
}

fn unset_whole<W: OsWorld>(
    sym: Symbol,
    state: &mut ShellState,
    world: &mut W,
) -> Result<bool, VmError> {
    let reveal_outer = !state.get_bash_shopt("localvar_unset").unwrap_or(false);
    if let Err(err) = state
        .scopes
        .unset_var_bash(sym, state.policy.scope_mode, reveal_outer)
    {
        report_unset_err(state, world, "unset", &err);
        return Ok(false);
    }
    Ok(true)
}
