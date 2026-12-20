//! Every Zsh option, the emulations that turn it on, and when `emulate` resets it.

use crate::emulation::EmulationMode;
use crate::zsh_options::ZshOption;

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
    pub option: ZshOption,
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
    (@one ($name:literal, $on:expr, $reset:expr)) => {
        OptionSpec {
            name: $name,
            option: ZshOption::Extended($name),
            negated: false,
            alias: false,
            on: $on,
            reset: $reset,
        }
    };
    (@one ($name:literal => alias $opt:expr, $neg:literal, $on:expr, $reset:expr)) => {
        OptionSpec {
            name: $name,
            option: $opt,
            negated: $neg,
            alias: true,
            on: $on,
            reset: $reset,
        }
    };
    (@one ($name:literal => $opt:ident, $on:expr, $reset:expr)) => {
        OptionSpec {
            name: $name,
            option: ZshOption::$opt,
            negated: false,
            alias: false,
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
    ("allexport", NONE, Emulate),
    ("alwayslastprompt", ALL, Full),
    ("alwaystoend", NONE, Full),
    ("appendcreate", BOURNE, Emulate),
    ("appendhistory", ALL, Full),
    ("autocd", NONE, Emulate),
    ("autocontinue", NONE, Full),
    ("autolist", ALL, Full),
    ("automenu", ALL, Full),
    ("autonamedirs", NONE, Full),
    ("autoparamkeys", ALL, Full),
    ("autoparamslash", ALL, Full),
    ("autopushd", NONE, Full),
    ("autoremoveslash", ALL, Full),
    ("autoresume", NONE, Full),
    ("badpattern", NONBOURNE, Emulate),
    ("banghist", NONBOURNE, Full),
    ("bareglobqual", ZSH, Emulate),
    ("bashautolist", NONE, Full),
    ("bashrematch", NONE, Full),
    ("beep", ALL, Full),
    ("bgnice", NONBOURNE, Emulate),
    ("braceccl", NONE, Emulate),
    ("braceexpand" => alias ZshOption::IgnoreBraces, true, NONSH, Emulate),
    ("bsdecho", SH, Emulate),
    ("caseglob" => CaseGlob, ALL, Full),
    ("casematch", ALL, Full),
    ("casepaths", NONE, Full),
    ("cbases", NONE, Full),
    ("cdablevars", NONE, Emulate),
    ("cdsilent", NONE, Full),
    ("chasedots", NONE, Emulate),
    ("chaselinks", NONE, Emulate),
    ("checkjobs", ZSH, Emulate),
    ("checkrunningjobs", ZSH, Emulate),
    ("clobber" => Clobber, ALL, Emulate),
    ("clobberempty", NONE, Full),
    ("combiningchars", NONE, Full),
    ("completealiases", NONE, Full),
    ("completeinword", NONE, Full),
    ("continueonerror", NONE, Full),
    ("correct", NONE, Full),
    ("correctall", NONE, Full),
    ("cprecedences", NONZSH, Emulate),
    ("cshjunkiehistory", CSH, Emulate),
    ("cshjunkieloops" => CshJunkieLoops, CSH, Emulate),
    ("cshjunkiequotes" => CshJunkieQuotes, CSH, Emulate),
    ("cshnullcmd", CSH, Emulate),
    ("cshnullglob", CSH, Emulate),
    ("debugbeforecmd", ALL, Full),
    ("dotglob" => alias ZshOption::GlobDots, false, NONE, Emulate),
    ("dvorak", NONE, Full),
    ("emacs", NONE, Full),
    ("equals", ZSH, Emulate),
    ("errexit" => ErrExit, NONE, Emulate),
    ("errreturn", NONE, Emulate),
    ("evallineno", ZSH, Emulate),
    ("exec" => Exec, ALL, Full),
    ("extendedglob" => ExtendedGlob, NONE, Emulate),
    ("extendedhistory", CSH, Full),
    ("flowcontrol", ALL, Full),
    ("forcefloat", NONE, Full),
    ("functionargzero", NONBOURNE, Emulate),
    ("glob", ALL, Emulate),
    ("globalexport", ZSH, Emulate),
    ("globalrcs", ALL, Full),
    ("globassign", CSH, Emulate),
    ("globcomplete", NONE, Full),
    ("globdots" => GlobDots, NONE, Emulate),
    ("globstarshort" => GlobStar, NONE, Emulate),
    ("globsubst" => GlobSubst, NONZSH, Emulate),
    ("hashall" => alias ZshOption::Extended("hashcmds"), false, ALL, Full),
    ("hashcmds", ALL, Full),
    ("hashdirs", ALL, Full),
    ("hashexecutablesonly", NONE, Full),
    ("hashlistall", ALL, Full),
    ("histallowclobber", NONE, Full),
    ("histappend" => alias ZshOption::Extended("appendhistory"), false, ALL, Full),
    ("histbeep", ALL, Full),
    ("histexpand" => alias ZshOption::Extended("banghist"), false, NONBOURNE, Full),
    ("histexpiredupsfirst", NONE, Full),
    ("histfcntllock", NONE, Full),
    ("histfindnodups", NONE, Full),
    ("histignorealldups", NONE, Full),
    ("histignoredups", NONE, Full),
    ("histignorespace", NONE, Full),
    ("histlexwords", NONE, Full),
    ("histnofunctions", NONE, Full),
    ("histnostore", NONE, Full),
    ("histreduceblanks", NONE, Full),
    ("histsavebycopy", ALL, Full),
    ("histsavenodups", NONE, Full),
    ("histsubstpattern", NONE, Emulate),
    ("histverify", NONE, Full),
    ("hup", ZSH, Emulate),
    ("ignorebraces" => IgnoreBraces, SH, Emulate),
    ("ignoreclosebraces" => IgnoreCloseBraces, NONE, Emulate),
    ("ignoreeof", NONE, Full),
    ("incappendhistory", NONE, Full),
    ("incappendhistorytime", NONE, Full),
    ("interactive", NONE, Never),
    ("interactivecomments" => InteractiveComments, BOURNE, Full),
    ("ksharrays" => KshArrays, BOURNE, Emulate),
    ("kshautoload", BOURNE, Emulate),
    ("kshglob" => KshGlob, KSH, Emulate),
    ("kshoptionprint", KSH, Emulate),
    ("kshtypeset" => KshTypeset, NONE, Full),
    ("kshzerosubscript", NONE, Full),
    ("listambiguous", ALL, Full),
    ("listbeep", ALL, Full),
    ("listpacked", NONE, Full),
    ("listrowsfirst", NONE, Full),
    ("listtypes", ALL, Full),
    ("localloops", NONE, Emulate),
    ("localoptions" => LocalOptions, KSH, Emulate),
    ("localpatterns", NONE, Emulate),
    ("localtraps" => LocalTraps, KSH, Emulate),
    ("log" => alias ZshOption::Extended("histnofunctions"), true, ALL, Full),
    ("login", NONE, Never),
    ("longlistjobs", NONE, Full),
    ("magicequalsubst", NONE, Emulate),
    ("mailwarn" => alias ZshOption::Extended("mailwarning"), false, NONE, Full),
    ("mailwarning", NONE, Full),
    ("markdirs", NONE, Full),
    ("menucomplete", NONE, Full),
    ("monitor", NONE, Never),
    ("multibyte", ALL, Full),
    ("multifuncdef", ZSH, Emulate),
    ("multios" => Multios, ZSH, Emulate),
    ("nomatch" => NoMatch, NONBOURNE, Emulate),
    ("notify", ZSH, Full),
    ("nullglob" => NullGlob, NONE, Emulate),
    ("numericglobsort", NONE, Emulate),
    ("octalzeroes", SH, Emulate),
    ("onecmd" => alias ZshOption::Extended("singlecommand"), false, NONE, Never),
    ("overstrike", NONE, Full),
    ("pathdirs", NONE, Emulate),
    ("pathscript", BOURNE, Emulate),
    ("physical" => alias ZshOption::Extended("chaselinks"), false, NONE, Emulate),
    ("pipefail" => PipeFail, NONE, Emulate),
    ("posixaliases" => PosixAliases, BOURNE, Emulate),
    ("posixargzero", NONE, Emulate),
    ("posixbuiltins", BOURNE, Emulate),
    ("posixcd", BOURNE, Emulate),
    ("posixidentifiers" => PosixIdentifiers, BOURNE, Emulate),
    ("posixjobs", BOURNE, Emulate),
    ("posixstrings" => PosixStrings, BOURNE, Emulate),
    ("posixtraps", BOURNE, Emulate),
    ("printeightbit", NONE, Full),
    ("printexitvalue", NONE, Full),
    ("privileged", NONE, Never),
    ("promptbang", KSH, Full),
    ("promptcr", ALL, Full),
    ("promptpercent", NONBOURNE, Full),
    ("promptsp", ALL, Full),
    ("promptsubst" => PromptSubst, BOURNE, Full),
    ("promptvars" => alias ZshOption::PromptSubst, false, BOURNE, Full),
    ("pushdignoredups", NONE, Emulate),
    ("pushdminus", NONE, Emulate),
    ("pushdsilent", NONE, Full),
    ("pushdtohome", NONE, Emulate),
    ("rcexpandparam" => RcExpandParam, NONE, Emulate),
    ("rcquotes" => RcQuotes, NONE, Emulate),
    ("rcs", ALL, Full),
    ("recexact", NONE, Full),
    ("rematchpcre", NONE, Full),
    ("restricted", NONE, Never),
    ("rmstarsilent", BOURNE, Full),
    ("rmstarwait", NONE, Full),
    ("sharehistory", KSH, Full),
    ("shfileexpansion", BOURNE, Emulate),
    ("shglob" => ShGlob, BOURNE, Emulate),
    ("shinstdin", NONE, Never),
    ("shnullcmd" => ShNullCmd, BOURNE, Emulate),
    ("shoptionletters", BOURNE, Emulate),
    ("shortloops" => ShortLoops, NONBOURNE, Emulate),
    ("shortrepeat" => ShortRepeat, NONE, Emulate),
    ("shwordsplit" => ShWordSplit, BOURNE, Emulate),
    ("singlecommand", NONE, Never),
    ("singlelinezle", KSH, Full),
    ("sourcetrace", NONE, Full),
    ("stdin" => alias ZshOption::Extended("shinstdin"), false, NONE, Never),
    ("sunkeyboardhack", NONE, Full),
    ("trackall" => alias ZshOption::Extended("hashcmds"), false, ALL, Full),
    ("transientrprompt", NONE, Full),
    ("trapsasync", NONE, Full),
    ("typesetsilent", BOURNE, Emulate),
    ("typesettounset", BOURNE, Emulate),
    ("unset" => Unset, NONCSH, Emulate),
    ("verbose", NONE, Full),
    ("vi", NONE, Full),
    ("warncreateglobal", NONE, Emulate),
    ("warnnestedvar", NONE, Emulate),
    ("xtrace", NONE, Full),
    ("zle", NONE, Never),
};

pub(crate) fn find_spec(name: &str) -> Option<&'static OptionSpec> {
    OPTION_SPECS
        .binary_search_by_key(&name, |spec| spec.name)
        .ok()
        .map(|idx| &OPTION_SPECS[idx])
}
