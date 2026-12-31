//! Zero-allocation runtime evaluation policy snapshot derived from [`ShellOptions`].

use crate::options::OptId;
use crate::policy::{ArrayBase, DialectCaps, DialectId, NoMatchPolicy, NulPolicy};
use crate::shell_options::{CondGlobMode, NounsetErrorKind, RematchMode, ShellOptions};

/// Single `Copy` snapshot of dialect capabilities and runtime evaluation options.
///
/// Consolidates scattered `dialect == DialectId::*` and `options.get(OptId::...)` checks
/// into one read-only value passed through evaluators and builtins.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "flat Copy snapshot of boolean runtime evaluation flags avoids per-check option decoding"
)]
pub struct EvalPolicy {
    pub dialect: DialectId,
    pub caps: DialectCaps,
    pub array_base: ArrayBase,
    pub ksh_zero_subscript: bool,
    pub sh_word_split: bool,
    pub glob_subst: bool,
    pub extended_glob: bool,
    pub null_glob: bool,
    pub nocase_glob: bool,
    pub nocase_match: bool,
    pub prompt_subst: bool,
    pub c_bases: bool,
    pub octal_zeroes: bool,
    pub rematch_mode: RematchMode,
    pub cond_glob_mode: CondGlobMode,
    pub nounset_error_kind: NounsetErrorKind,
    pub no_match: NoMatchPolicy,
    pub nul_policy: NulPolicy,
}

impl EvalPolicy {
    /// Captures the active evaluation policy snapshot from `opts`.
    #[inline]
    #[must_use]
    pub const fn from_options(opts: &ShellOptions) -> Self {
        let caps = opts.dialect.caps();
        let no_match = opts.glob_nomatch();
        Self {
            dialect: opts.dialect,
            caps,
            array_base: opts.array_base(),
            ksh_zero_subscript: opts.get(OptId::KshZeroSubscript),
            sh_word_split: opts.word_split_default(),
            glob_subst: opts.get(OptId::GlobSubst),
            extended_glob: opts.get(OptId::ExtendedGlob),
            null_glob: matches!(no_match, NoMatchPolicy::NullGlob),
            nocase_glob: opts.glob_nocase(),
            nocase_match: opts.bash_nocasematch(),
            prompt_subst: opts.prompt_subst(),
            c_bases: opts.get(OptId::CBases),
            octal_zeroes: opts.get(OptId::OctalZeroes),
            rematch_mode: opts.rematch_mode(),
            cond_glob_mode: opts.cond_glob_mode(),
            nounset_error_kind: opts.nounset_error_kind(),
            no_match,
            nul_policy: opts.nul_in_scalar(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eval_policy_defaults_and_option_flips() {
        let mut zsh = ShellOptions::for_dialect(DialectId::Zsh, false);
        let zp = zsh.eval_policy();
        assert_eq!(zp.dialect, DialectId::Zsh);
        assert_eq!(zp.array_base, ArrayBase::OneBased);
        assert!(!zp.sh_word_split);
        assert!(!zp.extended_glob);
        assert!(!zp.null_glob);
        assert_eq!(zp.rematch_mode, RematchMode::ZshMatch);
        assert_eq!(zp.cond_glob_mode, CondGlobMode::OptionControlled);
        assert_eq!(zp.nounset_error_kind, NounsetErrorKind::ZshParameterNotSet);
        assert_eq!(zp.no_match, NoMatchPolicy::Error);
        assert_eq!(zp.nul_policy, NulPolicy::Allow);

        zsh.set(OptId::KshArrays, true);
        zsh.set(OptId::ShWordSplit, true);
        zsh.set(OptId::ExtendedGlob, true);
        zsh.set(OptId::RematchPcre, true);
        let zp2 = zsh.eval_policy();
        assert_eq!(zp2.array_base, ArrayBase::ZeroBased);
        assert!(zp2.sh_word_split);
        assert!(zp2.extended_glob);

        let mut bash = ShellOptions::for_dialect(DialectId::Bash, false);
        let bp = bash.eval_policy();
        assert_eq!(bp.dialect, DialectId::Bash);
        assert_eq!(bp.array_base, ArrayBase::ZeroBased);
        assert!(bp.sh_word_split);
        assert_eq!(bp.rematch_mode, RematchMode::BashRematch);
        assert_eq!(bp.cond_glob_mode, CondGlobMode::AlwaysKshGlob);
        assert_eq!(bp.nounset_error_kind, NounsetErrorKind::UnboundVariable);
        assert_eq!(bp.no_match, NoMatchPolicy::KeepLiteral);
        assert_eq!(bp.nul_policy, NulPolicy::StripSilent);

        bash.set(OptId::ShoptNullglob, true);
        let bng = bash.eval_policy();
        assert_eq!(bng.no_match, NoMatchPolicy::NullGlob);
        assert!(bng.null_glob);

        bash.set(OptId::ShoptFailglob, true);
        let bfg = bash.eval_policy();
        assert_eq!(bfg.no_match, NoMatchPolicy::Error);
        assert!(!bfg.null_glob);

        let posix = ShellOptions::for_dialect(DialectId::Posix, false);
        let pp = posix.eval_policy();
        assert_eq!(pp.dialect, DialectId::Posix);
        assert_eq!(pp.array_base, ArrayBase::ZeroBased);
        assert!(pp.sh_word_split);
        assert_eq!(pp.nounset_error_kind, NounsetErrorKind::UnboundVariable);
    }
}
