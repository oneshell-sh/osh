use bitflags::bitflags;
use osh_core::DialectId;

macro_rules! define_hot_options {
    ($(($name:ident, $bit:expr, $canon:literal)),* $(,)?) => {
        bitflags! {
            /// 64-bit fast-path option bitmask mirrored on [`crate::ShellState`] for single-cycle
            /// reads across VM expansion, assignment, dispatch, arithmetic, and builtin hot paths.
            #[derive(Copy, Clone, Eq, PartialEq, Hash, Default, Debug)]
            pub struct HotOptions: u64 {
                $(const $name = 1u64 << $bit;)*
            }
        }

        impl HotOptions {
            /// Maps a canonical lowercase underscore-free Zsh option name to its [`HotOptions`] bit.
            #[must_use]
            pub fn from_canonical(canonical: &str) -> Option<Self> {
                match canonical {
                    $($canon => Some(Self::$name),)*
                    _ => None,
                }
            }
        }
    };
}

define_hot_options! {
    (GLOB, 0, "glob"),
    (EQUALS, 1, "equals"),
    (BAD_PATTERN, 2, "badpattern"),
    (MULTIBYTE, 3, "multibyte"),
    (FUNCTION_ARGZERO, 4, "functionargzero"),
    (CLOBBER, 5, "clobber"),
    (NOTIFY, 6, "notify"),
    (BG_NICE, 7, "bgnice"),
    (GLOBAL_RCS, 8, "globalrcs"),
    (RCS, 9, "rcs"),
    (EVAL_LINENO, 10, "evallineno"),
    (DEBUG_BEFORE_CMD, 11, "debugbeforecmd"),
    (MAGIC_EQUAL_SUBST, 12, "magicequalsubst"),
    (NUMERIC_GLOB_SORT, 13, "numericglobsort"),
    (SH_FILE_EXPANSION, 14, "shfileexpansion"),
    (BRACE_CCL, 15, "braceccl"),
    (HIST_SUBST_PATTERN, 16, "histsubstpattern"),
    (C_PRECEDENCES, 17, "cprecedences"),
    (FORCE_FLOAT, 18, "forcefloat"),
    (OCTAL_ZEROES, 19, "octalzeroes"),
    (C_BASES, 20, "cbases"),
    (POSIX_IDENTIFIERS, 21, "posixidentifiers"),
    (REMATCH_PCRE, 22, "rematchpcre"),
    (WARN_NESTED_VAR, 23, "warnnestedvar"),
    (WARN_CREATE_GLOBAL, 24, "warncreateglobal"),
    (RESTRICTED, 25, "restricted"),
    (POSIX_BUILTINS, 26, "posixbuiltins"),
    (PATH_DIRS, 27, "pathdirs"),
    (LOCAL_LOOPS, 28, "localloops"),
    (CSH_NULL_CMD, 29, "cshnullcmd"),
    (KSH_ZERO_SUBSCRIPT, 30, "kshzerosubscript"),
    (XTRACE, 31, "xtrace"),
    (VERBOSE, 32, "verbose"),
    (MONITOR, 33, "monitor"),
    (ERR_EXIT, 34, "errexit"),
    (ERR_RETURN, 35, "errreturn"),
    (PIPE_FAIL, 36, "pipefail"),
    (SHORT_LOOPS, 37, "shortloops"),
    (GLOB_ASSIGN, 38, "globassign"),
    (KSH_AUTOLOAD, 39, "kshautoload"),
    (POSIX_TRAPS, 40, "posixtraps"),
    (ALL_EXPORT, 41, "allexport"),
    (CSH_JUNKIE_QUOTES, 42, "cshjunkiequotes"),
    (NO_MATCH, 43, "nomatch"),
    (PROMPT_BANG, 44, "promptbang"),
    (PROMPT_PERCENT, 45, "promptpercent"),
    (GLOBAL_EXPORT, 46, "globalexport"),
    (TYPESET_TO_UNSET, 47, "typesettounset"),
    (TYPESET_SILENT, 48, "typesetsilent"),
    (CHASE_LINKS, 49, "chaselinks"),
    (CHASE_DOTS, 50, "chasedots"),
    (AUTO_PUSHD, 51, "autopushd"),
    (PUSHD_IGNORE_DUPS, 52, "pushdignoredups"),
    (PUSHD_TO_HOME, 53, "pushdtohome"),
    (PUSHD_MINUS, 54, "pushdminus"),
    (CDABLE_VARS, 55, "cdablevars"),
    (KSH_OPTION_PRINT, 56, "kshoptionprint"),
    (CASE_MATCH, 57, "casematch"),
    (BASH_REMATCH, 58, "bashrematch"),
    (CD_SILENT, 59, "cdsilent"),
    (CONTINUE_ON_ERROR, 60, "continueonerror"),
    (POSIX_CD, 61, "posixcd"),
    (POSIX_ARGZERO, 62, "posixargzero"),
    (CLOBBER_EMPTY, 63, "clobberempty"),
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
        if matches!(dialect, DialectId::Bash) {
            bits &= !(Self::FUNCTION_ARGZERO.bits() | Self::EQUALS.bits());
            bits |= Self::C_PRECEDENCES.bits()
                | Self::OCTAL_ZEROES.bits()
                | Self::BASH_REMATCH.bits()
                | Self::POSIX_TRAPS.bits();
        }
        if interactive {
            bits |= Self::MONITOR.bits();
        }
        Self::from_bits_retain(bits)
    }
}
