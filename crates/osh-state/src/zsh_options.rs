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
    PosixIdentifiers,
    PosixStrings,
    AliasFuncDef,
    IgnoreCloseBraces,
    CshJunkieLoops,
    CshJunkieQuotes,
    ShortRepeat,
    KshTypeset,
    Exec,
    /// Extended Zsh 5.9.2 option stored in [`ShellState::extra_options`].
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

macro_rules! opt_specs {
    ($($entry:tt),* $(,)?) => {
        &[$(opt_specs!(@one $entry)),*]
    };
    (@one ($name:literal, $def:literal)) => {
        OptionSpec { name: $name, option: ZshOption::Extended($name), negated: false, default_on: $def }
    };
    (@one ($name:literal => $opt:ident, $def:literal)) => {
        OptionSpec { name: $name, option: ZshOption::$opt, negated: false, default_on: $def }
    };
    (@one ($name:literal => $opt:expr, $neg:literal, $def:literal)) => {
        OptionSpec { name: $name, option: $opt, negated: $neg, default_on: $def }
    };
}

/// All 197 canonical Zsh 5.9.2 option entries in strictly sorted ASCII order.
#[rustfmt::skip]
pub(crate) const OPTION_SPECS: &[OptionSpec] = opt_specs! {
    ("aliases" => Aliases, true), ("aliasfuncdef" => AliasFuncDef, false), ("allexport", false),
    ("alwayslastprompt", true), ("alwaystoend", false), ("appendcreate", false),
    ("appendhistory", true), ("autocd", false), ("autocontinue", false),
    ("autolist", true), ("automenu", true), ("autonamedirs", false),
    ("autoparamkeys", true), ("autoparamslash", true), ("autopushd", false),
    ("autoremoveslash", true), ("autoresume", false), ("badpattern", true),
    ("banghist", true), ("bareglobqual", true), ("bashautolist", false),
    ("bashrematch", false), ("beep", true), ("bgnice", true), ("braceccl", false),
    ("braceexpand" => ZshOption::IgnoreBraces, true, true), ("bsdecho", false),
    ("caseglob" => CaseGlob, true), ("casematch", true), ("casepaths", false),
    ("cbases", false), ("cdablevars", false), ("cdsilent", false),
    ("chasedots", false), ("chaselinks", false), ("checkjobs", true),
    ("checkrunningjobs", true), ("clobber" => Clobber, true), ("clobberempty", false),
    ("combiningchars", false), ("completealiases", false), ("completeinword", false),
    ("continueonerror", false), ("correct", false), ("correctall", false),
    ("cprecedences", false), ("cshjunkiehistory", false),
    ("cshjunkieloops" => CshJunkieLoops, false), ("cshjunkiequotes" => CshJunkieQuotes, false),
    ("cshnullcmd", false), ("cshnullglob", false), ("debugbeforecmd", true),
    ("dotglob" => ZshOption::GlobDots, false, false), ("dvorak", false), ("emacs", false),
    ("equals", true), ("errexit" => ErrExit, false), ("errreturn", false),
    ("evallineno", true), ("exec" => Exec, true), ("extendedglob" => ExtendedGlob, false),
    ("extendedhistory", false), ("flowcontrol", true), ("forcefloat", false),
    ("functionargzero", true), ("glob", true), ("globalexport", true), ("globalrcs", true),
    ("globassign", false), ("globcomplete", false), ("globdots" => GlobDots, false),
    ("globstarshort" => GlobStar, false), ("globsubst" => GlobSubst, false),
    ("hashall" => ZshOption::Extended("hashcmds"), false, true), ("hashcmds", true),
    ("hashdirs", false), ("hashexecutablesonly", false), ("hashlistall", true),
    ("histallowclobber", false), ("histappend" => ZshOption::Extended("appendhistory"), false, true),
    ("histbeep", true), ("histexpand" => ZshOption::Extended("banghist"), false, true),
    ("histexpiredupsfirst", false), ("histfcntllock", false), ("histfindnodups", false),
    ("histignorealldups", false), ("histignoredups", false), ("histignorespace", false),
    ("histlexwords", false), ("histnofunctions", false), ("histnostore", false),
    ("histreduceblanks", false), ("histsavebycopy", true), ("histsavenodups", false),
    ("histsubstpattern", false), ("histverify", false), ("hup", true),
    ("ignorebraces" => IgnoreBraces, false), ("ignoreclosebraces" => IgnoreCloseBraces, false),
    ("ignoreeof", false), ("incappendhistory", false), ("incappendhistorytime", false),
    ("interactive", false), ("interactivecomments" => InteractiveComments, false),
    ("ksharrays" => KshArrays, false), ("kshautoload", false), ("kshglob" => KshGlob, false),
    ("kshoptionprint", false), ("kshtypeset" => KshTypeset, false), ("kshzerosubscript", false),
    ("listambiguous", true), ("listbeep", true), ("listpacked", false),
    ("listrowsfirst", false), ("listtypes", true), ("localloops", false),
    ("localoptions" => LocalOptions, false), ("localpatterns", false),
    ("localtraps" => LocalTraps, false), ("log" => ZshOption::Extended("histnofunctions"), true, true),
    ("login", false), ("longlistjobs", false), ("magicequalsubst", false),
    ("mailwarn" => ZshOption::Extended("mailwarning"), false, false), ("mailwarning", false),
    ("markdirs", false), ("menucomplete", false), ("monitor", false), ("multibyte", true),
    ("multifuncdef", true), ("multios" => Multios, true), ("nomatch" => NoMatch, true),
    ("notify", true), ("nullglob" => NullGlob, false), ("numericglobsort", false),
    ("octalzeroes", false), ("onecmd" => ZshOption::Extended("singlecommand"), false, false),
    ("overstrike", false), ("pathdirs", false), ("pathscript", false),
    ("physical" => ZshOption::Extended("chaselinks"), false, false), ("pipefail" => PipeFail, false),
    ("posixaliases" => PosixAliases, false), ("posixargzero", false), ("posixbuiltins", false),
    ("posixcd", false), ("posixidentifiers" => PosixIdentifiers, false), ("posixjobs", false),
    ("posixstrings" => PosixStrings, false), ("posixtraps", false), ("printeightbit", false),
    ("printexitvalue", false), ("privileged", false), ("promptbang", false),
    ("promptcr", true), ("promptpercent", true), ("promptsp", true),
    ("promptsubst" => PromptSubst, false), ("promptvars" => ZshOption::PromptSubst, false, false),
    ("pushdignoredups", false), ("pushdminus", false), ("pushdsilent", false),
    ("pushdtohome", false), ("rcexpandparam" => RcExpandParam, false),
    ("rcquotes" => RcQuotes, false), ("rcs", true), ("recexact", false),
    ("rematchpcre", false), ("restricted", false), ("rmstarsilent", false),
    ("rmstarwait", false), ("sharehistory", false), ("shfileexpansion", false),
    ("shglob" => ShGlob, false), ("shinstdin", false), ("shnullcmd" => ShNullCmd, false),
    ("shoptionletters", false), ("shortloops" => ShortLoops, true),
    ("shortrepeat" => ShortRepeat, false), ("shwordsplit" => ShWordSplit, false),
    ("singlecommand", false), ("singlelinezle", false), ("sourcetrace", false),
    ("stdin" => ZshOption::Extended("shinstdin"), false, false), ("sunkeyboardhack", false),
    ("trackall" => ZshOption::Extended("hashcmds"), false, true), ("transientrprompt", false),
    ("trapsasync", false), ("typesetsilent", false), ("typesettounset", false),
    ("unset" => Unset, true), ("verbose", false), ("vi", false),
    ("warncreateglobal", false), ("warnnestedvar", false), ("xtrace", false), ("zle", false),
};

/// Resolves a Zsh option name using Zsh's normalization rules: ASCII case-insensitive,
/// underscores ignored, and a single optional leading `no` prefix flips polarity.
#[must_use]
pub fn resolve_option(name: &str) -> Option<ResolvedOption> {
    // Zero-allocation normalization into a stack buffer: every canonical Zsh option name is
    // far shorter than `MAX_OPTION_NAME`, so longer inputs can never resolve.
    const MAX_OPTION_NAME: usize = 48;
    let mut buf = [0u8; MAX_OPTION_NAME];
    let mut len = 0usize;
    for b in name.bytes().filter(|&b| b != b'_') {
        if len == MAX_OPTION_NAME {
            return None;
        }
        buf[len] = b.to_ascii_lowercase();
        len += 1;
    }
    let normalized = std::str::from_utf8(&buf[..len]).ok()?;
    if let Some((option, negated)) = lookup_canonical_option(normalized) {
        return Some(ResolvedOption { option, negated });
    }
    let stripped = normalized.strip_prefix("no")?;
    let (option, base_negated) = lookup_canonical_option(stripped)?;
    Some(ResolvedOption {
        option,
        negated: !base_negated,
    })
}

/// Maps a Zsh (or `SH_OPTION_LETTERS`) single-letter shell option flag (`-X`/`+X` on CLI or `set`)
/// to its canonical option name (with leading `no` prefix when `-X` disables the base option).
#[must_use]
pub const fn resolve_short_option(letter: u8, sh_option_letters: bool) -> Option<&'static str> {
    if sh_option_letters {
        return match letter {
            b'a' => Some("allexport"),
            b'b' => Some("notify"),
            b'C' => Some("noclobber"),
            b'e' => Some("errexit"),
            b'f' => Some("noglob"),
            b'h' => Some("hashcmds"),
            b'i' => Some("interactive"),
            b'l' => Some("login"),
            b'm' => Some("monitor"),
            b'n' => Some("noexec"),
            b'p' => Some("privileged"),
            b'r' => Some("restricted"),
            b's' => Some("shinstdin"),
            b't' => Some("singlecommand"),
            b'u' => Some("nounset"),
            b'v' => Some("verbose"),
            b'x' => Some("xtrace"),
            b'X' => Some("markdirs"),
            b'V' => Some("vi"),
            b'E' => Some("emacs"),
            _ => None,
        };
    }
    match letter {
        b'0' => Some("correct"),
        b'1' => Some("printexitvalue"),
        b'2' => Some("nobadpattern"),
        b'3' => Some("nonomatch"),
        b'4' => Some("globdots"),
        b'5' => Some("notify"),
        b'6' => Some("bgnice"),
        b'7' => Some("ignoreeof"),
        b'8' => Some("markdirs"),
        b'9' => Some("autolist"),
        b'B' => Some("nobeep"),
        b'C' => Some("noclobber"),
        b'D' => Some("pushdtohome"),
        b'E' => Some("pushdsilent"),
        b'F' => Some("noglob"),
        b'G' => Some("nullglob"),
        b'H' => Some("rmstarsilent"),
        b'I' => Some("ignorebraces"),
        b'J' => Some("autocd"),
        b'K' => Some("nobanghist"),
        b'L' => Some("sunkeyboardhack"),
        b'M' => Some("singlelinezle"),
        b'N' => Some("autopushd"),
        b'O' => Some("correctall"),
        b'P' => Some("rcexpandparam"),
        b'Q' => Some("pathdirs"),
        b'R' => Some("longlistjobs"),
        b'S' => Some("recexact"),
        b'T' => Some("cdablevars"),
        b'U' => Some("mailwarning"),
        b'V' => Some("nopromptcr"),
        b'W' => Some("autoresume"),
        b'X' => Some("listtypes"),
        b'Y' => Some("menucomplete"),
        b'Z' => Some("zle"),
        b'a' => Some("allexport"),
        b'd' => Some("noglobalrcs"),
        b'e' => Some("errexit"),
        b'f' => Some("norcs"),
        b'g' => Some("histignorespace"),
        b'h' => Some("histignoredups"),
        b'i' => Some("interactive"),
        b'k' => Some("interactivecomments"),
        b'l' => Some("login"),
        b'm' => Some("monitor"),
        b'n' => Some("noexec"),
        b'p' => Some("privileged"),
        b'r' => Some("restricted"),
        b's' => Some("shinstdin"),
        b't' => Some("singlecommand"),
        b'u' => Some("nounset"),
        b'v' => Some("verbose"),
        b'w' => Some("chaselinks"),
        b'x' => Some("xtrace"),
        b'y' => Some("shwordsplit"),
        _ => None,
    }
}

fn lookup_canonical_option(normalized: &str) -> Option<(ZshOption, bool)> {
    if normalized == "globstar" {
        return Some((ZshOption::GlobStar, false));
    }
    let idx = OPTION_SPECS
        .binary_search_by_key(&normalized, |spec| spec.name)
        .ok()?;
    Some((OPTION_SPECS[idx].option, OPTION_SPECS[idx].negated))
}

fn extended_option_default(canonical: &str, interactive: bool) -> bool {
    match canonical {
        "interactive" | "zle" | "monitor" | "hashdirs" => interactive,
        _ => OPTION_SPECS
            .binary_search_by_key(&canonical, |spec| spec.name)
            .is_ok_and(|idx| OPTION_SPECS[idx].default_on),
    }
}

macro_rules! bool_field_opt {
    ($($var:ident : $kind:ident . $field:ident $(inv=$inv:ident)?),* $(,)?) => {
        fn try_set_bool_opt(&mut self, opt: ZshOption, eff: bool) -> bool {
            match opt {
                $(ZshOption::$var => {
                    let v = bool_field_opt!(@val eff $(, $inv)?);
                    bool_field_opt!(@write self, $kind, $field, v);
                    true
                })*
                _ => false,
            }
        }
        fn try_get_bool_opt(&self, opt: ZshOption) -> Option<bool> {
            Some(match opt {
                $(ZshOption::$var => bool_field_opt!(@val bool_field_opt!(@read self, $kind, $field) $(, $inv)?),)*
                _ => return None,
            })
        }
    };
    (@val $e:expr) => { $e };
    (@val $e:expr, invert) => { !$e };
    (@write $self:expr, policy, $f:ident, $v:expr) => { $self.policy_mut().$f = $v; };
    (@write $self:expr, syntax, $f:ident, $v:expr) => { $self.syntax.$f = $v; };
    (@write $self:expr, hot, $f:ident, $v:expr) => { $self.hot_opts.set(HotOptions::$f, $v); };
    (@write $self:expr, state, $f:ident, $v:expr) => { $self.$f = $v; };
    (@read $self:expr, policy, $f:ident) => { $self.policy.$f };
    (@read $self:expr, syntax, $f:ident) => { $self.syntax.$f };
    (@read $self:expr, hot, $f:ident) => { $self.hot_opt(HotOptions::$f) };
    (@read $self:expr, state, $f:ident) => { $self.$f };
}

impl ShellState {
    bool_field_opt! {
        ShWordSplit: policy.word_split_default,
        GlobSubst: policy.glob_on_expansion,
        GlobDots: policy.glob_dot,
        GlobStar: policy.glob_star,
        CaseGlob: policy.glob_nocase inv=invert,
        KshGlob: syntax.ksh_glob,
        LocalOptions: policy.local_options,
        LocalTraps: policy.local_traps,
        Multios: policy.multios,
        ExtendedGlob: syntax.extended_glob,
        RcQuotes: syntax.rc_quotes,
        ShortLoops: syntax.short_loops,
        InteractiveComments: syntax.interactive_comments,
        IgnoreBraces: syntax.ignore_braces,
        ErrExit: hot.ERR_EXIT,
        Unset: policy.nounset inv=invert,
        PipeFail: hot.PIPE_FAIL,
        Clobber: hot.CLOBBER,
        PromptSubst: state.prompt_subst,
        ShNullCmd: policy.sh_nullcmd,
        ShGlob: syntax.sh_glob,
        PosixAliases: syntax.posix_aliases,
        PosixIdentifiers: syntax.posix_identifiers,
        PosixStrings: syntax.posix_strings,
        AliasFuncDef: syntax.alias_func_def,
        IgnoreCloseBraces: syntax.ignore_close_braces,
        CshJunkieLoops: syntax.csh_junkie_loops,
        CshJunkieQuotes: syntax.csh_junkie_quotes,
        ShortRepeat: syntax.short_repeat,
        KshTypeset: syntax.ksh_typeset,
        Exec: state.no_exec inv=invert,
    }

    /// The value of the canonical option `name`, or `default` if nothing has set it.
    #[inline]
    #[must_use]
    pub fn extra_option(&self, name: &str, default: bool) -> bool {
        self.explicit_option(name).unwrap_or(default)
    }

    /// The value that a command gave the canonical option `name`.
    fn explicit_option(&self, name: &str) -> Option<bool> {
        if self.explicit_hot_opts.is_empty() && self.extra_options.is_empty() {
            return None;
        }
        match HotOptions::from_canonical(name) {
            Some(bit) => self
                .explicit_hot_opts
                .contains(bit)
                .then(|| self.hot_opt(bit)),
            None => self.extra_options.get(name.as_bytes()).copied(),
        }
    }

    /// Sets the canonical option `name`, which an emulation change then leaves alone.
    pub(crate) fn set_extra_option(&mut self, name: &str, on: bool) {
        match HotOptions::from_canonical(name) {
            Some(bit) => {
                self.hot_opts.set(bit, on);
                self.explicit_hot_opts.insert(bit);
            }
            None => {
                Arc::make_mut(&mut self.extra_options).insert(SmallBytes::from(name), on);
            }
        }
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
        let base = self.read_resolved_base(resolved.option);
        Some(if resolved.negated { !base } else { base })
    }

    /// Returns all canonical Zsh 5.9.2 options and their current boolean states in sorted order.
    #[must_use]
    pub fn list_zsh_options(&self) -> Vec<(SmallBytes, bool)> {
        OPTION_SPECS
            .iter()
            .map(|spec| {
                let base = self.read_resolved_base(spec.option);
                (
                    SmallBytes::from(spec.name),
                    if spec.negated { !base } else { base },
                )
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
        let eff = if resolved.negated { !on } else { on };
        if self.try_set_bool_opt(resolved.option, eff) {
            return Ok(());
        }
        match resolved.option {
            ZshOption::NoMatch => {
                self.set_extra_option("nomatch", eff);
                if self.policy.glob_nomatch != NoMatchPolicy::NullGlob {
                    self.policy_mut().glob_nomatch = if eff {
                        NoMatchPolicy::Error
                    } else {
                        NoMatchPolicy::KeepLiteral
                    };
                }
            }
            ZshOption::NullGlob => {
                let nomatch = self.hot_opt(HotOptions::NO_MATCH);
                self.policy_mut().glob_nomatch = if eff {
                    NoMatchPolicy::NullGlob
                } else if nomatch {
                    NoMatchPolicy::Error
                } else {
                    NoMatchPolicy::KeepLiteral
                };
            }
            ZshOption::KshArrays => {
                self.policy_mut().array_base = if eff {
                    ArrayBase::ZeroBased
                } else {
                    ArrayBase::OneBased
                };
            }
            ZshOption::RcExpandParam => {
                self.policy_mut().concat_mode = if eff {
                    ConcatMode::Cartesian {
                        empty_annihilates: false,
                    }
                } else {
                    ConcatMode::Splice
                };
            }
            ZshOption::Aliases => {
                self.syntax.alias_mode = if eff {
                    match self.syntax.dialect {
                        DialectId::Zsh => AliasMode::GlobalAndSuffix,
                        DialectId::Posix | DialectId::Bash => AliasMode::CommandPosition,
                        DialectId::Fish => AliasMode::Disabled,
                    }
                } else {
                    AliasMode::Disabled
                };
            }
            ZshOption::Extended("interactive") => self.interactive = eff,
            ZshOption::Extended("allexport") => {
                self.scopes.allexport = eff;
                self.set_extra_option("allexport", eff);
            }
            ZshOption::Extended("restricted") => {
                if !eff && self.hot_opt(HotOptions::RESTRICTED) {
                    return Err(StateError::UnknownOption {
                        name: "can't change option: restricted".to_owned(),
                    });
                }
                self.set_extra_option("restricted", eff);
            }
            ZshOption::Extended("monitor") => {
                if eff && !self.interactive && !self.has_tty.unwrap_or(false) {
                    return Err(StateError::UnknownOption {
                        name: "can't change option: monitor".to_owned(),
                    });
                }
                self.set_extra_option("monitor", eff);
            }
            ZshOption::Extended(key) => self.set_extra_option(key, eff),
            _ => unreachable!("handled by try_set_bool_opt"),
        }
        Ok(())
    }

    fn read_resolved_base(&self, option: ZshOption) -> bool {
        if let Some(v) = self.try_get_bool_opt(option) {
            return v;
        }
        match option {
            ZshOption::NoMatch => self.extra_option(
                "nomatch",
                self.policy.glob_nomatch != NoMatchPolicy::KeepLiteral,
            ),
            ZshOption::NullGlob => self.policy.glob_nomatch == NoMatchPolicy::NullGlob,
            ZshOption::KshArrays => self.policy.array_base == ArrayBase::ZeroBased,
            ZshOption::RcExpandParam => {
                matches!(self.policy.concat_mode, ConcatMode::Cartesian { .. })
            }
            ZshOption::Aliases => self.syntax.alias_mode != AliasMode::Disabled,
            ZshOption::Extended("interactive") => self.interactive,
            ZshOption::Extended(key) => self
                .explicit_option(key)
                .unwrap_or_else(|| extended_option_default(key, self.interactive)),
            _ => unreachable!("handled by try_get_bool_opt"),
        }
    }
}

pub(crate) fn discover_system_fpath_dirs() -> Vec<SmallBytes> {
    let mut dirs = vec![
        SmallBytes::from("/usr/local/share/zsh/site-functions"),
        SmallBytes::from("/usr/share/zsh/site-functions"),
    ];
    if std::path::Path::new("/usr/share/zsh/vendor-functions").is_dir() {
        dirs.push(SmallBytes::from("/usr/share/zsh/vendor-functions"));
        if std::path::Path::new("/usr/share/zsh/vendor-completions").is_dir() {
            dirs.push(SmallBytes::from("/usr/share/zsh/vendor-completions"));
        }
    }
    let func_root = std::path::Path::new("/usr/share/zsh/functions");
    if func_root.is_dir() {
        let subdirs = sorted_child_dirs(func_root);
        if subdirs.is_empty() {
            dirs.push(SmallBytes::from("/usr/share/zsh/functions"));
        } else {
            for sub in subdirs {
                dirs.push(SmallBytes::from(sub.to_string_lossy().as_ref()));
                if sub
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| matches!(n, "Completion" | "VCS_Info"))
                {
                    for nested in sorted_child_dirs(&sub) {
                        dirs.push(SmallBytes::from(nested.to_string_lossy().as_ref()));
                    }
                }
            }
        }
    }
    dirs
}

fn sorted_child_dirs(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort_unstable();
    dirs
}
