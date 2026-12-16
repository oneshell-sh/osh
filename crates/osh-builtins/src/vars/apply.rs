//! Helpers for `typeset` option parsing, subscript assignment, and slot flag updates.

use osh_core::{ArrayBase, SmallBytes, Symbol};
use osh_hir::AssignScope;
use osh_state::{ScopeCell, ScopeKind, ShellState, Value, VarFlags};
use osh_sys::OsWorld;
use osh_vm::VmError;

use crate::util::{parse_int_arg, write_stderr};

/// Global frame index inside `ScopeStack::frames` (`Universal = 0`, `Global = 1`).
pub(super) const GLOBAL_FRAME_IDX: usize = 1;

pub(super) fn local_frame_idx(state: &ShellState) -> usize {
    for (idx, frame) in state.scopes.frames.iter().enumerate().rev() {
        if !matches!(frame.kind, ScopeKind::TempEnv) {
            return idx;
        }
    }
    GLOBAL_FRAME_IDX
}

pub(super) fn parse_opt_num(
    b: &[u8],
    ci: usize,
    args: &[SmallBytes],
    idx: usize,
    consumed_next: &mut bool,
    min: i64,
    max: i64,
) -> Option<i64> {
    if ci + 1 < b.len() && b[ci + 1].is_ascii_digit() {
        return parse_int_arg(&b[ci + 1..]).filter(|v| (min..=max).contains(v));
    }
    if ci + 1 == b.len()
        && let Some(next) = args.get(idx + 1)
        && !next.is_empty()
        && next.as_bytes().iter().all(u8::is_ascii_digit)
    {
        *consumed_next = true;
        return parse_int_arg(next.as_bytes()).filter(|v| (min..=max).contains(v));
    }
    None
}

pub(super) fn apply_typeset_subscript<W: OsWorld>(
    cmd_name: &str,
    base: &[u8],
    key: &[u8],
    val: &[u8],
    make_local: bool,
    state: &mut ShellState,
    world: &mut W,
) -> Result<bool, VmError> {
    let err_msg = || {
        format!(
            "{}[{}]: can't create local array elements",
            String::from_utf8_lossy(base),
            String::from_utf8_lossy(key)
        )
    };
    let Some(sym) = state.interner.lookup(base) else {
        write_stderr(world, cmd_name, &err_msg());
        return Ok(false);
    };
    let fi = if make_local {
        let lfi = local_frame_idx(state);
        if state.scopes.frames[lfi].find_slot(sym).is_none() {
            write_stderr(world, cmd_name, &err_msg());
            return Ok(false);
        }
        lfi
    } else {
        let Some((found_fi, _)) = state
            .scopes
            .frames
            .iter()
            .enumerate()
            .rev()
            .find_map(|(i, f)| f.find_slot(sym).map(|si| (i, si)))
        else {
            write_stderr(world, cmd_name, &err_msg());
            return Ok(false);
        };
        found_fi
    };
    let Some(si) = state.scopes.frames[fi].find_slot(sym) else {
        return Ok(false);
    };
    let base_idx = state.policy.array_base;
    if let ScopeCell::Slot(ref mut slot) = state.scopes.frames[fi].slots[si] {
        let cur = slot.value.get_or_insert_with(Value::default);
        match cur {
            Value::AssocArray(m) => {
                m.insert(SmallBytes::from_slice(key), SmallBytes::from_slice(val));
            }
            Value::DenseArray(_) | Value::SparseArray(_) => {
                if let Some(n) = parse_int_arg(key) {
                    cur.set_indexed(n, base_idx, SmallBytes::from_slice(val));
                }
            }
            Value::Scalar(s) => {
                if let Some(n) = parse_int_arg(key) {
                    let raw = s.as_bytes();
                    let pos = if base_idx == ArrayBase::OneBased {
                        n.saturating_sub(1).max(0) as usize
                    } else {
                        n.max(0) as usize
                    };
                    let mut out = Vec::with_capacity(raw.len() + val.len());
                    if pos >= raw.len() {
                        out.extend_from_slice(raw);
                        out.extend_from_slice(val);
                    } else {
                        out.extend_from_slice(&raw[..pos]);
                        out.extend_from_slice(val);
                        out.extend_from_slice(&raw[pos + 1..]);
                    }
                    *s = SmallBytes::from(out);
                }
            }
            _ => {}
        }
    }
    Ok(true)
}

pub(super) fn update_slot_flags(
    state: &mut ShellState,
    sym: Symbol,
    add: VarFlags,
    remove: VarFlags,
    justify_width: Option<u16>,
    local_only: bool,
) -> Result<(), VmError> {
    let target_loc = if local_only {
        let fi = local_frame_idx(state);
        state.scopes.frames[fi].find_slot(sym).map(|si| (fi, si))
    } else {
        let mut found = None;
        for (fi, frame) in state.scopes.frames.iter().enumerate().rev() {
            if let Some(si) = frame.find_slot(sym) {
                found = Some((fi, si));
                break;
            }
        }
        found
    };
    let Some((fi, si)) = target_loc else {
        return Ok(());
    };
    let mut resync_tied: Option<Value> = None;
    if let ScopeCell::Slot(ref mut slot) = state.scopes.frames[fi].slots[si] {
        if slot.flags.contains(VarFlags::READONLY) && !remove.is_empty() {
            return Err(VmError::State(osh_state::StateError::ReadonlyVariable {
                name: sym,
            }));
        }
        slot.flags.remove(remove);
        slot.flags |= add;
        if let Some(w) = justify_width {
            slot.justify_width = w;
        }
        if let Some(ref mut val) = slot.value {
            if slot.flags.contains(VarFlags::INTEGER) {
                *val = Value::Integer(val.to_int());
            } else if slot.flags.contains(VarFlags::FLOAT) {
                *val = Value::Float(val.to_float());
            }
            if slot.flags.contains(VarFlags::UNIQUE) {
                val.apply_unique();
                if slot.tied_peer.is_some() {
                    resync_tied = Some(val.clone());
                }
            }
        }
    }
    if let Some(val) = resync_tied {
        let policy = state.policy.clone();
        let scope = if local_only {
            AssignScope::Local
        } else {
            AssignScope::Default
        };
        let _ = state.scopes.set_var(sym, val, scope, &policy);
    }
    Ok(())
}

pub(super) fn split_name_val(bytes: &[u8]) -> (&[u8], Option<&[u8]>) {
    match bytes.iter().position(|&b| b == b'=') {
        Some(pos) => (&bytes[..pos], Some(&bytes[pos + 1..])),
        None => (bytes, None),
    }
}
