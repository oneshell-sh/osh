//! Bash `localvar_inherit` / `-I` local variable inheritance and readonly-shadow checks.

use std::sync::Arc;

use osh_core::{ExitStatus, SmallBytes, Symbol};
use osh_state::{ScopeCell, ScopeKind, ShellState, Value, VarFlags};
use osh_sys::OsWorld;
use osh_vm::VmError;

use super::apply::{TypesetOpts, local_frame_idx, report_var_state_err, update_slot_flags};
use crate::util::write_builtin_stderr;

pub(super) fn tempenv_binding_for_local(
    sym: Symbol,
    state: &ShellState,
) -> Option<(Option<Value>, VarFlags)> {
    let lf = local_frame_idx(state);
    for frame in state.scopes.frames[..lf].iter().rev() {
        if !matches!(frame.kind, ScopeKind::TempEnv) {
            break;
        }
        if let Some(si) = frame.find_slot(sym)
            && let ScopeCell::Slot(slot) = &frame.slots[si]
        {
            return Some((slot.value.clone(), slot.flags & VarFlags::EXPORT));
        }
    }
    None
}

pub(super) fn is_inherit_active(opts: &TypesetOpts, state: &ShellState) -> bool {
    opts.inherit || state.get_bash_shopt("localvar_inherit") == Some(true)
}

/// Returns `true` if `local name` in Bash is blocked because an enclosing visible slot is
/// `readonly` (emitting `cmd_name: name: readonly variable`).
pub(super) fn check_local_outer_readonly<W: OsWorld>(
    cmd_name: &str,
    name_b: &[u8],
    sym: Symbol,
    state: &ShellState,
    world: &mut W,
) -> bool {
    if let Some(outer) = state.scopes.get(sym, state.policy.scope_mode)
        && !outer.flags.contains(VarFlags::LOCAL)
        && outer.flags.contains(VarFlags::READONLY)
    {
        let name = String::from_utf8_lossy(name_b);
        write_builtin_stderr(
            state,
            world,
            cmd_name,
            &format!("{name}: readonly variable"),
        );
        return true;
    }
    false
}

/// Returns `(is_arr, is_assoc)` of any outer visible slot when local inheritance is active, and
/// checks whether `opts` conflicts with that outer array kind.
pub(super) fn check_outer_inherit_conflict<W: OsWorld>(
    cmd_name: &str,
    name_b: &[u8],
    sym: Symbol,
    opts: &TypesetOpts,
    state: &ShellState,
    world: &mut W,
) -> Result<(bool, bool), ExitStatus> {
    if !is_inherit_active(opts, state) {
        return Ok((false, false));
    }
    let Some(outer) = state.scopes.get(sym, state.policy.scope_mode) else {
        return Ok((false, false));
    };
    let outer_is_assoc =
        outer.flags.contains(VarFlags::ASSOC) || matches!(outer.value, Some(Value::AssocArray(_)));
    let outer_is_arr = outer.flags.contains(VarFlags::ARRAY)
        || matches!(
            outer.value,
            Some(Value::DenseArray(_) | Value::SparseArray(_))
        );
    if let Some(problem) = opts.array_conflict(outer_is_arr, outer_is_assoc) {
        let name = String::from_utf8_lossy(name_b);
        write_builtin_stderr(state, world, cmd_name, &format!("{name}: {problem}"));
        return Err(ExitStatus::FAILURE);
    }
    Ok((outer_is_arr, outer_is_assoc))
}

/// Returns the outer value and flags to inherit for a fresh local variable when `-I` or
/// `localvar_inherit` is active.
pub(super) fn inherited_slot_for_local(
    sym: Symbol,
    opts: &TypesetOpts,
    state: &ShellState,
) -> Option<(Option<Value>, VarFlags)> {
    if !is_inherit_active(opts, state) {
        return None;
    }
    let outer = state.scopes.get(sym, state.policy.scope_mode)?;
    let flags = outer.flags.difference(VarFlags::READONLY | VarFlags::LOCAL);
    Some((outer.value.clone(), flags))
}

/// Declares a fresh local variable inheriting from any visible outer slot (when `-I` or
/// `localvar_inherit` is enabled and no explicit non-append RHS overwrote it).
#[expect(
    clippy::too_many_arguments,
    reason = "local inheritance applies outer value/flags, optional append, and typeset flags"
)]
pub(super) fn declare_inherited_local<W: OsWorld>(
    cmd_name: &str,
    sym: Symbol,
    val_opt: Option<&[u8]>,
    initial_val: Option<Value>,
    append: bool,
    opts: &TypesetOpts,
    is_local_special_arr: bool,
    state: &mut ShellState,
    world: &mut W,
) -> Result<Option<ExitStatus>, VmError> {
    if !is_inherit_active(opts, state) || (val_opt.is_some() && !append) {
        return Ok(None);
    }
    let Some((outer_val_opt, outer_flags)) = inherited_slot_for_local(sym, opts, state) else {
        return Ok(None);
    };
    let (fmt_add, clear) = opts.format_flag_masks();
    let mut effective_add = (outer_flags | opts.add_flags | fmt_add).difference(opts.remove_flags);
    if is_local_special_arr {
        effective_add |= VarFlags::ARRAY;
    }
    let converted_val = match outer_val_opt {
        Some(Value::Scalar(s)) if effective_add.contains(VarFlags::ASSOC) => {
            let mut map = rustc_hash::FxHashMap::default();
            map.insert(SmallBytes::from("0"), s);
            Some(Value::AssocArray(Arc::new(map)))
        }
        Some(Value::Scalar(s)) if effective_add.contains(VarFlags::ARRAY) => {
            Some(Value::DenseArray(vec![s]))
        }
        other => other,
    };
    let final_val = if append {
        match (converted_val, initial_val) {
            (Some(Value::DenseArray(mut elems)), Some(v)) => {
                let s = v.to_scalar_bytes(b' ');
                if elems.is_empty() {
                    elems.push(s);
                } else {
                    let mut buf = elems[0].as_bytes().to_vec();
                    buf.extend_from_slice(s.as_bytes());
                    elems[0] = SmallBytes::from(buf);
                }
                Some(Value::DenseArray(elems))
            }
            (Some(Value::SparseArray(mut map)), Some(v)) => {
                let s = v.to_scalar_bytes(b' ');
                let cur = map.get(&0).map(SmallBytes::as_bytes).unwrap_or_default();
                let mut buf = cur.to_vec();
                buf.extend_from_slice(s.as_bytes());
                map.insert(0, SmallBytes::from(buf));
                Some(Value::SparseArray(map))
            }
            (Some(Value::AssocArray(mut map)), Some(v)) => {
                let s = v.to_scalar_bytes(b' ');
                let k = SmallBytes::from("0");
                let cur = map
                    .get(k.as_bytes())
                    .map(SmallBytes::as_bytes)
                    .unwrap_or_default();
                let mut buf = cur.to_vec();
                buf.extend_from_slice(s.as_bytes());
                Arc::make_mut(&mut map).insert(k, SmallBytes::from(buf));
                Some(Value::AssocArray(map))
            }
            (Some(cur), Some(v)) => {
                let mut buf = cur.to_scalar_bytes(b' ').as_bytes().to_vec();
                buf.extend_from_slice(v.to_scalar_bytes(b' ').as_bytes());
                Some(Value::Scalar(SmallBytes::from(buf)))
            }
            (None, Some(v)) => Some(v),
            (cur, None) => cur,
        }
    } else {
        converted_val
    };
    if let Err(err) = state.scopes.declare_local(sym, final_val, effective_add) {
        report_var_state_err(state, world, cmd_name, &err);
        return Ok(Some(ExitStatus::FAILURE));
    }
    if !fmt_add.is_empty()
        || !clear.is_empty()
        || opts.justify_width.is_some()
        || effective_add.contains(VarFlags::UNIQUE)
    {
        let _ = update_slot_flags(state, sym, fmt_add, clear, opts.justify_width, true);
    }
    if let Some(slot) = state
        .scopes
        .frames
        .get(local_frame_idx(state))
        .and_then(|f| f.find_slot(sym).map(|si| &f.slots[si]))
        && matches!(slot, ScopeCell::Slot(_))
    {
        return Ok(Some(ExitStatus::SUCCESS));
    }
    Ok(Some(ExitStatus::SUCCESS))
}
