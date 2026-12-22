//! Runs hot shell functions natively as a whole, using structural protector epochs and
//! cached `ScopeLoc` entries for O(1) entry/exit overhead.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use osh_core::{ExitStatus, SmallBytes};
use osh_jit::mir::MirFuncId;
use osh_jit::osr::analyze::analyze_function;
use osh_jit::osr::feedback::{
    BailoutFeedback, MAX_FRUITLESS_BEFORE_BLACKLIST, MAX_FRUITLESS_BEFORE_RETRY,
};
use osh_jit::osr::func_lower::{DEOPT_FALLBACK_ID, build_func_mir};
use osh_jit::osr::layout::SlotLayout;
use osh_jit::{JitExitCode, JitOptTier};
use osh_state::{FunctionEntry, ShellState};
use osh_sys::OsWorld;
use smallvec::SmallVec;

use crate::error::VmError;
pub(super) use crate::osr::func_cache::load_with_guard_cache;
use crate::osr::func_cache::{load_frame_cached, store_frame_cached};
use crate::osr::native::{CodeSettings, NativeCode};
use crate::osr::runtime::{FuncJitSlot, JitSlotTarget};
use crate::osr::state_bridge::{
    CachedLoadStatus, NativeFrame, funcnest_allows_call, settings_allow_native,
};
use crate::traits::BuiltinDispatcher;
use crate::vm::{ExecCtx, ShellVm};

/// Number of calls before attempting lazy Whole-Function Tier-2 Forge JIT compilation.
pub(crate) const FUNC_JIT_THRESHOLD: u32 = 16;

#[inline]
const fn func_opt_tier() -> JitOptTier {
    JitOptTier::Optimizing
}

/// Per-VM cached whole-function JIT entry synchronized by `SharedJitRuntime::func_cache_epoch`.
#[derive(Clone, Debug)]
pub(crate) enum CachedFuncJit {
    Ineligible,
    Compiled {
        func: Arc<CompiledJitFunc>,
        guard: Option<Arc<EntryGuardCache>>,
    },
}

pub(crate) use crate::osr::func_cache::EntryGuardCache;

/// Native code of a whole shell function.
#[derive(Debug)]
pub(crate) struct CompiledJitFunc {
    code: NativeCode,
    pub(super) layout: SlotLayout,
    guard_cache: Mutex<Option<Arc<EntryGuardCache>>>,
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
        ctx.state.core.last_status = st;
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

    /// Returns `true` when `func_id` currently has a compiled whole-function entry.
    #[inline]
    #[must_use]
    pub fn has_compiled_func(&self, func_id: u64) -> bool {
        self.jit_runtime.has_compiled_func(func_id)
    }

    /// Prunes stale compiled function entries and drops the VM-local cache when epochs change.
    #[inline]
    pub(crate) fn sync_func_jit_cache(&mut self, functions: &osh_state::FuncTable) {
        self.jit_runtime.prune_stale_funcs(functions);
        let ep = self.jit_runtime.func_cache_epoch();
        if ep != self.func_jit_cache_epoch {
            self.func_jit_cache.clear();
            self.func_jit_cache_epoch = ep;
        }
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
            || entry.dialect != state.core.options.dialect
            || state.core.xtrace_local
            || state.core.func_exit_trap.is_some()
            || state.session.zprof.is_some()
        {
            return Ok(None);
        }

        let settings = CodeSettings::of(state);
        let epoch = self.jit_runtime.func_cache_epoch();
        if epoch != self.func_jit_cache_epoch {
            self.func_jit_cache.clear();
            self.func_jit_cache_epoch = epoch;
        }
        let mut frame = self
            .native_frame_scratch
            .take()
            .unwrap_or_else(NativeFrame::new_empty);
        let protector = state.jit_protector_key();

        // Zero-lock, zero-refcount fast path from VM-local cache synchronized by epoch.
        let fast_hit = match self.func_jit_cache.get(&entry.id) {
            Some(CachedFuncJit::Ineligible) => {
                self.native_frame_scratch = Some(frame);
                return Ok(None);
            }
            Some(CachedFuncJit::Compiled { func, guard })
                if func.code.settings == settings
                    && func.layout.footprint.array_vars.is_empty()
                    && func.layout.footprint.assoc_vars.is_empty() =>
            {
                let layout = &func.layout;
                if let Some(cache) = guard.as_deref()
                    && cache.key == protector
                    && cache.check_entry(state, layout, args.len()) == CachedLoadStatus::Loaded
                {
                    let mut borrowed: SmallVec<[Option<&SmallBytes>; 16]> =
                        SmallVec::with_capacity(layout.footprint.bytes_vars.len());
                    if load_frame_cached(
                        &mut frame,
                        layout,
                        func.code.literals(),
                        cache,
                        args,
                        state.core.last_status,
                        state,
                        Some(&mut borrowed),
                    ) == CachedLoadStatus::Loaded
                    {
                        let outcome = func.code.run_no_containers(
                            layout,
                            &mut frame,
                            &borrowed,
                            &mut self.osr_scratch,
                            state,
                            world,
                        );
                        drop(borrowed);
                        if outcome.exit == JitExitCode::Completed && frame.body_ran(layout) {
                            func.fruitless_entries.store(0, Ordering::Relaxed);
                            let store_res =
                                store_frame_cached(&mut frame, layout, Some(cache), state);
                            let status = frame.status(layout);
                            self.native_frame_scratch = Some(frame);
                            store_res?;
                            (self.pipe_multio_in, self.pipe_multio_out) = (false, false);
                            return Ok(Some(status));
                        }
                        Some((Arc::clone(func), outcome))
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some((compiled, outcome)) = fast_hit {
            self.native_frame_scratch = Some(frame);
            self.record_func_deopt(entry, state, settings, &compiled, outcome);
            return Ok(None);
        }

        let mut recompiled = false;
        let (compiled, protector) = loop {
            let slot_val = self.jit_runtime.load_func_slot(entry.id);
            let cached = match slot_val {
                Some(FuncJitSlot::Ineligible) => {
                    self.func_jit_cache
                        .insert(entry.id, CachedFuncJit::Ineligible);
                    self.native_frame_scratch = Some(frame);
                    return Ok(None);
                }
                Some(FuncJitSlot::Compiled(cached)) if cached.code.settings == settings => {
                    Some(cached)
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
                    let slot_target = JitSlotTarget::Func;
                    let Some(compiled) = self.compile_jit_function(
                        entry,
                        state,
                        settings,
                        BailoutFeedback::default(),
                        1,
                        slot_target,
                    ) else {
                        self.jit_runtime.store_func_slot(
                            entry.id,
                            entry.name,
                            FuncJitSlot::Ineligible,
                        );
                        self.func_jit_cache
                            .insert(entry.id, CachedFuncJit::Ineligible);
                        self.func_jit_cache_epoch = self.jit_runtime.func_cache_epoch();
                        self.native_frame_scratch = Some(frame);
                        return Ok(None);
                    };
                    let compiled = Arc::new(compiled);
                    self.jit_runtime.store_func_slot(
                        entry.id,
                        entry.name,
                        FuncJitSlot::Compiled(Arc::clone(&compiled)),
                    );
                    self.func_jit_cache_epoch = self.jit_runtime.func_cache_epoch();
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
                state.core.last_status,
                state,
            ) {
                CachedLoadStatus::Loaded => {
                    let guard = compiled.guard_cache.lock().ok().and_then(|g| g.clone());
                    self.func_jit_cache.insert(
                        entry.id,
                        CachedFuncJit::Compiled {
                            func: Arc::clone(&compiled),
                            guard,
                        },
                    );
                    break (compiled, protector);
                }
                CachedLoadStatus::Stale if !recompiled => {
                    recompiled = true;
                    self.jit_runtime.clear_func_slot(entry.id);
                    self.func_jit_cache.remove(&entry.id);
                    self.func_jit_cache_epoch = self.jit_runtime.func_cache_epoch();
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
            let guard = compiled.guard_cache.lock().ok().and_then(|g| g.clone());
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
        outcome: osh_jit::OsrOutcome,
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
                        .store_func_slot(entry.id, entry.name, recompiled);
                }
            } else if (compiled.feedback.deopted_once && fruitless >= MAX_FRUITLESS_BEFORE_RETRY)
                || fruitless >= MAX_FRUITLESS_BEFORE_BLACKLIST
            {
                self.jit_runtime
                    .store_func_slot(entry.id, entry.name, FuncJitSlot::Ineligible);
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
        let slot_target = JitSlotTarget::Func;
        self.compile_jit_function(
            entry,
            state,
            settings,
            next_feedback,
            next_count,
            slot_target,
        )
        .map(|recompiled| FuncJitSlot::Compiled(Arc::new(recompiled)))
    }

    pub(super) fn compile_jit_function(
        &mut self,
        entry: &FunctionEntry,
        state: &ShellState,
        settings: CodeSettings,
        feedback: BailoutFeedback,
        compile_count: u32,
        slot: JitSlotTarget,
    ) -> Option<CompiledJitFunc> {
        let hir = entry.try_loaded_hir()?;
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
            guard_cache: Mutex::new(None),
            fruitless_entries: AtomicU32::new(0),
            feedback_tried,
            feedback,
            compile_count,
        })
    }
}
