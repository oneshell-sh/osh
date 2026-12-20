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
