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
mod simple_cmd;
mod state_bridge;
mod visit;

pub(crate) use func_jit::{CompiledJitFunc, try_fast_func_dispatch};
pub(crate) use state_bridge::NativeFrame;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use osh_core::ExitStatus;
use osh_jit_forge::{JitExitCode, JitOptTier};
use osh_mir::MirFuncId;
use osh_state::{ScopeKind, ShellState};
use osh_sys::OsWorld;

use crate::bytecode::BytecodeChunk;
use crate::error::VmError;
use crate::osr::analyze::analyze_loop;
use crate::osr::feedback::{
    BailoutFeedback, MAX_FRUITLESS_BEFORE_BLACKLIST, MAX_FRUITLESS_BEFORE_RETRY,
};
use crate::osr::lower::{LoopLayout, build_loop_mir};
use crate::osr::native::{CodeSettings, NativeCode};
use crate::osr::state_bridge::{funcnest_allows_call, settings_allow_native, state_allows_layout};
use crate::traits::{BuiltinDispatcher, EvalHost};
use crate::vm::exec::poll_signal_traps;
use crate::vm::{ActiveLoop, CallFrame, ExecCtx, IterState, ShellVm};

/// Number of loop backedges before attempting lazy Tier-2 Forge OSR compilation.
pub const OSR_THRESHOLD: u32 = 32;

/// Sentinel loop ID used to key Whole-Function JIT entries inside `ShellVm::osr_cache`.
pub(crate) const FUNC_CACHE_LOOP_ID: u32 = u32::MAX;

/// Cached OSR or Whole-Function JIT compilation status in `ShellVm::osr_cache`.
#[derive(Clone, Debug)]
pub(crate) enum OsrCacheEntry {
    Ineligible,
    Compiled(Arc<CompiledOsrLoop>),
    CompiledFunc(Arc<CompiledJitFunc>),
}

/// Native code of a loop, entered at its back edge.
#[derive(Debug)]
pub(crate) struct CompiledOsrLoop {
    code: NativeCode,
    layout: LoopLayout,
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
        if osr_ineligible || !self.jit_enabled {
            frames.last_mut().expect("active frame").pc = target_pc as usize;
            return Ok(());
        }
        let key = (chunk.func_id.unwrap_or(chunk.chunk_id), loop_id);
        let count = self.loop_hotness.entry(key).or_insert(0);
        *count = count.saturating_add(1);
        let hot_count = *count;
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
        if !self.jit_enabled {
            return Ok(OsrBackedgeOutcome::NotRun);
        }

        let settings = CodeSettings::of(state);
        let key = (chunk.chunk_id, loop_id);
        let cached = match self.osr_cache.get(&key) {
            Some(OsrCacheEntry::Ineligible | OsrCacheEntry::CompiledFunc(_)) => {
                lp.osr_ineligible = true;
                return Ok(OsrBackedgeOutcome::NotRun);
            }
            Some(OsrCacheEntry::Compiled(cached))
                if cached.code.settings == settings
                    && inline_call::inlined_funcs_ids_match(
                        &cached.layout.inlined_funcs,
                        state,
                    ) =>
            {
                Some(Arc::clone(cached))
            }
            Some(OsrCacheEntry::Compiled(_)) | None => None,
        };
        let compiled = match cached {
            Some(compiled) => compiled,
            None => {
                let Some(compiled) = self.compile_osr_loop(
                    chunk,
                    loop_id,
                    state,
                    settings,
                    BailoutFeedback::default(),
                    1,
                ) else {
                    self.osr_cache.insert(key, OsrCacheEntry::Ineligible);
                    lp.osr_ineligible = true;
                    return Ok(OsrBackedgeOutcome::NotRun);
                };
                let compiled = Arc::new(compiled);
                let cached = OsrCacheEntry::Compiled(Arc::clone(&compiled));
                self.osr_cache.insert(key, cached);
                compiled
            }
        };
        let layout = &compiled.layout;
        let slots = &layout.slots;

        if !loop_may_run(state, layout) {
            return Ok(OsrBackedgeOutcome::NotRun);
        }
        let Some(mut frame) = compiled.code.load(slots, &[], lp.last_body_status, state) else {
            return Ok(OsrBackedgeOutcome::NotRun);
        };
        if !load_iterator(layout, iter_state.as_deref(), state, &mut frame) {
            return Ok(OsrBackedgeOutcome::NotRun);
        }
        let entry_slots = frame.local_slots.clone();
        let items = match iter_state.as_deref() {
            Some(IterState::ForIn { items, .. }) if layout.iter_len_slot.is_some() => {
                Some(items.as_slice())
            }
            _ => None,
        };
        let outcome = compiled.code.run(slots, &mut frame, items, state, world);

        let body_ran = frame.body_ran(slots);
        if body_ran {
            compiled.fruitless_entries.store(0, Ordering::Relaxed);
            frame.store(slots, state)?;
            store_iterator(layout, iter_state, &frame);
            let status = frame.status(slots);
            lp.last_body_status = status;
            lp.ran_body = true;
            state.last_status = status;
        } else if outcome.exit == JitExitCode::Completed {
            frame.store_condition_effects(&entry_slots, slots, state)?;
        }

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
                        self.osr_cache.insert(key, recompiled);
                    }
                } else if (compiled.feedback.deopted_once
                    && fruitless >= MAX_FRUITLESS_BEFORE_RETRY)
                    || fruitless >= MAX_FRUITLESS_BEFORE_BLACKLIST
                {
                    self.osr_cache.insert(key, OsrCacheEntry::Ineligible);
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
        deopt_id: u32,
    ) -> Option<OsrCacheEntry> {
        if compiled.feedback.deopted_once {
            return None;
        }
        let mut next_feedback = compiled.feedback.clone();
        let has_inlining = !compiled.layout.inlined_funcs.is_empty();
        // `lower.rs` only strip-mines infallible loops, so counted loops cannot emit overflow deopts.
        let changed = next_feedback.record_bailout(exit, deopt_id, has_inlining, false, None);
        if !changed {
            return None;
        }
        next_feedback.mark_recompiled();
        let next_count = compiled.compile_count.saturating_add(1);
        self.compile_osr_loop(chunk, loop_id, state, settings, next_feedback, next_count)
            .map(|recompiled| OsrCacheEntry::Compiled(Arc::new(recompiled)))
    }

    fn compile_osr_loop(
        &mut self,
        chunk: &BytecodeChunk,
        loop_id: u32,
        state: &ShellState,
        settings: CodeSettings,
        feedback: BailoutFeedback,
        compile_count: u32,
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
        )?;
        let feedback_tried = AtomicBool::new(feedback.deopted_once);
        Some(CompiledOsrLoop {
            code,
            layout,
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

#[cfg(test)]
mod feedback_tests {
    use std::sync::Arc;

    use osh_core::{DialectId, SmallBytes, SourceId, Span};
    use osh_hir::{
        ArithAssignOp, ArithBinOp, ArithExpr, HirUnit, LoopStmt, SimpleCmd, Stmt, WordExpr,
        WordPart,
    };
    use osh_state::{FunctionEntry, ShellState};
    use smallvec::smallvec;

    use super::*;
    use crate::bytecode::compile_hir;
    use crate::osr::func_lower::DEOPT_FALLBACK_ID;

    fn sp() -> Span {
        Span::new(SourceId(0), 0, 1)
    }

    #[test]
    fn non_actionable_loop_bailout_blacklists_without_recompile() {
        let mut state = ShellState::new(DialectId::Zsh, false);
        let i_sym = Arc::make_mut(&mut state.interner).intern(b"i");
        let mut u = HirUnit::new(DialectId::Zsh);
        let iv = u.alloc_arith(ArithExpr::Var(i_sym), sp());
        let lim = u.alloc_arith(ArithExpr::Int(100), sp());
        let cond = u.alloc_arith(
            ArithExpr::Binary {
                op: ArithBinOp::Lt,
                lhs: iv,
                rhs: lim,
            },
            sp(),
        );
        let one = u.alloc_arith(ArithExpr::Int(1), sp());
        let inc = u.alloc_arith(
            ArithExpr::Assign {
                op: ArithAssignOp::AddAssign,
                target: i_sym,
                index: None,
                value: one,
            },
            sp(),
        );
        let body = u.alloc_stmt(
            Stmt::ArithCmd {
                expr: inc,
                redirs: smallvec![],
            },
            sp(),
        );
        let cond_stmt = u.alloc_stmt(
            Stmt::ArithCmd {
                expr: cond,
                redirs: smallvec![],
            },
            sp(),
        );
        let lp = u.alloc_stmt(
            Stmt::Loop(LoopStmt::While {
                cond: cond_stmt,
                body,
                redirs: smallvec![],
            }),
            sp(),
        );
        u.set_root(lp);
        let chunk = compile_hir(Arc::new(u)).expect("compile loop");
        let mut vm = ShellVm::new_lazy_jit(true);
        let settings = CodeSettings::of(&state);
        let compiled = vm
            .compile_osr_loop(&chunk, 0, &state, settings, BailoutFeedback::default(), 1)
            .expect("loop compiles");
        assert_eq!(compiled.compile_count, 1);

        // At 2 fruitless deopts, non-actionable feedback returns `None` without recompiling or
        // blacklisting immediately so transient mismatches < MAX_FRUITLESS_BEFORE_BLACKLIST recover.
        let next = vm.handle_loop_bailout(
            &chunk,
            0,
            &state,
            settings,
            &compiled,
            JitExitCode::DeoptRuntimeError,
            0,
        );
        assert!(next.is_none());
        assert_eq!(compiled.compile_count, 1);
        assert!(!compiled.feedback.deopted_once);

        // Verify the blacklist threshold is MAX_FRUITLESS_BEFORE_BLACKLIST (16).
        let should_blacklist = |fruitless: u32| {
            (compiled.feedback.deopted_once && fruitless >= MAX_FRUITLESS_BEFORE_RETRY)
                || fruitless >= MAX_FRUITLESS_BEFORE_BLACKLIST
        };
        assert!(!should_blacklist(MAX_FRUITLESS_BEFORE_RETRY));
        assert!(!should_blacklist(MAX_FRUITLESS_BEFORE_BLACKLIST - 1));
        assert!(should_blacklist(MAX_FRUITLESS_BEFORE_BLACKLIST));
    }

    #[test]
    fn func_bailout_recompiles_once_with_no_inlining_then_blacklists() {
        let mut state = ShellState::new(DialectId::Zsh, false);
        let helper_sym = Arc::make_mut(&mut state.interner).intern(b"helper");
        let outer_sym = Arc::make_mut(&mut state.interner).intern(b"outer");
        let x_sym = Arc::make_mut(&mut state.interner).intern(b"x");

        // helper() { (( x += 1 )); }
        let mut hu = HirUnit::new(DialectId::Zsh);
        let one = hu.alloc_arith(ArithExpr::Int(1), sp());
        let h_inc = hu.alloc_arith(
            ArithExpr::Assign {
                op: ArithAssignOp::AddAssign,
                target: x_sym,
                index: None,
                value: one,
            },
            sp(),
        );
        let h_root = hu.alloc_stmt(
            Stmt::ArithCmd {
                expr: h_inc,
                redirs: smallvec![],
            },
            sp(),
        );
        hu.set_root(h_root);
        let h_entry = FunctionEntry::new_loaded(
            1,
            helper_sym,
            DialectId::Zsh,
            Arc::new(hu),
            h_root,
            None,
            sp(),
            None,
        );
        Arc::make_mut(&mut state.functions).insert_entry(helper_sym, Arc::new(h_entry));

        // outer() { if (( x < 0 )); then helper; else (( x += 2 )); fi; }
        let mut ou = HirUnit::new(DialectId::Zsh);
        let xv = ou.alloc_arith(ArithExpr::Var(x_sym), sp());
        let zero = ou.alloc_arith(ArithExpr::Int(0), sp());
        let cond_e = ou.alloc_arith(
            ArithExpr::Binary {
                op: ArithBinOp::Lt,
                lhs: xv,
                rhs: zero,
            },
            sp(),
        );
        let cond_s = ou.alloc_stmt(
            Stmt::ArithCmd {
                expr: cond_e,
                redirs: smallvec![],
            },
            sp(),
        );
        let helper_w = ou.alloc_word(
            WordExpr {
                parts: smallvec![WordPart::Literal {
                    bytes: SmallBytes::from_slice(b"helper"),
                    quoted: false,
                }],
                concat_override: None,
            },
            sp(),
        );
        let call_s = ou.alloc_stmt(
            Stmt::Simple(SimpleCmd {
                assigns: vec![],
                args: smallvec![helper_w],
                redirs: smallvec![],
            }),
            sp(),
        );
        let two = ou.alloc_arith(ArithExpr::Int(2), sp());
        let else_inc = ou.alloc_arith(
            ArithExpr::Assign {
                op: ArithAssignOp::AddAssign,
                target: x_sym,
                index: None,
                value: two,
            },
            sp(),
        );
        let else_s = ou.alloc_stmt(
            Stmt::ArithCmd {
                expr: else_inc,
                redirs: smallvec![],
            },
            sp(),
        );
        let o_root = ou.alloc_stmt(
            Stmt::If {
                branches: smallvec![(cond_s, call_s)],
                else_body: Some(else_s),
                redirs: smallvec![],
            },
            sp(),
        );
        ou.set_root(o_root);
        let o_entry = FunctionEntry::new_loaded(
            2,
            outer_sym,
            DialectId::Zsh,
            Arc::new(ou),
            o_root,
            None,
            sp(),
            None,
        );

        let mut vm = ShellVm::new_lazy_jit(true);
        let settings = CodeSettings::of(&state);
        let compiled = vm
            .compile_jit_function(&o_entry, &state, settings, BailoutFeedback::default(), 1)
            .expect("outer compiles");
        assert_eq!(compiled.compile_count, 1);
        assert!(!compiled.layout.inlined_funcs.is_empty());

        // First retry drops inlining while keeping the else branch native.
        let retry = vm.handle_func_bailout(
            &o_entry,
            &state,
            settings,
            &compiled,
            JitExitCode::DeoptScopeEpochChanged,
            DEOPT_FALLBACK_ID,
        );
        let Some(OsrCacheEntry::CompiledFunc(recompiled)) = retry else {
            panic!("expected feedback-guided recompile, got {retry:?}");
        };
        assert_eq!(recompiled.compile_count, 2);
        assert!(recompiled.feedback.no_inlining);
        assert!(recompiled.feedback.deopted_once);
        assert!(recompiled.layout.inlined_funcs.is_empty());

        // Second retry is strictly blocked (`None`), and caller blacklists once fruitless >= 2.
        let final_retry = vm.handle_func_bailout(
            &o_entry,
            &state,
            settings,
            &recompiled,
            JitExitCode::DeoptScopeEpochChanged,
            DEOPT_FALLBACK_ID,
        );
        assert!(final_retry.is_none());
        assert!(recompiled.feedback.deopted_once);
    }
}
