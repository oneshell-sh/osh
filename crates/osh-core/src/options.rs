//! Fixed-width shell option bitset ([`OptionBits`]), typed option IDs ([`OptId`]),
//! and emulation modes ([`EmulationMode`]) shared across all dialects.

use crate::DialectId;

/// Number of `u64` words backing [`OptionBits`]:
/// - Words `0..=2` (`0..192`): all 185 canonical Zsh 5.9.2 options.
/// - Word `3` (`192..256`): Bash-only `shopt` state (never leaks into Zsh `$options` or `emulate`).
/// - Word `4` (`256..320`): Bash `set -o` standalone flags and shared runtime/syntax policy bits.
pub const OPTION_WORDS: usize = 5;

/// The shell that `emulate` makes Zsh act like.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Default)]
pub enum EmulationMode {
    #[default]
    Zsh,
    Sh,
    Ksh,
    Csh,
}

impl EmulationMode {
    /// The mode for the shell called `name`, which Zsh tells from the first letter, or from the
    /// second one if the first is the `r` of a restricted shell.
    #[must_use]
    pub fn from_shell_name(name: &[u8]) -> Self {
        match name.strip_prefix(b"r").unwrap_or(name).first() {
            Some(b'c') => Self::Csh,
            Some(b'k') => Self::Ksh,
            Some(b's' | b'b') => Self::Sh,
            _ => Self::Zsh,
        }
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Zsh => "zsh",
            Self::Sh => "sh",
            Self::Ksh => "ksh",
            Self::Csh => "csh",
        }
    }

    /// The mode that a shell for `dialect` starts in.
    #[must_use]
    pub const fn for_dialect(dialect: DialectId) -> Self {
        match dialect {
            DialectId::Posix => Self::Sh,
            DialectId::Zsh | DialectId::Bash => Self::Zsh,
        }
    }
}

/// Fixed-width 320-bit shell option bitset (40 bytes, `Copy`, zero heap allocation).
#[derive(Copy, Clone, Eq, PartialEq, Hash, Default, Debug)]
pub struct OptionBits([u64; OPTION_WORDS]);

impl OptionBits {
    /// Returns an empty bitset with every bit cleared.
    #[inline]
    #[must_use]
    pub const fn empty() -> Self {
        Self([0; OPTION_WORDS])
    }

    /// Returns a bitset containing only `id`.
    #[inline]
    #[must_use]
    pub const fn single(id: OptId) -> Self {
        let mut words = [0u64; OPTION_WORDS];
        words[id.word()] = id.mask();
        Self(words)
    }

    /// Builds a bitset from a slice of [`OptId`]s at compile or run time.
    #[must_use]
    pub const fn of(ids: &[OptId]) -> Self {
        let mut words = [0u64; OPTION_WORDS];
        let mut i = 0;
        while i < ids.len() {
            let id = ids[i];
            words[id.word()] |= id.mask();
            i += 1;
        }
        Self(words)
    }

    /// Returns `true` if no bits are set.
    #[inline]
    #[must_use]
    pub const fn is_empty(self) -> bool {
        (self.0[0] | self.0[1] | self.0[2] | self.0[3] | self.0[4]) == 0
    }

    /// Reads the bit for `id` in a single word load + mask test.
    #[inline(always)]
    #[must_use]
    pub const fn get(self, id: OptId) -> bool {
        (self.0[id.word()] & id.mask()) != 0
    }

    /// Sets or clears `id` in place.
    #[inline(always)]
    pub const fn set(&mut self, id: OptId, on: bool) {
        if on {
            self.0[id.word()] |= id.mask();
        } else {
            self.0[id.word()] &= !id.mask();
        }
    }

    /// Sets `id`.
    #[inline(always)]
    pub const fn insert(&mut self, id: OptId) {
        self.0[id.word()] |= id.mask();
    }

    /// Clears `id`.
    #[inline(always)]
    pub const fn remove(&mut self, id: OptId) {
        self.0[id.word()] &= !id.mask();
    }

    /// Returns `self | other`.
    #[inline]
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self([
            self.0[0] | other.0[0],
            self.0[1] | other.0[1],
            self.0[2] | other.0[2],
            self.0[3] | other.0[3],
            self.0[4] | other.0[4],
        ])
    }

    /// Returns `self & other`.
    #[inline]
    #[must_use]
    pub const fn intersection(self, other: Self) -> Self {
        Self([
            self.0[0] & other.0[0],
            self.0[1] & other.0[1],
            self.0[2] & other.0[2],
            self.0[3] & other.0[3],
            self.0[4] & other.0[4],
        ])
    }

    /// Returns `self & !other`.
    #[inline]
    #[must_use]
    pub const fn difference(self, other: Self) -> Self {
        Self([
            self.0[0] & !other.0[0],
            self.0[1] & !other.0[1],
            self.0[2] & !other.0[2],
            self.0[3] & !other.0[3],
            self.0[4] & !other.0[4],
        ])
    }

    /// Returns `true` if `self` and `other` share any set bit.
    #[inline(always)]
    #[must_use]
    pub const fn intersects(self, other: Self) -> bool {
        !self.intersection(other).is_empty()
    }

    /// Returns the raw backing words (used by JIT protector hashing).
    #[inline]
    #[must_use]
    pub const fn words(self) -> [u64; OPTION_WORDS] {
        self.0
    }
}

/// Typed identifier for every boolean option across Zsh, POSIX, and Bash.
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Debug)]
#[repr(u16)]
pub enum OptId {
    Aliases = 0,
    AliasFuncDef = 1,
    AllExport = 2,
    AlwaysLastPrompt = 3,
    AlwaysToEnd = 4,
    AppendCreate = 5,
    AppendHistory = 6,
    AutoCd = 7,
    AutoContinue = 8,
    AutoList = 9,
    AutoMenu = 10,
    AutoNameDirs = 11,
    AutoParamKeys = 12,
    AutoParamSlash = 13,
    AutoPushd = 14,
    AutoRemoveSlash = 15,
    AutoResume = 16,
    BadPattern = 17,
    BangHist = 18,
    BareGlobQual = 19,
    BashAutoList = 20,
    BashRematch = 21,
    Beep = 22,
    BgNice = 23,
    BraceCcl = 24,
    BsdEcho = 25,
    CaseGlob = 26,
    CaseMatch = 27,
    CasePaths = 28,
    CBases = 29,
    CdableVars = 30,
    CdSilent = 31,
    ChaseDots = 32,
    ChaseLinks = 33,
    CheckJobs = 34,
    CheckRunningJobs = 35,
    Clobber = 36,
    ClobberEmpty = 37,
    CombiningChars = 38,
    CompleteAliases = 39,
    CompleteInWord = 40,
    ContinueOnError = 41,
    Correct = 42,
    CorrectAll = 43,
    CPrecedences = 44,
    CshJunkieHistory = 45,
    CshJunkieLoops = 46,
    CshJunkieQuotes = 47,
    CshNullCmd = 48,
    CshNullGlob = 49,
    DebugBeforeCmd = 50,
    Dvorak = 51,
    Emacs = 52,
    Equals = 53,
    ErrExit = 54,
    ErrReturn = 55,
    EvalLineno = 56,
    Exec = 57,
    ExtendedGlob = 58,
    ExtendedHistory = 59,
    FlowControl = 60,
    ForceFloat = 61,
    FunctionArgzero = 62,
    Glob = 63,
    GlobalExport = 64,
    GlobalRcs = 65,
    GlobAssign = 66,
    GlobComplete = 67,
    GlobDots = 68,
    GlobStar = 69,
    GlobSubst = 70,
    HashCmds = 71,
    HashDirs = 72,
    HashExecutablesOnly = 73,
    HashListAll = 74,
    HistAllowClobber = 75,
    HistBeep = 76,
    HistExpireDupsFirst = 77,
    HistFcntlLock = 78,
    HistFindNoDups = 79,
    HistIgnoreAllDups = 80,
    HistIgnoreDups = 81,
    HistIgnoreSpace = 82,
    HistLexWords = 83,
    HistNoFunctions = 84,
    HistNoStore = 85,
    HistReduceBlanks = 86,
    HistSaveByCopy = 87,
    HistSaveNoDups = 88,
    HistSubstPattern = 89,
    HistVerify = 90,
    Hup = 91,
    IgnoreBraces = 92,
    IgnoreCloseBraces = 93,
    IgnoreEof = 94,
    IncAppendHistory = 95,
    IncAppendHistoryTime = 96,
    Interactive = 97,
    InteractiveComments = 98,
    KshArrays = 99,
    KshAutoload = 100,
    KshGlob = 101,
    KshOptionPrint = 102,
    KshTypeset = 103,
    KshZeroSubscript = 104,
    ListAmbiguous = 105,
    ListBeep = 106,
    ListPacked = 107,
    ListRowsFirst = 108,
    ListTypes = 109,
    LocalLoops = 110,
    LocalOptions = 111,
    LocalPatterns = 112,
    LocalTraps = 113,
    Login = 114,
    LongListJobs = 115,
    MagicEqualSubst = 116,
    MailWarning = 117,
    MarkDirs = 118,
    MenuComplete = 119,
    Monitor = 120,
    Multibyte = 121,
    MultiFuncDef = 122,
    Multios = 123,
    NoMatch = 124,
    Notify = 125,
    NullGlob = 126,
    NumericGlobSort = 127,
    OctalZeroes = 128,
    Overstrike = 129,
    PathDirs = 130,
    PathScript = 131,
    PipeFail = 132,
    PosixAliases = 133,
    PosixArgzero = 134,
    PosixBuiltins = 135,
    PosixCd = 136,
    PosixIdentifiers = 137,
    PosixJobs = 138,
    PosixStrings = 139,
    PosixTraps = 140,
    PrintEightBit = 141,
    PrintExitValue = 142,
    Privileged = 143,
    PromptBang = 144,
    PromptCr = 145,
    PromptPercent = 146,
    PromptSp = 147,
    PromptSubst = 148,
    PushdIgnoreDups = 149,
    PushdMinus = 150,
    PushdSilent = 151,
    PushdToHome = 152,
    RcExpandParam = 153,
    RcQuotes = 154,
    Rcs = 155,
    RecExact = 156,
    RematchPcre = 157,
    Restricted = 158,
    RmStarSilent = 159,
    RmStarWait = 160,
    ShareHistory = 161,
    ShFileExpansion = 162,
    ShGlob = 163,
    Shinstdin = 164,
    ShNullCmd = 165,
    ShOptionLetters = 166,
    ShortLoops = 167,
    ShortRepeat = 168,
    ShWordSplit = 169,
    SingleCommand = 170,
    SingleLineZle = 171,
    SourceTrace = 172,
    SunKeyboardHack = 173,
    TransientRprompt = 174,
    TrapsAsync = 175,
    TypesetSilent = 176,
    TypesetToUnset = 177,
    Unset = 178,
    Verbose = 179,
    Vi = 180,
    WarnCreateGlobal = 181,
    WarnNestedVar = 182,
    Xtrace = 183,
    Zle = 184,
    // Bash-only `shopt` state (word 3: bits 192..255).
    ShoptArrayExpandOnce = 192,
    ShoptAssocExpandOnce = 193,
    ShoptAutocd = 194,
    ShoptBashSourceFullpath = 195,
    ShoptCdableVars = 196,
    ShoptCdspell = 197,
    ShoptCheckhash = 198,
    ShoptCheckjobs = 199,
    ShoptCheckwinsize = 200,
    ShoptCmdhist = 201,
    ShoptCompat31 = 202,
    ShoptCompat32 = 203,
    ShoptCompat40 = 204,
    ShoptCompat41 = 205,
    ShoptCompat42 = 206,
    ShoptCompat43 = 207,
    ShoptCompat44 = 208,
    ShoptCompleteFullquote = 209,
    ShoptDirexpand = 210,
    ShoptDirspell = 211,
    ShoptExecfail = 212,
    ShoptExtdebug = 213,
    ShoptExtquote = 214,
    ShoptFailglob = 215,
    ShoptForceFignore = 216,
    ShoptGlobasciiranges = 217,
    ShoptGlobskipdots = 218,
    ShoptGnuErrfmt = 219,
    ShoptHistappend = 220,
    ShoptHistreedit = 221,
    ShoptHistverify = 222,
    ShoptHostcomplete = 223,
    ShoptHuponexit = 224,
    ShoptInheritErrexit = 225,
    ShoptLithist = 226,
    ShoptLocalvarInherit = 227,
    ShoptLocalvarUnset = 228,
    ShoptLoginShell = 229,
    ShoptMailwarn = 230,
    ShoptNoEmptyCmdCompletion = 231,
    ShoptNocasematch = 232,
    ShoptNoexpandTranslation = 233,
    ShoptNullglob = 234,
    ShoptPatsubReplacement = 235,
    ShoptProgcomp = 236,
    ShoptProgcompAlias = 237,
    ShoptPromptvars = 238,
    ShoptRestrictedShell = 239,
    ShoptShiftVerbose = 240,
    ShoptSourcepath = 241,
    ShoptVarredirClose = 242,
    ShoptXpgEcho = 243,
    // Bash `set -o` standalone flags and shared runtime/syntax bits (word 4: bits 256..319).
    BashErrTrace = 256,
    BashFuncTrace = 257,
    BashHashAll = 258,
    BashHistExpand = 259,
    BashHistory = 260,
    BashKeyword = 261,
    BashNoLog = 262,
    BashOneCmd = 263,
    BashPosix = 264,
    LastPipe = 265,
    ProcessSubst = 266,
    SparseArrays = 267,
    StripNulInScalar = 268,
}

impl OptId {
    /// Index of the backing `u64` word (`0..OPTION_WORDS`).
    #[inline(always)]
    #[must_use]
    pub const fn word(self) -> usize {
        (self as usize) >> 6
    }

    /// Single-bit mask within [`Self::word`].
    #[inline(always)]
    #[must_use]
    pub const fn mask(self) -> u64 {
        1u64 << ((self as u32) & 63)
    }
}
