use bitflags::bitflags;
use osh_core::DialectId;

bitflags! {
    /// 64-bit fast-path option bitmask mirrored on [`crate::ShellState`] for single-cycle
    /// reads across VM expansion, assignment, dispatch, arithmetic, and builtin hot paths.
    ///
    /// Kept strictly synchronized with [`crate::ShellState::set_zsh_option`],
    /// `LOCAL_OPTIONS` frame restore, `emulate`, and sticky emulation transitions.
    #[derive(Copy, Clone, Eq, PartialEq, Hash, Default, Debug)]
    pub struct HotOptions: u64 {
        const GLOB               = 1 << 0;
        const EQUALS             = 1 << 1;
        const BAD_PATTERN        = 1 << 2;
        const MULTIBYTE          = 1 << 3;
        const FUNCTION_ARGZERO   = 1 << 4;
        const CLOBBER            = 1 << 5;
        const NOTIFY             = 1 << 6;
        const BG_NICE            = 1 << 7;
        const GLOBAL_RCS         = 1 << 8;
        const RCS                = 1 << 9;
        const EVAL_LINENO        = 1 << 10;
        const DEBUG_BEFORE_CMD   = 1 << 11;
        const MAGIC_EQUAL_SUBST  = 1 << 12;
        const NUMERIC_GLOB_SORT  = 1 << 13;
        const SH_FILE_EXPANSION  = 1 << 14;
        const BRACE_CCL          = 1 << 15;
        const HIST_SUBST_PATTERN = 1 << 16;
        const C_PRECEDENCES      = 1 << 17;
        const FORCE_FLOAT        = 1 << 18;
        const OCTAL_ZEROES       = 1 << 19;
        const C_BASES            = 1 << 20;
        const POSIX_IDENTIFIERS  = 1 << 21;
        const REMATCH_PCRE       = 1 << 22;
        const WARN_NESTED_VAR    = 1 << 23;
        const WARN_CREATE_GLOBAL = 1 << 24;
        const RESTRICTED         = 1 << 25;
        const POSIX_BUILTINS     = 1 << 26;
        const PATH_DIRS          = 1 << 27;
        const LOCAL_LOOPS        = 1 << 28;
        const CSH_NULL_CMD       = 1 << 29;
        const KSH_ZERO_SUBSCRIPT = 1 << 30;
        const XTRACE             = 1 << 31;
        const VERBOSE            = 1 << 32;
        const MONITOR            = 1 << 33;
        const ERR_EXIT           = 1 << 34;
        const ERR_RETURN         = 1 << 35;
        const PIPE_FAIL          = 1 << 36;
        const SHORT_LOOPS        = 1 << 37;
        const GLOB_ASSIGN        = 1 << 38;
        const KSH_AUTOLOAD       = 1 << 39;
        const POSIX_TRAPS        = 1 << 40;
        const ALL_EXPORT         = 1 << 41;
        const CSH_JUNKIE_QUOTES  = 1 << 42;
        const NO_MATCH           = 1 << 43;
        const PROMPT_BANG        = 1 << 44;
        const PROMPT_PERCENT     = 1 << 45;
        const GLOBAL_EXPORT      = 1 << 46;
        const TYPESET_TO_UNSET   = 1 << 47;
        const TYPESET_SILENT     = 1 << 48;
        const CHASE_LINKS        = 1 << 49;
        const CHASE_DOTS         = 1 << 50;
        const AUTO_PUSHD         = 1 << 51;
        const PUSHD_IGNORE_DUPS  = 1 << 52;
        const PUSHD_TO_HOME      = 1 << 53;
        const PUSHD_MINUS        = 1 << 54;
        const CDABLE_VARS        = 1 << 55;
        const KSH_OPTION_PRINT   = 1 << 56;
        const CASE_MATCH         = 1 << 57;
        const BASH_REMATCH       = 1 << 58;
        const CD_SILENT          = 1 << 59;
        const CONTINUE_ON_ERROR  = 1 << 60;
        const POSIX_CD           = 1 << 61;
        const POSIX_ARGZERO      = 1 << 62;
        const CLOBBER_EMPTY      = 1 << 63;
    }
}

impl HotOptions {
    /// Default hot option bitmask for `dialect` and `interactive` mode (zero allocations).
    #[inline]
    #[must_use]
    pub const fn for_dialect(dialect: DialectId, interactive: bool) -> Self {
        let mut bits = Self::GLOB.bits()
            | Self::EQUALS.bits()
            | Self::BAD_PATTERN.bits()
            | Self::MULTIBYTE.bits()
            | Self::FUNCTION_ARGZERO.bits()
            | Self::CLOBBER.bits()
            | Self::NOTIFY.bits()
            | Self::BG_NICE.bits()
            | Self::GLOBAL_RCS.bits()
            | Self::RCS.bits()
            | Self::EVAL_LINENO.bits()
            | Self::DEBUG_BEFORE_CMD.bits()
            | Self::PROMPT_PERCENT.bits()
            | Self::GLOBAL_EXPORT.bits()
            | Self::CASE_MATCH.bits();

        if matches!(dialect, DialectId::Zsh | DialectId::Fish) {
            bits |= Self::NO_MATCH.bits();
        }
        if matches!(dialect, DialectId::Zsh) {
            bits |= Self::SHORT_LOOPS.bits();
        }
        if matches!(dialect, DialectId::Posix) {
            bits |= Self::SH_FILE_EXPANSION.bits();
        }
        if interactive {
            bits |= Self::MONITOR.bits();
        }
        Self::from_bits_retain(bits)
    }

    /// Maps a canonical lowercase underscore-free Zsh option name to its [`HotOptions`] bit.
    #[must_use]
    pub fn from_canonical(canonical: &str) -> Option<Self> {
        Some(match canonical {
            "glob" => Self::GLOB,
            "equals" => Self::EQUALS,
            "badpattern" => Self::BAD_PATTERN,
            "multibyte" => Self::MULTIBYTE,
            "functionargzero" => Self::FUNCTION_ARGZERO,
            "clobber" => Self::CLOBBER,
            "notify" => Self::NOTIFY,
            "bgnice" => Self::BG_NICE,
            "globalrcs" => Self::GLOBAL_RCS,
            "rcs" => Self::RCS,
            "evallineno" => Self::EVAL_LINENO,
            "debugbeforecmd" => Self::DEBUG_BEFORE_CMD,
            "magicequalsubst" => Self::MAGIC_EQUAL_SUBST,
            "numericglobsort" => Self::NUMERIC_GLOB_SORT,
            "shfileexpansion" => Self::SH_FILE_EXPANSION,
            "braceccl" => Self::BRACE_CCL,
            "histsubstpattern" => Self::HIST_SUBST_PATTERN,
            "cprecedences" => Self::C_PRECEDENCES,
            "forcefloat" => Self::FORCE_FLOAT,
            "octalzeroes" => Self::OCTAL_ZEROES,
            "cbases" => Self::C_BASES,
            "posixidentifiers" => Self::POSIX_IDENTIFIERS,
            "rematchpcre" => Self::REMATCH_PCRE,
            "warnnestedvar" => Self::WARN_NESTED_VAR,
            "warncreateglobal" => Self::WARN_CREATE_GLOBAL,
            "restricted" => Self::RESTRICTED,
            "posixbuiltins" => Self::POSIX_BUILTINS,
            "pathdirs" => Self::PATH_DIRS,
            "localloops" => Self::LOCAL_LOOPS,
            "cshnullcmd" => Self::CSH_NULL_CMD,
            "kshzerosubscript" => Self::KSH_ZERO_SUBSCRIPT,
            "xtrace" => Self::XTRACE,
            "verbose" => Self::VERBOSE,
            "monitor" => Self::MONITOR,
            "errexit" => Self::ERR_EXIT,
            "errreturn" => Self::ERR_RETURN,
            "pipefail" => Self::PIPE_FAIL,
            "shortloops" => Self::SHORT_LOOPS,
            "globassign" => Self::GLOB_ASSIGN,
            "kshautoload" => Self::KSH_AUTOLOAD,
            "posixtraps" => Self::POSIX_TRAPS,
            "allexport" => Self::ALL_EXPORT,
            "cshjunkiequotes" => Self::CSH_JUNKIE_QUOTES,
            "nomatch" => Self::NO_MATCH,
            "promptbang" => Self::PROMPT_BANG,
            "promptpercent" => Self::PROMPT_PERCENT,
            "globalexport" => Self::GLOBAL_EXPORT,
            "typesettounset" => Self::TYPESET_TO_UNSET,
            "typesetsilent" => Self::TYPESET_SILENT,
            "chaselinks" => Self::CHASE_LINKS,
            "chasedots" => Self::CHASE_DOTS,
            "autopushd" => Self::AUTO_PUSHD,
            "pushdignoredups" => Self::PUSHD_IGNORE_DUPS,
            "pushdtohome" => Self::PUSHD_TO_HOME,
            "pushdminus" => Self::PUSHD_MINUS,
            "cdablevars" => Self::CDABLE_VARS,
            "kshoptionprint" => Self::KSH_OPTION_PRINT,
            "casematch" => Self::CASE_MATCH,
            "bashrematch" => Self::BASH_REMATCH,
            "cdsilent" => Self::CD_SILENT,
            "continueonerror" => Self::CONTINUE_ON_ERROR,
            "posixcd" => Self::POSIX_CD,
            "posixargzero" => Self::POSIX_ARGZERO,
            "clobberempty" => Self::CLOBBER_EMPTY,
            _ => return None,
        })
    }
}
