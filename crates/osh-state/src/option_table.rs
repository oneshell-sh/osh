//! Every Zsh option, the emulations that turn it on, and when `emulate` resets it.

use osh_core::{EmulationMode, OptId};

/// The emulations in which an option is on by default.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) struct Modes(u8);

impl Modes {
    pub(crate) const fn contains(self, mode: EmulationMode) -> bool {
        self.0 & (1 << mode as u8) != 0
    }

    const fn of(modes: &[EmulationMode]) -> Self {
        let mut bits = 0;
        let mut i = 0;
        while i < modes.len() {
            bits |= 1 << modes[i] as u8;
            i += 1;
        }
        Self(bits)
    }
}

const NONE: Modes = Modes::of(&[]);
const ZSH: Modes = Modes::of(&[EmulationMode::Zsh]);
const SH: Modes = Modes::of(&[EmulationMode::Sh]);
const KSH: Modes = Modes::of(&[EmulationMode::Ksh]);
const CSH: Modes = Modes::of(&[EmulationMode::Csh]);
const BOURNE: Modes = Modes::of(&[EmulationMode::Sh, EmulationMode::Ksh]);
const ALL: Modes = Modes(0b1111);
const NONBOURNE: Modes = Modes(ALL.0 & !BOURNE.0);
const NONCSH: Modes = Modes(ALL.0 & !CSH.0);
const NONSH: Modes = Modes(ALL.0 & !SH.0);
const NONZSH: Modes = Modes(ALL.0 & !ZSH.0);

/// What gives an option the default of the new emulation.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum Reset {
    /// `emulate`, with or without `-R`.
    Emulate,
    /// Only `emulate -R`.
    Full,
    /// Nothing, because the option describes the session.
    Never,
}
use Reset::{Emulate, Full, Never};

#[derive(Copy, Clone)]
pub(crate) struct OptionSpec {
    pub name: &'static str,
    pub option: OptId,
    /// Whether the name stands for the opposite of `option`.
    pub negated: bool,
    /// Whether another row holds the main name of `option`.
    pub alias: bool,
    pub on: Modes,
    pub reset: Reset,
}

impl OptionSpec {
    /// Whether `emulate`, or `emulate -R` if `reset_all`, gives the option its default.
    pub(crate) fn is_reset(&self, reset_all: bool) -> bool {
        match self.reset {
            Emulate => true,
            Full => reset_all,
            Never => false,
        }
    }
}

macro_rules! opt_specs {
    ($($entry:tt),* $(,)?) => {
        &[$(opt_specs!(@one $entry)),*]
    };
    (@one ($name:literal => $opt:ident, $on:expr, $reset:expr)) => {
        OptionSpec {
            name: $name,
            option: OptId::$opt,
            negated: false,
            alias: false,
            on: $on,
            reset: $reset,
        }
    };
    (@one ($name:literal => alias $opt:ident, $neg:literal, $on:expr, $reset:expr)) => {
        OptionSpec {
            name: $name,
            option: OptId::$opt,
            negated: $neg,
            alias: true,
            on: $on,
            reset: $reset,
        }
    };
}

/// All 197 option names of Zsh 5.9.2 in strictly sorted ASCII order.
#[rustfmt::skip]
pub(crate) const OPTION_SPECS: &[OptionSpec] = opt_specs! {
    ("aliases" => Aliases, ALL, Emulate),
    ("aliasfuncdef" => AliasFuncDef, BOURNE, Emulate),
    ("allexport" => AllExport, NONE, Emulate),
    ("alwayslastprompt" => AlwaysLastPrompt, ALL, Full),
    ("alwaystoend" => AlwaysToEnd, NONE, Full),
    ("appendcreate" => AppendCreate, BOURNE, Emulate),
    ("appendhistory" => AppendHistory, ALL, Full),
    ("autocd" => AutoCd, NONE, Emulate),
    ("autocontinue" => AutoContinue, NONE, Full),
    ("autolist" => AutoList, ALL, Full),
    ("automenu" => AutoMenu, ALL, Full),
    ("autonamedirs" => AutoNameDirs, NONE, Full),
    ("autoparamkeys" => AutoParamKeys, ALL, Full),
    ("autoparamslash" => AutoParamSlash, ALL, Full),
    ("autopushd" => AutoPushd, NONE, Full),
    ("autoremoveslash" => AutoRemoveSlash, ALL, Full),
    ("autoresume" => AutoResume, NONE, Full),
    ("badpattern" => BadPattern, NONBOURNE, Emulate),
    ("banghist" => BangHist, NONBOURNE, Full),
    ("bareglobqual" => BareGlobQual, ZSH, Emulate),
    ("bashautolist" => BashAutoList, NONE, Full),
    ("bashrematch" => BashRematch, NONE, Full),
    ("beep" => Beep, ALL, Full),
    ("bgnice" => BgNice, NONBOURNE, Emulate),
    ("braceccl" => BraceCcl, NONE, Emulate),
    ("braceexpand" => alias IgnoreBraces, true, NONSH, Emulate),
    ("bsdecho" => BsdEcho, SH, Emulate),
    ("caseglob" => CaseGlob, ALL, Full),
    ("casematch" => CaseMatch, ALL, Full),
    ("casepaths" => CasePaths, NONE, Full),
    ("cbases" => CBases, NONE, Full),
    ("cdablevars" => CdableVars, NONE, Emulate),
    ("cdsilent" => CdSilent, NONE, Full),
    ("chasedots" => ChaseDots, NONE, Emulate),
    ("chaselinks" => ChaseLinks, NONE, Emulate),
    ("checkjobs" => CheckJobs, ZSH, Emulate),
    ("checkrunningjobs" => CheckRunningJobs, ZSH, Emulate),
    ("clobber" => Clobber, ALL, Emulate),
    ("clobberempty" => ClobberEmpty, NONE, Full),
    ("combiningchars" => CombiningChars, NONE, Full),
    ("completealiases" => CompleteAliases, NONE, Full),
    ("completeinword" => CompleteInWord, NONE, Full),
    ("continueonerror" => ContinueOnError, NONE, Full),
    ("correct" => Correct, NONE, Full),
    ("correctall" => CorrectAll, NONE, Full),
    ("cprecedences" => CPrecedences, NONZSH, Emulate),
    ("cshjunkiehistory" => CshJunkieHistory, CSH, Emulate),
    ("cshjunkieloops" => CshJunkieLoops, CSH, Emulate),
    ("cshjunkiequotes" => CshJunkieQuotes, CSH, Emulate),
    ("cshnullcmd" => CshNullCmd, CSH, Emulate),
    ("cshnullglob" => CshNullGlob, CSH, Emulate),
    ("debugbeforecmd" => DebugBeforeCmd, ALL, Full),
    ("dotglob" => alias GlobDots, false, NONE, Emulate),
    ("dvorak" => Dvorak, NONE, Full),
    ("emacs" => Emacs, NONE, Full),
    ("equals" => Equals, ZSH, Emulate),
    ("errexit" => ErrExit, NONE, Emulate),
    ("errreturn" => ErrReturn, NONE, Emulate),
    ("evallineno" => EvalLineno, ZSH, Emulate),
    ("exec" => Exec, ALL, Full),
    ("extendedglob" => ExtendedGlob, NONE, Emulate),
    ("extendedhistory" => ExtendedHistory, CSH, Full),
    ("flowcontrol" => FlowControl, ALL, Full),
    ("forcefloat" => ForceFloat, NONE, Full),
    ("functionargzero" => FunctionArgzero, NONBOURNE, Emulate),
    ("glob" => Glob, ALL, Emulate),
    ("globalexport" => GlobalExport, ZSH, Emulate),
    ("globalrcs" => GlobalRcs, ALL, Full),
    ("globassign" => GlobAssign, CSH, Emulate),
    ("globcomplete" => GlobComplete, NONE, Full),
    ("globdots" => GlobDots, NONE, Emulate),
    ("globstarshort" => GlobStar, NONE, Emulate),
    ("globsubst" => GlobSubst, NONZSH, Emulate),
    ("hashall" => alias HashCmds, false, ALL, Full),
    ("hashcmds" => HashCmds, ALL, Full),
    ("hashdirs" => HashDirs, ALL, Full),
    ("hashexecutablesonly" => HashExecutablesOnly, NONE, Full),
    ("hashlistall" => HashListAll, ALL, Full),
    ("histallowclobber" => HistAllowClobber, NONE, Full),
    ("histappend" => alias AppendHistory, false, ALL, Full),
    ("histbeep" => HistBeep, ALL, Full),
    ("histexpand" => alias BangHist, false, NONBOURNE, Full),
    ("histexpiredupsfirst" => HistExpireDupsFirst, NONE, Full),
    ("histfcntllock" => HistFcntlLock, NONE, Full),
    ("histfindnodups" => HistFindNoDups, NONE, Full),
    ("histignorealldups" => HistIgnoreAllDups, NONE, Full),
    ("histignoredups" => HistIgnoreDups, NONE, Full),
    ("histignorespace" => HistIgnoreSpace, NONE, Full),
    ("histlexwords" => HistLexWords, NONE, Full),
    ("histnofunctions" => HistNoFunctions, NONE, Full),
    ("histnostore" => HistNoStore, NONE, Full),
    ("histreduceblanks" => HistReduceBlanks, NONE, Full),
    ("histsavebycopy" => HistSaveByCopy, ALL, Full),
    ("histsavenodups" => HistSaveNoDups, NONE, Full),
    ("histsubstpattern" => HistSubstPattern, NONE, Emulate),
    ("histverify" => HistVerify, NONE, Full),
    ("hup" => Hup, ZSH, Emulate),
    ("ignorebraces" => IgnoreBraces, SH, Emulate),
    ("ignoreclosebraces" => IgnoreCloseBraces, NONE, Emulate),
    ("ignoreeof" => IgnoreEof, NONE, Full),
    ("incappendhistory" => IncAppendHistory, NONE, Full),
    ("incappendhistorytime" => IncAppendHistoryTime, NONE, Full),
    ("interactive" => Interactive, NONE, Never),
    ("interactivecomments" => InteractiveComments, BOURNE, Full),
    ("ksharrays" => KshArrays, BOURNE, Emulate),
    ("kshautoload" => KshAutoload, BOURNE, Emulate),
    ("kshglob" => KshGlob, KSH, Emulate),
    ("kshoptionprint" => KshOptionPrint, KSH, Emulate),
    ("kshtypeset" => KshTypeset, NONE, Full),
    ("kshzerosubscript" => KshZeroSubscript, NONE, Full),
    ("listambiguous" => ListAmbiguous, ALL, Full),
    ("listbeep" => ListBeep, ALL, Full),
    ("listpacked" => ListPacked, NONE, Full),
    ("listrowsfirst" => ListRowsFirst, NONE, Full),
    ("listtypes" => ListTypes, ALL, Full),
    ("localloops" => LocalLoops, NONE, Emulate),
    ("localoptions" => LocalOptions, KSH, Emulate),
    ("localpatterns" => LocalPatterns, NONE, Emulate),
    ("localtraps" => LocalTraps, KSH, Emulate),
    ("log" => alias HistNoFunctions, true, ALL, Full),
    ("login" => Login, NONE, Never),
    ("longlistjobs" => LongListJobs, NONE, Full),
    ("magicequalsubst" => MagicEqualSubst, NONE, Emulate),
    ("mailwarn" => alias MailWarning, false, NONE, Full),
    ("mailwarning" => MailWarning, NONE, Full),
    ("markdirs" => MarkDirs, NONE, Full),
    ("menucomplete" => MenuComplete, NONE, Full),
    ("monitor" => Monitor, NONE, Never),
    ("multibyte" => Multibyte, ALL, Full),
    ("multifuncdef" => MultiFuncDef, ZSH, Emulate),
    ("multios" => Multios, ZSH, Emulate),
    ("nomatch" => NoMatch, NONBOURNE, Emulate),
    ("notify" => Notify, ZSH, Full),
    ("nullglob" => NullGlob, NONE, Emulate),
    ("numericglobsort" => NumericGlobSort, NONE, Emulate),
    ("octalzeroes" => OctalZeroes, SH, Emulate),
    ("onecmd" => alias SingleCommand, false, NONE, Never),
    ("overstrike" => Overstrike, NONE, Full),
    ("pathdirs" => PathDirs, NONE, Emulate),
    ("pathscript" => PathScript, BOURNE, Emulate),
    ("physical" => alias ChaseLinks, false, NONE, Emulate),
    ("pipefail" => PipeFail, NONE, Emulate),
    ("posixaliases" => PosixAliases, BOURNE, Emulate),
    ("posixargzero" => PosixArgzero, NONE, Emulate),
    ("posixbuiltins" => PosixBuiltins, BOURNE, Emulate),
    ("posixcd" => PosixCd, BOURNE, Emulate),
    ("posixidentifiers" => PosixIdentifiers, BOURNE, Emulate),
    ("posixjobs" => PosixJobs, BOURNE, Emulate),
    ("posixstrings" => PosixStrings, BOURNE, Emulate),
    ("posixtraps" => PosixTraps, BOURNE, Emulate),
    ("printeightbit" => PrintEightBit, NONE, Full),
    ("printexitvalue" => PrintExitValue, NONE, Full),
    ("privileged" => Privileged, NONE, Never),
    ("promptbang" => PromptBang, KSH, Full),
    ("promptcr" => PromptCr, ALL, Full),
    ("promptpercent" => PromptPercent, NONBOURNE, Full),
    ("promptsp" => PromptSp, ALL, Full),
    ("promptsubst" => PromptSubst, BOURNE, Full),
    ("promptvars" => alias PromptSubst, false, BOURNE, Full),
    ("pushdignoredups" => PushdIgnoreDups, NONE, Emulate),
    ("pushdminus" => PushdMinus, NONE, Emulate),
    ("pushdsilent" => PushdSilent, NONE, Full),
    ("pushdtohome" => PushdToHome, NONE, Emulate),
    ("rcexpandparam" => RcExpandParam, NONE, Emulate),
    ("rcquotes" => RcQuotes, NONE, Emulate),
    ("rcs" => Rcs, ALL, Full),
    ("recexact" => RecExact, NONE, Full),
    ("rematchpcre" => RematchPcre, NONE, Full),
    ("restricted" => Restricted, NONE, Never),
    ("rmstarsilent" => RmStarSilent, BOURNE, Full),
    ("rmstarwait" => RmStarWait, NONE, Full),
    ("sharehistory" => ShareHistory, KSH, Full),
    ("shfileexpansion" => ShFileExpansion, BOURNE, Emulate),
    ("shglob" => ShGlob, BOURNE, Emulate),
    ("shinstdin" => Shinstdin, NONE, Never),
    ("shnullcmd" => ShNullCmd, BOURNE, Emulate),
    ("shoptionletters" => ShOptionLetters, BOURNE, Emulate),
    ("shortloops" => ShortLoops, NONBOURNE, Emulate),
    ("shortrepeat" => ShortRepeat, NONE, Emulate),
    ("shwordsplit" => ShWordSplit, BOURNE, Emulate),
    ("singlecommand" => SingleCommand, NONE, Never),
    ("singlelinezle" => SingleLineZle, KSH, Full),
    ("sourcetrace" => SourceTrace, NONE, Full),
    ("stdin" => alias Shinstdin, false, NONE, Never),
    ("sunkeyboardhack" => SunKeyboardHack, NONE, Full),
    ("trackall" => alias HashCmds, false, ALL, Full),
    ("transientrprompt" => TransientRprompt, NONE, Full),
    ("trapsasync" => TrapsAsync, NONE, Full),
    ("typesetsilent" => TypesetSilent, BOURNE, Emulate),
    ("typesettounset" => TypesetToUnset, BOURNE, Emulate),
    ("unset" => Unset, NONCSH, Emulate),
    ("verbose" => Verbose, NONE, Full),
    ("vi" => Vi, NONE, Full),
    ("warncreateglobal" => WarnCreateGlobal, NONE, Emulate),
    ("warnnestedvar" => WarnNestedVar, NONE, Emulate),
    ("xtrace" => Xtrace, NONE, Full),
    ("zle" => Zle, NONE, Never),
};

pub(crate) fn find_spec(name: &str) -> Option<&'static OptionSpec> {
    OPTION_SPECS
        .binary_search_by_key(&name, |spec| spec.name)
        .ok()
        .map(|idx| &OPTION_SPECS[idx])
}
