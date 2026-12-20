//! Structured bailout feedback for single-retry Tier-2 JIT specialization.

use crate::abi::JitExitCode;

/// Consecutive fruitless speculative deopts before triggering feedback-guided recompilation
/// (or blacklisting when the recompiled entry also fails).
pub const MAX_FRUITLESS_BEFORE_RETRY: u32 = 2;

/// Consecutive fruitless speculative deopts before blacklisting an entry whose feedback retry
/// was non-actionable or could not compile.
pub const MAX_FRUITLESS_BEFORE_BLACKLIST: u32 = 16;

/// Records speculative assumptions that repeatedly failed on a compiled loop or function so a
/// single feedback-guided recompile can drop only the failing speculation before blacklisting.
#[derive(Clone, Default, Eq, PartialEq, Debug)]
pub struct BailoutFeedback {
    /// Suppress speculative function-call inlining (`try_analyze_inline_call`).
    pub no_inlining: bool,
    /// Set once the single feedback-guided recompile has been attempted.
    pub deopted_once: bool,
}

impl BailoutFeedback {
    /// Returns `true` when at least one speculative optimization is suppressed.
    #[inline]
    #[must_use]
    pub const fn has_actionable_feedback(&self) -> bool {
        self.no_inlining
    }

    /// Records a fruitless bailout and updates suppression flags for the failing speculation.
    ///
    /// Returns `true` when `!self.deopted_once` and a new suppression was recorded, meaning a
    /// single feedback-guided recompile is worthwhile. Returns `false` when the entry has already
    /// recompiled once or when no actionable speculation can be dropped.
    pub fn record_bailout(&mut self, exit: JitExitCode, has_inlining: bool) -> bool {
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
    pub const fn mark_recompiled(&mut self) {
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
