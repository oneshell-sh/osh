//! Moves variables between `ShellState` and native slots, and decides when native code may run.

use osh_core::{ExitStatus, ScopeLookupMode, SmallBytes, Symbol};
use osh_hir::AssignScope;
use osh_jit::mir::LocalSlot;
use osh_jit::osr::inline_args::unquoted_args_allow_osr;
use osh_jit::osr::int_text::parse_canonical_decimal;
use osh_jit::osr::layout::SlotLayout;
use osh_jit::osr::plan::{AssocVar, BytesVar, IntVar, JUSTIFY_FLAGS};
use osh_state::{
    HotOptions, ScopeCell, ScopeKind, ScopeStack, ShellState, TrapTrigger, Value, VarFlags, VarSlot,
};
use smallvec::SmallVec;

use crate::arith::stored_int;
use crate::error::VmError;
use crate::osr::int_slot::store_int;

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
        | HotOptions::ERR_EXIT
        | HotOptions::ERR_RETURN
        | HotOptions::WARN_NESTED_VAR
        | HotOptions::WARN_CREATE_GLOBAL;
    !state.hot_opt_any(observed)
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
    pub(super) fn store(
        &mut self,
        layout: &SlotLayout,
        state: &mut ShellState,
    ) -> Result<(), VmError> {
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
                let text = Value::Scalar(std::mem::take(&mut self.bytes_vars[var.init_bytes_idx]));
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
    if uses.str_read && !osh_jit::osr::int_text::int_text_is_exact(Some(slot), uses.str_entry) {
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

pub(super) fn borrow_bytes_cached<'a>(
    var: &BytesVar,
    meta: CachedGlobalSlot,
    state: &'a ShellState,
) -> Result<Option<&'a SmallBytes>, CachedLoadStatus> {
    let Some(loc) = meta.loc else {
        return if meta.missing_ok {
            Ok(None)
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
        None => Ok(None),
        Some(Value::Scalar(text)) => Ok(Some(text)),
        Some(_) => Err(CachedLoadStatus::ValueRejected),
    }
}

pub(super) fn load_bytes_cached(
    var: &BytesVar,
    meta: CachedGlobalSlot,
    state: &ShellState,
) -> Result<SmallBytes, CachedLoadStatus> {
    borrow_bytes_cached(var, meta, state).map(|opt| opt.cloned().unwrap_or_else(SmallBytes::empty))
}

pub(super) fn store_int_direct(
    state: &mut ShellState,
    loc: ScopeLoc,
    meta: CachedGlobalSlot,
    var: &IntVar,
    val: i64,
) -> bool {
    let posix_ids = state.syntax.posix_identifiers;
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

#[derive(Clone, PartialEq, Debug)]
pub(super) enum FuncnestRawVal {
    None,
    Integer(i64),
    Scalar(SmallBytes),
}

#[derive(Clone, Debug)]
pub(super) enum FuncnestCache {
    Unset,
    Slot {
        loc: ScopeLoc,
        expected_val: FuncnestRawVal,
        expected_flags: VarFlags,
        limit: usize,
    },
    Dynamic,
}

pub(super) fn funcnest_val_matches(slot: &VarSlot, expected: &FuncnestRawVal) -> bool {
    match (&slot.value, expected) {
        (None, FuncnestRawVal::None) => true,
        (Some(Value::Integer(a)), FuncnestRawVal::Integer(b)) => a == b,
        (Some(Value::Scalar(a)), FuncnestRawVal::Scalar(b)) => a == b,
        _ => false,
    }
}

pub(super) fn resolve_funcnest_cache(state: &ShellState, mode: ScopeLookupMode) -> FuncnestCache {
    let Some(sym) = state.interner.lookup(b"FUNCNEST") else {
        return FuncnestCache::Unset;
    };
    match resolve_slot_state(&state.scopes, sym, mode) {
        SlotLookup::Missing => FuncnestCache::Unset,
        SlotLookup::Found(loc, slot) => {
            let expected_val = match &slot.value {
                None => Some(FuncnestRawVal::None),
                Some(Value::Integer(n)) => Some(FuncnestRawVal::Integer(*n)),
                Some(Value::Scalar(b)) => Some(FuncnestRawVal::Scalar(b.clone())),
                Some(_) => None,
            };
            match expected_val {
                Some(expected_val) => FuncnestCache::Slot {
                    loc,
                    expected_val,
                    expected_flags: slot.flags,
                    limit: parse_funcnest_slot(slot, state.max_call_depth),
                },
                None => FuncnestCache::Dynamic,
            }
        }
        SlotLookup::Dynamic => FuncnestCache::Dynamic,
    }
}

/// Reads `(is_set, optional_int)` for a global variable without mutating state.
pub(super) fn read_var_state(state: &ShellState, sym: Symbol) -> (bool, Option<i64>) {
    match resolve_slot_state(&state.scopes, sym, state.policy.scope_mode) {
        SlotLookup::Found(_, slot) => match &slot.value {
            None => (false, None),
            Some(Value::Integer(n)) => (true, Some(*n)),
            Some(Value::Scalar(text)) => {
                let b = text.as_bytes();
                let n = if b.iter().all(u8::is_ascii_whitespace) {
                    Some(0)
                } else {
                    stored_int(state, b)
                };
                (true, n)
            }
            Some(_) => (true, None),
        },
        SlotLookup::Missing | SlotLookup::Dynamic => (false, None),
    }
}

/// Captures pre-execution snapshots of every global integer variable in `layout`.
pub(super) fn snapshot_osr_pre(
    state: &ShellState,
    layout: &SlotLayout,
) -> Vec<(Symbol, Vec<u8>, bool, Option<i64>)> {
    layout
        .footprint
        .int_vars
        .iter()
        .filter_map(|var| {
            let sym = var.global()?;
            let name = state.interner.resolve(sym).to_vec();
            let (pre_set, pre_val) = read_var_state(state, sym);
            Some((sym, name, pre_set, pre_val))
        })
        .collect()
}

/// Finalizes [`crate::vm::trace::OsrIntVarSnapshot`] records after writeback completes.
pub(super) fn snapshot_osr_post(
    state: &ShellState,
    layout: &SlotLayout,
    frame: &NativeFrame,
    pre: Vec<(Symbol, Vec<u8>, bool, Option<i64>)>,
) -> (Vec<crate::vm::trace::OsrIntVarSnapshot>, bool) {
    let mut pre_iter = pre.into_iter();
    let mut wrote = false;
    let mut out = Vec::new();
    for var in &layout.footprint.int_vars {
        let Some(sym) = var.global() else {
            continue;
        };
        let Some((psym, name, pre_set, pre_val)) = pre_iter.next() else {
            continue;
        };
        debug_assert_eq!(sym, psym);
        let (post_set, post_val) = read_var_state(state, sym);
        if pre_set != post_set || pre_val != post_val {
            wrote = true;
        }
        out.push(crate::vm::trace::OsrIntVarSnapshot {
            name,
            written: var.uses.written,
            has_dirty_slot: var.dirty_slot.is_some(),
            dirty_flag: frame.is_dirty(var.dirty_slot),
            slot_val: frame.get(var.slot),
            pre_set,
            pre_val,
            post_set,
            post_val,
        });
    }
    (out, wrote)
}
