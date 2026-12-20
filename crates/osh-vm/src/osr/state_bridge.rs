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
pub(super) const CONVERT_FLAGS: VarFlags = VarFlags::READONLY
    .union(VarFlags::INTEGER)
    .union(VarFlags::FLOAT)
    .union(VarFlags::LOWERCASE)
    .union(VarFlags::UPPERCASE);

pub(super) const CONVERT_EXCEPT_INT: VarFlags = VarFlags::READONLY
    .union(VarFlags::FLOAT)
    .union(VarFlags::LOWERCASE)
    .union(VarFlags::UPPERCASE);

pub(super) const SPECIAL_FLAGS: VarFlags = VarFlags::SPECIAL.union(JUSTIFY_FLAGS);

/// Frame and slot index of a variable in the scope stack.
pub(super) type ScopeLoc = (usize, usize);

/// Checks whether entering `additional_depth` nested shell function call(s) stays within
/// `FUNCNEST` (or `state.max_call_depth` when unset/negative), matching Tier-1 `effective_funcnest`.
pub(super) fn funcnest_allows_call(state: &ShellState, additional_depth: usize) -> bool {
    let limit = match state.interner.lookup(b"FUNCNEST") {
        None => state.max_call_depth as usize,
        Some(sym) => match state.scopes.try_get(sym, state.policy.scope_mode) {
            Ok(Some(slot)) => parse_funcnest_slot(slot, state.max_call_depth),
            Ok(None) => state.max_call_depth as usize,
            Err(_) => return false,
        },
    };
    (state.scopes.func_frame_depth() as usize).saturating_add(additional_depth) <= limit
}

pub(super) fn parse_funcnest_slot(slot: &VarSlot, max_call_depth: u32) -> usize {
    slot.value
        .as_ref()
        .and_then(|v| match v {
            Value::Integer(n) => Some(*n),
            _ => std::str::from_utf8(v.to_scalar_bytes(b' ').as_bytes())
                .ok()
                .and_then(|s| s.trim().parse::<i64>().ok()),
        })
        .filter(|&n| n >= 0)
        .map_or(max_call_depth as usize, |n| n as usize)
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
#[derive(Debug)]
pub(crate) struct NativeFrame {
    pub(super) local_slots: SmallVec<[u64; 16]>,
    pub(super) bytes_vars: SmallVec<[SmallBytes; 16]>,
    pub(super) array_locs: SmallVec<[ScopeLoc; 4]>,
    pub(super) assoc_locs: SmallVec<[ScopeLoc; 4]>,
}

impl NativeFrame {
    /// Creates an empty reusable frame buffer with zero heap allocations.
    pub(super) fn new_empty() -> Self {
        Self {
            local_slots: SmallVec::new(),
            bytes_vars: SmallVec::new(),
            array_locs: SmallVec::new(),
            assoc_locs: SmallVec::new(),
        }
    }

    pub(super) fn reset(&mut self, layout: &SlotLayout) {
        self.local_slots.clear();
        self.local_slots.resize(layout.total_local_slots, 0);
        self.bytes_vars.clear();
        self.bytes_vars
            .resize(layout.footprint.bytes_vars.len(), SmallBytes::empty());
        self.array_locs.clear();
        self.assoc_locs.clear();
    }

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

    #[inline]
    pub(super) fn get(&self, slot: LocalSlot) -> i64 {
        self.local_slots[slot.index()] as i64
    }

    #[inline]
    pub(super) fn set(&mut self, slot: LocalSlot, val: i64) {
        self.local_slots[slot.index()] = val as u64;
    }

    /// Returns `true` when native code finished an iteration or the function.
    #[inline]
    pub(super) fn body_ran(&self, layout: &SlotLayout) -> bool {
        self.get(layout.control.body_ran) != 0
    }

    #[inline]
    pub(super) fn status(&self, layout: &SlotLayout) -> ExitStatus {
        ExitStatus(self.get(layout.control.status) as i32)
    }

    #[inline]
    pub(super) fn is_dirty(&self, flag: Option<LocalSlot>) -> bool {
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
        IntOrigin::Positional(pos) => load_int_positional(state, pos, var, args),
    }
}

pub(super) fn load_int_positional(
    state: &ShellState,
    pos: u32,
    var: &IntVar,
    args: &[SmallBytes],
) -> Option<i64> {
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

pub(super) fn read_slot_int(state: &ShellState, slot: &VarSlot) -> Option<i64> {
    match &slot.value {
        None => Some(0),
        Some(Value::Integer(n)) => Some(*n),
        Some(Value::Scalar(text)) => {
            let text = text.as_bytes();
            if text.iter().all(u8::is_ascii_whitespace) {
                Some(0)
            } else {
                stored_int(state, text)
            }
        }
        Some(_) => None,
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

pub(super) fn assoc_slot_is_plain(slot: &VarSlot, var: &AssocVar) -> bool {
    let write_rejects = CONVERT_FLAGS | VarFlags::UNIQUE | VarFlags::EXPORT;
    slot.tied_peer.is_none()
        && !slot.flags.intersects(SPECIAL_FLAGS)
        && !(var.written && slot.flags.intersects(write_rejects))
}

#[inline]
pub(super) fn get_slot(scopes: &ScopeStack, (frame, slot): ScopeLoc) -> Option<&VarSlot> {
    match scopes.frames.get(frame)?.slots.get(slot)? {
        ScopeCell::Slot(s) => Some(s),
        ScopeCell::Nameref { .. } | ScopeCell::UnsetShadow => None,
    }
}

#[inline]
pub(super) fn get_slot_mut(
    scopes: &mut ScopeStack,
    (frame, slot): ScopeLoc,
) -> Option<&mut VarSlot> {
    match scopes.frames.get_mut(frame)?.slots.get_mut(slot)? {
        ScopeCell::Slot(s) => Some(s),
        ScopeCell::Nameref { .. } | ScopeCell::UnsetShadow => None,
    }
}

pub(super) enum SlotLookup<'a> {
    Found(ScopeLoc, &'a VarSlot),
    Missing,
    Dynamic,
}

pub(super) fn resolve_slot_state(
    scopes: &ScopeStack,
    sym: Symbol,
    mode: ScopeLookupMode,
) -> SlotLookup<'_> {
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
                    return SlotLookup::Found((idx, slot_idx), s);
                }
                ScopeCell::UnsetShadow => return SlotLookup::Missing,
                ScopeCell::Nameref { .. } => return SlotLookup::Dynamic,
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
    SlotLookup::Missing
}

/// Finds the slot that `sym` resolves to, unless it is a nameref or hides an unset variable.
pub(super) fn locate_plain_slot(
    scopes: &ScopeStack,
    sym: Symbol,
    mode: ScopeLookupMode,
) -> Option<(ScopeLoc, &VarSlot)> {
    match resolve_slot_state(scopes, sym, mode) {
        SlotLookup::Found(loc, slot) => Some((loc, slot)),
        SlotLookup::Missing | SlotLookup::Dynamic => None,
    }
}

pub(super) const FAST_STORE_REJECT_INT: VarFlags = CONVERT_EXCEPT_INT
    .union(SPECIAL_FLAGS)
    .union(VarFlags::ARRAY)
    .union(VarFlags::ASSOC)
    .union(VarFlags::EXPORT);

pub(super) const FAST_STORE_REJECT_BYTES: VarFlags = CONVERT_FLAGS
    .union(SPECIAL_FLAGS)
    .union(VarFlags::ARRAY)
    .union(VarFlags::ASSOC)
    .union(VarFlags::EXPORT);

#[derive(Copy, Clone, Debug)]
pub(super) struct CachedGlobalSlot {
    pub(super) loc: Option<ScopeLoc>,
    pub(super) expected_flags: VarFlags,
    pub(super) is_tied: bool,
    pub(super) missing_ok: bool,
    pub(super) direct_store_ok: bool,
}

impl CachedGlobalSlot {
    pub(super) const NON_GLOBAL: Self = Self {
        loc: None,
        expected_flags: VarFlags::empty(),
        is_tied: false,
        missing_ok: false,
        direct_store_ok: false,
    };
}

#[derive(Copy, Clone, Debug)]
pub(super) struct CachedContainerSlot {
    pub(super) loc: ScopeLoc,
    pub(super) expected_flags: VarFlags,
    pub(super) is_tied: bool,
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(super) enum CachedLoadStatus {
    Loaded,
    ValueRejected,
    Stale,
}

pub(super) fn cache_global_slot(
    state: &ShellState,
    sym: Symbol,
    mode: ScopeLookupMode,
    missing_ok: bool,
    allow_direct: bool,
    reject_flags: VarFlags,
) -> Option<CachedGlobalSlot> {
    match resolve_slot_state(&state.scopes, sym, mode) {
        SlotLookup::Found(loc, slot) => Some(CachedGlobalSlot {
            loc: Some(loc),
            expected_flags: slot.flags,
            is_tied: slot.tied_peer.is_some(),
            missing_ok: false,
            direct_store_ok: allow_direct
                && loc.0 == 0
                && !state.scopes.allexport
                && slot.tied_peer.is_none()
                && !slot.flags.intersects(reject_flags),
        }),
        SlotLookup::Missing => Some(CachedGlobalSlot {
            loc: None,
            expected_flags: VarFlags::empty(),
            is_tied: false,
            missing_ok,
            direct_store_ok: false,
        }),
        SlotLookup::Dynamic => None,
    }
}

pub(super) fn collect_container_slots(
    state: &ShellState,
    mode: ScopeLookupMode,
    syms: impl Iterator<Item = Symbol>,
) -> Option<SmallVec<[CachedContainerSlot; 4]>> {
    let mut out: SmallVec<[CachedContainerSlot; 4]> = SmallVec::new();
    for sym in syms {
        let (loc, slot) = locate_plain_slot(&state.scopes, sym, mode)?;
        if out.iter().any(|c| c.loc == loc) {
            return None;
        }
        out.push(CachedContainerSlot {
            loc,
            expected_flags: slot.flags,
            is_tied: slot.tied_peer.is_some(),
        });
    }
    Some(out)
}

pub(super) fn load_int_cached(
    state: &ShellState,
    var: &IntVar,
    meta: CachedGlobalSlot,
) -> Result<i64, CachedLoadStatus> {
    let Some(loc) = meta.loc else {
        return if meta.missing_ok {
            Ok(0)
        } else {
            Err(CachedLoadStatus::ValueRejected)
        };
    };
    let Some(slot) = get_slot(&state.scopes, loc) else {
        return Err(CachedLoadStatus::Stale);
    };
    if slot.flags != meta.expected_flags || slot.tied_peer.is_some() != meta.is_tied {
        return Err(CachedLoadStatus::Stale);
    }
    let uses = var.uses;
    if uses.str_read && !crate::osr::int_text::int_text_is_exact(Some(slot), uses.str_entry) {
        return Err(CachedLoadStatus::ValueRejected);
    }
    let takes_new_base = uses.literal_base && uses.written_as_arith;
    let is_ambiguous = uses.written_as_arith && uses.written_as_scalar;
    if (takes_new_base || is_ambiguous) && crate::arith::store::creates_number(state, Some(slot)) {
        return Err(CachedLoadStatus::ValueRejected);
    }
    let flags = slot.flags;
    if flags.intersects(JUSTIFY_FLAGS | VarFlags::SPECIAL | VarFlags::FLOAT) {
        return Err(CachedLoadStatus::ValueRejected);
    }
    let fixed = VarFlags::READONLY | VarFlags::LOWERCASE | VarFlags::UPPERCASE;
    if uses.written && (slot.tied_peer.is_some() || flags.intersects(fixed)) {
        return Err(CachedLoadStatus::ValueRejected);
    }
    if takes_new_base && flags.contains(VarFlags::INTEGER) && flags.int_base().is_none() {
        return Err(CachedLoadStatus::ValueRejected);
    }
    read_slot_int(state, slot).ok_or(CachedLoadStatus::ValueRejected)
}

pub(super) fn load_bytes_cached(
    var: &BytesVar,
    meta: CachedGlobalSlot,
    state: &ShellState,
) -> Result<SmallBytes, CachedLoadStatus> {
    let Some(loc) = meta.loc else {
        return if meta.missing_ok {
            Ok(SmallBytes::empty())
        } else {
            Err(CachedLoadStatus::ValueRejected)
        };
    };
    let Some(slot) = get_slot(&state.scopes, loc) else {
        return Err(CachedLoadStatus::Stale);
    };
    if slot.flags != meta.expected_flags || slot.tied_peer.is_some() != meta.is_tied {
        return Err(CachedLoadStatus::Stale);
    }
    if slot.flags.intersects(SPECIAL_FLAGS)
        || (var.written && (slot.tied_peer.is_some() || slot.flags.intersects(CONVERT_FLAGS)))
    {
        return Err(CachedLoadStatus::ValueRejected);
    }
    match &slot.value {
        None => Ok(SmallBytes::empty()),
        Some(Value::Scalar(text)) => Ok(text.clone()),
        Some(_) => Err(CachedLoadStatus::ValueRejected),
    }
}

pub(super) fn store_int_direct(
    state: &mut ShellState,
    loc: ScopeLoc,
    meta: CachedGlobalSlot,
    var: &IntVar,
    val: i64,
) -> bool {
    let posix_ids = state.hot_opt(HotOptions::POSIX_IDENTIFIERS);
    let Some(slot) = get_slot_mut(&mut state.scopes, loc) else {
        return false;
    };
    if slot.flags != meta.expected_flags || slot.tied_peer.is_some() {
        return false;
    }
    let next = if var.uses.written_as_scalar && !var.uses.written_as_arith {
        matches!(slot.value, None | Some(Value::Scalar(_)))
            .then(|| Value::Scalar(crate::arith::ArithVal::Int(val).to_small_bytes()))
    } else if slot.flags.contains(VarFlags::INTEGER) {
        matches!(
            slot.value,
            None | Some(Value::Integer(_)) | Some(Value::Scalar(_))
        )
        .then_some(Value::Integer(val))
    } else {
        match &slot.value {
            Some(Value::Scalar(_)) => Some(Value::Scalar(
                crate::arith::ArithVal::Int(val).to_small_bytes(),
            )),
            Some(Value::Integer(_)) => Some(Value::Integer(val)),
            None if !slot.flags.intersects(VarFlags::ARRAY | VarFlags::ASSOC) => {
                if posix_ids && slot.flags.is_empty() {
                    Some(Value::Scalar(
                        crate::arith::ArithVal::Int(val).to_small_bytes(),
                    ))
                } else {
                    Some(Value::Integer(val))
                }
            }
            _ => None,
        }
    };
    if let Some(new_val) = next {
        slot.value = Some(new_val);
        true
    } else {
        false
    }
}
