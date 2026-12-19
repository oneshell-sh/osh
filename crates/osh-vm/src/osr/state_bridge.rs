//! Entry validation, scope slot location, and writeback bridge between `ShellState` and OSR.

use osh_core::{ExitStatus, ScopeLookupMode, SemanticsPolicy, SmallBytes, Symbol};
use osh_hir::AssignScope;
use osh_state::{
    HotOptions, ScopeCell, ScopeKind, ScopeStack, ShellState, TrapTrigger, Value, VarFlags,
};
use smallvec::SmallVec;

use crate::arith::ArithVal;
use crate::arith::parse::parse_zsh_number;
use crate::error::VmError;
use crate::osr::CompiledOsrLoop;
use crate::osr::array_access::array_slot_allows_osr;
use crate::osr::inline_args::unquoted_args_allow_osr;
use crate::osr::inline_call::inlined_funcs_allow_osr;
use crate::osr::int_text::int_text_is_exact;
use crate::osr::lower::OsrSlotLayout;
use crate::osr::plan::OsrIntVar;
use crate::vm::{ActiveLoop, IterState};

const OSR_FORMAT_FLAGS: VarFlags = VarFlags::LEFT_JUSTIFY
    .union(VarFlags::RIGHT_JUSTIFY)
    .union(VarFlags::ZERO_FILL);

/// Checks whether entering `additional_depth` nested shell function call(s) stays within
/// `FUNCNEST` (or `state.max_call_depth` when unset/negative), matching Tier-1 `effective_funcnest`.
pub(super) fn funcnest_allows_call(state: &ShellState, additional_depth: usize) -> bool {
    let limit = match state.interner.lookup(b"FUNCNEST") {
        None => state.max_call_depth as usize,
        Some(sym) => match state.scopes.try_get(sym, state.policy.scope_mode) {
            Ok(Some(slot)) => slot
                .value
                .as_ref()
                .and_then(|v| {
                    std::str::from_utf8(v.to_scalar_bytes(b' ').as_bytes())
                        .ok()
                        .and_then(|s| s.trim().parse::<i64>().ok())
                })
                .filter(|&n| n >= 0)
                .map_or(state.max_call_depth as usize, |n| n as usize),
            Ok(None) => state.max_call_depth as usize,
            Err(_) => return false,
        },
    };
    let depth = state
        .scopes
        .frames
        .iter()
        .filter(|f| matches!(f.kind, ScopeKind::Function { .. }))
        .count();
    depth.saturating_add(additional_depth) <= limit
}

pub(super) fn state_allows_osr(state: &ShellState, layout: &OsrSlotLayout) -> bool {
    if state.policy.errexit
        || state.hot_opt_any(
            HotOptions::XTRACE
                | HotOptions::ERR_RETURN
                | HotOptions::WARN_NESTED_VAR
                | HotOptions::WARN_CREATE_GLOBAL,
        )
    {
        return false;
    }
    if state.functions.has_warn_nested()
        && state
            .scopes
            .frames
            .iter()
            .rev()
            .find_map(|f| match f.kind {
                ScopeKind::Function { name, .. } => Some(name),
                _ => None,
            })
            .is_some_and(|fn_sym| {
                state
                    .functions
                    .get(fn_sym)
                    .is_some_and(|e| e.warn_nested_var)
            })
    {
        return false;
    }
    if state.traps.get(TrapTrigger::Debug).is_some()
        || state.traps.get(TrapTrigger::Err).is_some()
        || state.traps.get(TrapTrigger::Zerr).is_some()
    {
        return false;
    }
    if !layout.match_pat_raws.is_empty() && !state.disabled_patterns.is_empty() {
        return false;
    }
    if layout.has_array_index_get && state.hot_opt(HotOptions::KSH_ZERO_SUBSCRIPT) {
        return false;
    }
    if state.policy.nounset && (layout.has_array_index_get || layout.has_assoc_get) {
        return false;
    }
    if layout.has_assoc_set && state.scopes.allexport {
        return false;
    }
    if state.scopes.allexport
        && (layout.has_local_decl || layout.array_vars.iter().any(|a| a.written))
    {
        return false;
    }
    if !layout.inlined_funcs.is_empty()
        && (state.xtrace_local
            || state.func_exit_trap.is_some()
            || !inlined_funcs_allow_osr(&layout.inlined_funcs, state)
            || !funcnest_allows_call(state, 1))
    {
        return false;
    }
    if !unquoted_args_allow_osr(layout.unquoted_args, state) {
        return false;
    }
    if layout.uses_flow_builtins {
        for name in [b"break".as_slice(), b"continue".as_slice()] {
            if state.disabled_builtins.contains(name) {
                return false;
            }
            if let Some(sym) = state.interner.lookup(name)
                && state.functions.get(sym).is_some()
            {
                return false;
            }
        }
    }
    for &name in &layout.checked_builtins {
        if state.disabled_builtins.contains(name) {
            return false;
        }
        if let Some(sym) = state.interner.lookup(name)
            && state.functions.get(sym).is_some()
        {
            return false;
        }
    }
    true
}

#[expect(
    clippy::too_many_arguments,
    reason = "single-pass read-only OSR entry validation populates slot buffers and pinned locations"
)]
pub(super) fn populate_and_validate_osr_inputs(
    compiled: &CompiledOsrLoop,
    lp: &ActiveLoop,
    iter_state: Option<&IterState>,
    state: &ShellState,
    local_slots: &mut [u64],
    bytes_vars: &mut [SmallBytes],
    array_locs: &mut SmallVec<[(usize, usize); 4]>,
    assoc_locs: &mut SmallVec<[(usize, usize); 4]>,
) -> Result<bool, VmError> {
    let layout = &compiled.layout;
    let mode = state.policy.scope_mode;
    let check_ascii = layout.has_bytes_len && state.hot_opt(HotOptions::MULTIBYTE);

    if check_ascii && compiled.literals.iter().any(|l| !l.as_bytes().is_ascii()) {
        return Ok(false);
    }

    for var in &layout.int_vars {
        if var.is_local {
            local_slots[var.slot.index()] = 0;
            continue;
        }
        let Ok(slot_opt) = state.scopes.try_get(var.sym, mode) else {
            return Ok(false);
        };
        if var.str_read && !int_text_is_exact(slot_opt, var.str_entry) {
            return Ok(false);
        }
        let init_val = match slot_opt {
            None => {
                if state.policy.nounset && var.read_before_write {
                    return Ok(false);
                }
                0i64
            }
            Some(slot) => {
                if slot.flags.intersects(VarFlags::SPECIAL | OSR_FORMAT_FLAGS) {
                    return Ok(false);
                }
                if var.written
                    && (slot.tied_peer.is_some()
                        || slot.flags.intersects(
                            VarFlags::READONLY
                                | VarFlags::FLOAT
                                | VarFlags::LOWERCASE
                                | VarFlags::UPPERCASE,
                        ))
                {
                    return Ok(false);
                }
                if slot.flags.contains(VarFlags::FLOAT) {
                    return Ok(false);
                }
                match &slot.value {
                    None => 0i64,
                    Some(Value::Integer(n)) => *n,
                    Some(Value::Scalar(s)) => {
                        let bytes = s.as_bytes();
                        if bytes.iter().all(u8::is_ascii_whitespace) {
                            0i64
                        } else if let Some(ArithVal::Int(n)) = parse_zsh_number(bytes) {
                            n
                        } else {
                            return Ok(false);
                        }
                    }
                    Some(_) => return Ok(false),
                }
            }
        };
        local_slots[var.slot.index()] = init_val as u64;
    }

    let lit_len = compiled.literals.len();
    for var in &layout.bytes_vars {
        if var.is_local {
            bytes_vars[var.init_bytes_idx] = SmallBytes::empty();
            local_slots[var.slot.index()] = (lit_len + var.init_bytes_idx) as u64;
            continue;
        }
        let Ok(slot_opt) = state.scopes.try_get(var.sym, mode) else {
            return Ok(false);
        };
        let init_bytes = match slot_opt {
            None => {
                if state.policy.nounset && var.read_before_write {
                    return Ok(false);
                }
                SmallBytes::empty()
            }
            Some(slot) => {
                if slot.flags.intersects(VarFlags::SPECIAL | OSR_FORMAT_FLAGS) {
                    return Ok(false);
                }
                if var.written
                    && (slot.tied_peer.is_some()
                        || slot.flags.intersects(
                            VarFlags::READONLY
                                | VarFlags::INTEGER
                                | VarFlags::FLOAT
                                | VarFlags::LOWERCASE
                                | VarFlags::UPPERCASE,
                        ))
                {
                    return Ok(false);
                }
                match &slot.value {
                    None => SmallBytes::empty(),
                    Some(Value::Scalar(s)) => s.clone(),
                    Some(_) => return Ok(false),
                }
            }
        };
        if check_ascii && !init_bytes.as_bytes().is_ascii() {
            return Ok(false);
        }
        bytes_vars[var.init_bytes_idx] = init_bytes;
        local_slots[var.slot.index()] = (lit_len + var.init_bytes_idx) as u64;
    }

    for arr in &layout.array_vars {
        let Some((fi, si)) = locate_plain_slot(&state.scopes, arr.sym, mode) else {
            return Ok(false);
        };
        let ScopeCell::Slot(ref slot) = state.scopes.frames[fi].slots[si] else {
            return Ok(false);
        };
        if slot.flags.intersects(VarFlags::SPECIAL | OSR_FORMAT_FLAGS) {
            return Ok(false);
        }
        if !array_slot_allows_osr(slot, arr.written, check_ascii) || array_locs.contains(&(fi, si))
        {
            return Ok(false);
        }
        array_locs.push((fi, si));
    }

    for assoc in &layout.assoc_vars {
        let Some((fi, si)) = locate_plain_slot(&state.scopes, assoc.sym, mode) else {
            return Ok(false);
        };
        if assoc_locs.contains(&(fi, si)) {
            return Ok(false);
        }
        let ScopeCell::Slot(ref slot) = state.scopes.frames[fi].slots[si] else {
            return Ok(false);
        };
        if slot.tied_peer.is_some() || slot.flags.intersects(VarFlags::SPECIAL | OSR_FORMAT_FLAGS) {
            return Ok(false);
        }
        if assoc.written
            && slot.flags.intersects(
                VarFlags::READONLY
                    | VarFlags::UNIQUE
                    | VarFlags::EXPORT
                    | VarFlags::INTEGER
                    | VarFlags::FLOAT
                    | VarFlags::LOWERCASE
                    | VarFlags::UPPERCASE,
            )
        {
            return Ok(false);
        }
        let Some(Value::AssocArray(ref map)) = slot.value else {
            return Ok(false);
        };
        if check_ascii && map.values().any(|v| !v.as_bytes().is_ascii()) {
            return Ok(false);
        }
        assoc_locs.push((fi, si));
    }

    if layout.is_repeat {
        let Some(IterState::Repeat { remaining }) = iter_state else {
            return Ok(false);
        };
        let Ok(rem_i64) = i64::try_from(*remaining) else {
            return Ok(false);
        };
        let slot = layout.iter_slot.expect("repeat iter_slot");
        local_slots[slot.index()] = rem_i64 as u64;
    } else if layout.for_in_var.is_some() {
        let Some(IterState::ForIn { items, idx }) = iter_state else {
            return Ok(false);
        };
        if check_ascii && items.iter().any(|e| !e.as_bytes().is_ascii()) {
            return Ok(false);
        }
        let Ok(idx_i64) = i64::try_from(*idx) else {
            return Ok(false);
        };
        let Ok(len_i64) = i64::try_from(items.len()) else {
            return Ok(false);
        };
        local_slots[layout.iter_slot.expect("for-in iter_slot").index()] = idx_i64 as u64;
        local_slots[layout.iter_len_slot.expect("for-in len_slot").index()] = len_i64 as u64;
    }

    local_slots[layout.epoch_slot.index()] = state.scopes.scope_epoch();
    local_slots[layout.status_slot.index()] = i64::from(lp.last_body_status.0) as u64;
    Ok(true)
}

pub(super) fn locate_plain_slot(
    scopes: &ScopeStack,
    sym: Symbol,
    mode: ScopeLookupMode,
) -> Option<(usize, usize)> {
    let active_local_frame = if scopes.has_private_vars {
        scopes.active_local_frame_idx()
    } else {
        usize::MAX
    };
    let mut idx = scopes.frames.len();
    while idx > 0 {
        idx -= 1;
        let frame = &scopes.frames[idx];
        if let Some(slot_idx) = frame.find_slot(sym) {
            match &frame.slots[slot_idx] {
                ScopeCell::Slot(s) => {
                    if scopes.has_private_vars
                        && idx != active_local_frame
                        && s.flags.contains(VarFlags::PRIVATE)
                    {
                        continue;
                    }
                    return Some((idx, slot_idx));
                }
                ScopeCell::Nameref { .. } | ScopeCell::UnsetShadow => return None,
            }
        }
        if mode == ScopeLookupMode::Lexical
            && matches!(
                frame.kind,
                ScopeKind::Function {
                    lexical_barrier: true,
                    ..
                }
            )
            && idx > 1
        {
            idx = 2;
        }
    }
    None
}

fn writeback_int(
    var: &OsrIntVar,
    local_slots: &[u64],
    state: &mut ShellState,
    policy: &SemanticsPolicy,
) -> Result<(), VmError> {
    let val = local_slots[var.slot.index()] as i64;
    let keep_scalar = state
        .scopes
        .get(var.sym, policy.scope_mode)
        .is_some_and(|s| {
            !s.flags.intersects(VarFlags::INTEGER | VarFlags::FLOAT)
                && matches!(s.value, Some(Value::Scalar(_)))
        });
    let value = if (var.written_as_scalar && !var.written_as_arith) || keep_scalar {
        Value::Scalar(SmallBytes::from(val.to_string()))
    } else {
        Value::Integer(val)
    };
    state
        .scopes
        .set_var(var.sym, value, AssignScope::Default, policy)?;
    Ok(())
}

/// Writes back integers changed by a loop condition (`while (( i++ < n ))`) that ended the loop
/// before native code ran the body. Body-only variables keep their values.
pub(super) fn writeback_condition_effects(
    layout: &OsrSlotLayout,
    state: &mut ShellState,
    entry_slots: &[u64],
    local_slots: &[u64],
) -> Result<(), VmError> {
    let policy = state.policy.clone();
    for var in &layout.int_vars {
        let slot = var.slot.index();
        if !var.is_local && var.written && entry_slots[slot] != local_slots[slot] {
            writeback_int(var, local_slots, state, &policy)?;
        }
    }
    Ok(())
}

pub(super) fn writeback_osr_outputs(
    layout: &OsrSlotLayout,
    lp: &mut ActiveLoop,
    iter_state: Option<&mut IterState>,
    state: &mut ShellState,
    local_slots: &[u64],
    bytes_vars: &[SmallBytes],
) -> Result<(), VmError> {
    let policy = state.policy.clone();

    for var in &layout.int_vars {
        if !var.is_local
            && var.written
            && var.dirty_slot.is_none_or(|ds| local_slots[ds.index()] != 0)
        {
            writeback_int(var, local_slots, state, &policy)?;
        }
    }

    for var in &layout.bytes_vars {
        if !var.is_local
            && var.written
            && var.dirty_slot.is_none_or(|ds| local_slots[ds.index()] != 0)
        {
            let bytes = bytes_vars[var.init_bytes_idx].clone();
            state
                .scopes
                .set_var(var.sym, Value::Scalar(bytes), AssignScope::Default, &policy)?;
        }
    }

    if let Some(iter_slot) = layout.iter_slot {
        let cur = local_slots[iter_slot.index()] as i64;
        match iter_state {
            Some(IterState::Repeat { remaining }) if layout.is_repeat => {
                *remaining = cur.max(0) as u64;
            }
            Some(IterState::ForIn { idx, .. }) if layout.for_in_var.is_some() => {
                *idx = cur.max(0) as usize;
            }
            _ => {}
        }
    }

    let status = ExitStatus(local_slots[layout.status_slot.index()] as i32);
    lp.last_body_status = status;
    state.last_status = status;
    lp.ran_body = true;
    Ok(())
}
