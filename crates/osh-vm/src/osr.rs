//! Live Tier-2 Forge JIT On-Stack Replacement (OSR) driver for hot loops in [`ShellVm`].

mod analyze;
mod analyze_cond;
mod analyze_expr;
mod analyze_helpers;
mod analyze_stmt;
mod array_access;
mod counted;
mod def_writes;
mod expanded_text;
mod feedback;
mod func_jit;
mod func_lower;
mod inline_args;
mod inline_call;
mod int_slot;
mod int_text;
mod layout;
mod lower;
mod lower_arith;
mod lower_ctx;
mod lower_expr;
mod lower_flow;
mod lower_stmt;
mod native;
mod plan;
mod prescan;
pub(crate) mod runtime;
mod simple_cmd;
mod state_bridge;
mod visit;

pub use runtime::{JitDisableReason, SharedJitRuntime};

pub(crate) use func_jit::try_fast_func_dispatch;
pub(crate) use state_bridge::NativeFrame;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use arc_swap::ArcSwapOption;
use osh_core::ExitStatus;
use osh_jit_forge::{JitExitCode, JitOptTier};
use osh_mir::MirFuncId;
use osh_state::{ScopeKind, ShellState};
use osh_sys::OsWorld;
use smallvec::SmallVec;

use crate::bytecode::BytecodeChunk;
use crate::error::VmError;
use crate::osr::analyze::analyze_loop;
use crate::osr::feedback::{
    BailoutFeedback, MAX_FRUITLESS_BEFORE_BLACKLIST, MAX_FRUITLESS_BEFORE_RETRY,
};
use crate::osr::func_jit::{EntryGuardCache, load_with_guard_cache};
use crate::osr::lower::{LoopLayout, build_loop_mir};
use crate::osr::native::{CodeSettings, NativeCode};
use crate::osr::runtime::{OsrLoopSlot, WeakJitSlot};
use crate::osr::state_bridge::{
    CachedLoadStatus, funcnest_allows_call, settings_allow_native, state_allows_layout,
};
use crate::traits::{BuiltinDispatcher, EvalHost};
use crate::vm::exec::poll_signal_traps;
use crate::vm::trace::{OsrExitKind, OsrTraceEvent, emit_osr};
use crate::vm::{ActiveLoop, CallFrame, ExecCtx, IterState, ShellVm};

/// Number of loop backedges before attempting lazy Tier-2 Forge OSR compilation.
pub const OSR_THRESHOLD: u32 = 32;

/// Native code of a loop, entered at its back edge.
#[derive(Debug)]
pub(crate) struct CompiledOsrLoop {
    code: NativeCode,
    layout: LoopLayout,
    guard_cache: ArcSwapOption<EntryGuardCache>,
    exit_pc: u32,
    /// Entries that deoptimized before finishing one iteration since the last that did.
    fruitless_entries: AtomicU32,
    /// Set once a feedback-guided retry has been attempted for this entry.
    feedback_tried: AtomicBool,
    /// Bailout feedback accumulated across the single allowed retry compile.
    feedback: BailoutFeedback,
    /// Total number of successful compilations performed for this loop entry (`<= 2`).
    compile_count: u32,
}

/// Outcome of attempting an OSR execution at `Op::LoopBackedge`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum OsrBackedgeOutcome {
    /// Loop was ineligible, guarded out, or JIT disabled; continue Tier-1 execution.
    NotRun,
    /// Native code completed the entire loop; jump to `exit_pc` (`Op::LoopExit`).
    CompletedLoop { exit_pc: u32, status: ExitStatus },
    /// Native code deoptimized due to a pending async signal; poll traps then resume Tier-1.
    DeoptSignal,
    /// Native code deoptimized due to runtime fault/epoch/type mismatch; resume Tier-1.
    DeoptResumeTier1,
}

impl ShellVm {
    #[expect(
        clippy::too_many_arguments,
        reason = "loop backedge updates frame PC, polls traps, and runs OSR with disjoint borrows"
    )]
    pub(crate) fn exec_loop_backedge<W: OsWorld, B: BuiltinDispatcher<W>>(
        &mut self,
        frames: &mut [CallFrame],
        chunk: &Arc<BytecodeChunk>,
        loop_id: u32,
        target_pc: u32,
        state: &mut ShellState,
        world: &mut W,
        builtins: &mut B,
        host: &mut dyn EvalHost<W>,
    ) -> Result<(), VmError> {
        let osr_ineligible = if let Some(lp) = frames
            .last_mut()
            .expect("active frame")
            .loop_stack
            .last_mut()
        {
            lp.last_body_status = state.last_status;
            lp.osr_ineligible
        } else {
            true
        };
        {
            let mut ctx = ExecCtx {
                state,
                world,
                builtins,
                host,
                vm: self,
            };
            poll_signal_traps(&mut ctx)?;
        }
        if osr_ineligible || !self.jit_runtime.is_enabled() {
            frames.last_mut().expect("active frame").pc = target_pc as usize;
            return Ok(());
        }
        let Some(loop_slot) = chunk.loop_slots.get(loop_id as usize) else {
            frames.last_mut().expect("active frame").pc = target_pc as usize;
            return Ok(());
        };
        let hot_count = loop_slot
            .hotness
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        if hot_count >= OSR_THRESHOLD {
            let frame = frames.last_mut().expect("active frame");
            let iter_depth_opt = frame
                .loop_stack
                .last()
                .filter(|lp| lp.continue_iter_depth > lp.iter_depth)
                .map(|lp| lp.iter_depth);
            if let Some(lp) = frame.loop_stack.last_mut() {
                let iter_state = iter_depth_opt.and_then(|d| frame.iter_stack.get_mut(d));
                match self.try_osr_backedge(chunk, loop_id, lp, iter_state, state, world)? {
                    OsrBackedgeOutcome::CompletedLoop { exit_pc, status } => {
                        state.last_status = status;
                        frame.pc = exit_pc as usize;
                        return Ok(());
                    }
                    OsrBackedgeOutcome::DeoptSignal => {
                        let mut ctx = ExecCtx {
                            state,
                            world,
                            builtins,
                            host,
                            vm: self,
                        };
                        poll_signal_traps(&mut ctx)?;
                        frames.last_mut().expect("active frame").pc = target_pc as usize;
                        return Ok(());
                    }
                    OsrBackedgeOutcome::DeoptResumeTier1 | OsrBackedgeOutcome::NotRun => {}
                }
            }
        }
        frames.last_mut().expect("active frame").pc = target_pc as usize;
        Ok(())
    }

    pub(crate) fn try_osr_backedge<W: OsWorld>(
        &mut self,
        chunk: &Arc<BytecodeChunk>,
        loop_id: u32,
        lp: &mut ActiveLoop,
        iter_state: Option<&mut IterState>,
        state: &mut ShellState,
        world: &W,
    ) -> Result<OsrBackedgeOutcome, VmError> {
        if !self.jit_runtime.is_enabled() {
            return Ok(OsrBackedgeOutcome::NotRun);
        }
        let Some(loop_slot) = chunk.loop_slots.get(loop_id as usize) else {
            return Ok(OsrBackedgeOutcome::NotRun);
        };

        let settings = CodeSettings::of(state);
        let slot_val = loop_slot.osr.load_full();
        let cached = match slot_val.as_deref() {
            Some(OsrLoopSlot::Ineligible) => {
                lp.osr_ineligible = true;
                return Ok(OsrBackedgeOutcome::NotRun);
            }
            Some(OsrLoopSlot::Compiled(cached))
                if cached.code.settings == settings
                    && inline_call::inlined_funcs_ids_match(
                        &cached.layout.inlined_funcs,
                        state,
                    ) =>
            {
                Some(Arc::clone(cached))
            }
            Some(OsrLoopSlot::Compiled(_)) | None => None,
        };
        let compiled = match cached {
            Some(compiled) => compiled,
            None => {
                let slot_weak = WeakJitSlot::Osr(Arc::downgrade(&loop_slot.osr));
                let Some(compiled) = self.compile_osr_loop(
                    chunk,
                    loop_id,
                    state,
                    settings,
                    BailoutFeedback::default(),
                    1,
                    slot_weak,
                ) else {
                    self.jit_runtime
                        .store_osr_slot(&loop_slot.osr, OsrLoopSlot::Ineligible);
                    lp.osr_ineligible = true;
                    return Ok(OsrBackedgeOutcome::NotRun);
                };
                let compiled = Arc::new(compiled);
                self.jit_runtime
                    .store_osr_slot(&loop_slot.osr, OsrLoopSlot::Compiled(Arc::clone(&compiled)));
                compiled
            }
        };
        let layout = &compiled.layout;
        let slots = &layout.slots;
        emit_osr(&self.osr_observer, OsrTraceEvent::StartPreCheck { loop_id });

        if !loop_may_run(state, layout) {
            emit_osr(
                &self.osr_observer,
                OsrTraceEvent::PreCheckReject { loop_id },
            );
            return Ok(OsrBackedgeOutcome::NotRun);
        }
        let mut frame = self
            .native_frame_scratch
            .take()
            .unwrap_or_else(NativeFrame::new_empty);
        let protector = state.jit_protector_key();
        if load_with_guard_cache(
            &compiled.guard_cache,
            &compiled.code,
            slots,
            protector,
            &mut frame,
            &[],
            lp.last_body_status,
            state,
        ) != CachedLoadStatus::Loaded
        {
            self.native_frame_scratch = Some(frame);
            emit_osr(
                &self.osr_observer,
                OsrTraceEvent::PreCheckReject { loop_id },
            );
            return Ok(OsrBackedgeOutcome::NotRun);
        }
        if !load_iterator(layout, iter_state.as_deref(), state, &mut frame) {
            self.native_frame_scratch = Some(frame);
            emit_osr(
                &self.osr_observer,
                OsrTraceEvent::PreCheckReject { loop_id },
            );
            return Ok(OsrBackedgeOutcome::NotRun);
        }
        emit_osr(&self.osr_observer, OsrTraceEvent::PreCheckPass { loop_id });
        let osr_pre = self
            .osr_observer
            .is_some()
            .then(|| state_bridge::snapshot_osr_pre(state, slots));
        let entry_slots: SmallVec<[u64; 16]> = frame.local_slots.clone();
        let items = match iter_state.as_deref() {
            Some(IterState::ForIn { items, .. }) if layout.iter_len_slot.is_some() => {
                Some(items.as_slice())
            }
            _ => None,
        };
        let outcome = compiled.code.run(
            slots,
            &mut frame,
            items,
            &mut self.osr_scratch,
            state,
            world,
        );

        let body_ran = frame.body_ran(slots);
        let effect_res = if body_ran {
            compiled.fruitless_entries.store(0, Ordering::Relaxed);
            let res = frame.store(slots, state);
            store_iterator(layout, iter_state, &frame);
            let status = frame.status(slots);
            lp.last_body_status = status;
            lp.ran_body = true;
            state.last_status = status;
            res
        } else if outcome.exit == JitExitCode::Completed {
            frame.store_condition_effects(&entry_slots, slots, state)
        } else {
            Ok(())
        };
        if let Some(pre) = osr_pre {
            let (int_vars, wrote_shell_state) =
                state_bridge::snapshot_osr_post(state, slots, &frame, pre);
            emit_osr(
                &self.osr_observer,
                OsrTraceEvent::NativeExit {
                    loop_id,
                    exit: OsrExitKind::from(outcome.exit),
                    body_ran,
                    wrote_shell_state,
                    int_vars,
                },
            );
        }
        self.native_frame_scratch = Some(frame);
        effect_res?;

        match outcome.exit {
            JitExitCode::Completed => Ok(OsrBackedgeOutcome::CompletedLoop {
                exit_pc: compiled.exit_pc,
                status: if lp.ran_body {
                    lp.last_body_status
                } else {
                    ExitStatus::SUCCESS
                },
            }),
            JitExitCode::DeoptSignalPending => Ok(OsrBackedgeOutcome::DeoptSignal),
            _ if body_ran => Ok(OsrBackedgeOutcome::DeoptResumeTier1),
            JitExitCode::DeoptScopeEpochChanged
            | JitExitCode::DeoptTypeMismatch
            | JitExitCode::DeoptIntOverflow
            | JitExitCode::DeoptRuntimeError => {
                let fruitless = compiled.fruitless_entries.fetch_add(1, Ordering::Relaxed) + 1;
                if fruitless >= MAX_FRUITLESS_BEFORE_RETRY
                    && !compiled.feedback_tried.swap(true, Ordering::Relaxed)
                {
                    if let Some(recompiled) = self.handle_loop_bailout(
                        chunk,
                        loop_id,
                        state,
                        settings,
                        &compiled,
                        outcome.exit,
                        outcome.deopt_id,
                    ) {
                        self.jit_runtime.store_osr_slot(&loop_slot.osr, recompiled);
                    }
                } else if (compiled.feedback.deopted_once
                    && fruitless >= MAX_FRUITLESS_BEFORE_RETRY)
                    || fruitless >= MAX_FRUITLESS_BEFORE_BLACKLIST
                {
                    self.jit_runtime
                        .store_osr_slot(&loop_slot.osr, OsrLoopSlot::Ineligible);
                }
                Ok(OsrBackedgeOutcome::DeoptResumeTier1)
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "feedback-guided loop retry needs chunk metadata, runtime state, and bailout details"
    )]
    fn handle_loop_bailout(
        &mut self,
        chunk: &BytecodeChunk,
        loop_id: u32,
        state: &ShellState,
        settings: CodeSettings,
        compiled: &CompiledOsrLoop,
        exit: JitExitCode,
        _deopt_id: u32,
    ) -> Option<OsrLoopSlot> {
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
        let slot_weak = WeakJitSlot::Osr(Arc::downgrade(&chunk.loop_slots[loop_id as usize].osr));
        self.compile_osr_loop(
            chunk,
            loop_id,
            state,
            settings,
            next_feedback,
            next_count,
            slot_weak,
        )
        .map(|recompiled| OsrLoopSlot::Compiled(Arc::new(recompiled)))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "OSR compiler wires chunk metadata, settings, feedback, and flush registration slot"
    )]
    fn compile_osr_loop(
        &mut self,
        chunk: &BytecodeChunk,
        loop_id: u32,
        state: &ShellState,
        settings: CodeSettings,
        feedback: BailoutFeedback,
        compile_count: u32,
        slot: WeakJitSlot,
    ) -> Option<CompiledOsrLoop> {
        let meta = *chunk.loop_meta.get(loop_id as usize)?;
        let unit = &chunk.unit;
        let plan = analyze_loop(unit, meta.stmt_id, state, &feedback)?;
        let (mir, layout) = build_loop_mir(unit, &plan, unit.dialect, settings.array_base)?;
        let code = NativeCode::compile(
            self,
            MirFuncId(loop_id),
            mir,
            &layout.slots,
            settings,
            JitOptTier::FastOsr,
            slot,
        )?;
        let feedback_tried = AtomicBool::new(feedback.deopted_once);
        Some(CompiledOsrLoop {
            code,
            layout,
            guard_cache: ArcSwapOption::empty(),
            exit_pc: meta.exit_pc,
            fruitless_entries: AtomicU32::new(0),
            feedback_tried,
            feedback,
            compile_count,
        })
    }
}

fn loop_may_run(state: &ShellState, layout: &LoopLayout) -> bool {
    // `functions -W` warns about assignments that the function around the loop makes.
    let warns_nested = || {
        let name = state.scopes.frames.iter().rev().find_map(|f| match f.kind {
            ScopeKind::Function { name, .. } => Some(name),
            _ => None,
        });
        name.and_then(|name| state.functions.get(name))
            .is_some_and(|entry| entry.warn_nested_var)
    };
    let calls_may_run = || {
        !state.xtrace_local
            && state.func_exit_trap.is_none()
            && inline_call::inlined_funcs_allow_osr(&layout.inlined_funcs, state)
            && funcnest_allows_call(state, usize::from(layout.slots.max_inline_depth.max(1)))
    };
    settings_allow_native(state)
        && !(state.functions.has_warn_nested() && warns_nested())
        && (layout.inlined_funcs.is_empty() || calls_may_run())
        && state_allows_layout(state, &layout.slots, 0)
}

/// Loads the position of a `repeat` or `for x in ...` loop.
fn load_iterator(
    layout: &LoopLayout,
    iter_state: Option<&IterState>,
    state: &ShellState,
    frame: &mut NativeFrame,
) -> bool {
    let Some(iter_slot) = layout.iter_slot else {
        return true;
    };
    let (position, len) = match (iter_state, layout.iter_len_slot) {
        (Some(IterState::Repeat { remaining }), None) => (i64::try_from(*remaining), None),
        (Some(IterState::ForIn { items, idx }), Some(len_slot)) => {
            let needs_ascii = layout.slots.footprint.has_bytes_len
                && state.hot_opt(osh_state::HotOptions::MULTIBYTE);
            if needs_ascii && items.iter().any(|e| !e.as_bytes().is_ascii()) {
                return false;
            }
            (i64::try_from(*idx), Some((len_slot, items.len())))
        }
        _ => return false,
    };
    let Ok(position) = position else {
        return false;
    };
    frame.set(iter_slot, position);
    if let Some((slot, len)) = len {
        let Ok(len) = i64::try_from(len) else {
            return false;
        };
        frame.set(slot, len);
    }
    true
}

fn store_iterator(layout: &LoopLayout, iter_state: Option<&mut IterState>, frame: &NativeFrame) {
    let Some(slot) = layout.iter_slot else {
        return;
    };
    let position = frame.get(slot).max(0);
    match iter_state {
        Some(IterState::Repeat { remaining }) => *remaining = position as u64,
        Some(IterState::ForIn { idx, .. }) => *idx = position as usize,
        _ => {}
    }
}
