//! Runs hot shell functions natively as a whole, using structural protector epochs and
//! cached `ScopeLoc` entries for O(1) entry/exit overhead.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use arc_swap::ArcSwapOption;

use osh_core::{ExitStatus, NulPolicy, SmallBytes};
use osh_hir::AssignScope;
use osh_jit_forge::{JitExitCode, JitOptTier};
use osh_mir::MirFuncId;
use osh_state::{FunctionEntry, HotOptions, JitProtectorKey, ShellState, Value};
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
use crate::osr::runtime::{FuncJitSlot, WeakJitSlot, read_func_slot};
use crate::osr::state_bridge::{
    CachedContainerSlot, CachedGlobalSlot, CachedLoadStatus, FAST_STORE_REJECT_BYTES,
    FAST_STORE_REJECT_INT, FuncnestCache, NativeFrame, assoc_slot_is_plain, borrow_bytes_cached,
    cache_global_slot, collect_container_slots, funcnest_allows_call, funcnest_val_matches,
    get_slot, get_slot_mut, load_bytes_cached, load_int_cached, load_int_positional,
    resolve_funcnest_cache, settings_allow_native, state_allows_layout, store_int_direct,
};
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

/// Validated guard metadata and direct [`ScopeLoc`] indices cached on a compiled entry.
#[derive(Clone, Debug)]
pub(super) struct EntryGuardCache {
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
    guard_cache: ArcSwapOption<EntryGuardCache>,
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
    if !clean_call || !ctx.vm.jit_runtime.is_enabled() || call_count < FUNC_JIT_THRESHOLD {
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
    /// Returns the number of live native Whole-Function Forge JIT entries in this VM's runtime.
    #[inline]
    #[must_use]
    pub fn func_jit_compiled_count(&self) -> usize {
        self.jit_runtime.func_jit_compiled_count()
    }

    /// Attempts to execute `entry` natively via Whole-Function Tier-2 Forge JIT.
    pub(crate) fn try_exec_jit_function<W: OsWorld>(
        &mut self,
        entry: &FunctionEntry,
        args: &[SmallBytes],
        state: &mut ShellState,
        world: &W,
    ) -> Result<Option<ExitStatus>, VmError> {
        if !self.jit_runtime.is_enabled()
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
        let mut frame = self
            .native_frame_scratch
            .take()
            .unwrap_or_else(NativeFrame::new_empty);
        let protector = state.jit_protector_key();

        // Zero-refcount fast path: borrow slot & guard cache without Arc::clone on hot hits.
        let fast_hit = {
            let slot_guard = entry.jit_slot.load();
            match slot_guard.as_deref().and_then(read_func_slot) {
                Some(FuncJitSlot::Ineligible) => {
                    self.native_frame_scratch = Some(frame);
                    return Ok(None);
                }
                Some(FuncJitSlot::Compiled(compiled)) if compiled.code.settings == settings => {
                    let layout = &compiled.layout;
                    if layout.footprint.array_vars.is_empty()
                        && layout.footprint.assoc_vars.is_empty()
                    {
                        let guard_ref = compiled.guard_cache.load();
                        if let Some(cache) = guard_ref.as_deref()
                            && cache.key == protector
                            && cache.check_entry(state, layout, args.len())
                                == CachedLoadStatus::Loaded
                        {
                            let mut borrowed: SmallVec<[Option<&SmallBytes>; 16]> =
                                SmallVec::with_capacity(layout.footprint.bytes_vars.len());
                            let load_st = load_frame_cached(
                                &mut frame,
                                layout,
                                compiled.code.literals(),
                                cache,
                                args,
                                state.last_status,
                                state,
                                Some(&mut borrowed),
                            );
                            if load_st == CachedLoadStatus::Loaded {
                                let outcome = compiled.code.run_no_containers(
                                    layout,
                                    &mut frame,
                                    &borrowed,
                                    &mut self.osr_scratch,
                                    state,
                                    world,
                                );
                                drop(borrowed);
                                if outcome.exit == JitExitCode::Completed && frame.body_ran(layout)
                                {
                                    compiled.fruitless_entries.store(0, Ordering::Relaxed);
                                    let store_res =
                                        store_frame_cached(&mut frame, layout, Some(cache), state);
                                    let status = frame.status(layout);
                                    self.native_frame_scratch = Some(frame);
                                    store_res?;
                                    (self.pipe_multio_in, self.pipe_multio_out) = (false, false);
                                    return Ok(Some(status));
                                }
                                Some(outcome)
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                }
                Some(FuncJitSlot::Compiled(_)) | None => None,
            }
        };
        if let Some(outcome) = fast_hit {
            self.native_frame_scratch = Some(frame);
            if let Some(FuncJitSlot::Compiled(compiled)) = entry
                .jit_slot
                .load_full()
                .as_deref()
                .and_then(read_func_slot)
            {
                self.record_func_deopt(entry, state, settings, compiled, outcome);
            }
            return Ok(None);
        }

        let mut recompiled = false;
        let (compiled, protector) = loop {
            let slot_val = entry.jit_slot.load_full();
            let cached = match slot_val.as_deref().and_then(read_func_slot) {
                Some(FuncJitSlot::Ineligible) => {
                    self.native_frame_scratch = Some(frame);
                    return Ok(None);
                }
                Some(FuncJitSlot::Compiled(cached)) if cached.code.settings == settings => {
                    Some(Arc::clone(cached))
                }
                Some(FuncJitSlot::Compiled(_)) | None => None,
            };
            let compiled = match cached {
                Some(compiled) => compiled,
                None => {
                    if !settings_allow_native(state) || !funcnest_allows_call(state, 1) {
                        self.native_frame_scratch = Some(frame);
                        return Ok(None);
                    }
                    let slot_weak = WeakJitSlot::Func(Arc::downgrade(&entry.jit_slot));
                    let Some(compiled) = self.compile_jit_function(
                        entry,
                        state,
                        settings,
                        BailoutFeedback::default(),
                        1,
                        slot_weak,
                    ) else {
                        self.jit_runtime
                            .store_func_slot(&entry.jit_slot, FuncJitSlot::Ineligible);
                        self.native_frame_scratch = Some(frame);
                        return Ok(None);
                    };
                    let compiled = Arc::new(compiled);
                    self.jit_runtime.store_func_slot(
                        &entry.jit_slot,
                        FuncJitSlot::Compiled(Arc::clone(&compiled)),
                    );
                    compiled
                }
            };
            match load_with_guard_cache(
                &compiled.guard_cache,
                &compiled.code,
                &compiled.layout,
                protector,
                &mut frame,
                args,
                state.last_status,
                state,
            ) {
                CachedLoadStatus::Loaded => break (compiled, protector),
                CachedLoadStatus::Stale if !recompiled => {
                    recompiled = true;
                    self.jit_runtime.clear_func_slot(&entry.jit_slot);
                }
                CachedLoadStatus::ValueRejected | CachedLoadStatus::Stale => {
                    self.native_frame_scratch = Some(frame);
                    return Ok(None);
                }
            }
        };
        let layout = &compiled.layout;

        let outcome = compiled.code.run(
            layout,
            &mut frame,
            None,
            &mut self.osr_scratch,
            state,
            world,
        );
        if outcome.exit == JitExitCode::Completed && frame.body_ran(layout) {
            compiled.fruitless_entries.store(0, Ordering::Relaxed);
            let guard = compiled.guard_cache.load();
            let valid = guard.as_deref().filter(|c| c.key == protector);
            let store_res = store_frame_cached(&mut frame, layout, valid, state);
            let status = frame.status(layout);
            self.native_frame_scratch = Some(frame);
            store_res?;
            (self.pipe_multio_in, self.pipe_multio_out) = (false, false);
            return Ok(Some(status));
        }

        self.native_frame_scratch = Some(frame);
        self.record_func_deopt(entry, state, settings, &compiled, outcome);
        Ok(None)
    }

    fn record_func_deopt(
        &mut self,
        entry: &FunctionEntry,
        state: &ShellState,
        settings: CodeSettings,
        compiled: &CompiledJitFunc,
        outcome: osh_jit_forge::OsrOutcome,
    ) {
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
                    compiled,
                    outcome.exit,
                    outcome.deopt_id,
                ) {
                    self.jit_runtime
                        .store_func_slot(&entry.jit_slot, recompiled);
                }
            } else if (compiled.feedback.deopted_once && fruitless >= MAX_FRUITLESS_BEFORE_RETRY)
                || fruitless >= MAX_FRUITLESS_BEFORE_BLACKLIST
            {
                self.jit_runtime
                    .store_func_slot(&entry.jit_slot, FuncJitSlot::Ineligible);
            }
        }
    }

    pub(super) fn handle_func_bailout(
        &mut self,
        entry: &FunctionEntry,
        state: &ShellState,
        settings: CodeSettings,
        compiled: &CompiledJitFunc,
        exit: JitExitCode,
        _deopt_id: u32,
    ) -> Option<FuncJitSlot> {
        if compiled.feedback.deopted_once {
            return None;
        }
        let mut next_feedback = compiled.feedback.clone();
        let has_inlining = !compiled.layout.inlined_funcs.is_empty();
        if !next_feedback.record_bailout(exit, has_inlining) {
            return None;
        }
        next_feedback.mark_recompiled();
        let next_count = compiled.compile_count.saturating_add(1);
        let slot_weak = WeakJitSlot::Func(Arc::downgrade(&entry.jit_slot));
        self.compile_jit_function(entry, state, settings, next_feedback, next_count, slot_weak)
            .map(|recompiled| FuncJitSlot::Compiled(Arc::new(recompiled)))
    }

    pub(super) fn compile_jit_function(
        &mut self,
        entry: &FunctionEntry,
        state: &ShellState,
        settings: CodeSettings,
        feedback: BailoutFeedback,
        compile_count: u32,
        slot: WeakJitSlot,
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
            code: NativeCode::compile(self, id, mir, &layout, settings, func_opt_tier(), slot)?,
            layout,
            guard_cache: ArcSwapOption::empty(),
            fruitless_entries: AtomicU32::new(0),
            feedback_tried,
            feedback,
            compile_count,
        })
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared lock-free guard-cache loader for both functions and OSR loops"
)]
pub(super) fn load_with_guard_cache(
    guard_slot: &ArcSwapOption<EntryGuardCache>,
    code: &NativeCode,
    layout: &SlotLayout,
    protector: JitProtectorKey,
    frame: &mut NativeFrame,
    args: &[SmallBytes],
    status: ExitStatus,
    state: &ShellState,
) -> CachedLoadStatus {
    let literals = code.literals();
    if let Some(cache) = guard_slot.load_full()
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

    guard_slot.store(None);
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
    if st != CachedLoadStatus::Stale {
        guard_slot.store(Some(Arc::new(cache)));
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

#[expect(
    clippy::too_many_arguments,
    reason = "shared frame loader optionally borrows read-only SmallBytes without cloning"
)]
fn load_frame_cached<'a>(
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
    frame.set(layout.control.status, i64::from(status.0));
    CachedLoadStatus::Loaded
}

fn store_frame_cached(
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
                && let Some(slot) = get_slot_mut(&mut state.scopes, loc)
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
                .scopes
                .set_var(sym, text, AssignScope::Default, &state.policy)?;
        }
    }
    Ok(())
}
