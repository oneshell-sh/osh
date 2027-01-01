//! Zero-allocation runtime evaluation policy snapshot derived from [`ShellOptions`].

use crate::options::OptId;
use crate::policy::{
    ArrayBase, DialectCaps, DialectId, EchoMode, NoMatchPolicy, NulPolicy, ShellProfile,
    SpecialBuiltinMode,
};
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
    pub profile: ShellProfile,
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
    pub posix_mode: bool,
    pub posix_builtins: bool,
    pub restricted: bool,
    pub special_builtin: SpecialBuiltinMode,
    pub echo_mode: EchoMode,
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
            profile: opts.profile,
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
            posix_mode: opts.posix_mode(),
            posix_builtins: opts.posix_builtins(),
            restricted: opts.get(OptId::Restricted),
            special_builtin: opts.special_builtin_mode(),
            echo_mode: opts.echo_mode(),
            rematch_mode: opts.rematch_mode(),
            cond_glob_mode: opts.cond_glob_mode(),
            nounset_error_kind: opts.nounset_error_kind(),
            no_match,
            nul_policy: opts.nul_in_scalar(),
        }
    }

    /// Deterministically packs every semantic field into a 64-bit invalidation key
    /// for Tier-2 JIT guards and policy/bytecode caches.
    #[inline]
    #[must_use]
    pub const fn policy_key(self) -> u64 {
        let mut k: u64 = 0;
        let d = match self.dialect {
            DialectId::Posix => 0u64,
            DialectId::Bash => 1u64,
            DialectId::Zsh => 2u64,
        };
        let p = match self.profile {
            ShellProfile::PosixSh => 0u64,
            ShellProfile::Dash => 1u64,
            ShellProfile::Bash => 2u64,
            ShellProfile::Rbash => 3u64,
            ShellProfile::Zsh => 4u64,
            ShellProfile::Ksh => 5u64,
        };
        let sb = match self.special_builtin {
            SpecialBuiltinMode::PosixStrict => 0u64,
            SpecialBuiltinMode::BashDefault => 1u64,
            SpecialBuiltinMode::ZshDefault => 2u64,
        };
        let em = match self.echo_mode {
            EchoMode::PosixLiteral => 0u64,
            EchoMode::DashEscapes => 1u64,
            EchoMode::BashLiteral => 2u64,
            EchoMode::BashXpgEcho => 3u64,
            EchoMode::ZshEscapes => 4u64,
            EchoMode::ZshBsdEcho => 5u64,
        };
        let nm = match self.no_match {
            NoMatchPolicy::Error => 0u64,
            NoMatchPolicy::KeepLiteral => 1u64,
            NoMatchPolicy::NullGlob => 2u64,
        };
        let np = match self.nul_policy {
            NulPolicy::Allow => 0u64,
            NulPolicy::StripSilent => 1u64,
        };
        let nk = match self.nounset_error_kind {
            NounsetErrorKind::ZshParameterNotSet => 0u64,
            NounsetErrorKind::UnboundVariable => 1u64,
        };
        let cg = match self.cond_glob_mode {
            CondGlobMode::OptionControlled => 0u64,
            CondGlobMode::AlwaysKshGlob => 1u64,
        };
        let rm = match self.rematch_mode {
            RematchMode::ZshMatch => 0u64,
            RematchMode::BashRematch => 1u64,
        };
        let ab = match self.array_base {
            ArrayBase::ZeroBased => 0u64,
            ArrayBase::OneBased => 1u64,
        };
        k |= d; // bits 0..2
        k |= p << 2; // bits 2..5
        k |= sb << 5; // bits 5..7
        k |= em << 7; // bits 7..10
        k |= nm << 10; // bits 10..12
        k |= np << 12; // bit 12
        k |= nk << 13; // bit 13
        k |= cg << 14; // bit 14
        k |= rm << 15; // bit 15
        k |= ab << 16; // bit 16
        if self.ksh_zero_subscript {
            k |= 1u64 << 17;
        }
        if self.sh_word_split {
            k |= 1u64 << 18;
        }
        if self.glob_subst {
            k |= 1u64 << 19;
        }
        if self.extended_glob {
            k |= 1u64 << 20;
        }
        if self.null_glob {
            k |= 1u64 << 21;
        }
        if self.nocase_glob {
            k |= 1u64 << 22;
        }
        if self.nocase_match {
            k |= 1u64 << 23;
        }
        if self.prompt_subst {
            k |= 1u64 << 24;
        }
        if self.c_bases {
            k |= 1u64 << 25;
        }
        if self.octal_zeroes {
            k |= 1u64 << 26;
        }
        if self.posix_mode {
            k |= 1u64 << 27;
        }
        if self.posix_builtins {
            k |= 1u64 << 28;
        }
        if self.restricted {
            k |= 1u64 << 29;
        }
        k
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

    #[test]
    fn policy_key_distinguishes_profiles_and_runtime_flips() {
        let dash = ShellOptions::for_profile(ShellProfile::Dash, false);
        let posix = ShellOptions::for_profile(ShellProfile::PosixSh, false);
        assert_ne!(
            dash.eval_policy().policy_key(),
            posix.eval_policy().policy_key()
        );
        assert_eq!(dash.eval_policy().echo_mode, EchoMode::DashEscapes);
        assert_eq!(posix.eval_policy().echo_mode, EchoMode::PosixLiteral);

        let mut bash = ShellOptions::for_profile(ShellProfile::Bash, false);
        let k_def = bash.eval_policy().policy_key();
        bash.set(OptId::BashPosix, true);
        let k_posix = bash.eval_policy().policy_key();
        assert_ne!(k_def, k_posix);
        assert_eq!(
            bash.eval_policy().special_builtin,
            SpecialBuiltinMode::PosixStrict
        );

        bash.set(OptId::ShoptXpgEcho, true);
        assert_ne!(k_posix, bash.eval_policy().policy_key());

        let mut zsh = ShellOptions::for_profile(ShellProfile::Zsh, false);
        let kz_def = zsh.eval_policy().policy_key();
        zsh.set(OptId::KshArrays, true);
        assert_ne!(kz_def, zsh.eval_policy().policy_key());
        zsh.set(OptId::PosixBuiltins, true);
        assert_eq!(
            zsh.eval_policy().special_builtin,
            SpecialBuiltinMode::PosixStrict
        );
        assert_ne!(kz_def, zsh.eval_policy().policy_key());
    }
}
