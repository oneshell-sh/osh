use std::sync::Arc;

use osh_core::{
    AliasMode, ArrayBase, ConcatMode, DialectId, ExitStatus, Interner, NoMatchPolicy, NulFreeBytes,
    NulPolicy, Pid, ScopeLookupMode, SemanticsPolicy, SmallBytes, Symbol, SyntaxOptions,
};
use rustc_hash::FxHashMap;

use crate::scope::{ScopeFrame, ScopeKind, ScopeStack, StateError};
use crate::tables::{AliasTable, FuncTable, JobTable, ModuleRegistry, TrapTable, ZshHookTable};

/// Default recursion limit for shell function calls (matches Zsh `FUNCNEST` safety guard).
pub const DEFAULT_MAX_CALL_DEPTH: u32 = 1000;

/// Canonical Zsh option identifiers backed by [`SemanticsPolicy`], [`SyntaxOptions`], or
/// [`ShellState`].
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
}

/// Result of normalizing a Zsh option name with case- and underscore-insensitivity plus
/// optional single `no` prefix negation.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct ResolvedOption {
    pub option: ZshOption,
    pub negated: bool,
}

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
    if let Some(option) = lookup_canonical_option(&normalized) {
        return Some(ResolvedOption {
            option,
            negated: false,
        });
    }
    if let Some(stripped) = normalized.strip_prefix("no")
        && let Some(option) = lookup_canonical_option(stripped)
    {
        return Some(ResolvedOption {
            option,
            negated: true,
        });
    }
    None
}

fn lookup_canonical_option(normalized: &str) -> Option<ZshOption> {
    match normalized {
        "shwordsplit" => Some(ZshOption::ShWordSplit),
        "globsubst" => Some(ZshOption::GlobSubst),
        "nomatch" => Some(ZshOption::NoMatch),
        "nullglob" => Some(ZshOption::NullGlob),
        "globdots" => Some(ZshOption::GlobDots),
        "globstarshort" | "globstar" => Some(ZshOption::GlobStar),
        "caseglob" => Some(ZshOption::CaseGlob),
        "ksharrays" => Some(ZshOption::KshArrays),
        "kshglob" => Some(ZshOption::KshGlob),
        "localoptions" => Some(ZshOption::LocalOptions),
        "localtraps" => Some(ZshOption::LocalTraps),
        "multios" => Some(ZshOption::Multios),
        "extendedglob" => Some(ZshOption::ExtendedGlob),
        "rcquotes" => Some(ZshOption::RcQuotes),
        "shortloops" => Some(ZshOption::ShortLoops),
        "interactivecomments" => Some(ZshOption::InteractiveComments),
        "ignorebraces" => Some(ZshOption::IgnoreBraces),
        "errexit" => Some(ZshOption::ErrExit),
        "unset" => Some(ZshOption::Unset),
        "pipefail" => Some(ZshOption::PipeFail),
        "clobber" => Some(ZshOption::Clobber),
        "rcexpandparam" => Some(ZshOption::RcExpandParam),
        "promptsubst" => Some(ZshOption::PromptSubst),
        "shnullcmd" => Some(ZshOption::ShNullCmd),
        "aliases" => Some(ZshOption::Aliases),
        _ => None,
    }
}

/// Complete, instantiable shell runtime state with zero process-global mutable state.
///
/// Cold construction via [`Self::new`] performs minimal allocations and no I/O so
/// non-interactive `-fc ':'` startups stay sub-millisecond.
#[derive(Clone, Debug)]
pub struct ShellState {
    pub interner: Arc<Interner>,
    pub scopes: ScopeStack,
    pub syntax: SyntaxOptions,
    pub policy: Arc<SemanticsPolicy>,
    pub aliases: Arc<AliasTable>,
    pub functions: Arc<FuncTable>,
    pub path_cache: FxHashMap<Symbol, NulFreeBytes>,
    pub traps: TrapTable,
    pub hooks: ZshHookTable,
    pub jobs: JobTable,
    pub modules: ModuleRegistry,
    pub dir_stack: Vec<SmallBytes>,
    pub fpath: Vec<SmallBytes>,
    pub last_status: ExitStatus,
    pub pipestatus: Vec<ExitStatus>,
    pub last_bg_pid: Option<Pid>,
    pub subshell_depth: u32,
    pub max_call_depth: u32,
    pub interactive: bool,
    pub prompt_subst: bool,
}

impl Default for ShellState {
    fn default() -> Self {
        Self::new(DialectId::Zsh, false)
    }
}

impl ShellState {
    /// Creates a minimal, lazily initialized shell state for `dialect` and `interactive`.
    #[must_use]
    pub fn new(dialect: DialectId, interactive: bool) -> Self {
        Self {
            interner: Arc::new(Interner::new()),
            scopes: ScopeStack::new(),
            syntax: SyntaxOptions::for_dialect(dialect, interactive),
            policy: Arc::new(SemanticsPolicy::for_dialect(dialect)),
            aliases: Arc::new(AliasTable::new()),
            functions: Arc::new(FuncTable::new()),
            path_cache: FxHashMap::default(),
            traps: TrapTable::new(),
            hooks: ZshHookTable::new(),
            jobs: JobTable::new(),
            modules: ModuleRegistry::new(),
            dir_stack: Vec::new(),
            fpath: Vec::new(),
            last_status: ExitStatus::SUCCESS,
            pipestatus: Vec::new(),
            last_bg_pid: None,
            subshell_depth: 0,
            max_call_depth: DEFAULT_MAX_CALL_DEPTH,
            interactive,
            prompt_subst: false,
        }
    }

    /// Creates a Zsh non-interactive shell state seeded with exported environment pairs.
    #[must_use]
    pub fn from_env_pairs(pairs: &[(SmallBytes, SmallBytes)]) -> Self {
        Self::from_env_pairs_with(DialectId::Zsh, false, pairs)
    }

    /// Creates a shell state for `dialect`/`interactive` seeded with exported environment pairs.
    #[must_use]
    pub fn from_env_pairs_with(
        dialect: DialectId,
        interactive: bool,
        pairs: &[(SmallBytes, SmallBytes)],
    ) -> Self {
        let mut state = Self::new(dialect, interactive);
        let strip_nul = state.policy.nul_in_scalar == NulPolicy::StripSilent;
        let interner = Arc::make_mut(&mut state.interner);
        for (key, val) in pairs {
            if key.is_empty() {
                continue;
            }
            let sym = interner.intern(key.as_bytes());
            let clean_val = if strip_nul && val.as_bytes().contains(&0) {
                let bytes: Vec<u8> = val.as_bytes().iter().copied().filter(|&b| b != 0).collect();
                SmallBytes::from(bytes)
            } else {
                val.clone()
            };
            state.scopes.seed_global_env(sym, clean_val);
        }
        state
    }

    /// Creates an isolated logical subshell clone sharing immutable `Arc` tables via O(1)
    /// copy-on-write and incrementing `subshell_depth`.
    #[must_use]
    pub fn fork_logical(&self) -> Self {
        let mut child = self.clone();
        child.subshell_depth = child.subshell_depth.saturating_add(1);
        child
    }

    /// Interns a raw byte slice in this shell's [`Interner`].
    pub fn intern(&mut self, bytes: &[u8]) -> Symbol {
        Arc::make_mut(&mut self.interner).intern(bytes)
    }

    /// Interns a UTF-8 identifier in this shell's [`Interner`].
    pub fn intern_str(&mut self, s: &str) -> Symbol {
        Arc::make_mut(&mut self.interner).intern_str(s)
    }

    /// Returns a copy-on-write mutable handle to the alias table.
    pub fn aliases_mut(&mut self) -> &mut AliasTable {
        Arc::make_mut(&mut self.aliases)
    }

    /// Returns a copy-on-write mutable handle to the function table.
    pub fn functions_mut(&mut self) -> &mut FuncTable {
        Arc::make_mut(&mut self.functions)
    }

    /// Returns a copy-on-write mutable handle to the active semantics policy.
    pub fn policy_mut(&mut self) -> &mut SemanticsPolicy {
        Arc::make_mut(&mut self.policy)
    }

    /// Pushes a function scope frame, snapshotting options and traps for `LOCAL_OPTIONS`
    /// and `LOCAL_TRAPS` restoration on exit.
    pub fn push_function_frame(
        &mut self,
        name: Symbol,
        dialect: DialectId,
        positional: Vec<SmallBytes>,
    ) {
        let lexical_barrier =
            dialect == DialectId::Fish || self.policy.scope_mode == ScopeLookupMode::Lexical;
        let frame = ScopeFrame::new(ScopeKind::Function {
            name,
            dialect,
            positional,
            saved_policy: Some(Arc::clone(&self.policy)),
            saved_syntax: Some(self.syntax),
            saved_traps: Some(self.traps.clone()),
            lexical_barrier,
        });
        self.scopes.push_frame(frame);
    }

    /// Pops the current function scope frame and restores saved options/traps if
    /// `LOCAL_OPTIONS` / `LOCAL_TRAPS` is enabled.
    pub fn pop_function_frame(&mut self) -> Option<ScopeFrame> {
        let popped = self.scopes.pop_frame()?;
        if let ScopeKind::Function {
            ref saved_policy,
            saved_syntax,
            ref saved_traps,
            ..
        } = popped.kind
        {
            let restore_options = self.policy.local_options;
            let restore_traps = self.policy.local_traps;
            if restore_options {
                if let Some(policy) = saved_policy {
                    self.policy = Arc::clone(policy);
                }
                if let Some(syntax) = saved_syntax {
                    self.syntax = syntax;
                }
            }
            if restore_traps && let Some(traps) = saved_traps {
                self.traps = traps.clone();
            }
        }
        Some(popped)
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
        let base_value = match resolved.option {
            ZshOption::ShWordSplit => self.policy.word_split_default,
            ZshOption::GlobSubst => self.policy.glob_on_expansion,
            ZshOption::NoMatch => self.policy.glob_nomatch == NoMatchPolicy::Error,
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
        };
        Some(if resolved.negated {
            !base_value
        } else {
            base_value
        })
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
            ZshOption::ShWordSplit => {
                Arc::make_mut(&mut self.policy).word_split_default = effective
            }
            ZshOption::GlobSubst => Arc::make_mut(&mut self.policy).glob_on_expansion = effective,
            ZshOption::NoMatch => {
                Arc::make_mut(&mut self.policy).glob_nomatch = if effective {
                    NoMatchPolicy::Error
                } else {
                    NoMatchPolicy::KeepLiteral
                };
            }
            ZshOption::NullGlob => {
                let policy = Arc::make_mut(&mut self.policy);
                if effective {
                    policy.glob_nomatch = NoMatchPolicy::NullGlob;
                } else if policy.glob_nomatch == NoMatchPolicy::NullGlob {
                    policy.glob_nomatch = match policy.dialect {
                        DialectId::Zsh | DialectId::Fish => NoMatchPolicy::Error,
                        DialectId::Posix | DialectId::Bash => NoMatchPolicy::KeepLiteral,
                    };
                }
            }
            ZshOption::GlobDots => Arc::make_mut(&mut self.policy).glob_dot = effective,
            ZshOption::GlobStar => Arc::make_mut(&mut self.policy).glob_star = effective,
            ZshOption::CaseGlob => Arc::make_mut(&mut self.policy).glob_nocase = !effective,
            ZshOption::KshArrays => {
                Arc::make_mut(&mut self.policy).array_base = if effective {
                    ArrayBase::ZeroBased
                } else {
                    ArrayBase::OneBased
                };
            }
            ZshOption::KshGlob => self.syntax.ksh_glob = effective,
            ZshOption::LocalOptions => Arc::make_mut(&mut self.policy).local_options = effective,
            ZshOption::LocalTraps => Arc::make_mut(&mut self.policy).local_traps = effective,
            ZshOption::Multios => Arc::make_mut(&mut self.policy).multios = effective,
            ZshOption::ExtendedGlob => self.syntax.extended_glob = effective,
            ZshOption::RcQuotes => self.syntax.rc_quotes = effective,
            ZshOption::ShortLoops => self.syntax.short_loops = effective,
            ZshOption::InteractiveComments => self.syntax.interactive_comments = effective,
            ZshOption::IgnoreBraces => self.syntax.ignore_braces = effective,
            ZshOption::ErrExit => Arc::make_mut(&mut self.policy).errexit = effective,
            ZshOption::Unset => Arc::make_mut(&mut self.policy).nounset = !effective,
            ZshOption::PipeFail => Arc::make_mut(&mut self.policy).pipefail = effective,
            ZshOption::Clobber => Arc::make_mut(&mut self.policy).noclobber = !effective,
            ZshOption::RcExpandParam => {
                Arc::make_mut(&mut self.policy).concat_mode = if effective {
                    ConcatMode::Cartesian {
                        empty_annihilates: false,
                    }
                } else {
                    ConcatMode::Splice
                };
            }
            ZshOption::PromptSubst => self.prompt_subst = effective,
            ZshOption::ShNullCmd => Arc::make_mut(&mut self.policy).sh_nullcmd = effective,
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
        }
        Ok(())
    }
}
