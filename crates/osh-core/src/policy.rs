/// Shell dialect selected for parsing and semantic evaluation.
#[derive(
    Copy,
    Clone,
    Eq,
    PartialEq,
    Hash,
    Debug,
    Default,
    rkyv::Archive,
    rkyv::Serialize,
    rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
pub enum DialectId {
    /// Primary target: Zsh 5.9+ semantics.
    #[default]
    Zsh,
    /// POSIX `sh` semantics (exercised via Zsh `emulate -L sh`).
    Posix,
    /// Bash semantics (additive frontend).
    Bash,
}

/// Concrete invocation profile distinguishing `sh`/`dash` and `bash`/`rbash`.
#[derive(
    Copy,
    Clone,
    Eq,
    PartialEq,
    Hash,
    Debug,
    Default,
    rkyv::Archive,
    rkyv::Serialize,
    rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
pub enum ShellProfile {
    #[default]
    Zsh,
    PosixSh,
    Dash,
    Bash,
    Rbash,
    Ksh,
}

impl ShellProfile {
    /// Returns the base [`DialectId`] family for this profile.
    #[inline]
    #[must_use]
    pub const fn base_dialect(self) -> DialectId {
        match self {
            Self::PosixSh | Self::Dash => DialectId::Posix,
            Self::Bash | Self::Rbash => DialectId::Bash,
            Self::Zsh | Self::Ksh => DialectId::Zsh,
        }
    }

    /// Returns the default profile corresponding to `dialect`.
    #[inline]
    #[must_use]
    pub const fn for_dialect(dialect: DialectId) -> Self {
        match dialect {
            DialectId::Posix => Self::PosixSh,
            DialectId::Bash => Self::Bash,
            DialectId::Zsh => Self::Zsh,
        }
    }

    /// Returns `true` when invoked as `dash`.
    #[inline]
    #[must_use]
    pub const fn is_dash(self) -> bool {
        matches!(self, Self::Dash)
    }

    /// Returns `true` when invoked as a restricted profile (`rbash`).
    #[inline]
    #[must_use]
    pub const fn is_restricted(self) -> bool {
        matches!(self, Self::Rbash)
    }
}

/// How POSIX special builtins behave for lookup precedence, prefix assignments, and error aborts.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum SpecialBuiltinMode {
    PosixStrict,
    BashDefault,
    ZshDefault,
}

/// Default escape-interpretation mode for the `echo` builtin.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum EchoMode {
    PosixLiteral,
    DashEscapes,
    BashLiteral,
    BashXpgEcho,
    ZshEscapes,
    ZshBsdEcho,
}

/// Diagnostic formatting family shared by POSIX/Bash versus Zsh.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum DiagStyle {
    PosixBash,
    Zsh,
}

/// Exhaustive per-dialect capability and policy table.
///
/// This is the single source of truth mapping [`DialectId`] to concrete grammar,
/// runtime, and diagnostic policies so production code avoids negated dialect checks.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "exhaustive per-dialect capability matrix replaces negated dialect checks"
)]
pub struct DialectCaps {
    pub zsh_ext: bool,
    pub bash_ext: bool,
    pub strict_posix: bool,
    pub bash_loadables: bool,
    pub bash_shopt: bool,
    pub bash_ignoreeof: bool,
    pub bash_rematch: bool,
    pub bash_keyword_opt: bool,
    pub bash_declare_ext: bool,
    pub bash_arrays_nameref: bool,
    pub arrays: bool,
    pub cond_cmd: bool,
    pub diag_style: DiagStyle,
    pub array_base: ArrayBase,
    pub posix_bash_word_split: bool,
    pub posix_bash_printf: bool,
    pub posix_bash_compat: bool,
}

impl DialectId {
    /// Returns the compile-time capability and policy record for this dialect.
    #[must_use]
    pub const fn caps(self) -> DialectCaps {
        match self {
            Self::Posix => DialectCaps {
                zsh_ext: false,
                bash_ext: false,
                strict_posix: true,
                bash_loadables: false,
                bash_shopt: false,
                bash_ignoreeof: false,
                bash_rematch: false,
                bash_keyword_opt: false,
                bash_declare_ext: false,
                bash_arrays_nameref: false,
                arrays: false,
                cond_cmd: false,
                diag_style: DiagStyle::PosixBash,
                array_base: ArrayBase::ZeroBased,
                posix_bash_word_split: true,
                posix_bash_printf: true,
                posix_bash_compat: true,
            },
            Self::Bash => DialectCaps {
                zsh_ext: false,
                bash_ext: true,
                strict_posix: false,
                bash_loadables: true,
                bash_shopt: true,
                bash_ignoreeof: true,
                bash_rematch: true,
                bash_keyword_opt: true,
                bash_declare_ext: true,
                bash_arrays_nameref: true,
                arrays: true,
                cond_cmd: true,
                diag_style: DiagStyle::PosixBash,
                array_base: ArrayBase::ZeroBased,
                posix_bash_word_split: true,
                posix_bash_printf: true,
                posix_bash_compat: true,
            },
            Self::Zsh => DialectCaps {
                zsh_ext: true,
                bash_ext: false,
                strict_posix: false,
                bash_loadables: false,
                bash_shopt: false,
                bash_ignoreeof: false,
                bash_rematch: false,
                bash_keyword_opt: false,
                bash_declare_ext: false,
                bash_arrays_nameref: false,
                arrays: true,
                cond_cmd: true,
                diag_style: DiagStyle::Zsh,
                array_base: ArrayBase::OneBased,
                posix_bash_word_split: false,
                posix_bash_printf: false,
                posix_bash_compat: false,
            },
        }
    }

    /// Returns `true` only when `BASH_FUNC_*%%` exported-function import is permitted
    /// (Bash dialect with `set -o posix` disabled).
    #[must_use]
    pub const fn allows_bash_exported_funcs(self, posix_mode: bool) -> bool {
        self.caps().bash_ext && !posix_mode
    }
}

/// Lex-time alias expansion behavior.
#[derive(
    Copy, Clone, Eq, PartialEq, Hash, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
pub enum AliasMode {
    /// No lex-time alias expansion (non-interactive Bash by default).
    Disabled,
    /// Expand aliases only in command position (POSIX `sh`, interactive Bash).
    CommandPosition,
    /// Expand command, global (`alias -g`), and suffix (`alias -s`) aliases (Zsh).
    GlobalAndSuffix,
}

/// Parse-time grammar switches projected into `SyntaxView` between top-level commands.
#[derive(
    Copy, Clone, Eq, PartialEq, Hash, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
pub struct SyntaxOptions {
    pub dialect: DialectId,
    pub alias_mode: AliasMode,
    /// Zsh `EXTENDED_GLOB` (`#`, `^`, `~`).
    pub extended_glob: bool,
    /// Zsh `KSH_GLOB` / Bash `extglob`.
    pub ksh_glob: bool,
    /// Zsh `RC_QUOTES` (`''` inside `'...'`).
    pub rc_quotes: bool,
    /// Zsh `SHORT_LOOPS`.
    pub short_loops: bool,
    /// Whether `#` starts a comment in the current interactive/script context.
    pub interactive_comments: bool,
    /// Disable `{a,b}` brace expansion (POSIX `sh` / Zsh `IGNORE_BRACES`).
    pub ignore_braces: bool,
    /// Enable `<(...)`, `>(...)` (and Zsh `=(...)`) process substitution syntax.
    pub process_subst: bool,
    /// Zsh `SH_GLOB` (disable bare `(`, `|`, `)` and `<m-n>` globbing syntax).
    pub sh_glob: bool,
    /// Zsh `POSIX_ALIASES` (do not expand aliases matching reserved words).
    pub posix_aliases: bool,
    /// Zsh `POSIX_STRINGS` (strip embedded NULs in `$'...'` strings).
    pub posix_strings: bool,
    /// Zsh `ALIAS_FUNC_DEF` (allow alias expansion of function names in `name() { ... }`).
    pub alias_func_def: bool,
    /// Zsh `IGNORE_CLOSE_BRACES` (suppress unmatched `}` error in brace expansion).
    pub ignore_close_braces: bool,
    /// Zsh `CSH_JUNKIE_LOOPS` (allow `while cond; body; end` loop syntax).
    pub csh_junkie_loops: bool,
    /// Zsh `CSH_JUNKIE_QUOTES` (complain about unescaped newlines inside quotes).
    pub csh_junkie_quotes: bool,
    /// Zsh `SHORT_REPEAT` (allow `repeat N cmd` without braces).
    pub short_repeat: bool,
    /// Zsh `KSH_TYPESET` (disable glob/word-splitting quirks on `typeset` arguments).
    pub ksh_typeset: bool,
    /// Zsh `POSIX_IDENTIFIERS` (restrict variable names to ASCII `[A-Za-z_][A-Za-z0-9_]*`).
    pub posix_identifiers: bool,
}

impl SyntaxOptions {
    /// Returns the default parse-time syntax options for `dialect`.
    #[must_use]
    pub const fn for_dialect(dialect: DialectId, interactive: bool) -> Self {
        match dialect {
            DialectId::Zsh => Self {
                dialect,
                alias_mode: AliasMode::GlobalAndSuffix,
                extended_glob: false,
                ksh_glob: false,
                rc_quotes: false,
                short_loops: true,
                interactive_comments: !interactive,
                ignore_braces: false,
                process_subst: true,
                sh_glob: false,
                posix_aliases: false,
                posix_strings: false,
                alias_func_def: false,
                ignore_close_braces: false,
                csh_junkie_loops: false,
                csh_junkie_quotes: false,
                short_repeat: false,
                ksh_typeset: false,
                posix_identifiers: false,
            },
            DialectId::Posix => Self {
                dialect,
                alias_mode: AliasMode::CommandPosition,
                extended_glob: false,
                ksh_glob: false,
                rc_quotes: false,
                short_loops: false,
                interactive_comments: true,
                ignore_braces: true,
                process_subst: false,
                sh_glob: true,
                posix_aliases: true,
                posix_strings: true,
                alias_func_def: false,
                ignore_close_braces: false,
                csh_junkie_loops: false,
                csh_junkie_quotes: false,
                short_repeat: false,
                ksh_typeset: false,
                posix_identifiers: true,
            },
            DialectId::Bash => Self {
                dialect,
                alias_mode: if interactive {
                    AliasMode::CommandPosition
                } else {
                    AliasMode::Disabled
                },
                extended_glob: false,
                ksh_glob: false,
                rc_quotes: false,
                short_loops: false,
                interactive_comments: true,
                ignore_braces: false,
                process_subst: true,
                sh_glob: false,
                posix_aliases: false,
                posix_strings: false,
                alias_func_def: false,
                ignore_close_braces: false,
                csh_junkie_loops: false,
                csh_junkie_quotes: false,
                short_repeat: false,
                ksh_typeset: false,
                posix_identifiers: true,
            },
        }
    }
}

impl Default for SyntaxOptions {
    #[inline]
    fn default() -> Self {
        Self::for_dialect(DialectId::Zsh, false)
    }
}

/// First index of indexed arrays and string subscripts.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum ArrayBase {
    /// 0-based indexing (`KSH_ARRAYS`, POSIX, Bash).
    ZeroBased,
    /// 1-based indexing (Zsh default).
    OneBased,
}

/// How adjacent words combine with multi-element array expansions.
#[derive(
    Copy, Clone, Eq, PartialEq, Hash, Debug, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
#[rkyv(derive(Copy, Clone, Eq, PartialEq, Debug))]
pub enum ConcatMode {
    /// Splice adjacent parts onto the first/last elements (Zsh default, POSIX, Bash).
    Splice,
    /// Distribute across every element (Zsh `RC_EXPAND_PARAM` / `${^name}`).
    Cartesian,
}

/// Behavior when a filename glob matches zero paths.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum NoMatchPolicy {
    /// Keep the literal pattern word (`NO_NOMATCH`, POSIX, Bash default).
    KeepLiteral,
    /// Expand to zero words (`NULL_GLOB`).
    NullGlob,
    /// Raise an error (Zsh `NOMATCH` default).
    Error,
}

/// How embedded NUL bytes (`0u8`) are treated in scalar values.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum NulPolicy {
    /// Preserve embedded NUL bytes (Zsh binary scalars).
    Allow,
    /// Silently strip NUL bytes (POSIX, Bash).
    StripSilent,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn syntax_options_presets_reflect_dialect_and_interactivity() {
        let zsh_script = SyntaxOptions::for_dialect(DialectId::Zsh, false);
        assert_eq!(zsh_script.alias_mode, AliasMode::GlobalAndSuffix);
        assert!(zsh_script.short_loops);
        assert!(zsh_script.interactive_comments);
        assert!(!zsh_script.ignore_braces);
        assert!(zsh_script.process_subst);
        assert!(!zsh_script.sh_glob);
        assert!(!zsh_script.posix_aliases);
        assert!(!zsh_script.posix_strings);
        assert!(!zsh_script.alias_func_def);
        assert!(!zsh_script.ignore_close_braces);
        assert!(!zsh_script.csh_junkie_loops);
        assert!(!zsh_script.csh_junkie_quotes);
        assert!(!zsh_script.short_repeat);
        assert!(!zsh_script.ksh_typeset);

        let zsh_interactive = SyntaxOptions::for_dialect(DialectId::Zsh, true);
        assert!(!zsh_interactive.interactive_comments);

        let posix = SyntaxOptions::for_dialect(DialectId::Posix, false);
        assert_eq!(posix.alias_mode, AliasMode::CommandPosition);
        assert!(posix.ignore_braces);
        assert!(!posix.process_subst);
        assert!(posix.interactive_comments);
        assert!(posix.sh_glob);
        assert!(posix.posix_aliases);
        assert!(posix.posix_strings);
        assert!(!posix.alias_func_def);

        let bash_script = SyntaxOptions::for_dialect(DialectId::Bash, false);
        assert_eq!(bash_script.alias_mode, AliasMode::Disabled);
        assert!(bash_script.process_subst);

        let bash_interactive = SyntaxOptions::for_dialect(DialectId::Bash, true);
        assert_eq!(bash_interactive.alias_mode, AliasMode::CommandPosition);
    }
}
