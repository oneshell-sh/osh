//! Bash 5.x `shopt` option storage backed directly by fixed-width [`OptId`] bits in
//! [`osh_core::ShellOptions`] (word 3: never leaks into Zsh `$options` or `emulate`).

use osh_core::OptId;

use crate::shell_state::ShellState;

#[derive(Copy, Clone)]
struct ShoptSpec {
    name: &'static str,
    opt: OptId,
}

/// Supported Bash 5.x `shopt` options in strictly sorted ASCII order.
const BASH_SHOPT_SPECS: &[ShoptSpec] = &[
    ShoptSpec {
        name: "array_expand_once",
        opt: OptId::ShoptArrayExpandOnce,
    },
    ShoptSpec {
        name: "assoc_expand_once",
        opt: OptId::ShoptAssocExpandOnce,
    },
    ShoptSpec {
        name: "autocd",
        opt: OptId::ShoptAutocd,
    },
    ShoptSpec {
        name: "bash_source_fullpath",
        opt: OptId::ShoptBashSourceFullpath,
    },
    ShoptSpec {
        name: "cdable_vars",
        opt: OptId::ShoptCdableVars,
    },
    ShoptSpec {
        name: "cdspell",
        opt: OptId::ShoptCdspell,
    },
    ShoptSpec {
        name: "checkhash",
        opt: OptId::ShoptCheckhash,
    },
    ShoptSpec {
        name: "checkjobs",
        opt: OptId::ShoptCheckjobs,
    },
    ShoptSpec {
        name: "checkwinsize",
        opt: OptId::ShoptCheckwinsize,
    },
    ShoptSpec {
        name: "cmdhist",
        opt: OptId::ShoptCmdhist,
    },
    ShoptSpec {
        name: "compat31",
        opt: OptId::ShoptCompat31,
    },
    ShoptSpec {
        name: "compat32",
        opt: OptId::ShoptCompat32,
    },
    ShoptSpec {
        name: "compat40",
        opt: OptId::ShoptCompat40,
    },
    ShoptSpec {
        name: "compat41",
        opt: OptId::ShoptCompat41,
    },
    ShoptSpec {
        name: "compat42",
        opt: OptId::ShoptCompat42,
    },
    ShoptSpec {
        name: "compat43",
        opt: OptId::ShoptCompat43,
    },
    ShoptSpec {
        name: "compat44",
        opt: OptId::ShoptCompat44,
    },
    ShoptSpec {
        name: "complete_fullquote",
        opt: OptId::ShoptCompleteFullquote,
    },
    ShoptSpec {
        name: "direxpand",
        opt: OptId::ShoptDirexpand,
    },
    ShoptSpec {
        name: "dirspell",
        opt: OptId::ShoptDirspell,
    },
    ShoptSpec {
        name: "dotglob",
        opt: OptId::GlobDots,
    },
    ShoptSpec {
        name: "execfail",
        opt: OptId::ShoptExecfail,
    },
    ShoptSpec {
        name: "expand_aliases",
        opt: OptId::Aliases,
    },
    ShoptSpec {
        name: "extdebug",
        opt: OptId::ShoptExtdebug,
    },
    ShoptSpec {
        name: "extglob",
        opt: OptId::KshGlob,
    },
    ShoptSpec {
        name: "extquote",
        opt: OptId::ShoptExtquote,
    },
    ShoptSpec {
        name: "failglob",
        opt: OptId::ShoptFailglob,
    },
    ShoptSpec {
        name: "force_fignore",
        opt: OptId::ShoptForceFignore,
    },
    ShoptSpec {
        name: "globasciiranges",
        opt: OptId::ShoptGlobasciiranges,
    },
    ShoptSpec {
        name: "globskipdots",
        opt: OptId::ShoptGlobskipdots,
    },
    ShoptSpec {
        name: "globstar",
        opt: OptId::GlobStar,
    },
    ShoptSpec {
        name: "gnu_errfmt",
        opt: OptId::ShoptGnuErrfmt,
    },
    ShoptSpec {
        name: "histappend",
        opt: OptId::ShoptHistappend,
    },
    ShoptSpec {
        name: "histreedit",
        opt: OptId::ShoptHistreedit,
    },
    ShoptSpec {
        name: "histverify",
        opt: OptId::ShoptHistverify,
    },
    ShoptSpec {
        name: "hostcomplete",
        opt: OptId::ShoptHostcomplete,
    },
    ShoptSpec {
        name: "huponexit",
        opt: OptId::ShoptHuponexit,
    },
    ShoptSpec {
        name: "inherit_errexit",
        opt: OptId::ShoptInheritErrexit,
    },
    ShoptSpec {
        name: "interactive_comments",
        opt: OptId::InteractiveComments,
    },
    ShoptSpec {
        name: "lastpipe",
        opt: OptId::LastPipe,
    },
    ShoptSpec {
        name: "lithist",
        opt: OptId::ShoptLithist,
    },
    ShoptSpec {
        name: "localvar_inherit",
        opt: OptId::ShoptLocalvarInherit,
    },
    ShoptSpec {
        name: "localvar_unset",
        opt: OptId::ShoptLocalvarUnset,
    },
    ShoptSpec {
        name: "login_shell",
        opt: OptId::ShoptLoginShell,
    },
    ShoptSpec {
        name: "mailwarn",
        opt: OptId::ShoptMailwarn,
    },
    ShoptSpec {
        name: "no_empty_cmd_completion",
        opt: OptId::ShoptNoEmptyCmdCompletion,
    },
    ShoptSpec {
        name: "nocaseglob",
        opt: OptId::CaseGlob,
    },
    ShoptSpec {
        name: "nocasematch",
        opt: OptId::ShoptNocasematch,
    },
    ShoptSpec {
        name: "noexpand_translation",
        opt: OptId::ShoptNoexpandTranslation,
    },
    ShoptSpec {
        name: "nullglob",
        opt: OptId::ShoptNullglob,
    },
    ShoptSpec {
        name: "patsub_replacement",
        opt: OptId::ShoptPatsubReplacement,
    },
    ShoptSpec {
        name: "progcomp",
        opt: OptId::ShoptProgcomp,
    },
    ShoptSpec {
        name: "progcomp_alias",
        opt: OptId::ShoptProgcompAlias,
    },
    ShoptSpec {
        name: "promptvars",
        opt: OptId::ShoptPromptvars,
    },
    ShoptSpec {
        name: "restricted_shell",
        opt: OptId::ShoptRestrictedShell,
    },
    ShoptSpec {
        name: "shift_verbose",
        opt: OptId::ShoptShiftVerbose,
    },
    ShoptSpec {
        name: "sourcepath",
        opt: OptId::ShoptSourcepath,
    },
    ShoptSpec {
        name: "varredir_close",
        opt: OptId::ShoptVarredirClose,
    },
    ShoptSpec {
        name: "xpg_echo",
        opt: OptId::ShoptXpgEcho,
    },
];

/// Mutually exclusive Bash compatibility-level `shopt` options (`compat31..compat44`).
const BASH_COMPAT_OPTS: &[OptId] = &[
    OptId::ShoptCompat31,
    OptId::ShoptCompat32,
    OptId::ShoptCompat40,
    OptId::ShoptCompat41,
    OptId::ShoptCompat42,
    OptId::ShoptCompat43,
    OptId::ShoptCompat44,
];

fn lookup_shopt(name: &str) -> Option<&'static ShoptSpec> {
    BASH_SHOPT_SPECS
        .binary_search_by_key(&name, |s| s.name)
        .ok()
        .map(|idx| &BASH_SHOPT_SPECS[idx])
}

impl ShellState {
    fn clear_bash_compat_opts(&mut self) {
        for &opt in BASH_COMPAT_OPTS {
            self.core.options.set_explicit(opt, false);
        }
    }

    /// Parses a `BASH_COMPAT` value into its corresponding `compat31..44` option,
    /// `None` for `5.0..5.3` or empty string, or an error message if out of range.
    ///
    /// # Errors
    ///
    /// Returns an error message when `raw` is not empty or a recognized version in `3.1..=5.3`.
    pub fn parse_bash_compat(raw: &[u8]) -> Result<Option<OptId>, String> {
        match raw {
            b"" | b"5.0" | b"50" | b"5.1" | b"51" | b"5.2" | b"52" | b"5.3" | b"53" => Ok(None),
            b"3.1" | b"31" => Ok(Some(OptId::ShoptCompat31)),
            b"3.2" | b"32" => Ok(Some(OptId::ShoptCompat32)),
            b"4.0" | b"40" => Ok(Some(OptId::ShoptCompat40)),
            b"4.1" | b"41" => Ok(Some(OptId::ShoptCompat41)),
            b"4.2" | b"42" => Ok(Some(OptId::ShoptCompat42)),
            b"4.3" | b"43" => Ok(Some(OptId::ShoptCompat43)),
            b"4.4" | b"44" => Ok(Some(OptId::ShoptCompat44)),
            _ => Err(format!(
                "{}: compatibility value out of range",
                String::from_utf8_lossy(raw)
            )),
        }
    }

    /// Synchronizes `compat31..44` options from a `BASH_COMPAT` string value.
    ///
    /// Accepts dotted and undotted forms from `3.1`/`31` through `5.3`/`53`, plus empty string.
    /// Versions `3.1..=4.4` enable the matching `compat*` bit and clear all others;
    /// versions `5.0..=5.3` and empty string clear all `compat31..44` bits.
    /// Invalid values clear all `compat31..44` bits and return an error.
    ///
    /// # Errors
    ///
    /// Returns an error message when `raw` is invalid or out of range.
    pub fn set_bash_compat_from_str(&mut self, raw: &[u8]) -> Result<(), String> {
        let target = Self::parse_bash_compat(raw);
        self.clear_bash_compat_opts();
        if let Some(opt) = target? {
            self.core.options.set_explicit(opt, true);
        }
        Ok(())
    }
    /// Returns `true` when Bash `shopt -s nocasematch` is enabled.
    #[inline]
    #[must_use]
    pub const fn bash_nocasematch(&self) -> bool {
        self.core.options.bash_nocasematch()
    }

    /// Returns `true` when Bash `shopt -s xpg_echo` is enabled.
    #[inline]
    #[must_use]
    pub const fn bash_xpg_echo(&self) -> bool {
        self.core.options.bash_xpg_echo()
    }

    /// Every `shopt` option name in sorted order.
    pub fn list_bash_shopt_names() -> impl Iterator<Item = &'static str> {
        BASH_SHOPT_SPECS.iter().map(|spec| spec.name)
    }

    /// Queries the current boolean state of a Bash `shopt` option, or `None` if unknown.
    #[must_use]
    pub fn get_bash_shopt(&self, name: &str) -> Option<bool> {
        let spec = lookup_shopt(name)?;
        let raw = self.core.options.get(spec.opt);
        Some(if spec.opt == OptId::CaseGlob {
            !raw
        } else {
            raw
        })
    }

    /// Sets a Bash `shopt` option directly inside [`crate::CoreState::options`].
    ///
    /// # Errors
    ///
    /// Returns an error message when `name` is not a recognized Bash `shopt` option.
    pub fn set_bash_shopt(&mut self, name: &str, value: bool) -> Result<(), String> {
        let Some(spec) = lookup_shopt(name) else {
            return Err(format!("{name}: invalid shell option name"));
        };
        match spec.opt {
            OptId::ShoptRestrictedShell if !value => return Ok(()),
            OptId::CaseGlob => self.core.options.set_explicit(OptId::CaseGlob, !value),
            OptId::ShoptNocasematch => {
                self.core
                    .options
                    .set_explicit(OptId::ShoptNocasematch, value);
                self.core.options.set_explicit(OptId::CaseMatch, !value);
            }
            OptId::ShoptExtdebug => {
                self.core.options.set_explicit(OptId::ShoptExtdebug, value);
                self.core.options.set_explicit(OptId::BashErrTrace, value);
                self.core.options.set_explicit(OptId::BashFuncTrace, value);
            }
            opt if BASH_COMPAT_OPTS.contains(&opt) => {
                if value {
                    self.clear_bash_compat_opts();
                }
                self.core.options.set_explicit(opt, value);
            }
            opt => self.core.options.set_explicit(opt, value),
        }
        Ok(())
    }

    /// Returns all Bash `shopt` options and their current boolean states in sorted order.
    #[must_use]
    pub fn list_bash_shopts(&self) -> Vec<(&'static str, bool)> {
        BASH_SHOPT_SPECS
            .iter()
            .map(|spec| (spec.name, self.get_bash_shopt(spec.name).unwrap_or(false)))
            .collect()
    }

    /// Saves the current shell option state on the innermost function frame (`local -` in Bash)
    /// so any subsequent `set -o`/`set -f`/`set -e` changes are restored upon function return.
    ///
    /// Returns `false` if called outside of any active function frame.
    pub fn enable_bash_local_options(&mut self) -> bool {
        let options = self.save_options();
        let mut found = false;
        for frame in self.core.scopes.frames.iter_mut().rev() {
            if let crate::scope::ScopeKind::Function {
                ref mut saved_options,
                ..
            } = frame.kind
            {
                **saved_options = options;
                found = true;
                break;
            }
        }
        if found {
            self.core.options.set_explicit(OptId::LocalOptions, true);
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use osh_core::{DialectId, NoMatchPolicy};

    use super::*;

    #[test]
    fn shopt_table_is_sorted_and_syncs_state() {
        assert!(BASH_SHOPT_SPECS.windows(2).all(|w| w[0].name < w[1].name));
        let mut st = ShellState::new(DialectId::Bash, false);
        assert_eq!(st.get_bash_shopt("extglob"), Some(false));
        st.set_bash_shopt("extglob", true).unwrap();
        assert!(st.core.options.get(OptId::KshGlob));
        assert_eq!(st.get_bash_shopt("extglob"), Some(true));

        st.set_bash_shopt("nullglob", true).unwrap();
        assert_eq!(st.core.options.glob_nomatch(), NoMatchPolicy::NullGlob);
        st.set_bash_shopt("failglob", true).unwrap();
        assert_eq!(st.core.options.glob_nomatch(), NoMatchPolicy::Error);
        st.set_bash_shopt("failglob", false).unwrap();
        assert_eq!(st.core.options.glob_nomatch(), NoMatchPolicy::NullGlob);

        st.set_bash_shopt("nocasematch", true).unwrap();
        assert!(st.bash_nocasematch());
        assert!(!st.core.options.get(OptId::CaseMatch));
        assert!(st.set_bash_shopt("not_a_real_opt", true).is_err());
    }

    #[test]
    fn compat_opts_are_mutually_exclusive_and_parse_bash_compat() {
        let mut st = ShellState::new(DialectId::Bash, false);
        st.set_bash_shopt("compat42", true).unwrap();
        assert_eq!(st.get_bash_shopt("compat42"), Some(true));
        st.set_bash_shopt("compat32", true).unwrap();
        assert_eq!(st.get_bash_shopt("compat42"), Some(false));
        assert_eq!(st.get_bash_shopt("compat32"), Some(true));

        // Disabling a non-active compat option leaves the active one enabled.
        st.set_bash_shopt("compat42", false).unwrap();
        assert_eq!(st.get_bash_shopt("compat32"), Some(true));

        st.set_bash_compat_from_str(b"4.4").unwrap();
        assert_eq!(st.get_bash_shopt("compat32"), Some(false));
        assert_eq!(st.get_bash_shopt("compat44"), Some(true));

        // Invalid values return error and clear all compat31..44 bits (GNU Bash 5.3).
        assert!(st.set_bash_compat_from_str(b"bad").is_err());
        assert_eq!(st.get_bash_shopt("compat44"), Some(false));
        st.set_bash_compat_from_str(b"4.4").unwrap();
        assert!(st.set_bash_compat_from_str(b"5.4").is_err());
        assert_eq!(st.get_bash_shopt("compat44"), Some(false));
        st.set_bash_compat_from_str(b"4.4").unwrap();
        assert!(st.set_bash_compat_from_str(b"3.0").is_err());
        assert_eq!(st.get_bash_shopt("compat44"), Some(false));

        // 5.x and empty string clear all compat31..44 bits.
        st.set_bash_compat_from_str(b"5.3").unwrap();
        assert_eq!(st.get_bash_shopt("compat44"), Some(false));
        st.set_bash_compat_from_str(b"41").unwrap();
        assert_eq!(st.get_bash_shopt("compat41"), Some(true));
        st.set_bash_compat_from_str(b"").unwrap();
        assert_eq!(st.get_bash_shopt("compat41"), Some(false));
    }
}
