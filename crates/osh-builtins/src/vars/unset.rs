//! `unset 'name[subscript]'`.

use osh_core::{DialectId, Symbol};
use osh_hir::AssignScope;
use osh_state::{ShellState, Value, VarFlags, resolve_sparse_index};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};
use std::sync::Arc;

use super::opts::report_unset_err;
use crate::util::{eval_arith_int_arg, write_builtin_stderr};

fn bash_compat_level(state: &ShellState) -> u32 {
    let Some(sym) = state.interner.lookup(b"BASH_COMPAT") else {
        return 53;
    };
    let Some(val) = state
        .scopes
        .get(sym, state.policy.scope_mode)
        .and_then(|s| s.value.as_ref())
    else {
        return 53;
    };
    let raw = val.to_scalar_bytes(b' ');
    let s = std::str::from_utf8(raw.as_bytes().trim_ascii()).unwrap_or("");
    if s.is_empty() {
        return 53;
    }
    if let Some((maj, min)) = s.split_once('.')
        && let (Ok(a), Ok(b)) = (maj.parse::<u32>(), min.parse::<u32>())
    {
        return a * 10 + b;
    }
    s.parse::<u32>().unwrap_or(53)
}

/// Runs `unset 'name[key]'`. Returns `false` if it fails, and reports it.
pub(super) fn unset_array_element<W: OsWorld>(
    sym: Symbol,
    key: &[u8],
    from_nameref: bool,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<bool, VmError> {
    let is_bash = state.policy.dialect == DialectId::Bash;
    if is_bash {
        match state.interner.try_resolve(sym) {
            Some(b"BASH_ALIASES") => {
                if let Some(ksym) = state.interner.lookup(key) {
                    state.aliases_mut().remove_normal(ksym);
                }
                return Ok(true);
            }
            Some(b"BASH_CMDS") => {
                if let Some(ksym) = state.interner.lookup(key) {
                    state.path_cache.remove(&ksym);
                }
                return Ok(true);
            }
            _ => {}
        }
    }
    let Some((is_readonly, mut val)) =
        state
            .scopes
            .get(sym, state.policy.scope_mode)
            .and_then(|s| {
                s.value
                    .clone()
                    .map(|v| (s.flags.contains(VarFlags::READONLY), v))
            })
    else {
        return Ok(true);
    };
    if is_bash && matches!(key, b"@" | b"*") && !matches!(val, Value::AssocArray(_)) {
        if is_readonly {
            report_unset_err(
                state,
                world,
                "unset",
                &osh_state::StateError::ReadonlyVariable { name: sym },
            );
            return Ok(false);
        }
        if bash_compat_level(state) <= 51 {
            return unset_whole(sym, state, world);
        }
        match &mut val {
            Value::SparseArray(map) => {
                map.clear();
                let policy = state.policy.clone();
                let _ = state
                    .scopes
                    .set_var(sym, val, AssignScope::Default, &policy);
                return Ok(true);
            }
            Value::DenseArray(elems) => {
                elems.clear();
                let policy = state.policy.clone();
                let _ = state
                    .scopes
                    .set_var(sym, val, AssignScope::Default, &policy);
                return Ok(true);
            }
            _ => return unset_whole(sym, state, world),
        }
    }
    let changed = match &mut val {
        Value::AssocArray(map) => {
            let expanded;
            let eff_key = if is_bash
                && !state.get_bash_shopt("assoc_expand_once").unwrap_or(false)
                && (key.contains(&b'$')
                    || key.contains(&b'`')
                    || key.contains(&b'\\')
                    || key.contains(&b'"')
                    || key.contains(&b'\''))
            {
                match host.expand_text(state, world, osh_core::SmallBytes::from_slice(key)) {
                    Ok(res) => {
                        expanded = res;
                        expanded.as_bytes()
                    }
                    Err(_) if map.contains_key(key) => key,
                    Err(err) => return Err(err),
                }
            } else {
                key
            };
            Arc::make_mut(map).remove(eff_key);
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
            if from_nameref {
                return Ok(true);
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

/// Resolves nameref chain for `unset 'n[0]'` -> `unset 'v[0]'`.
pub(super) fn resolve_unset_array_sym(state: &ShellState, sym: Symbol) -> Symbol {
    if state.policy.dialect != DialectId::Bash {
        return sym;
    }
    let mut cur = sym;
    for _ in 0..=osh_state::MAX_NAMEREF_HOPS {
        if let Some((_, _, target, None, _)) = state
            .scopes
            .lookup_nameref_cell(cur, state.policy.scope_mode)
            && !state.scopes.is_empty_nameref_target(target)
        {
            cur = target;
            continue;
        }
        break;
    }
    cur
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
