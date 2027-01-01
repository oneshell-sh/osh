//! Unified fixed-width runtime and syntax shell options ([`ShellOptions`]) replacing
//! fragmented policy/syntax/hot/extra option stores with a single `Copy` value.

use crate::options::{EmulationMode, OptId, OptionBits};
use crate::policy::{
    AliasMode, ArrayBase, ConcatMode, DialectId, EchoMode, NoMatchPolicy, NulPolicy, ShellProfile,
    SpecialBuiltinMode, SyntaxOptions,
};

/// How `set -u` / `nounset` reports an unset parameter reference.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum NounsetErrorKind {
    /// Zsh: `name: parameter not set`.
    ZshParameterNotSet,
    /// POSIX/Bash: `name: unbound variable`.
    UnboundVariable,
}

/// How `[[ lhs == rhs ]]` / `[[ lhs != rhs ]]` enables `ksh_glob` / `extglob` syntax.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum CondGlobMode {
    /// Follow the active `KSH_GLOB` / `extglob` option.
    OptionControlled,
    /// Always parse extended glob operators inside `[[ == ]]` (Bash behavior).
    AlwaysKshGlob,
}

/// Which variable set receives capture groups from `[[ lhs =~ re ]]`.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum RematchMode {
    /// Zsh `MATCH`, `match`, `MBEGIN`, `MEND`, `mbegin`, `mend`.
    ZshMatch,
    /// `BASH_REMATCH` (Bash default, or Zsh with `BASH_REMATCH` enabled).
    BashRematch,
}

/// How `EXIT` traps behave upon entering a subshell, pipeline stage, or command substitution.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum SubshellExitTrapPolicy {
    /// Clear the `EXIT` trap on subshell entry (Zsh / POSIX).
    Clear,
    /// Keep the trap visible to `trap` without firing it on exit unless modified (Bash).
    InheritDeferred,
}

/// Session-describing bits preserved across dialect switches (`switch_dialect`).
const SESSION_BITS: OptionBits = OptionBits::of(&[
    OptId::Restricted,
    OptId::Privileged,
    OptId::Login,
    OptId::Shinstdin,
    OptId::SingleCommand,
]);

/// Zsh options enabled by default in `EmulationMode::Zsh` (matching `OPTION_SPECS`).
const ZSH_DEFAULT_ON: OptionBits = OptionBits::of(&[
    OptId::Aliases,
    OptId::AlwaysLastPrompt,
    OptId::AppendHistory,
    OptId::AutoList,
    OptId::AutoMenu,
    OptId::AutoParamKeys,
    OptId::AutoParamSlash,
    OptId::AutoRemoveSlash,
    OptId::BadPattern,
    OptId::BangHist,
    OptId::BareGlobQual,
    OptId::Beep,
    OptId::BgNice,
    OptId::CaseGlob,
    OptId::CaseMatch,
    OptId::CheckJobs,
    OptId::CheckRunningJobs,
    OptId::Clobber,
    OptId::DebugBeforeCmd,
    OptId::Equals,
    OptId::EvalLineno,
    OptId::Exec,
    OptId::FlowControl,
    OptId::FunctionArgzero,
    OptId::Glob,
    OptId::GlobalExport,
    OptId::GlobalRcs,
    OptId::HashCmds,
    OptId::HashListAll,
    OptId::HistBeep,
    OptId::HistSaveByCopy,
    OptId::Hup,
    OptId::ListAmbiguous,
    OptId::ListBeep,
    OptId::ListTypes,
    OptId::Multibyte,
    OptId::MultiFuncDef,
    OptId::Multios,
    OptId::NoMatch,
    OptId::Notify,
    OptId::PromptCr,
    OptId::PromptPercent,
    OptId::PromptSp,
    OptId::Rcs,
    OptId::ShortLoops,
    OptId::Unset,
]);

/// Default Bash `shopt` flags that start enabled in GNU Bash 5.x.
const BASH_SHOPT_DEFAULT_ON: OptionBits = OptionBits::of(&[
    OptId::ShoptCheckwinsize,
    OptId::ShoptCmdhist,
    OptId::ShoptCompleteFullquote,
    OptId::ShoptExtquote,
    OptId::ShoptForceFignore,
    OptId::ShoptGlobasciiranges,
    OptId::ShoptGlobskipdots,
    OptId::ShoptHostcomplete,
    OptId::ShoptPatsubReplacement,
    OptId::ShoptProgcomp,
    OptId::ShoptPromptvars,
    OptId::ShoptSourcepath,
]);

/// Single source of truth for all Zsh, POSIX, and Bash shell options (`Copy`, zero heap).
///
/// Replaces the legacy fragmented stores (`SemanticsPolicy`, `SyntaxOptions`, `HotOptions`,
/// `explicit_hot_opts`, `extra_options`, loose `prompt_subst`/`no_exec`, and `scopes.allexport`).
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct ShellOptions {
    pub bits: OptionBits,
    pub explicit: OptionBits,
    pub dialect: DialectId,
    pub profile: ShellProfile,
    pub emulation: EmulationMode,
}

impl ShellOptions {
    /// Default options for `profile` and `interactive` mode (zero allocations).
    #[must_use]
    pub const fn for_profile(profile: ShellProfile, interactive: bool) -> Self {
        let mut opts = Self::for_dialect(profile.base_dialect(), interactive);
        opts.profile = profile;
        if profile.is_restricted() {
            opts.bits.insert(OptId::Restricted);
        }
        opts
    }

    /// Default options for `dialect` and `interactive` mode (zero allocations).
    #[must_use]
    pub const fn for_dialect(dialect: DialectId, interactive: bool) -> Self {
        let mut bits = ZSH_DEFAULT_ON;
        bits.set(OptId::Interactive, interactive);
        bits.set(OptId::Zle, interactive);
        bits.set(OptId::Monitor, interactive);
        bits.set(OptId::HashDirs, interactive);

        match dialect {
            DialectId::Zsh => {
                bits.insert(OptId::ProcessSubst);
                bits.insert(OptId::LastPipe);
            }
            DialectId::Posix => {
                bits.remove(OptId::NoMatch);
                bits.remove(OptId::ShortLoops);
                bits.remove(OptId::Multios);
                bits.remove(OptId::LastPipe);
                bits.insert(OptId::ShFileExpansion);
                bits.insert(OptId::ShWordSplit);
                bits.insert(OptId::GlobSubst);
                bits.insert(OptId::KshArrays);
                bits.insert(OptId::ShNullCmd);
                bits.insert(OptId::InteractiveComments);
                bits.insert(OptId::IgnoreBraces);
                bits.insert(OptId::ShGlob);
                bits.insert(OptId::PosixAliases);
                bits.insert(OptId::PosixStrings);
                bits.insert(OptId::PosixIdentifiers);
                bits.insert(OptId::StripNulInScalar);
            }
            DialectId::Bash => {
                bits = bits.union(BASH_SHOPT_DEFAULT_ON);
                bits.remove(OptId::FunctionArgzero);
                bits.remove(OptId::Equals);
                bits.remove(OptId::NoMatch);
                bits.remove(OptId::ShortLoops);
                bits.remove(OptId::Multios);
                bits.remove(OptId::LastPipe);
                bits.remove(OptId::Notify);
                bits.set(OptId::Aliases, interactive);
                bits.insert(OptId::CPrecedences);
                bits.insert(OptId::OctalZeroes);
                bits.insert(OptId::BashRematch);
                bits.insert(OptId::PosixTraps);
                bits.insert(OptId::BashHashAll);
                bits.insert(OptId::ShWordSplit);
                bits.insert(OptId::GlobSubst);
                bits.insert(OptId::KshArrays);
                bits.insert(OptId::SparseArrays);
                bits.insert(OptId::ShNullCmd);
                bits.insert(OptId::InteractiveComments);
                bits.insert(OptId::ProcessSubst);
                bits.insert(OptId::PosixIdentifiers);
                bits.insert(OptId::StripNulInScalar);
            }
        }

        Self {
            bits,
            explicit: OptionBits::empty(),
            dialect,
            profile: ShellProfile::for_dialect(dialect),
            emulation: EmulationMode::for_dialect(dialect),
        }
    }

    /// Default Zsh 5.9+ non-interactive options.
    #[must_use]
    pub const fn zsh() -> Self {
        Self::for_dialect(DialectId::Zsh, false)
    }

    /// Default POSIX `sh` non-interactive options.
    #[must_use]
    pub const fn posix() -> Self {
        Self::for_dialect(DialectId::Posix, false)
    }

    /// Default Bash non-interactive options.
    #[must_use]
    pub const fn bash() -> Self {
        Self::for_dialect(DialectId::Bash, false)
    }

    /// Reads the current value of `id` in a single word load and mask test.
    #[inline(always)]
    #[must_use]
    pub const fn get(&self, id: OptId) -> bool {
        self.bits.get(id)
    }

    /// Returns `true` when any bit in `mask` is enabled.
    #[inline(always)]
    #[must_use]
    pub const fn any_mask(&self, mask: OptionBits) -> bool {
        self.bits.intersects(mask)
    }

    /// Sets or clears `id` without marking it as explicitly overridden by a user command.
    #[inline(always)]
    pub const fn set(&mut self, id: OptId, on: bool) {
        self.bits.set(id, on);
    }

    /// Sets or clears `id` and records that a user command explicitly set it.
    #[inline(always)]
    pub const fn set_explicit(&mut self, id: OptId, on: bool) {
        self.bits.set(id, on);
        self.explicit.insert(id);
    }

    /// Returns the explicit value given to `id`, or `None` if untouched since defaults/reset.
    #[inline(always)]
    #[must_use]
    pub const fn get_explicit(&self, id: OptId) -> Option<bool> {
        if self.explicit.get(id) {
            Some(self.bits.get(id))
        } else {
            None
        }
    }

    /// Switches to default options for `target`, preserving `noexec` and session flags.
    pub fn switch_dialect(&mut self, target: DialectId, interactive: bool) {
        let kept_session = self.bits.intersection(SESSION_BITS);
        let kept_exec = self.explicit.get(OptId::Exec);
        let prev_exec = self.bits.get(OptId::Exec);
        let mut next = Self::for_dialect(target, interactive);
        next.bits = next.bits.difference(SESSION_BITS).union(kept_session);
        next.explicit = kept_session.intersection(self.bits);
        if kept_exec {
            next.bits.set(OptId::Exec, prev_exec);
            next.explicit.insert(OptId::Exec);
        }
        *self = next;
    }

    /// Projects the 19 parse-time syntax switches consumed by `osh-parse` and `osh-pattern`.
    #[inline]
    #[must_use]
    pub const fn syntax_view(&self, interactive: bool) -> SyntaxOptions {
        SyntaxOptions {
            dialect: self.dialect,
            alias_mode: self.alias_mode(),
            extended_glob: self.get(OptId::ExtendedGlob),
            ksh_glob: self.get(OptId::KshGlob),
            rc_quotes: self.get(OptId::RcQuotes),
            short_loops: self.get(OptId::ShortLoops),
            // Zsh always parses `#` comments in non-interactive scripts regardless of the option.
            interactive_comments: self.get(OptId::InteractiveComments)
                || (matches!(self.dialect, DialectId::Zsh) && !interactive),
            ignore_braces: self.get(OptId::IgnoreBraces),
            process_subst: self.get(OptId::ProcessSubst),
            sh_glob: self.get(OptId::ShGlob),
            posix_aliases: self.get(OptId::PosixAliases),
            posix_strings: self.get(OptId::PosixStrings),
            alias_func_def: self.get(OptId::AliasFuncDef),
            ignore_close_braces: self.get(OptId::IgnoreCloseBraces),
            csh_junkie_loops: self.get(OptId::CshJunkieLoops),
            csh_junkie_quotes: self.get(OptId::CshJunkieQuotes),
            short_repeat: self.get(OptId::ShortRepeat),
            ksh_typeset: self.get(OptId::KshTypeset),
            posix_identifiers: self.get(OptId::PosixIdentifiers),
        }
    }

    /// Lex-time alias expansion mode derived from `OptId::Aliases` and `dialect`.
    #[inline]
    #[must_use]
    pub const fn alias_mode(&self) -> AliasMode {
        if !self.get(OptId::Aliases) {
            AliasMode::Disabled
        } else if matches!(self.dialect, DialectId::Zsh) {
            AliasMode::GlobalAndSuffix
        } else {
            AliasMode::CommandPosition
        }
    }

    /// First index of indexed arrays and string subscripts (`KSH_ARRAYS`, POSIX, Bash).
    #[inline]
    #[must_use]
    pub const fn array_base(&self) -> ArrayBase {
        if self.get(OptId::KshArrays) {
            ArrayBase::ZeroBased
        } else {
            ArrayBase::OneBased
        }
    }

    /// Whether indexed arrays preserve sparse indices (`Bash` default).
    #[inline]
    #[must_use]
    pub const fn sparse_arrays(&self) -> bool {
        self.get(OptId::SparseArrays)
    }

    /// Whether assigning an array strips `INTEGER`/`FLOAT` attributes (Zsh arrays hold strings).
    #[inline]
    #[must_use]
    pub const fn strips_num_attr_on_array_assign(&self) -> bool {
        matches!(self.dialect, DialectId::Zsh)
    }

    /// Whether scalar assignment to an associative array writes key `"0"` (Bash behavior).
    #[inline]
    #[must_use]
    pub const fn scalar_writes_assoc_zero(&self) -> bool {
        !matches!(self.dialect, DialectId::Zsh)
    }

    #[inline]
    #[must_use]
    pub const fn word_split_default(&self) -> bool {
        self.get(OptId::ShWordSplit)
    }

    #[inline]
    #[must_use]
    pub const fn glob_on_expansion(&self) -> bool {
        self.get(OptId::GlobSubst)
    }

    #[inline]
    #[must_use]
    pub const fn concat_mode(&self) -> ConcatMode {
        if self.get(OptId::RcExpandParam) {
            ConcatMode::Cartesian
        } else {
            ConcatMode::Splice
        }
    }

    /// Derived filename-glob no-match policy (single source of truth; eliminates drift).
    ///
    /// In Bash, `failglob` overrides `nullglob`; in Zsh/POSIX, `nullglob` overrides `nomatch`.
    #[inline]
    #[must_use]
    pub const fn glob_nomatch(&self) -> NoMatchPolicy {
        if matches!(self.dialect, DialectId::Bash) {
            if self.get(OptId::ShoptFailglob) {
                NoMatchPolicy::Error
            } else if self.get(OptId::ShoptNullglob) {
                NoMatchPolicy::NullGlob
            } else {
                NoMatchPolicy::KeepLiteral
            }
        } else if self.get(OptId::NullGlob) {
            NoMatchPolicy::NullGlob
        } else if self.get(OptId::NoMatch) {
            NoMatchPolicy::Error
        } else {
            NoMatchPolicy::KeepLiteral
        }
    }

    #[inline]
    #[must_use]
    pub const fn glob_dot(&self) -> bool {
        self.get(OptId::GlobDots)
    }

    #[inline]
    #[must_use]
    pub const fn glob_star(&self) -> bool {
        self.get(OptId::GlobStar)
    }

    #[inline]
    #[must_use]
    pub const fn glob_nocase(&self) -> bool {
        !self.get(OptId::CaseGlob)
    }

    #[inline]
    #[must_use]
    pub const fn multios(&self) -> bool {
        self.get(OptId::Multios)
    }

    #[inline]
    #[must_use]
    pub const fn nounset(&self) -> bool {
        !self.get(OptId::Unset)
    }

    #[inline]
    #[must_use]
    pub const fn lastpipe(&self) -> bool {
        self.get(OptId::LastPipe)
    }

    #[inline]
    #[must_use]
    pub const fn local_options(&self) -> bool {
        self.get(OptId::LocalOptions)
    }

    #[inline]
    #[must_use]
    pub const fn local_traps(&self) -> bool {
        self.get(OptId::LocalTraps)
    }

    #[inline]
    #[must_use]
    pub const fn nul_in_scalar(&self) -> NulPolicy {
        if self.get(OptId::StripNulInScalar) {
            NulPolicy::StripSilent
        } else {
            NulPolicy::Allow
        }
    }

    #[inline]
    #[must_use]
    pub const fn sh_nullcmd(&self) -> bool {
        self.get(OptId::ShNullCmd)
    }

    #[inline]
    #[must_use]
    pub const fn prompt_subst(&self) -> bool {
        self.get(OptId::PromptSubst)
    }

    #[inline]
    #[must_use]
    pub const fn no_exec(&self) -> bool {
        !self.get(OptId::Exec)
    }

    #[inline]
    #[must_use]
    pub const fn allexport(&self) -> bool {
        self.get(OptId::AllExport)
    }

    /// Returns `true` for POSIX `sh` or Bash running under `set -o posix`.
    #[inline]
    #[must_use]
    pub const fn posix_mode(&self) -> bool {
        matches!(self.dialect, DialectId::Posix)
            || (matches!(self.dialect, DialectId::Bash) && self.get(OptId::BashPosix))
    }

    /// Whether `posix` special-builtin semantics apply (`POSIX_BUILTINS` or `posix_mode`).
    #[inline]
    #[must_use]
    pub const fn posix_builtins(&self) -> bool {
        self.get(OptId::PosixBuiltins) || self.posix_mode()
    }

    /// Effective special-builtin precedence/persistence/abort mode.
    #[inline]
    #[must_use]
    pub const fn special_builtin_mode(&self) -> SpecialBuiltinMode {
        if self.posix_mode() {
            SpecialBuiltinMode::PosixStrict
        } else if matches!(self.dialect, DialectId::Zsh) {
            if self.get(OptId::PosixBuiltins) {
                SpecialBuiltinMode::PosixStrict
            } else {
                SpecialBuiltinMode::ZshDefault
            }
        } else {
            SpecialBuiltinMode::BashDefault
        }
    }

    /// Default escape-interpretation mode for `echo`.
    #[inline]
    #[must_use]
    pub const fn echo_mode(&self) -> EchoMode {
        match self.profile {
            ShellProfile::Dash => EchoMode::DashEscapes,
            ShellProfile::PosixSh => EchoMode::PosixLiteral,
            ShellProfile::Bash | ShellProfile::Rbash => {
                if self.get(OptId::ShoptXpgEcho) {
                    EchoMode::BashXpgEcho
                } else {
                    EchoMode::BashLiteral
                }
            }
            ShellProfile::Zsh | ShellProfile::Ksh => {
                if self.get(OptId::BsdEcho) {
                    EchoMode::ZshBsdEcho
                } else {
                    EchoMode::ZshEscapes
                }
            }
        }
    }

    /// Whether `[[ -t fd ]]` rejects non-integer fd arguments (Bash).
    #[inline]
    #[must_use]
    pub const fn cond_validates_fd_int(&self) -> bool {
        matches!(self.dialect, DialectId::Bash)
    }

    /// Whether `[[ -R name ]]` tests for namerefs (Bash).
    #[inline]
    #[must_use]
    pub const fn cond_supports_nameref_test(&self) -> bool {
        matches!(self.dialect, DialectId::Bash)
    }

    #[inline]
    #[must_use]
    pub const fn cond_glob_mode(&self) -> CondGlobMode {
        if matches!(self.dialect, DialectId::Bash) {
            CondGlobMode::AlwaysKshGlob
        } else {
            CondGlobMode::OptionControlled
        }
    }

    #[inline]
    #[must_use]
    pub const fn rematch_mode(&self) -> RematchMode {
        if self.get(OptId::BashRematch) {
            RematchMode::BashRematch
        } else {
            RematchMode::ZshMatch
        }
    }

    #[inline]
    #[must_use]
    pub const fn rematch_uses_pcre(&self) -> bool {
        self.get(OptId::RematchPcre)
    }

    #[inline]
    #[must_use]
    pub const fn cond_arith_error_is_fatal(&self) -> bool {
        matches!(self.dialect, DialectId::Zsh)
    }

    #[inline]
    #[must_use]
    pub const fn cond_regex_error_is_bad_pattern(&self) -> bool {
        matches!(self.dialect, DialectId::Bash)
    }

    #[inline]
    #[must_use]
    pub const fn bash_regex_word_quotes(&self) -> bool {
        matches!(self.dialect, DialectId::Bash)
    }

    #[inline]
    #[must_use]
    pub const fn bash_cond_pattern_escapes(&self) -> bool {
        matches!(self.dialect, DialectId::Bash)
    }

    #[inline]
    #[must_use]
    pub const fn subshell_exit_trap_policy(&self) -> SubshellExitTrapPolicy {
        if matches!(self.dialect, DialectId::Bash) {
            SubshellExitTrapPolicy::InheritDeferred
        } else {
            SubshellExitTrapPolicy::Clear
        }
    }

    #[inline]
    #[must_use]
    pub const fn nounset_error_kind(&self) -> NounsetErrorKind {
        if matches!(self.dialect, DialectId::Zsh) {
            NounsetErrorKind::ZshParameterNotSet
        } else {
            NounsetErrorKind::UnboundVariable
        }
    }

    #[inline]
    #[must_use]
    pub const fn supports_tied_vars(&self) -> bool {
        matches!(self.dialect, DialectId::Zsh)
    }

    #[inline]
    #[must_use]
    pub const fn strict_unfunc(&self) -> bool {
        matches!(self.dialect, DialectId::Zsh)
    }

    #[inline]
    #[must_use]
    pub const fn bash_nocasematch(&self) -> bool {
        self.get(OptId::ShoptNocasematch)
    }

    #[inline]
    #[must_use]
    pub const fn bash_xpg_echo(&self) -> bool {
        self.get(OptId::ShoptXpgEcho)
    }

    #[inline]
    #[must_use]
    pub const fn bash_inherit_errexit(&self) -> bool {
        self.get(OptId::ShoptInheritErrexit)
    }

    /// Captures a zero-allocation [`crate::EvalPolicy`] snapshot for evaluators and builtins.
    #[inline]
    #[must_use]
    pub const fn eval_policy(&self) -> crate::EvalPolicy {
        crate::EvalPolicy::from_options(self)
    }
}

impl Default for ShellOptions {
    #[inline]
    fn default() -> Self {
        Self::zsh()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_options_presets_match_dialect_contracts() {
        let zsh = ShellOptions::for_dialect(DialectId::Zsh, false);
        assert_eq!(zsh.array_base(), ArrayBase::OneBased);
        assert!(!zsh.sparse_arrays());
        assert!(!zsh.word_split_default());
        assert!(!zsh.glob_on_expansion());
        assert_eq!(zsh.concat_mode(), ConcatMode::Splice);
        assert_eq!(zsh.glob_nomatch(), NoMatchPolicy::Error);
        assert!(zsh.multios());
        assert!(zsh.lastpipe());
        assert_eq!(zsh.nul_in_scalar(), NulPolicy::Allow);
        assert!(!zsh.sh_nullcmd());
        assert!(zsh.strips_num_attr_on_array_assign());
        assert!(!zsh.scalar_writes_assoc_zero());
        assert_eq!(
            zsh.subshell_exit_trap_policy(),
            SubshellExitTrapPolicy::Clear
        );
        assert_eq!(zsh.rematch_mode(), RematchMode::ZshMatch);
        assert!(zsh.syntax_view(false).interactive_comments);
        assert!(!zsh.syntax_view(true).interactive_comments);

        let posix = ShellOptions::for_dialect(DialectId::Posix, false);
        assert_eq!(posix.array_base(), ArrayBase::ZeroBased);
        assert!(!posix.sparse_arrays());
        assert!(posix.word_split_default());
        assert!(posix.glob_on_expansion());
        assert_eq!(posix.glob_nomatch(), NoMatchPolicy::KeepLiteral);
        assert!(!posix.multios());
        assert!(!posix.lastpipe());
        assert_eq!(posix.nul_in_scalar(), NulPolicy::StripSilent);
        assert!(posix.sh_nullcmd());
        assert!(posix.posix_mode());
        assert!(!posix.syntax_view(false).process_subst);

        let mut bash = ShellOptions::for_dialect(DialectId::Bash, false);
        assert_eq!(bash.array_base(), ArrayBase::ZeroBased);
        assert!(bash.sparse_arrays());
        assert_eq!(bash.glob_nomatch(), NoMatchPolicy::KeepLiteral);
        assert_eq!(bash.rematch_mode(), RematchMode::BashRematch);
        assert_eq!(
            bash.subshell_exit_trap_policy(),
            SubshellExitTrapPolicy::InheritDeferred
        );
        assert!(!bash.get(OptId::Notify));
        assert!(!bash.get(OptId::Aliases));
        assert!(ShellOptions::for_dialect(DialectId::Bash, true).get(OptId::Aliases));
        bash.set(OptId::ShoptNullglob, true);
        assert_eq!(bash.glob_nomatch(), NoMatchPolicy::NullGlob);
        bash.set(OptId::ShoptFailglob, true);
        assert_eq!(bash.glob_nomatch(), NoMatchPolicy::Error);
        bash.set(OptId::ShoptFailglob, false);
        assert_eq!(bash.glob_nomatch(), NoMatchPolicy::NullGlob);
    }

    #[test]
    fn switch_dialect_preserves_session_and_exec() {
        let mut opts = ShellOptions::for_dialect(DialectId::Zsh, false);
        opts.set_explicit(OptId::Restricted, true);
        opts.set_explicit(OptId::Login, true);
        opts.set_explicit(OptId::Exec, false);
        opts.set_explicit(OptId::ExtendedGlob, true);
        opts.switch_dialect(DialectId::Posix, false);
        assert_eq!(opts.dialect, DialectId::Posix);
        assert!(opts.get(OptId::Restricted));
        assert!(opts.get(OptId::Login));
        assert!(opts.no_exec());
        assert!(!opts.get(OptId::ExtendedGlob));
    }
}
