//! Runs hot shell functions natively as a whole, using structural protector epochs and
//! cached `ScopeLoc` entries for O(1) entry/exit overhead.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use osh_core::{ExitStatus, NulPolicy, ScopeLookupMode, SmallBytes};
use osh_hir::AssignScope;
use osh_jit_forge::{JitExitCode, JitOptTier};
use osh_mir::MirFuncId;
use osh_state::{FunctionEntry, HotOptions, JitProtectorKey, ShellState, Value, VarFlags, VarSlot};
use osh_sys::OsWorld;
use smallvec::SmallVec;

use crate::arith::store::creates_number;
use crate::error::VmError;
use crate::osr::analyze::analyze_function;
use crate::osr::array_access::array_slot_allows_osr;
use crate::osr::feedback::{
    BailoutFeedback, MAX_FRUITLESS_BEFORE_BLACKLIST, MAX_FRUITLESS_BEFORE_RETRY,
};
use crate::osr::func_lower::{DEOPT_FALLBACK_ID, build_func_mir};
use crate::osr::inline_args::unquoted_args_allow_osr;
use crate::osr::inline_call::{inlined_funcs_allow_osr, inlined_funcs_ids_match};
use crate::osr::int_slot::store_int;
use crate::osr::int_text::int_text_is_exact;
use crate::osr::layout::SlotLayout;
use crate::osr::native::{CodeSettings, NativeCode};
use crate::osr::plan::{BytesOrigin, IntOrigin};
use crate::osr::state_bridge::{
    CachedContainerSlot, CachedGlobalSlot, CachedLoadStatus, FAST_STORE_REJECT_BYTES,
    FAST_STORE_REJECT_INT, NativeFrame, ScopeLoc, SlotLookup, assoc_slot_is_plain,
    cache_global_slot, collect_container_slots, funcnest_allows_call, get_slot, get_slot_mut,
    load_bytes_cached, load_int_cached, load_int_positional, parse_funcnest_slot,
    resolve_slot_state, settings_allow_native, state_allows_layout, store_int_direct,
};
use crate::osr::{FUNC_CACHE_LOOP_ID, OsrCacheEntry};
use crate::traits::BuiltinDispatcher;
use crate::vm::{ExecCtx, ShellVm};

/// Number of calls before attempting lazy Whole-Function Tier-2 Forge JIT compilation.
pub(crate) const FUNC_JIT_THRESHOLD: u32 = 16;

#[inline]
const fn func_opt_tier() -> JitOptTier {
    if osh_jit_forge::OPT_O2_ENABLED {
        JitOptTier::Optimizing
    } else {
        JitOptTier::FastOsr
    }
}

#[derive(Clone, PartialEq, Debug)]
enum FuncnestRawVal {
    None,
    Integer(i64),
    Scalar(SmallBytes),
}

#[derive(Clone, Debug)]
enum FuncnestCache {
    Unset,
    Slot {
        loc: ScopeLoc,
        expected_val: FuncnestRawVal,
        expected_flags: VarFlags,
        limit: usize,
    },
    Dynamic,
}

/// Validated guard metadata and direct [`ScopeLoc`] indices cached on a compiled function.
#[derive(Clone, Debug)]
struct EntryGuardCache {
    key: JitProtectorKey,
    max_call_depth: u32,
    funcnest: FuncnestCache,
    check_ifs: bool,
    needs_ascii: bool,
    literals_ascii_ok: bool,
    int_slots: SmallVec<[CachedGlobalSlot; 8]>,
    bytes_slots: SmallVec<[CachedGlobalSlot; 8]>,
    array_slots: SmallVec<[CachedContainerSlot; 4]>,
    assoc_slots: SmallVec<[CachedContainerSlot; 4]>,
}

/// Native code of a whole shell function.
#[derive(Debug)]
pub(crate) struct CompiledJitFunc {
    code: NativeCode,
    pub(super) layout: SlotLayout,
    guard_cache: Mutex<Option<EntryGuardCache>>,
    fruitless_entries: AtomicU32,
    feedback_tried: AtomicBool,
    pub(super) feedback: BailoutFeedback,
    pub(super) compile_count: u32,
}

/// Fast-path entry hook called from `exec_simple_cmd`: records the call and runs the
/// function natively via Whole-Function Tier-2 Forge JIT once hot (`>= FUNC_JIT_THRESHOLD`).
pub(crate) fn try_fast_func_dispatch<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    entry: &FunctionEntry,
    args: &[SmallBytes],
    clean_call: bool,
) -> Result<Option<ExitStatus>, VmError> {
    let call_count = entry.record_call();
    if !clean_call || !ctx.vm.jit_enabled || call_count < FUNC_JIT_THRESHOLD {
        return Ok(None);
    }
    let res = ctx
        .vm
        .try_exec_jit_function(entry, args, ctx.state, ctx.world)?;
    if let Some(st) = res {
        ctx.state.last_status = st;
    }
    Ok(res)
}

impl ShellVm {
    /// Returns the number of cached native Whole-Function Forge JIT entries compiled in this VM.
    #[must_use]
    pub fn func_jit_compiled_count(&self) -> usize {
        self.osr_cache
            .values()
            .filter(|e| matches!(e, OsrCacheEntry::CompiledFunc(_)))
            .count()
    }

    /// Attempts to execute `entry` natively via Whole-Function Tier-2 Forge JIT.
    pub(crate) fn try_exec_jit_function<W: OsWorld>(
        &mut self,
        entry: &FunctionEntry,
        args: &[SmallBytes],
        state: &mut ShellState,
        world: &W,
    ) -> Result<Option<ExitStatus>, VmError> {
        if !self.jit_enabled
            || entry.traced
            || entry.trace_local
            || entry.sticky_emulation.is_some()
            || entry.warn_nested_var
            || entry.dialect != state.policy.dialect
            || state.xtrace_local
            || state.func_exit_trap.is_some()
        {
            return Ok(None);
        }

        let settings = CodeSettings::of(state);
        let key = (entry.id, FUNC_CACHE_LOOP_ID);
        let mut frame = self
            .native_frame_scratch
            .take()
            .unwrap_or_else(NativeFrame::new_empty);
        let mut recompiled = false;
        let (compiled, protector) = loop {
            let cached = match self.osr_cache.get(&key) {
                Some(OsrCacheEntry::Ineligible | OsrCacheEntry::Compiled(_)) => {
                    self.native_frame_scratch = Some(frame);
                    return Ok(None);
                }
                Some(OsrCacheEntry::CompiledFunc(cached)) if cached.code.settings == settings => {
                    Some(Arc::clone(cached))
                }
                Some(OsrCacheEntry::CompiledFunc(_)) | None => None,
            };
            let compiled = match cached {
                Some(compiled) => compiled,
                None => {
                    if !settings_allow_native(state) || !funcnest_allows_call(state, 1) {
                        self.native_frame_scratch = Some(frame);
                        return Ok(None);
                    }
                    let Some(compiled) = self.compile_jit_function(
                        entry,
                        state,
                        settings,
                        BailoutFeedback::default(),
                        1,
                    ) else {
                        self.osr_cache.insert(key, OsrCacheEntry::Ineligible);
                        self.native_frame_scratch = Some(frame);
                        return Ok(None);
                    };
                    let compiled = Arc::new(compiled);
                    self.osr_cache
                        .insert(key, OsrCacheEntry::CompiledFunc(Arc::clone(&compiled)));
                    compiled
                }
            };
            let protector = state.jit_protector_key();
            match load_with_guard_cache(
                &compiled,
                &compiled.layout,
                protector,
                &mut frame,
                args,
                state,
            ) {
                CachedLoadStatus::Loaded => break (compiled, protector),
                CachedLoadStatus::Stale if !recompiled => {
                    recompiled = true;
                    self.osr_cache.remove(&key);
                }
                CachedLoadStatus::ValueRejected | CachedLoadStatus::Stale => {
                    self.native_frame_scratch = Some(frame);
                    return Ok(None);
                }
            }
        };
        let layout = &compiled.layout;

        let outcome = compiled.code.run(layout, &mut frame, None, state, world);
        if outcome.exit == JitExitCode::Completed && frame.body_ran(layout) {
            compiled.fruitless_entries.store(0, Ordering::Relaxed);
            let store_res = match compiled.guard_cache.lock() {
                Ok(guard) => {
                    let valid = guard.as_ref().filter(|c| c.key == protector);
                    store_frame_cached(&frame, layout, valid, state)
                }
                Err(_) => frame.store(layout, state),
            };
            let status = frame.status(layout);
            self.native_frame_scratch = Some(frame);
            store_res?;
            (self.pipe_multio_in, self.pipe_multio_out) = (false, false);
            return Ok(Some(status));
        }

        self.native_frame_scratch = Some(frame);
        let is_speculative_deopt = matches!(
            (outcome.exit, outcome.deopt_id),
            (JitExitCode::DeoptScopeEpochChanged, DEOPT_FALLBACK_ID)
                | (
                    JitExitCode::DeoptTypeMismatch | JitExitCode::DeoptIntOverflow,
                    _
                )
        );
        if is_speculative_deopt {
            let fruitless = compiled.fruitless_entries.fetch_add(1, Ordering::Relaxed) + 1;
            if fruitless >= MAX_FRUITLESS_BEFORE_RETRY
                && !compiled.feedback_tried.swap(true, Ordering::Relaxed)
            {
                if let Some(recompiled) = self.handle_func_bailout(
                    entry,
                    state,
                    settings,
                    &compiled,
                    outcome.exit,
                    outcome.deopt_id,
                ) {
                    self.osr_cache.insert(key, recompiled);
                }
            } else if (compiled.feedback.deopted_once && fruitless >= MAX_FRUITLESS_BEFORE_RETRY)
                || fruitless >= MAX_FRUITLESS_BEFORE_BLACKLIST
            {
                self.osr_cache.insert(key, OsrCacheEntry::Ineligible);
            }
        }
        Ok(None)
    }

    pub(super) fn handle_func_bailout(
        &mut self,
        entry: &FunctionEntry,
        state: &ShellState,
        settings: CodeSettings,
        compiled: &CompiledJitFunc,
        exit: JitExitCode,
        deopt_id: u32,
    ) -> Option<OsrCacheEntry> {
        if compiled.feedback.deopted_once {
            return None;
        }
        let mut next_feedback = compiled.feedback.clone();
        let has_inlining = !compiled.layout.inlined_funcs.is_empty();
        let changed = next_feedback.record_bailout(exit, deopt_id, has_inlining, false, None);
        if !changed {
            return None;
        }
        next_feedback.mark_recompiled();
        let next_count = compiled.compile_count.saturating_add(1);
        self.compile_jit_function(entry, state, settings, next_feedback, next_count)
            .map(|recompiled| OsrCacheEntry::CompiledFunc(Arc::new(recompiled)))
    }

    pub(super) fn compile_jit_function(
        &mut self,
        entry: &FunctionEntry,
        state: &ShellState,
        settings: CodeSettings,
        feedback: BailoutFeedback,
        compile_count: u32,
    ) -> Option<CompiledJitFunc> {
        let hir = entry.try_hir().ok()?;
        let plan = analyze_function(hir, entry.root, entry.id, state, &feedback)?;
        let (mir, mut layout) =
            build_func_mir(hir, &plan, entry.name, hir.dialect, settings.array_base)?;
        layout.inlined_funcs = plan.inlined_funcs;
        layout.max_inline_depth = plan.max_inline_depth;
        let id = MirFuncId(entry.id as u32);
        let feedback_tried = AtomicBool::new(feedback.deopted_once);
        Some(CompiledJitFunc {
            code: NativeCode::compile(self, id, mir, &layout, settings, func_opt_tier())?,
            layout,
            guard_cache: Mutex::new(None),
            fruitless_entries: AtomicU32::new(0),
            feedback_tried,
            feedback,
            compile_count,
        })
    }
}

fn load_with_guard_cache(
    compiled: &CompiledJitFunc,
    layout: &SlotLayout,
    protector: JitProtectorKey,
    frame: &mut NativeFrame,
    args: &[SmallBytes],
    state: &ShellState,
) -> CachedLoadStatus {
    let Ok(mut guard) = compiled.guard_cache.lock() else {
        return CachedLoadStatus::ValueRejected;
    };
    let literals = compiled.code.literals();
    if let Some(cache) = guard.as_ref()
        && cache.key == protector
    {
        match cache.check_entry(state, layout, args.len()) {
            CachedLoadStatus::Loaded => {
                let status = load_frame_cached(frame, layout, literals, cache, args, state);
                if status != CachedLoadStatus::Stale {
                    return status;
                }
            }
            CachedLoadStatus::ValueRejected => return CachedLoadStatus::ValueRejected,
            CachedLoadStatus::Stale => {}
        }
    }

    *guard = None;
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
    let status = load_frame_cached(frame, layout, literals, &cache, args, state);
    if status != CachedLoadStatus::Stale {
        *guard = Some(cache);
    }
    status
}

impl EntryGuardCache {
    fn build(
        key: JitProtectorKey,
        layout: &SlotLayout,
        literals: &[SmallBytes],
        state: &ShellState,
    ) -> Option<Self> {
        let footprint = &layout.footprint;
        let needs_ascii = footprint.has_bytes_len && state.hot_opt(HotOptions::MULTIBYTE);
        let literals_ascii_ok = !needs_ascii || literals.iter().all(|t| t.as_bytes().is_ascii());
        let mode = state.policy.scope_mode;
        let allow_nul = state.policy.nul_in_scalar == NulPolicy::Allow;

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
                && (!state.policy.nounset || !var.uses.read_before_write);
            int_slots.push(cache_global_slot(
                state,
                sym,
                mode,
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
            let missing_ok = !(state.policy.nounset && var.read_before_write);
            bytes_slots.push(cache_global_slot(
                state,
                sym,
                mode,
                missing_ok,
                allow_nul,
                FAST_STORE_REJECT_BYTES,
            )?);
        }

        let array_slots =
            collect_container_slots(state, mode, footprint.array_vars.iter().map(|v| v.sym))?;
        let assoc_slots =
            collect_container_slots(state, mode, footprint.assoc_vars.iter().map(|v| v.sym))?;

        Some(Self {
            key,
            max_call_depth: state.max_call_depth,
            funcnest: resolve_funcnest_cache(state, mode),
            check_ifs: footprint.unquoted_args == Some(true),
            needs_ascii,
            literals_ascii_ok,
            int_slots,
            bytes_slots,
            array_slots,
            assoc_slots,
        })
    }

    fn check_entry(
        &self,
        state: &ShellState,
        layout: &SlotLayout,
        argc: usize,
    ) -> CachedLoadStatus {
        if self.max_call_depth != state.max_call_depth {
            return CachedLoadStatus::Stale;
        }
        let required_depth = 1usize.saturating_add(usize::from(layout.max_inline_depth));
        let depth_next = (state.scopes.func_frame_depth() as usize).saturating_add(required_depth);
        match &self.funcnest {
            FuncnestCache::Unset if depth_next > state.max_call_depth as usize => {
                return CachedLoadStatus::ValueRejected;
            }
            FuncnestCache::Slot {
                loc,
                expected_val,
                expected_flags,
                limit,
            } => {
                let Some(slot) = get_slot(&state.scopes, *loc) else {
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
        if state.policy.nounset && argc < layout.footprint.max_pos_arg {
            return CachedLoadStatus::ValueRejected;
        }
        if self.check_ifs && !unquoted_args_allow_osr(layout.footprint.unquoted_args, state) {
            return CachedLoadStatus::ValueRejected;
        }
        CachedLoadStatus::Loaded
    }
}

fn funcnest_val_matches(slot: &VarSlot, expected: &FuncnestRawVal) -> bool {
    match (&slot.value, expected) {
        (None, FuncnestRawVal::None) => true,
        (Some(Value::Integer(a)), FuncnestRawVal::Integer(b)) => a == b,
        (Some(Value::Scalar(a)), FuncnestRawVal::Scalar(b)) => a == b,
        _ => false,
    }
}

fn resolve_funcnest_cache(state: &ShellState, mode: ScopeLookupMode) -> FuncnestCache {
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

fn load_frame_cached(
    frame: &mut NativeFrame,
    layout: &SlotLayout,
    literals: &[SmallBytes],
    cache: &EntryGuardCache,
    args: &[SmallBytes],
    state: &ShellState,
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
        frame.local_slots[var.slot.index()] = (literals.len() + var.init_bytes_idx) as u64;
    }

    for (var, meta) in footprint.array_vars.iter().zip(&cache.array_slots) {
        let Some(slot) = get_slot(&state.scopes, meta.loc) else {
            return CachedLoadStatus::Stale;
        };
        if slot.flags != meta.expected_flags || slot.tied_peer.is_some() != meta.is_tied {
            return CachedLoadStatus::Stale;
        }
        if !array_slot_allows_osr(slot, var.written, cache.needs_ascii) {
            return CachedLoadStatus::ValueRejected;
        }
        frame.array_locs.push(meta.loc);
    }

    for (var, meta) in footprint.assoc_vars.iter().zip(&cache.assoc_slots) {
        let Some(slot) = get_slot(&state.scopes, meta.loc) else {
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

    frame.set(layout.control.epoch, state.scopes.scope_epoch() as i64);
    frame.set(layout.control.status, i64::from(state.last_status.0));
    CachedLoadStatus::Loaded
}

fn store_frame_cached(
    frame: &NativeFrame,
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
                && let Some(slot) = get_slot_mut(&mut state.scopes, loc)
                && slot.flags == meta.expected_flags
                && slot.tied_peer.is_none()
                && matches!(slot.value, None | Some(Value::Scalar(_)))
            {
                slot.value = Some(Value::Scalar(frame.bytes_vars[var.init_bytes_idx].clone()));
                continue;
            }
            let text = Value::Scalar(frame.bytes_vars[var.init_bytes_idx].clone());
            state
                .scopes
                .set_var(sym, text, AssignScope::Default, &state.policy)?;
        }
    }
    Ok(())
}
