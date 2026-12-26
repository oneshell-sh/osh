//! Slot location lookup, flag updates, and error reporting helpers for `typeset` / `declare`.

use std::sync::Arc;

use osh_core::{DialectId, SmallBytes, Symbol};
use osh_hir::AssignScope;
use osh_state::{ScopeCell, ScopeKind, ShellState, Value, VarFlags};
use osh_sys::OsWorld;
use osh_vm::VmError;

use super::apply::GLOBAL_FRAME_IDX;
use crate::util::{write_builtin_stderr, write_shell_stderr};

pub(super) fn local_frame_idx(state: &ShellState) -> usize {
    for (idx, frame) in state.core.scopes.frames.iter().enumerate().rev() {
        if !matches!(frame.kind, ScopeKind::TempEnv) {
            return idx;
        }
    }
    GLOBAL_FRAME_IDX
}

pub(super) fn find_slot_location(
    state: &ShellState,
    sym: Symbol,
    local_only: bool,
) -> Option<(usize, usize)> {
    let slot_in = |fi: usize| {
        state.core.scopes.frames[fi].find_slot(sym).and_then(|si| {
            matches!(state.core.scopes.frames[fi].slots[si], ScopeCell::Slot(_)).then_some((fi, si))
        })
    };
    if local_only {
        slot_in(local_frame_idx(state))
    } else {
        (0..state.core.scopes.frames.len()).rev().find_map(slot_in)
    }
}

pub(super) fn report_var_state_err<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    cmd_name: &str,
    err: &osh_state::StateError,
) {
    report_var_state_err_opts(state, world, cmd_name, false, err);
}

pub(super) fn report_var_state_err_opts<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    cmd_name: &str,
    is_array_cmd: bool,
    err: &osh_state::StateError,
) {
    let msg = state.describe_error(err);
    let prefix_ro = state.core.options.dialect == DialectId::Bash
        && (matches!(cmd_name, "declare" | "local" | "typeset") || is_array_cmd);
    if matches!(err, osh_state::StateError::ReadonlyVariable { .. }) && !prefix_ro {
        write_shell_stderr(state, world, &msg);
    } else {
        write_builtin_stderr(state, world, cmd_name, &msg);
    }
}

pub(super) fn report_var_vm_err<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    cmd_name: &str,
    err: &VmError,
) {
    match err {
        VmError::State(se) => report_var_state_err(state, world, cmd_name, se),
        other => write_builtin_stderr(state, world, cmd_name, &other.to_string()),
    }
}

pub(super) fn update_slot_flags(
    state: &mut ShellState,
    sym: Symbol,
    add: VarFlags,
    remove: VarFlags,
    justify_width: Option<u16>,
    local_only: bool,
) -> Result<(), VmError> {
    let Some((fi, si)) = find_slot_location(state, sym, local_only) else {
        return Ok(());
    };
    let mut resync_tied: Option<Value> = None;
    if let ScopeCell::Slot(ref mut slot) = state.core.scopes.frames[fi].slots[si] {
        let non_hide_rem = if state.core.options.dialect == DialectId::Bash {
            remove.difference(VarFlags::HIDE_SPECIAL | VarFlags::EXPORT)
        } else {
            remove.difference(VarFlags::HIDE_SPECIAL)
        };
        if slot.flags.contains(VarFlags::READONLY) && !non_hide_rem.is_empty() {
            return Err(VmError::State(osh_state::StateError::ReadonlyVariable {
                name: sym,
            }));
        }
        let old_export = slot.flags.contains(VarFlags::EXPORT);
        let export_will_change =
            ((slot.flags & !remove) | add).contains(VarFlags::EXPORT) != old_export;
        if export_will_change {
            state.core.scopes.note_export_sym(sym);
        }
        let Some(ScopeCell::Slot(slot)) = state.core.scopes.frames[fi].slots.get_mut(si) else {
            return Ok(());
        };
        slot.flags.remove(remove);
        slot.flags |= add;
        let export_changed = slot.flags.contains(VarFlags::EXPORT) != old_export;
        if add.contains(VarFlags::PRIVATE) {
            state.core.scopes.has_private_vars = true;
        }
        if let Some(w) = justify_width {
            slot.justify_width = w;
        }
        if let Some(ref mut val) = slot.value {
            convert_stored(val, slot.flags, state.core.options.dialect);
            if slot.flags.contains(VarFlags::UNIQUE) {
                val.apply_unique();
                if slot.tied_peer.is_some() {
                    resync_tied = Some(val.clone());
                }
            }
        }
        if export_changed {
            state.core.scopes.mark_export_change(fi);
        }
    }
    if let Some(val) = resync_tied {
        let policy = state.core.options;
        let scope = if local_only {
            AssignScope::Local
        } else {
            AssignScope::Default
        };
        let _ = state.core.scopes.set_var(sym, val, scope, &policy);
    }
    Ok(())
}

/// Changes the stored value as the attributes `flags` ask once they apply to its variable.
pub(super) fn convert_stored(val: &mut Value, flags: VarFlags, dialect: DialectId) {
    if dialect == DialectId::Bash {
        // New attributes leave the text alone, but a scalar becomes element 0 of an array.
        if val.is_array() {
            return;
        }
        let text = val.to_scalar_bytes(b' ');
        if flags.contains(VarFlags::ARRAY) {
            *val = Value::SparseArray(Box::new([(0, text)].into()));
        } else if flags.contains(VarFlags::ASSOC) {
            *val = Value::AssocArray(Arc::new(
                [(SmallBytes::from("0"), text)].into_iter().collect(),
            ));
        } else if flags.contains(VarFlags::INTEGER) {
            let number = val.to_int();
            if text.as_bytes() == number.to_string().as_bytes() {
                *val = Value::Integer(number);
            }
        }
    } else if flags.contains(VarFlags::INTEGER) {
        *val = Value::Integer(if val.is_array() { 0 } else { val.to_int() });
    } else if flags.contains(VarFlags::FLOAT) {
        *val = Value::Float(if val.is_array() { 0.0 } else { val.to_float() });
    }
}
