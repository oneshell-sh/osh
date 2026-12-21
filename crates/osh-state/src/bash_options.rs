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

fn lookup_shopt(name: &str) -> Option<&'static ShoptSpec> {
    BASH_SHOPT_SPECS
        .binary_search_by_key(&name, |s| s.name)
        .ok()
        .map(|idx| &BASH_SHOPT_SPECS[idx])
}

impl ShellState {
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
}
