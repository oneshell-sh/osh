//! Bash 5.x `shopt` option storage and synchronization on [`ShellState`].
//!
//! Stores Bash-only `shopt` flags inside `ShellState::extra_options` under a dedicated
//! `bash_shopt:` key prefix so `ShellState` gains zero cold-startup overhead, inherits O(1)
//! copy-on-write subshell cloning (`fork_logical`), and never leaks keys into Zsh `$options`.

use std::sync::Arc;

use osh_core::{AliasMode, DialectId, NoMatchPolicy, SmallBytes};

use crate::hot_options::HotOptions;
use crate::shell_state::ShellState;

const SHOPT_KEY_PREFIX: &[u8] = b"bash_shopt:";

/// Backing mechanism for a Bash 5.x `shopt` option.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
enum ShoptBacking {
    ExtGlob,
    NullGlob,
    FailGlob,
    DotGlob,
    GlobStar,
    NoCaseGlob,
    NoCaseMatch,
    ExpandAliases,
    LastPipe,
    InteractiveComments,
    XpgEcho,
    InheritErrexit,
    Tracked(bool),
}

#[derive(Copy, Clone)]
struct ShoptSpec {
    name: &'static str,
    backing: ShoptBacking,
}

/// Supported Bash 5.x `shopt` options in strictly sorted ASCII order.
const BASH_SHOPT_SPECS: &[ShoptSpec] = &[
    ShoptSpec {
        name: "array_expand_once",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "assoc_expand_once",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "autocd",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "bash_source_fullpath",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "cdable_vars",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "cdspell",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "checkhash",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "checkjobs",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "checkwinsize",
        backing: ShoptBacking::Tracked(true),
    },
    ShoptSpec {
        name: "cmdhist",
        backing: ShoptBacking::Tracked(true),
    },
    ShoptSpec {
        name: "compat31",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "compat32",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "compat40",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "compat41",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "compat42",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "compat43",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "compat44",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "complete_fullquote",
        backing: ShoptBacking::Tracked(true),
    },
    ShoptSpec {
        name: "direxpand",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "dirspell",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "dotglob",
        backing: ShoptBacking::DotGlob,
    },
    ShoptSpec {
        name: "execfail",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "expand_aliases",
        backing: ShoptBacking::ExpandAliases,
    },
    ShoptSpec {
        name: "extdebug",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "extglob",
        backing: ShoptBacking::ExtGlob,
    },
    ShoptSpec {
        name: "extquote",
        backing: ShoptBacking::Tracked(true),
    },
    ShoptSpec {
        name: "failglob",
        backing: ShoptBacking::FailGlob,
    },
    ShoptSpec {
        name: "force_fignore",
        backing: ShoptBacking::Tracked(true),
    },
    ShoptSpec {
        name: "globasciiranges",
        backing: ShoptBacking::Tracked(true),
    },
    ShoptSpec {
        name: "globskipdots",
        backing: ShoptBacking::Tracked(true),
    },
    ShoptSpec {
        name: "globstar",
        backing: ShoptBacking::GlobStar,
    },
    ShoptSpec {
        name: "gnu_errfmt",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "histappend",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "histreedit",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "histverify",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "hostcomplete",
        backing: ShoptBacking::Tracked(true),
    },
    ShoptSpec {
        name: "huponexit",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "inherit_errexit",
        backing: ShoptBacking::InheritErrexit,
    },
    ShoptSpec {
        name: "interactive_comments",
        backing: ShoptBacking::InteractiveComments,
    },
    ShoptSpec {
        name: "lastpipe",
        backing: ShoptBacking::LastPipe,
    },
    ShoptSpec {
        name: "lithist",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "localvar_inherit",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "localvar_unset",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "login_shell",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "mailwarn",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "no_empty_cmd_completion",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "nocaseglob",
        backing: ShoptBacking::NoCaseGlob,
    },
    ShoptSpec {
        name: "nocasematch",
        backing: ShoptBacking::NoCaseMatch,
    },
    ShoptSpec {
        name: "noexpand_translation",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "nullglob",
        backing: ShoptBacking::NullGlob,
    },
    ShoptSpec {
        name: "patsub_replacement",
        backing: ShoptBacking::Tracked(true),
    },
    ShoptSpec {
        name: "progcomp",
        backing: ShoptBacking::Tracked(true),
    },
    ShoptSpec {
        name: "progcomp_alias",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "promptvars",
        backing: ShoptBacking::Tracked(true),
    },
    ShoptSpec {
        name: "restricted_shell",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "shift_verbose",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "sourcepath",
        backing: ShoptBacking::Tracked(true),
    },
    ShoptSpec {
        name: "varredir_close",
        backing: ShoptBacking::Tracked(false),
    },
    ShoptSpec {
        name: "xpg_echo",
        backing: ShoptBacking::XpgEcho,
    },
];

fn shopt_key(name: &str) -> SmallBytes {
    let mut buf = Vec::with_capacity(SHOPT_KEY_PREFIX.len() + name.len());
    buf.extend_from_slice(SHOPT_KEY_PREFIX);
    buf.extend_from_slice(name.as_bytes());
    SmallBytes::from(buf)
}

fn lookup_shopt(name: &str) -> Option<&'static ShoptSpec> {
    BASH_SHOPT_SPECS
        .binary_search_by_key(&name, |s| s.name)
        .ok()
        .map(|idx| &BASH_SHOPT_SPECS[idx])
}

impl ShellState {
    fn get_shopt_raw(&self, name: &str, default_val: bool) -> bool {
        if self.extra_options.is_empty() {
            return default_val;
        }
        let key = shopt_key(name);
        self.extra_options.get(&key).copied().unwrap_or(default_val)
    }

    fn set_shopt_raw(&mut self, name: &str, value: bool) {
        let key = shopt_key(name);
        Arc::make_mut(&mut self.extra_options).insert(key, value);
    }

    /// Returns `true` when Bash `shopt -s nocasematch` is enabled.
    #[inline]
    #[must_use]
    pub fn bash_nocasematch(&self) -> bool {
        self.get_shopt_raw("nocasematch", false)
    }

    /// Returns `true` when Bash `shopt -s xpg_echo` is enabled.
    #[inline]
    #[must_use]
    pub fn bash_xpg_echo(&self) -> bool {
        self.get_shopt_raw("xpg_echo", false)
    }

    /// Queries the current boolean state of a Bash `shopt` option, or `None` if unknown.
    #[must_use]
    pub fn get_bash_shopt(&self, name: &str) -> Option<bool> {
        let spec = lookup_shopt(name)?;
        Some(match spec.backing {
            ShoptBacking::ExtGlob => self.syntax.ksh_glob,
            ShoptBacking::NullGlob => self.get_shopt_raw(
                "nullglob",
                self.policy.glob_nomatch == NoMatchPolicy::NullGlob,
            ),
            ShoptBacking::FailGlob => {
                self.get_shopt_raw("failglob", self.policy.glob_nomatch == NoMatchPolicy::Error)
            }
            ShoptBacking::DotGlob => self.policy.glob_dot,
            ShoptBacking::GlobStar => self.policy.glob_star,
            ShoptBacking::NoCaseGlob => self.policy.glob_nocase,
            ShoptBacking::NoCaseMatch => self.get_shopt_raw("nocasematch", false),
            ShoptBacking::ExpandAliases => self.syntax.alias_mode != AliasMode::Disabled,
            ShoptBacking::LastPipe => self.policy.lastpipe,
            ShoptBacking::InteractiveComments => self.syntax.interactive_comments,
            ShoptBacking::XpgEcho => self.get_shopt_raw("xpg_echo", false),
            ShoptBacking::InheritErrexit => self.get_shopt_raw("inherit_errexit", false),
            ShoptBacking::Tracked(def) => self.get_shopt_raw(spec.name, def),
        })
    }

    /// Sets a Bash `shopt` option, synchronizing `syntax`, `policy`, and `hot_opts`.
    ///
    /// # Errors
    ///
    /// Returns an error message when `name` is not a recognized Bash `shopt` option.
    pub fn set_bash_shopt(&mut self, name: &str, value: bool) -> Result<(), String> {
        let Some(spec) = lookup_shopt(name) else {
            return Err(format!("{name}: invalid shell option name"));
        };
        match spec.backing {
            ShoptBacking::ExtGlob => {
                self.syntax.ksh_glob = value;
            }
            ShoptBacking::NullGlob => {
                self.set_shopt_raw("nullglob", value);
                self.sync_bash_nomatch_policy();
            }
            ShoptBacking::FailGlob => {
                self.set_shopt_raw("failglob", value);
                self.sync_bash_nomatch_policy();
            }
            ShoptBacking::DotGlob => {
                self.policy_mut().glob_dot = value;
            }
            ShoptBacking::GlobStar => {
                self.policy_mut().glob_star = value;
            }
            ShoptBacking::NoCaseGlob => {
                self.policy_mut().glob_nocase = value;
            }
            ShoptBacking::NoCaseMatch => {
                self.set_shopt_raw("nocasematch", value);
                self.hot_opts.set(HotOptions::CASE_MATCH, !value);
            }
            ShoptBacking::ExpandAliases => {
                self.syntax.alias_mode = if value {
                    if self.policy.dialect == DialectId::Zsh {
                        AliasMode::GlobalAndSuffix
                    } else {
                        AliasMode::CommandPosition
                    }
                } else {
                    AliasMode::Disabled
                };
            }
            ShoptBacking::LastPipe => {
                self.policy_mut().lastpipe = value;
            }
            ShoptBacking::InteractiveComments => {
                self.syntax.interactive_comments = value;
            }
            ShoptBacking::XpgEcho => {
                self.set_shopt_raw("xpg_echo", value);
            }
            ShoptBacking::InheritErrexit => {
                self.set_shopt_raw("inherit_errexit", value);
            }
            ShoptBacking::Tracked(_) => {
                self.set_shopt_raw(spec.name, value);
                if spec.name == "extdebug" {
                    let options = Arc::make_mut(&mut self.extra_options);
                    options.insert(SmallBytes::from("errtrace"), value);
                    options.insert(SmallBytes::from("functrace"), value);
                }
            }
        }
        Ok(())
    }

    fn sync_bash_nomatch_policy(&mut self) {
        // In Bash 5.x, `failglob` takes precedence over `nullglob` when both are enabled.
        let failglob = self.get_shopt_raw("failglob", false);
        let nullglob = self.get_shopt_raw("nullglob", false);
        let nomatch = if failglob {
            NoMatchPolicy::Error
        } else if nullglob {
            NoMatchPolicy::NullGlob
        } else {
            NoMatchPolicy::KeepLiteral
        };
        self.policy_mut().glob_nomatch = nomatch;
        self.hot_opts
            .set(HotOptions::NO_MATCH, nomatch != NoMatchPolicy::KeepLiteral);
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
        let cur_policy = Arc::clone(&self.policy);
        let cur_syntax = self.syntax;
        let cur_prompt_subst = self.prompt_subst;
        let cur_no_exec = self.no_exec;
        let cur_hot_opts = self.hot_opts;
        let cur_extra = (!self.extra_options.is_empty()).then(|| Arc::clone(&self.extra_options));
        let mut found = false;
        for frame in self.scopes.frames.iter_mut().rev() {
            if let crate::scope::ScopeKind::Function {
                ref mut saved_policy,
                ref mut saved_syntax,
                ref mut saved_prompt_subst,
                ref mut saved_no_exec,
                ref mut saved_extra_options,
                ref mut saved_hot_opts,
                ..
            } = frame.kind
            {
                *saved_policy = Some(cur_policy);
                *saved_syntax = Some(cur_syntax);
                *saved_prompt_subst = cur_prompt_subst;
                *saved_no_exec = cur_no_exec;
                *saved_extra_options = cur_extra;
                *saved_hot_opts = cur_hot_opts;
                found = true;
                break;
            }
        }
        if found {
            self.policy_mut().local_options = true;
        }
        found
    }
    /// Switches `policy`, `syntax`, and `hot_opts` to `target` defaults (used for cross-dialect
    /// sourcing and cross-dialect function calls), returning the previous runtime tuple.
    pub fn switch_dialect_runtime(
        &mut self,
        target: DialectId,
    ) -> (
        Arc<osh_core::SemanticsPolicy>,
        osh_core::SyntaxOptions,
        HotOptions,
    ) {
        let prev = (Arc::clone(&self.policy), self.syntax, self.hot_opts);
        self.policy = Arc::new(osh_core::SemanticsPolicy::for_dialect(target));
        self.syntax = osh_core::SyntaxOptions::for_dialect(target, self.interactive);
        self.hot_opts = HotOptions::for_dialect(target, self.interactive);
        self.scopes.allexport = self.hot_opt(HotOptions::ALL_EXPORT);
        prev
    }

    /// Restores `(policy, syntax, hot_opts)` saved by [`Self::switch_dialect_runtime`].
    pub fn restore_dialect_runtime(
        &mut self,
        saved: (
            Arc<osh_core::SemanticsPolicy>,
            osh_core::SyntaxOptions,
            HotOptions,
        ),
    ) {
        self.policy = saved.0;
        self.syntax = saved.1;
        self.hot_opts = saved.2;
        self.scopes.allexport = self.hot_opt(HotOptions::ALL_EXPORT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shopt_table_is_sorted_and_syncs_state() {
        assert!(BASH_SHOPT_SPECS.windows(2).all(|w| w[0].name < w[1].name));
        let mut st = ShellState::new(DialectId::Bash, false);
        assert_eq!(st.get_bash_shopt("extglob"), Some(false));
        st.set_bash_shopt("extglob", true).unwrap();
        assert!(st.syntax.ksh_glob);
        assert_eq!(st.get_bash_shopt("extglob"), Some(true));

        st.set_bash_shopt("nullglob", true).unwrap();
        assert_eq!(st.policy.glob_nomatch, NoMatchPolicy::NullGlob);
        st.set_bash_shopt("failglob", true).unwrap();
        assert_eq!(st.policy.glob_nomatch, NoMatchPolicy::Error);
        st.set_bash_shopt("failglob", false).unwrap();
        assert_eq!(st.policy.glob_nomatch, NoMatchPolicy::NullGlob);

        st.set_bash_shopt("nocasematch", true).unwrap();
        assert!(st.bash_nocasematch());
        assert!(st.set_bash_shopt("not_a_real_opt", true).is_err());
    }
}
