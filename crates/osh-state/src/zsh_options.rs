use std::sync::Arc;

use osh_core::{AliasMode, ArrayBase, ConcatMode, DialectId, NoMatchPolicy, SmallBytes};

use crate::hot_options::HotOptions;
use crate::scope::StateError;
use crate::shell_state::ShellState;

/// Canonical Zsh option identifiers backed by [`osh_core::SemanticsPolicy`],
/// [`osh_core::SyntaxOptions`], or [`ShellState::extra_options`].
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum ZshOption {
    ShWordSplit,
    GlobSubst,
    NoMatch,
    NullGlob,
    GlobDots,
    GlobStar,
    CaseGlob,
    KshArrays,
    KshGlob,
    LocalOptions,
    LocalTraps,
    Multios,
    ExtendedGlob,
    RcQuotes,
    ShortLoops,
    InteractiveComments,
    IgnoreBraces,
    ErrExit,
    Unset,
    PipeFail,
    Clobber,
    RcExpandParam,
    PromptSubst,
    ShNullCmd,
    Aliases,
    ShGlob,
    PosixAliases,
    PosixStrings,
    AliasFuncDef,
    IgnoreCloseBraces,
    CshJunkieLoops,
    CshJunkieQuotes,
    ShortRepeat,
    KshTypeset,
    Exec,
    /// Extended Zsh 5.9.2 option stored in [`ShellState::extra_options`] under its canonical
    /// lowercase underscore-free name.
    Extended(&'static str),
}

/// Result of normalizing a Zsh option name with case- and underscore-insensitivity plus
/// optional single `no` prefix negation.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct ResolvedOption {
    pub option: ZshOption,
    pub negated: bool,
}

#[derive(Copy, Clone)]
pub(crate) struct OptionSpec {
    pub name: &'static str,
    pub option: ZshOption,
    pub negated: bool,
    pub default_on: bool,
}

const fn core(name: &'static str, option: ZshOption, default_on: bool) -> OptionSpec {
    OptionSpec {
        name,
        option,
        negated: false,
        default_on,
    }
}

const fn alias(
    name: &'static str,
    option: ZshOption,
    negated: bool,
    default_on: bool,
) -> OptionSpec {
    OptionSpec {
        name,
        option,
        negated,
        default_on,
    }
}

const fn ext(name: &'static str, default_on: bool) -> OptionSpec {
    OptionSpec {
        name,
        option: ZshOption::Extended(name),
        negated: false,
        default_on,
    }
}

/// All 197 canonical Zsh 5.9.2 option entries in strictly sorted ASCII order.
pub(crate) const OPTION_SPECS: &[OptionSpec] = &[
    core("aliases", ZshOption::Aliases, true),
    core("aliasfuncdef", ZshOption::AliasFuncDef, false),
    ext("allexport", false),
    ext("alwayslastprompt", true),
    ext("alwaystoend", false),
    ext("appendcreate", false),
    ext("appendhistory", true),
    ext("autocd", false),
    ext("autocontinue", false),
    ext("autolist", true),
    ext("automenu", true),
    ext("autonamedirs", false),
    ext("autoparamkeys", true),
    ext("autoparamslash", true),
    ext("autopushd", false),
    ext("autoremoveslash", true),
    ext("autoresume", false),
    ext("badpattern", true),
    ext("banghist", true),
    ext("bareglobqual", true),
    ext("bashautolist", false),
    ext("bashrematch", false),
    ext("beep", true),
    ext("bgnice", true),
    ext("braceccl", false),
    alias("braceexpand", ZshOption::IgnoreBraces, true, true),
    ext("bsdecho", false),
    core("caseglob", ZshOption::CaseGlob, true),
    ext("casematch", true),
    ext("casepaths", false),
    ext("cbases", false),
    ext("cdablevars", false),
    ext("cdsilent", false),
    ext("chasedots", false),
    ext("chaselinks", false),
    ext("checkjobs", true),
    ext("checkrunningjobs", true),
    core("clobber", ZshOption::Clobber, true),
    ext("clobberempty", false),
    ext("combiningchars", false),
    ext("completealiases", false),
    ext("completeinword", false),
    ext("continueonerror", false),
    ext("correct", false),
    ext("correctall", false),
    ext("cprecedences", false),
    ext("cshjunkiehistory", false),
    core("cshjunkieloops", ZshOption::CshJunkieLoops, false),
    core("cshjunkiequotes", ZshOption::CshJunkieQuotes, false),
    ext("cshnullcmd", false),
    ext("cshnullglob", false),
    ext("debugbeforecmd", true),
    alias("dotglob", ZshOption::GlobDots, false, false),
    ext("dvorak", false),
    ext("emacs", false),
    ext("equals", true),
    core("errexit", ZshOption::ErrExit, false),
    ext("errreturn", false),
    ext("evallineno", true),
    core("exec", ZshOption::Exec, true),
    core("extendedglob", ZshOption::ExtendedGlob, false),
    ext("extendedhistory", false),
    ext("flowcontrol", true),
    ext("forcefloat", false),
    ext("functionargzero", true),
    ext("glob", true),
    ext("globalexport", true),
    ext("globalrcs", true),
    ext("globassign", false),
    ext("globcomplete", false),
    core("globdots", ZshOption::GlobDots, false),
    core("globstarshort", ZshOption::GlobStar, false),
    core("globsubst", ZshOption::GlobSubst, false),
    alias("hashall", ZshOption::Extended("hashcmds"), false, true),
    ext("hashcmds", true),
    ext("hashdirs", false),
    ext("hashexecutablesonly", false),
    ext("hashlistall", true),
    ext("histallowclobber", false),
    alias(
        "histappend",
        ZshOption::Extended("appendhistory"),
        false,
        true,
    ),
    ext("histbeep", true),
    alias("histexpand", ZshOption::Extended("banghist"), false, true),
    ext("histexpiredupsfirst", false),
    ext("histfcntllock", false),
    ext("histfindnodups", false),
    ext("histignorealldups", false),
    ext("histignoredups", false),
    ext("histignorespace", false),
    ext("histlexwords", false),
    ext("histnofunctions", false),
    ext("histnostore", false),
    ext("histreduceblanks", false),
    ext("histsavebycopy", true),
    ext("histsavenodups", false),
    ext("histsubstpattern", false),
    ext("histverify", false),
    ext("hup", true),
    core("ignorebraces", ZshOption::IgnoreBraces, false),
    core("ignoreclosebraces", ZshOption::IgnoreCloseBraces, false),
    ext("ignoreeof", false),
    ext("incappendhistory", false),
    ext("incappendhistorytime", false),
    ext("interactive", false),
    core("interactivecomments", ZshOption::InteractiveComments, false),
    core("ksharrays", ZshOption::KshArrays, false),
    ext("kshautoload", false),
    core("kshglob", ZshOption::KshGlob, false),
    ext("kshoptionprint", false),
    core("kshtypeset", ZshOption::KshTypeset, false),
    ext("kshzerosubscript", false),
    ext("listambiguous", true),
    ext("listbeep", true),
    ext("listpacked", false),
    ext("listrowsfirst", false),
    ext("listtypes", true),
    ext("localloops", false),
    core("localoptions", ZshOption::LocalOptions, false),
    ext("localpatterns", false),
    core("localtraps", ZshOption::LocalTraps, false),
    alias("log", ZshOption::Extended("histnofunctions"), true, true),
    ext("login", false),
    ext("longlistjobs", false),
    ext("magicequalsubst", false),
    alias("mailwarn", ZshOption::Extended("mailwarning"), false, false),
    ext("mailwarning", false),
    ext("markdirs", false),
    ext("menucomplete", false),
    ext("monitor", false),
    ext("multibyte", true),
    ext("multifuncdef", true),
    core("multios", ZshOption::Multios, true),
    core("nomatch", ZshOption::NoMatch, true),
    ext("notify", true),
    core("nullglob", ZshOption::NullGlob, false),
    ext("numericglobsort", false),
    ext("octalzeroes", false),
    alias("onecmd", ZshOption::Extended("singlecommand"), false, false),
    ext("overstrike", false),
    ext("pathdirs", false),
    ext("pathscript", false),
    alias("physical", ZshOption::Extended("chaselinks"), false, false),
    core("pipefail", ZshOption::PipeFail, false),
    core("posixaliases", ZshOption::PosixAliases, false),
    ext("posixargzero", false),
    ext("posixbuiltins", false),
    ext("posixcd", false),
    ext("posixidentifiers", false),
    ext("posixjobs", false),
    core("posixstrings", ZshOption::PosixStrings, false),
    ext("posixtraps", false),
    ext("printeightbit", false),
    ext("printexitvalue", false),
    ext("privileged", false),
    ext("promptbang", false),
    ext("promptcr", true),
    ext("promptpercent", true),
    ext("promptsp", true),
    core("promptsubst", ZshOption::PromptSubst, false),
    alias("promptvars", ZshOption::PromptSubst, false, false),
    ext("pushdignoredups", false),
    ext("pushdminus", false),
    ext("pushdsilent", false),
    ext("pushdtohome", false),
    core("rcexpandparam", ZshOption::RcExpandParam, false),
    core("rcquotes", ZshOption::RcQuotes, false),
    ext("rcs", true),
    ext("recexact", false),
    ext("rematchpcre", false),
    ext("restricted", false),
    ext("rmstarsilent", false),
    ext("rmstarwait", false),
    ext("sharehistory", false),
    ext("shfileexpansion", false),
    core("shglob", ZshOption::ShGlob, false),
    ext("shinstdin", false),
    core("shnullcmd", ZshOption::ShNullCmd, false),
    ext("shoptionletters", false),
    core("shortloops", ZshOption::ShortLoops, true),
    core("shortrepeat", ZshOption::ShortRepeat, false),
    core("shwordsplit", ZshOption::ShWordSplit, false),
    ext("singlecommand", false),
    ext("singlelinezle", false),
    ext("sourcetrace", false),
    alias("stdin", ZshOption::Extended("shinstdin"), false, false),
    ext("sunkeyboardhack", false),
    alias("trackall", ZshOption::Extended("hashcmds"), false, true),
    ext("transientrprompt", false),
    ext("trapsasync", false),
    ext("typesetsilent", false),
    ext("typesettounset", false),
    core("unset", ZshOption::Unset, true),
    ext("verbose", false),
    ext("vi", false),
    ext("warncreateglobal", false),
    ext("warnnestedvar", false),
    ext("xtrace", false),
    ext("zle", false),
];

/// Resolves a Zsh option name using Zsh's normalization rules: ASCII case-insensitive,
/// underscores ignored, and a single optional leading `no` prefix flips polarity.
///
/// Direct matches take precedence over `no`-stripping so `nomatch` resolves to
/// `ResolvedOption { option: ZshOption::NoMatch, negated: false }`, whereas `no_nomatch`
/// and `nonomatch` resolve to `ResolvedOption { option: ZshOption::NoMatch, negated: true }`.
#[must_use]
pub fn resolve_option(name: &str) -> Option<ResolvedOption> {
    let normalized: String = name
        .bytes()
        .filter(|&b| b != b'_')
        .map(|b| b.to_ascii_lowercase() as char)
        .collect();
    if let Some((option, negated)) = lookup_canonical_option(&normalized) {
        return Some(ResolvedOption { option, negated });
    }
    if let Some(stripped) = normalized.strip_prefix("no")
        && let Some((option, base_negated)) = lookup_canonical_option(stripped)
    {
        return Some(ResolvedOption {
            option,
            negated: !base_negated,
        });
    }
    None
}

fn lookup_canonical_option(normalized: &str) -> Option<(ZshOption, bool)> {
    if normalized == "globstar" {
        return Some((ZshOption::GlobStar, false));
    }
    let idx = OPTION_SPECS
        .binary_search_by_key(&normalized, |spec| spec.name)
        .ok()?;
    let spec = OPTION_SPECS[idx];
    Some((spec.option, spec.negated))
}

fn extended_option_default(canonical: &str, interactive: bool) -> bool {
    match canonical {
        "interactive" | "zle" | "monitor" | "hashdirs" => interactive,
        _ => OPTION_SPECS
            .binary_search_by_key(&canonical, |spec| spec.name)
            .is_ok_and(|idx| OPTION_SPECS[idx].default_on),
    }
}

impl ShellState {
    /// Fast O(1) lookup for a canonical extended Zsh option in [`Self::extra_options`].
    ///
    /// Returns `default` in a single empty-map check when no extended options have been
    /// modified, avoiding string normalization and binary search on VM hot paths.
    #[inline]
    #[must_use]
    pub fn extra_option(&self, canonical: &str, default: bool) -> bool {
        if self.extra_options.is_empty() {
            return default;
        }
        self.extra_options
            .get(canonical.as_bytes())
            .copied()
            .unwrap_or(default)
    }

    /// Resolves a Zsh option name via [`resolve_option`].
    #[inline]
    #[must_use]
    pub fn resolve_option(name: &str) -> Option<ResolvedOption> {
        resolve_option(name)
    }

    /// Reads the current boolean state of a Zsh option by name (respecting `no` prefixes).
    #[must_use]
    pub fn get_zsh_option(&self, name: &str) -> Option<bool> {
        let resolved = resolve_option(name)?;
        let base_value = self.read_resolved_base(resolved.option);
        Some(if resolved.negated {
            !base_value
        } else {
            base_value
        })
    }

    /// Returns all canonical Zsh 5.9.2 options and their current boolean states in
    /// sorted order (suitable for `$options` and 0-argument `setopt`).
    #[must_use]
    pub fn list_zsh_options(&self) -> Vec<(SmallBytes, bool)> {
        OPTION_SPECS
            .iter()
            .map(|spec| {
                let base = self.read_resolved_base(spec.option);
                let val = if spec.negated { !base } else { base };
                (SmallBytes::from(spec.name), val)
            })
            .collect()
    }

    /// Enables or disables a Zsh option by name (case- and underscore-insensitive, honoring
    /// optional leading `no` negation).
    ///
    /// # Errors
    ///
    /// Returns [`StateError::UnknownOption`] if `name` does not match a known Zsh option.
    pub fn set_zsh_option(&mut self, name: &str, on: bool) -> Result<(), StateError> {
        let Some(resolved) = resolve_option(name) else {
            return Err(StateError::UnknownOption {
                name: name.to_owned(),
            });
        };
        let effective = if resolved.negated { !on } else { on };
        match resolved.option {
            ZshOption::ShWordSplit => self.policy_mut().word_split_default = effective,
            ZshOption::GlobSubst => self.policy_mut().glob_on_expansion = effective,
            ZshOption::NoMatch => {
                self.hot_opts.set(HotOptions::NO_MATCH, effective);
                Arc::make_mut(&mut self.extra_options)
                    .insert(SmallBytes::from("nomatch"), effective);
                let nullglob = self.policy.glob_nomatch == NoMatchPolicy::NullGlob;
                if !nullglob {
                    self.policy_mut().glob_nomatch = if effective {
                        NoMatchPolicy::Error
                    } else {
                        NoMatchPolicy::KeepLiteral
                    };
                }
            }
            ZshOption::NullGlob => {
                let nomatch = self.hot_opt(HotOptions::NO_MATCH);
                let policy = self.policy_mut();
                if effective {
                    policy.glob_nomatch = NoMatchPolicy::NullGlob;
                } else {
                    policy.glob_nomatch = if nomatch {
                        NoMatchPolicy::Error
                    } else {
                        NoMatchPolicy::KeepLiteral
                    };
                }
            }
            ZshOption::GlobDots => self.policy_mut().glob_dot = effective,
            ZshOption::GlobStar => self.policy_mut().glob_star = effective,
            ZshOption::CaseGlob => self.policy_mut().glob_nocase = !effective,
            ZshOption::KshArrays => {
                self.policy_mut().array_base = if effective {
                    ArrayBase::ZeroBased
                } else {
                    ArrayBase::OneBased
                };
            }
            ZshOption::KshGlob => self.syntax.ksh_glob = effective,
            ZshOption::LocalOptions => self.policy_mut().local_options = effective,
            ZshOption::LocalTraps => self.policy_mut().local_traps = effective,
            ZshOption::Multios => self.policy_mut().multios = effective,
            ZshOption::ExtendedGlob => self.syntax.extended_glob = effective,
            ZshOption::RcQuotes => self.syntax.rc_quotes = effective,
            ZshOption::ShortLoops => {
                self.syntax.short_loops = effective;
                self.hot_opts.set(HotOptions::SHORT_LOOPS, effective);
            }
            ZshOption::InteractiveComments => self.syntax.interactive_comments = effective,
            ZshOption::IgnoreBraces => self.syntax.ignore_braces = effective,
            ZshOption::ErrExit => {
                self.policy_mut().errexit = effective;
                self.hot_opts.set(HotOptions::ERR_EXIT, effective);
            }
            ZshOption::Unset => self.policy_mut().nounset = !effective,
            ZshOption::PipeFail => {
                self.policy_mut().pipefail = effective;
                self.hot_opts.set(HotOptions::PIPE_FAIL, effective);
            }
            ZshOption::Clobber => {
                self.policy_mut().noclobber = !effective;
                self.hot_opts.set(HotOptions::CLOBBER, effective);
            }
            ZshOption::RcExpandParam => {
                self.policy_mut().concat_mode = if effective {
                    ConcatMode::Cartesian {
                        empty_annihilates: false,
                    }
                } else {
                    ConcatMode::Splice
                };
            }
            ZshOption::PromptSubst => self.prompt_subst = effective,
            ZshOption::ShNullCmd => self.policy_mut().sh_nullcmd = effective,
            ZshOption::Aliases => {
                self.syntax.alias_mode = if effective {
                    match self.syntax.dialect {
                        DialectId::Zsh => AliasMode::GlobalAndSuffix,
                        DialectId::Posix | DialectId::Bash => AliasMode::CommandPosition,
                        DialectId::Fish => AliasMode::Disabled,
                    }
                } else {
                    AliasMode::Disabled
                };
            }
            ZshOption::ShGlob => self.syntax.sh_glob = effective,
            ZshOption::PosixAliases => self.syntax.posix_aliases = effective,
            ZshOption::PosixStrings => self.syntax.posix_strings = effective,
            ZshOption::AliasFuncDef => self.syntax.alias_func_def = effective,
            ZshOption::IgnoreCloseBraces => self.syntax.ignore_close_braces = effective,
            ZshOption::CshJunkieLoops => self.syntax.csh_junkie_loops = effective,
            ZshOption::CshJunkieQuotes => {
                self.syntax.csh_junkie_quotes = effective;
                self.hot_opts.set(HotOptions::CSH_JUNKIE_QUOTES, effective);
            }
            ZshOption::ShortRepeat => self.syntax.short_repeat = effective,
            ZshOption::KshTypeset => self.syntax.ksh_typeset = effective,
            ZshOption::Exec => self.no_exec = !effective,
            ZshOption::Extended("interactive") => self.interactive = effective,
            ZshOption::Extended("allexport") => {
                self.scopes.allexport = effective;
                self.hot_opts.set(HotOptions::ALL_EXPORT, effective);
                Arc::make_mut(&mut self.extra_options)
                    .insert(SmallBytes::from("allexport"), effective);
            }
            ZshOption::Extended("restricted") => {
                if !effective && self.hot_opt(HotOptions::RESTRICTED) {
                    return Err(StateError::UnknownOption {
                        name: "can't change option: restricted".to_owned(),
                    });
                }
                self.hot_opts.set(HotOptions::RESTRICTED, effective);
                Arc::make_mut(&mut self.extra_options)
                    .insert(SmallBytes::from("restricted"), effective);
            }
            ZshOption::Extended(key) => {
                if let Some(bit) = HotOptions::from_canonical(key) {
                    self.hot_opts.set(bit, effective);
                }
                Arc::make_mut(&mut self.extra_options).insert(SmallBytes::from(key), effective);
            }
        }
        Ok(())
    }

    fn read_resolved_base(&self, option: ZshOption) -> bool {
        match option {
            ZshOption::ShWordSplit => self.policy.word_split_default,
            ZshOption::GlobSubst => self.policy.glob_on_expansion,
            ZshOption::NoMatch => self.extra_option(
                "nomatch",
                self.policy.glob_nomatch != NoMatchPolicy::KeepLiteral,
            ),
            ZshOption::NullGlob => self.policy.glob_nomatch == NoMatchPolicy::NullGlob,
            ZshOption::GlobDots => self.policy.glob_dot,
            ZshOption::GlobStar => self.policy.glob_star,
            ZshOption::CaseGlob => !self.policy.glob_nocase,
            ZshOption::KshArrays => self.policy.array_base == ArrayBase::ZeroBased,
            ZshOption::KshGlob => self.syntax.ksh_glob,
            ZshOption::LocalOptions => self.policy.local_options,
            ZshOption::LocalTraps => self.policy.local_traps,
            ZshOption::Multios => self.policy.multios,
            ZshOption::ExtendedGlob => self.syntax.extended_glob,
            ZshOption::RcQuotes => self.syntax.rc_quotes,
            ZshOption::ShortLoops => self.syntax.short_loops,
            ZshOption::InteractiveComments => self.syntax.interactive_comments,
            ZshOption::IgnoreBraces => self.syntax.ignore_braces,
            ZshOption::ErrExit => self.policy.errexit,
            ZshOption::Unset => !self.policy.nounset,
            ZshOption::PipeFail => self.policy.pipefail,
            ZshOption::Clobber => !self.policy.noclobber,
            ZshOption::RcExpandParam => {
                matches!(self.policy.concat_mode, ConcatMode::Cartesian { .. })
            }
            ZshOption::PromptSubst => self.prompt_subst,
            ZshOption::ShNullCmd => self.policy.sh_nullcmd,
            ZshOption::Aliases => self.syntax.alias_mode != AliasMode::Disabled,
            ZshOption::ShGlob => self.syntax.sh_glob,
            ZshOption::PosixAliases => self.syntax.posix_aliases,
            ZshOption::PosixStrings => self.syntax.posix_strings,
            ZshOption::AliasFuncDef => self.syntax.alias_func_def,
            ZshOption::IgnoreCloseBraces => self.syntax.ignore_close_braces,
            ZshOption::CshJunkieLoops => self.syntax.csh_junkie_loops,
            ZshOption::CshJunkieQuotes => self.syntax.csh_junkie_quotes,
            ZshOption::ShortRepeat => self.syntax.short_repeat,
            ZshOption::KshTypeset => self.syntax.ksh_typeset,
            ZshOption::Exec => !self.no_exec,
            ZshOption::Extended("interactive") => self.interactive,
            ZshOption::Extended(key) => self
                .extra_options
                .get(key.as_bytes())
                .copied()
                .unwrap_or_else(|| extended_option_default(key, self.interactive)),
        }
    }
}
