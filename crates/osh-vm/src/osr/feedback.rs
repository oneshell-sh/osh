//! Structured bailout feedback for single-retry Tier-2 JIT specialization.

use osh_jit_forge::JitExitCode;

/// Consecutive fruitless speculative deopts before triggering feedback-guided recompilation
/// (or blacklisting when the recompiled entry also fails).
pub(crate) const MAX_FRUITLESS_BEFORE_RETRY: u32 = 2;

/// Consecutive fruitless speculative deopts before blacklisting an entry whose feedback retry
/// was non-actionable or could not compile.
pub(crate) const MAX_FRUITLESS_BEFORE_BLACKLIST: u32 = 16;

/// Records speculative assumptions that repeatedly failed on a compiled loop or function so a
/// single feedback-guided recompile can drop only the failing speculation before blacklisting.
#[derive(Clone, Default, Eq, PartialEq, Debug)]
pub(crate) struct BailoutFeedback {
    /// Suppress speculative function-call inlining (`try_analyze_inline_call`).
    pub(crate) no_inlining: bool,
    /// Set once the single feedback-guided recompile has been attempted.
    pub(crate) deopted_once: bool,
}

impl BailoutFeedback {
    /// Returns `true` when at least one speculative optimization is suppressed.
    #[inline]
    #[cfg(test)]
    pub(crate) fn has_actionable_feedback(&self) -> bool {
        self.no_inlining
    }

    /// Records a fruitless bailout and updates suppression flags for the failing speculation.
    ///
    /// Returns `true` when `!self.deopted_once` and a new suppression was recorded, meaning a
    /// single feedback-guided recompile is worthwhile. Returns `false` when the entry has already
    /// recompiled once or when no actionable speculation can be dropped.
    pub(crate) fn record_bailout(&mut self, exit: JitExitCode, has_inlining: bool) -> bool {
        if self.deopted_once {
            return false;
        }
        if exit == JitExitCode::DeoptScopeEpochChanged && has_inlining && !self.no_inlining {
            self.no_inlining = true;
            return true;
        }
        false
    }

    /// Marks that the single allowed feedback-guided recompile has been performed.
    #[inline]
    pub(crate) fn mark_recompiled(&mut self) {
        self.deopted_once = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_epoch_bailout_sets_no_inlining_only_when_inlined() {
        let mut fb = BailoutFeedback::default();
        assert!(!fb.record_bailout(JitExitCode::DeoptScopeEpochChanged, false));
        assert!(!fb.has_actionable_feedback());

        assert!(fb.record_bailout(JitExitCode::DeoptScopeEpochChanged, true));
        assert!(fb.no_inlining);

        // Recording the same flag again is a no-op.
        assert!(!fb.record_bailout(JitExitCode::DeoptScopeEpochChanged, true));
    }

    #[test]
    fn deopted_once_blocks_second_retry() {
        let mut fb = BailoutFeedback::default();
        assert!(fb.record_bailout(JitExitCode::DeoptScopeEpochChanged, true));
        fb.mark_recompiled();
        assert!(fb.deopted_once);

        assert!(!fb.record_bailout(JitExitCode::DeoptScopeEpochChanged, true));
        assert!(!fb.record_bailout(JitExitCode::DeoptIntOverflow, true));
    }

    #[test]
    fn non_epoch_bailouts_are_not_actionable() {
        let mut fb = BailoutFeedback::default();
        assert!(!fb.record_bailout(JitExitCode::DeoptIntOverflow, true));
        assert!(!fb.record_bailout(JitExitCode::DeoptTypeMismatch, true));
        assert!(!fb.record_bailout(JitExitCode::DeoptRuntimeError, true));
        assert!(!fb.record_bailout(JitExitCode::DeoptSignalPending, true));
        assert!(!fb.has_actionable_feedback());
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
    use osh_jit_forge::JitExitCode;
    use osh_state::{FunctionEntry, ShellState};
    use smallvec::smallvec;

    use super::{BailoutFeedback, MAX_FRUITLESS_BEFORE_BLACKLIST, MAX_FRUITLESS_BEFORE_RETRY};
    use crate::bytecode::compile_hir;
    use crate::osr::func_lower::DEOPT_FALLBACK_ID;
    use crate::osr::native::CodeSettings;
    use crate::osr::runtime::{self, WeakJitSlot};
    use crate::vm::ShellVm;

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
        let slot_weak = WeakJitSlot::Osr(Arc::downgrade(&chunk.loop_slots[0].osr));
        let compiled = vm
            .compile_osr_loop(
                &chunk,
                0,
                &state,
                settings,
                BailoutFeedback::default(),
                1,
                slot_weak,
            )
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
        let slot_weak = WeakJitSlot::Func(Arc::downgrade(&o_entry.jit_slot));
        let compiled = vm
            .compile_jit_function(
                &o_entry,
                &state,
                settings,
                BailoutFeedback::default(),
                1,
                slot_weak,
            )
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
        let Some(runtime::FuncJitSlot::Compiled(recompiled)) = retry else {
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
