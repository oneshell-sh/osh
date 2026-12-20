//! Moves variables between `ShellState` and native slots, and decides when native code may run.

use osh_core::{ExitStatus, ScopeLookupMode, SmallBytes, Symbol};
use osh_hir::AssignScope;
use osh_mir::LocalSlot;
use osh_state::{
    HotOptions, ScopeCell, ScopeKind, ScopeStack, ShellState, TrapTrigger, Value, VarFlags, VarSlot,
};
use smallvec::SmallVec;

use crate::arith::stored_int;
use crate::error::VmError;
use crate::osr::array_access::array_slot_allows_osr;
use crate::osr::inline_args::unquoted_args_allow_osr;
use crate::osr::int_slot::{JUSTIFY_FLAGS, load_int, store_int};
use crate::osr::int_text::parse_canonical_decimal;
use crate::osr::layout::SlotLayout;
use crate::osr::plan::{AssocVar, BytesOrigin, BytesVar, IntOrigin, IntVar};

/// Attributes that change text when it is stored.
const CONVERT_FLAGS: VarFlags = VarFlags::READONLY
    .union(VarFlags::INTEGER)
    .union(VarFlags::FLOAT)
    .union(VarFlags::LOWERCASE)
    .union(VarFlags::UPPERCASE);

const SPECIAL_FLAGS: VarFlags = VarFlags::SPECIAL.union(JUSTIFY_FLAGS);

/// Frame and slot index of a variable in the scope stack.
pub(super) type ScopeLoc = (usize, usize);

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

/// Returns `false` when an option or trap observes single commands.
pub(super) fn settings_allow_native(state: &ShellState) -> bool {
    let observed = HotOptions::XTRACE
        | HotOptions::ERR_RETURN
        | HotOptions::WARN_NESTED_VAR
        | HotOptions::WARN_CREATE_GLOBAL;
    !state.policy.errexit
        && !state.hot_opt_any(observed)
        && [TrapTrigger::Debug, TrapTrigger::Err, TrapTrigger::Zerr]
            .into_iter()
            .all(|trigger| state.traps.get(trigger).is_none())
}

/// Checks the settings that the compiled code depends on. `argc` counts the arguments of a
/// function call.
pub(super) fn state_allows_layout(state: &ShellState, layout: &SlotLayout, argc: usize) -> bool {
    let footprint = &layout.footprint;
    let is_renamed = |name: &[u8]| {
        state.disabled_builtins.contains(name)
            || state
                .interner
                .lookup(name)
                .is_some_and(|sym| state.functions.get(sym).is_some())
    };
    let reads_may_fail =
        footprint.has_array_index_get || footprint.has_assoc_get || argc < footprint.max_pos_arg;
    let writes_export = footprint.has_assoc_set
        || footprint.has_local_decl
        || footprint.array_vars.iter().any(|a| a.written);
    (layout.match_pat_raws.is_empty() || state.disabled_patterns.is_empty())
        && !(footprint.has_array_index_get && state.hot_opt(HotOptions::KSH_ZERO_SUBSCRIPT))
        && !(state.policy.nounset && reads_may_fail)
        && !(state.scopes.allexport && writes_export)
        && unquoted_args_allow_osr(footprint.unquoted_args, state)
        && !footprint
            .checked_builtins
            .iter()
            .any(|name| is_renamed(name))
}

/// Values that native code starts with and leaves behind.
pub(super) struct NativeFrame {
    pub(super) local_slots: SmallVec<[u64; 16]>,
    pub(super) bytes_vars: SmallVec<[SmallBytes; 16]>,
    pub(super) array_locs: SmallVec<[ScopeLoc; 4]>,
    pub(super) assoc_locs: SmallVec<[ScopeLoc; 4]>,
}

impl NativeFrame {
    /// Reads the variables of `layout`. `args` are the arguments of a function call. Returns
    /// `None` when a value needs something that native code cannot do.
    pub(super) fn load(
        layout: &SlotLayout,
        literals: &[SmallBytes],
        args: &[SmallBytes],
        status: ExitStatus,
        state: &ShellState,
    ) -> Option<Self> {
        let footprint = &layout.footprint;
        // Native lengths count bytes.
        let needs_ascii = footprint.has_bytes_len && state.hot_opt(HotOptions::MULTIBYTE);
        let is_allowed = |text: &SmallBytes| !needs_ascii || text.as_bytes().is_ascii();
        if !literals.iter().all(is_allowed) {
            return None;
        }

        let mut frame = Self {
            local_slots: SmallVec::from_elem(0, layout.total_local_slots),
            bytes_vars: SmallVec::from_elem(SmallBytes::empty(), footprint.bytes_vars.len()),
            array_locs: SmallVec::with_capacity(footprint.array_vars.len()),
            assoc_locs: SmallVec::with_capacity(footprint.assoc_vars.len()),
        };
        for var in &footprint.int_vars {
            frame.set(var.slot, load_int_var(state, var, args)?);
        }
        for var in &footprint.bytes_vars {
            let text = load_bytes_var(state, var, args)?;
            if !is_allowed(&text) {
                return None;
            }
            frame.bytes_vars[var.init_bytes_idx] = text;
            frame.local_slots[var.slot.index()] = (literals.len() + var.init_bytes_idx) as u64;
        }
        for var in &footprint.array_vars {
            let (loc, slot) = locate_plain_slot(&state.scopes, var.sym, state.policy.scope_mode)?;
            if frame.array_locs.contains(&loc)
                || !array_slot_allows_osr(slot, var.written, needs_ascii)
            {
                return None;
            }
            frame.array_locs.push(loc);
        }
        for var in &footprint.assoc_vars {
            let (loc, slot) = locate_plain_slot(&state.scopes, var.sym, state.policy.scope_mode)?;
            let Some(Value::AssocArray(map)) = &slot.value else {
                return None;
            };
            if frame.assoc_locs.contains(&loc)
                || !assoc_slot_is_plain(slot, var)
                || !map.values().all(is_allowed)
            {
                return None;
            }
            frame.assoc_locs.push(loc);
        }
        frame.set(layout.control.epoch, state.scopes.scope_epoch() as i64);
        frame.set(layout.control.status, i64::from(status.0));
        Some(frame)
    }

    pub(super) fn get(&self, slot: LocalSlot) -> i64 {
        self.local_slots[slot.index()] as i64
    }

    pub(super) fn set(&mut self, slot: LocalSlot, val: i64) {
        self.local_slots[slot.index()] = val as u64;
    }

    /// Returns `true` when native code finished an iteration or the function.
    pub(super) fn body_ran(&self, layout: &SlotLayout) -> bool {
        self.get(layout.control.body_ran) != 0
    }

    pub(super) fn status(&self, layout: &SlotLayout) -> ExitStatus {
        ExitStatus(self.get(layout.control.status) as i32)
    }

    fn is_dirty(&self, flag: Option<LocalSlot>) -> bool {
        flag.is_none_or(|slot| self.get(slot) != 0)
    }

    /// Stores every variable that native code wrote.
    pub(super) fn store(&self, layout: &SlotLayout, state: &mut ShellState) -> Result<(), VmError> {
        for var in &layout.footprint.int_vars {
            if let Some(sym) = var.global()
                && var.uses.written
                && self.is_dirty(var.dirty_slot)
            {
                store_int(state, sym, self.get(var.slot), var.uses)?;
            }
        }
        for var in &layout.footprint.bytes_vars {
            if let Some(sym) = var.global()
                && var.written
                && self.is_dirty(var.dirty_slot)
            {
                let text = Value::Scalar(self.bytes_vars[var.init_bytes_idx].clone());
                state
                    .scopes
                    .set_var(sym, text, AssignScope::Default, &state.policy)?;
            }
        }
        Ok(())
    }

    /// Stores integers changed by a loop condition (`while (( i++ < n ))`) that ended the loop
    /// before native code ran the body. Body-only variables keep their values.
    pub(super) fn store_condition_effects(
        &self,
        entry_slots: &[u64],
        layout: &SlotLayout,
        state: &mut ShellState,
    ) -> Result<(), VmError> {
        for var in &layout.footprint.int_vars {
            let slot = var.slot.index();
            if let Some(sym) = var.global()
                && var.uses.written
                && entry_slots[slot] != self.local_slots[slot]
            {
                store_int(state, sym, self.get(var.slot), var.uses)?;
            }
        }
        Ok(())
    }
}

fn load_int_var(state: &ShellState, var: &IntVar, args: &[SmallBytes]) -> Option<i64> {
    match var.origin {
        IntOrigin::Global(sym) => load_int(state, sym, var.uses),
        IntOrigin::Local(_) => Some(0),
        IntOrigin::ArgCount => i64::try_from(args.len()).ok(),
        IntOrigin::Positional(pos) => {
            let Some(arg) = args.get(pos as usize - 1) else {
                return (!var.uses.str_entry).then_some(0);
            };
            let text = arg.as_bytes();
            if var.uses.str_entry {
                parse_canonical_decimal(text)
            } else if text.iter().all(u8::is_ascii_whitespace) {
                Some(0)
            } else {
                stored_int(state, text)
            }
        }
    }
}

fn load_bytes_var(state: &ShellState, var: &BytesVar, args: &[SmallBytes]) -> Option<SmallBytes> {
    let sym = match var.origin {
        BytesOrigin::Global(sym) => sym,
        BytesOrigin::Local(_) | BytesOrigin::Lent(_) => return Some(SmallBytes::empty()),
        BytesOrigin::Positional(pos) => {
            let arg = args.get(pos as usize - 1);
            return Some(arg.cloned().unwrap_or_else(SmallBytes::empty));
        }
    };
    let Some(slot) = state.scopes.try_get(sym, state.policy.scope_mode).ok()? else {
        let is_error = state.policy.nounset && var.read_before_write;
        return (!is_error).then(SmallBytes::empty);
    };
    if slot.flags.intersects(SPECIAL_FLAGS)
        || (var.written && (slot.tied_peer.is_some() || slot.flags.intersects(CONVERT_FLAGS)))
    {
        return None;
    }
    match &slot.value {
        None => Some(SmallBytes::empty()),
        Some(Value::Scalar(text)) => Some(text.clone()),
        Some(_) => None,
    }
}

fn assoc_slot_is_plain(slot: &VarSlot, var: &AssocVar) -> bool {
    let write_rejects = CONVERT_FLAGS | VarFlags::UNIQUE | VarFlags::EXPORT;
    slot.tied_peer.is_none()
        && !slot.flags.intersects(SPECIAL_FLAGS)
        && !(var.written && slot.flags.intersects(write_rejects))
}

/// Finds the slot that `sym` resolves to, unless it is a nameref or hides an unset variable.
fn locate_plain_slot(
    scopes: &ScopeStack,
    sym: Symbol,
    mode: ScopeLookupMode,
) -> Option<(ScopeLoc, &VarSlot)> {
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
                    return Some(((idx, slot_idx), s));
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
