//! Guard-cache validation, loading, and writeback for whole-function and OSR JIT entries.

use std::sync::{Arc, Mutex};

use osh_core::{DialectId, ExitStatus, NulPolicy, SmallBytes, Symbol};
use osh_hir::AssignScope;
use osh_jit::osr::array_access::array_slot_allows_osr;
use osh_jit::osr::inline_args::unquoted_args_allow_osr;
use osh_jit::osr::inline_call::{inlined_funcs_allow_osr, inlined_funcs_ids_match};
use osh_jit::osr::int_text::int_text_is_exact;
use osh_jit::osr::layout::SlotLayout;
use osh_jit::osr::plan::{BytesOrigin, IntOrigin};
use osh_state::{JitProtectorKey, OptId, ShellState, Value, VarFlags};
use smallvec::SmallVec;

use crate::arith::store::creates_number;
use crate::error::VmError;
use crate::osr::int_slot::store_int;
use crate::osr::native::NativeCode;
use crate::osr::state_bridge::{
    CachedContainerSlot, CachedGlobalSlot, CachedLoadStatus, FAST_STORE_REJECT_BYTES,
    FAST_STORE_REJECT_INT, FuncnestCache, NativeFrame, assoc_slot_is_plain, borrow_bytes_cached,
    cache_global_slot, collect_container_slots, funcnest_allows_call, funcnest_val_matches,
    get_slot, get_slot_mut, load_bytes_cached, load_int_cached, load_int_positional,
    resolve_funcnest_cache, settings_allow_native, state_allows_layout, store_int_direct,
};

/// Validated guard metadata and direct `ScopeLoc` indices cached on a compiled entry.
#[derive(Clone, Debug)]
pub(crate) struct EntryGuardCache {
    pub(super) key: JitProtectorKey,
    max_call_depth: u32,
    funcnest: FuncnestCache,
    check_ifs: bool,
    needs_ascii: bool,
    literals_ascii_ok: bool,
    int_slots: SmallVec<[CachedGlobalSlot; 8]>,
    bytes_slots: SmallVec<[CachedGlobalSlot; 8]>,
    array_slots: SmallVec<[CachedContainerSlot; 4]>,
    assoc_slots: SmallVec<[CachedContainerSlot; 4]>,
    bash_local_syms: SmallVec<[Symbol; 4]>,
}

fn collect_bash_local_syms(state: &ShellState, layout: &SlotLayout) -> SmallVec<[Symbol; 4]> {
    let mut syms = SmallVec::new();
    if state.core.options.dialect != DialectId::Bash || !layout.footprint.has_local_decl {
        return syms;
    }
    for var in &layout.footprint.int_vars {
        if let IntOrigin::Local(sym) = var.origin
            && !syms.contains(&sym)
        {
            syms.push(sym);
        }
    }
    for var in &layout.footprint.bytes_vars {
        if let BytesOrigin::Local(sym) | BytesOrigin::Lent(sym) = var.origin
            && !syms.contains(&sym)
        {
            syms.push(sym);
        }
    }
    syms
}

fn bash_local_syms_allow_entry(state: &ShellState, syms: &[Symbol]) -> bool {
    for &sym in syms {
        match state.core.scopes.try_get(sym) {
            Ok(Some(outer))
                if outer.flags.contains(VarFlags::READONLY)
                    && !outer.flags.contains(VarFlags::LOCAL) =>
            {
                return false;
            }
            Ok(_) => {}
            Err(_) => return false,
        }
    }
    true
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared guard-cache loader for both functions and OSR loops"
)]
pub(super) fn load_with_guard_cache(
    guard_slot: &Mutex<Option<Arc<EntryGuardCache>>>,
    code: &NativeCode,
    layout: &SlotLayout,
    protector: JitProtectorKey,
    frame: &mut NativeFrame,
    args: &[SmallBytes],
    status: ExitStatus,
    state: &ShellState,
) -> CachedLoadStatus {
    let literals = code.literals();
    let existing = guard_slot.lock().ok().and_then(|g| g.clone());
    if let Some(cache) = existing
        && cache.key == protector
    {
        match cache.check_entry(state, layout, args.len()) {
            CachedLoadStatus::Loaded => {
                let st =
                    load_frame_cached(frame, layout, literals, &cache, args, status, state, None);
                if st != CachedLoadStatus::Stale {
                    return st;
                }
            }
            CachedLoadStatus::ValueRejected => return CachedLoadStatus::ValueRejected,
            CachedLoadStatus::Stale => {}
        }
    }

    if let Ok(mut g) = guard_slot.lock() {
        *g = None;
    }
    let required_depth = 1usize.saturating_add(usize::from(layout.max_inline_depth));
    if !layout.inlined_funcs.is_empty() && !inlined_funcs_ids_match(&layout.inlined_funcs, state) {
        return CachedLoadStatus::Stale;
    }
    if !settings_allow_native(state)
        || !funcnest_allows_call(state, required_depth)
        || (!layout.inlined_funcs.is_empty()
            && !inlined_funcs_allow_osr(&layout.inlined_funcs, state))
        || !state_allows_layout(state, layout, args.len())
    {
        return CachedLoadStatus::ValueRejected;
    }
    let Some(cache) = EntryGuardCache::build(protector, layout, literals, state) else {
        return CachedLoadStatus::ValueRejected;
    };
    let st = load_frame_cached(frame, layout, literals, &cache, args, status, state, None);
    if st != CachedLoadStatus::Stale
        && let Ok(mut g) = guard_slot.lock()
    {
        *g = Some(Arc::new(cache));
    }
    st
}

impl EntryGuardCache {
    fn build(
        key: JitProtectorKey,
        layout: &SlotLayout,
        literals: &[SmallBytes],
        state: &ShellState,
    ) -> Option<Self> {
        let footprint = &layout.footprint;
        let needs_ascii = footprint.has_bytes_len && state.core.options.get(OptId::Multibyte);
        let literals_ascii_ok = !needs_ascii || literals.iter().all(|t| t.as_bytes().is_ascii());
        let allow_nul = state.core.options.nul_in_scalar() == NulPolicy::Allow;

        let mut int_slots = SmallVec::with_capacity(footprint.int_vars.len());
        for var in &footprint.int_vars {
            let Some(sym) = var.global() else {
                int_slots.push(CachedGlobalSlot::NON_GLOBAL);
                continue;
            };
            let takes_new_base = var.uses.literal_base && var.uses.written_as_arith;
            let is_ambiguous = var.uses.written_as_arith && var.uses.written_as_scalar;
            let missing_ok = (!var.uses.str_read || int_text_is_exact(None, var.uses.str_entry))
                && !((takes_new_base || is_ambiguous) && creates_number(state, None))
                && (!state.core.options.nounset() || !var.uses.read_before_write);
            int_slots.push(cache_global_slot(
                state,
                sym,
                missing_ok,
                true,
                FAST_STORE_REJECT_INT,
            )?);
        }

        let mut bytes_slots = SmallVec::with_capacity(footprint.bytes_vars.len());
        for var in &footprint.bytes_vars {
            let Some(sym) = var.global() else {
                bytes_slots.push(CachedGlobalSlot::NON_GLOBAL);
                continue;
            };
            let missing_ok = !(state.core.options.nounset() && var.read_before_write);
            bytes_slots.push(cache_global_slot(
                state,
                sym,
                missing_ok,
                allow_nul,
                FAST_STORE_REJECT_BYTES,
            )?);
        }

        let array_slots =
            collect_container_slots(state, footprint.array_vars.iter().map(|v| v.sym))?;
        let assoc_slots =
            collect_container_slots(state, footprint.assoc_vars.iter().map(|v| v.sym))?;
        let bash_local_syms = collect_bash_local_syms(state, layout);
        if !bash_local_syms_allow_entry(state, &bash_local_syms) {
            return None;
        }

        Some(Self {
            key,
            max_call_depth: state.core.max_call_depth,
            funcnest: resolve_funcnest_cache(state),
            check_ifs: footprint.unquoted_args == Some(true),
            needs_ascii,
            literals_ascii_ok,
            int_slots,
            bytes_slots,
            array_slots,
            assoc_slots,
            bash_local_syms,
        })
    }

    pub(super) fn check_entry(
        &self,
        state: &ShellState,
        layout: &SlotLayout,
        argc: usize,
    ) -> CachedLoadStatus {
        if self.max_call_depth != state.core.max_call_depth {
            return CachedLoadStatus::Stale;
        }
        let required_depth = 1usize.saturating_add(usize::from(layout.max_inline_depth));
        let depth_next =
            (state.core.scopes.func_frame_depth() as usize).saturating_add(required_depth);
        match &self.funcnest {
            FuncnestCache::Unset if depth_next > state.core.max_call_depth as usize => {
                return CachedLoadStatus::ValueRejected;
            }
            FuncnestCache::Slot {
                loc,
                expected_val,
                expected_flags,
                limit,
            } => {
                let Some(slot) = get_slot(&state.core.scopes, *loc) else {
                    return CachedLoadStatus::Stale;
                };
                if slot.flags != *expected_flags || !funcnest_val_matches(slot, expected_val) {
                    return CachedLoadStatus::Stale;
                }
                if depth_next > *limit {
                    return CachedLoadStatus::ValueRejected;
                }
            }
            FuncnestCache::Dynamic if !funcnest_allows_call(state, required_depth) => {
                return CachedLoadStatus::ValueRejected;
            }
            FuncnestCache::Unset | FuncnestCache::Dynamic => {}
        }
        if state.core.options.nounset() && argc < layout.footprint.max_pos_arg {
            return CachedLoadStatus::ValueRejected;
        }
        if self.check_ifs && !unquoted_args_allow_osr(layout.footprint.unquoted_args, state) {
            return CachedLoadStatus::ValueRejected;
        }
        if !self.bash_local_syms.is_empty()
            && !bash_local_syms_allow_entry(state, &self.bash_local_syms)
        {
            return CachedLoadStatus::ValueRejected;
        }
        CachedLoadStatus::Loaded
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared frame loader optionally borrows read-only SmallBytes without cloning"
)]
pub(super) fn load_frame_cached<'a>(
    frame: &mut NativeFrame,
    layout: &SlotLayout,
    literals: &[SmallBytes],
    cache: &EntryGuardCache,
    args: &'a [SmallBytes],
    status: ExitStatus,
    state: &'a ShellState,
    mut borrowed: Option<&mut SmallVec<[Option<&'a SmallBytes>; 16]>>,
) -> CachedLoadStatus {
    if !cache.literals_ascii_ok {
        return CachedLoadStatus::ValueRejected;
    }
    let footprint = &layout.footprint;
    let is_allowed = |text: &SmallBytes| !cache.needs_ascii || text.as_bytes().is_ascii();
    frame.reset(layout);

    for (var, meta) in footprint.int_vars.iter().zip(&cache.int_slots) {
        let val = match var.origin {
            IntOrigin::Global(_) => match load_int_cached(state, var, *meta) {
                Ok(v) => v,
                Err(st) => return st,
            },
            IntOrigin::Local(_) => 0,
            IntOrigin::ArgCount => match i64::try_from(args.len()) {
                Ok(v) => v,
                Err(_) => return CachedLoadStatus::ValueRejected,
            },
            IntOrigin::Positional(pos) => match load_int_positional(state, pos, var, args) {
                Some(v) => v,
                None => return CachedLoadStatus::ValueRejected,
            },
        };
        frame.set(var.slot, val);
    }

    for (var, meta) in footprint.bytes_vars.iter().zip(&cache.bytes_slots) {
        if let Some(borrowed_vec) = borrowed.as_deref_mut() {
            let borrowed_opt = match var.origin {
                BytesOrigin::Global(_) => match borrow_bytes_cached(var, *meta, state) {
                    Ok(opt) => opt,
                    Err(st) => return st,
                },
                BytesOrigin::Local(_) | BytesOrigin::Lent(_) => None,
                BytesOrigin::Positional(pos) => args.get(pos as usize - 1),
            };
            if let Some(sb) = borrowed_opt
                && !is_allowed(sb)
            {
                return CachedLoadStatus::ValueRejected;
            }
            if !var.written {
                borrowed_vec.push(borrowed_opt);
            } else {
                borrowed_vec.push(None);
                if let Some(sb) = borrowed_opt {
                    frame.bytes_vars[var.init_bytes_idx] = sb.clone();
                }
            }
        } else {
            let text = match var.origin {
                BytesOrigin::Global(_) => match load_bytes_cached(var, *meta, state) {
                    Ok(t) => t,
                    Err(st) => return st,
                },
                BytesOrigin::Local(_) | BytesOrigin::Lent(_) => SmallBytes::empty(),
                BytesOrigin::Positional(pos) => args
                    .get(pos as usize - 1)
                    .cloned()
                    .unwrap_or_else(SmallBytes::empty),
            };
            if !is_allowed(&text) {
                return CachedLoadStatus::ValueRejected;
            }
            frame.bytes_vars[var.init_bytes_idx] = text;
        }
        frame.local_slots[var.slot.index()] = (literals.len() + var.init_bytes_idx) as u64;
    }

    for (var, meta) in footprint.array_vars.iter().zip(&cache.array_slots) {
        let Some(slot) = get_slot(&state.core.scopes, meta.loc) else {
            return CachedLoadStatus::Stale;
        };
        if slot.flags != meta.expected_flags || slot.tied_peer.is_some() != meta.is_tied {
            return CachedLoadStatus::Stale;
        }
        if !array_slot_allows_osr(slot, var.written, cache.needs_ascii) {
            return CachedLoadStatus::ValueRejected;
        }
        if state.core.options.array_base() != osh_core::ArrayBase::OneBased
            && !footprint.has_fallible_arith
            && matches!(slot.value, Some(Value::SparseArray(_)))
        {
            return CachedLoadStatus::ValueRejected;
        }
        frame.array_locs.push(meta.loc);
    }

    for (var, meta) in footprint.assoc_vars.iter().zip(&cache.assoc_slots) {
        let Some(slot) = get_slot(&state.core.scopes, meta.loc) else {
            return CachedLoadStatus::Stale;
        };
        if slot.flags != meta.expected_flags || slot.tied_peer.is_some() != meta.is_tied {
            return CachedLoadStatus::Stale;
        }
        let Some(Value::AssocArray(map)) = &slot.value else {
            return CachedLoadStatus::ValueRejected;
        };
        if !assoc_slot_is_plain(slot, var) || !map.values().all(is_allowed) {
            return CachedLoadStatus::ValueRejected;
        }
        frame.assoc_locs.push(meta.loc);
    }

    frame.set(layout.control.epoch, state.core.scopes.scope_epoch() as i64);
    frame.set(layout.control.status, i64::from(status.0));
    CachedLoadStatus::Loaded
}

pub(super) fn store_frame_cached(
    frame: &mut NativeFrame,
    layout: &SlotLayout,
    cache: Option<&EntryGuardCache>,
    state: &mut ShellState,
) -> Result<(), VmError> {
    let Some(cache) = cache else {
        return frame.store(layout, state);
    };
    for (var, meta) in layout.footprint.int_vars.iter().zip(&cache.int_slots) {
        if let Some(sym) = var.global()
            && var.uses.written
            && frame.is_dirty(var.dirty_slot)
        {
            let val = frame.get(var.slot);
            if meta.direct_store_ok
                && let Some(loc) = meta.loc
                && store_int_direct(state, loc, *meta, var, val)
            {
                continue;
            }
            store_int(state, sym, val, var.uses)?;
        }
    }
    for (var, meta) in layout.footprint.bytes_vars.iter().zip(&cache.bytes_slots) {
        if let Some(sym) = var.global()
            && var.written
            && frame.is_dirty(var.dirty_slot)
        {
            if meta.direct_store_ok
                && let Some(loc) = meta.loc
                && let Some(slot) = get_slot_mut(&mut state.core.scopes, loc)
                && slot.flags == meta.expected_flags
                && slot.tied_peer.is_none()
                && matches!(slot.value, None | Some(Value::Scalar(_)))
            {
                slot.value = Some(Value::Scalar(std::mem::take(
                    &mut frame.bytes_vars[var.init_bytes_idx],
                )));
                continue;
            }
            let text = Value::Scalar(std::mem::take(&mut frame.bytes_vars[var.init_bytes_idx]));
            state
                .core
                .scopes
                .set_var(sym, text, AssignScope::Default, &state.core.options)?;
        }
    }
    Ok(())
}
