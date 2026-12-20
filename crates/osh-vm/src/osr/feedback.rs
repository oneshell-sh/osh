//! Structured bailout feedback for single-retry Tier-2 JIT specialization.

use osh_core::Symbol;
use osh_jit_forge::JitExitCode;
use smallvec::SmallVec;

/// Maximum number of variables excluded from integer speculation per compiled entry.
pub(crate) const MAX_AVOID_INT_SYMS: usize = 4;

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
    /// Suppress counted-loop strip-mining (`detect_counted_loop`).
    pub(crate) no_counted_stripmine: bool,
    /// Set once the single feedback-guided recompile has been attempted.
    pub(crate) deopted_once: bool,
    /// Variables excluded from integer speculation (deduplicated, capped at [`MAX_AVOID_INT_SYMS`]).
    pub(crate) avoid_int_syms: SmallVec<[Symbol; MAX_AVOID_INT_SYMS]>,
}

impl BailoutFeedback {
    /// Returns `true` when `sym` is excluded from integer speculation.
    #[inline]
    pub(crate) fn is_avoid_int(&self, sym: Symbol) -> bool {
        self.avoid_int_syms.contains(&sym)
    }

    /// Returns `true` when at least one speculative optimization is suppressed.
    #[inline]
    #[cfg(test)]
    pub(crate) fn has_actionable_feedback(&self) -> bool {
        self.no_inlining || self.no_counted_stripmine || !self.avoid_int_syms.is_empty()
    }

    /// Adds `sym` to `avoid_int_syms` if not already present and below [`MAX_AVOID_INT_SYMS`].
    /// Returns `true` if `avoid_int_syms` changed.
    pub(crate) fn add_avoid_int_sym(&mut self, sym: Symbol) -> bool {
        if self.avoid_int_syms.len() >= MAX_AVOID_INT_SYMS || self.avoid_int_syms.contains(&sym) {
            return false;
        }
        self.avoid_int_syms.push(sym);
        true
    }

    /// Records a fruitless bailout and updates suppression flags for the failing speculation.
    ///
    /// Returns `true` when `!self.deopted_once` and a new suppression was recorded, meaning a
    /// single feedback-guided recompile is worthwhile. Returns `false` when the entry has already
    /// recompiled once or when no actionable speculation can be dropped.
    pub(crate) fn record_bailout(
        &mut self,
        exit: JitExitCode,
        _deopt_id: u32,
        has_inlining: bool,
        has_stripmine: bool,
        offending_sym: Option<Symbol>,
    ) -> bool {
        if self.deopted_once {
            return false;
        }
        let mut changed = false;
        match exit {
            JitExitCode::DeoptScopeEpochChanged => {
                if has_inlining && !self.no_inlining {
                    self.no_inlining = true;
                    changed = true;
                }
            }
            JitExitCode::DeoptIntOverflow => {
                if has_stripmine && !self.no_counted_stripmine {
                    self.no_counted_stripmine = true;
                    changed = true;
                }
                if let Some(sym) = offending_sym {
                    changed |= self.add_avoid_int_sym(sym);
                }
            }
            JitExitCode::DeoptTypeMismatch => {
                if let Some(sym) = offending_sym {
                    changed |= self.add_avoid_int_sym(sym);
                }
            }
            JitExitCode::Completed
            | JitExitCode::DeoptSignalPending
            | JitExitCode::DeoptRuntimeError => {}
        }
        changed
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
        assert!(!fb.record_bailout(JitExitCode::DeoptScopeEpochChanged, 0, false, false, None));
        assert!(!fb.has_actionable_feedback());

        assert!(fb.record_bailout(JitExitCode::DeoptScopeEpochChanged, 1, true, false, None));
        assert!(fb.no_inlining);
        assert!(!fb.no_counted_stripmine);
        assert!(fb.avoid_int_syms.is_empty());

        // Recording the same flag again is a no-op.
        assert!(!fb.record_bailout(JitExitCode::DeoptScopeEpochChanged, 1, true, false, None));
    }

    #[test]
    fn int_overflow_drops_stripmine_and_records_offending_sym() {
        let mut fb = BailoutFeedback::default();
        assert!(fb.record_bailout(
            JitExitCode::DeoptIntOverflow,
            0,
            false,
            true,
            Some(Symbol(7))
        ));
        assert!(fb.no_counted_stripmine);
        assert!(!fb.no_inlining);
        assert!(fb.is_avoid_int(Symbol(7)));
    }

    #[test]
    fn avoid_int_syms_dedups_and_caps_at_four() {
        let mut fb = BailoutFeedback::default();
        assert!(fb.add_avoid_int_sym(Symbol(1)));
        assert!(!fb.add_avoid_int_sym(Symbol(1)));
        assert!(fb.add_avoid_int_sym(Symbol(2)));
        assert!(fb.add_avoid_int_sym(Symbol(3)));
        assert!(fb.add_avoid_int_sym(Symbol(4)));
        assert!(!fb.add_avoid_int_sym(Symbol(5)));
        assert_eq!(fb.avoid_int_syms.len(), MAX_AVOID_INT_SYMS);
        assert!(!fb.is_avoid_int(Symbol(5)));
    }

    #[test]
    fn deopted_once_blocks_second_retry() {
        let mut fb = BailoutFeedback::default();
        assert!(fb.record_bailout(JitExitCode::DeoptScopeEpochChanged, 1, true, false, None));
        fb.mark_recompiled();
        assert!(fb.deopted_once);

        // Even a brand new failure reason cannot trigger a second recompile.
        assert!(!fb.record_bailout(
            JitExitCode::DeoptIntOverflow,
            0,
            true,
            true,
            Some(Symbol(9))
        ));
        assert!(!fb.no_counted_stripmine);
        assert!(!fb.is_avoid_int(Symbol(9)));
    }

    #[test]
    fn type_mismatch_records_symbol_when_known() {
        let mut fb = BailoutFeedback::default();
        assert!(!fb.record_bailout(JitExitCode::DeoptTypeMismatch, 0, true, false, None));
        assert!(fb.record_bailout(
            JitExitCode::DeoptTypeMismatch,
            0,
            true,
            false,
            Some(Symbol(42))
        ));
        assert!(fb.is_avoid_int(Symbol(42)));
        assert!(!fb.no_inlining);
    }

    #[test]
    fn runtime_error_and_signal_are_not_actionable() {
        let mut fb = BailoutFeedback::default();
        assert!(!fb.record_bailout(JitExitCode::DeoptRuntimeError, 0, true, true, None));
        assert!(!fb.record_bailout(JitExitCode::DeoptSignalPending, 0, true, true, None));
        assert!(!fb.has_actionable_feedback());
    }
}
