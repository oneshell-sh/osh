use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use osh_core::{
    DialectId, ExitStatus, Interner, NulFreeBytes, NulPolicy, Pid, ScopeLookupMode,
    SemanticsPolicy, SmallBytes, Symbol, SyntaxOptions,
};
use osh_hir::AssignScope;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::comp_state::CompletionRuntime;
use crate::epoch_set::{EpochSet, JitProtectorKey};
use crate::hot_options::HotOptions;
use crate::private_fd::{PrivateFdHandle, PrivateFdTable, TraceSink};
use crate::scope::{FuncExitTrap, ScopeFrame, ScopeKind, ScopeStack};
use crate::tables::{
    AliasTable, FuncTable, FunctionEntry, JobTable, ModuleRegistry, StickyEmulation, TrapTable,
    TrapTrigger, ZshHookTable,
};
use crate::value::Value;
use crate::zpty::ZptyEntry;
use crate::zsh_ext::{
    AutoloadTable, CompDefTable, HistoryStore, KeymapTable, MathFuncSpec, WidgetTable, ZStyleTable,
};
pub use crate::zsh_options::{ResolvedOption, ZshOption, resolve_option};

/// Default recursion limit for shell function calls (matches Zsh `FUNCNEST` safety guard).
pub const DEFAULT_MAX_CALL_DEPTH: u32 = 1000;

fn empty_extra_options() -> Arc<FxHashMap<SmallBytes, bool>> {
    static EMPTY: OnceLock<Arc<FxHashMap<SmallBytes, bool>>> = OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new(FxHashMap::default())))
}

/// Where the shell was told to read its commands from.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum CommandSource {
    #[default]
    File,
    /// The text after `-c`.
    Argument,
    Stdin,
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
    pub buffer_stack: Vec<SmallBytes>,
    pub fpath: Vec<SmallBytes>,
    pub last_status: ExitStatus,
    pub pipestatus: Vec<ExitStatus>,
    pub last_bg_pid: Option<Pid>,
    pub subshell_depth: u32,
    pub max_call_depth: u32,
    pub interactive: bool,
    pub prompt_subst: bool,
    pub zle_active: bool,
    pub zle_accept_line: bool,
    pub zle_send_break: bool,
    pub zle_fd_handlers: BTreeMap<i32, SmallBytes>,
    pub zle_unread_keys: VecDeque<u8>,
    pub zle_status_msg: Option<SmallBytes>,
    pub zle_invalidate_requested: bool,
    pub zle_redraw_requested: bool,
    pub zle_clear_list_requested: bool,
    /// Editor lent by `osh-zle` while a user widget runs.
    pub zle_engine: Option<crate::SharedZleEngine>,
    pub zle_line: Option<crate::ZleLineVars>,
    pub cmd_closed_stdout: bool,
    pub arg0: SmallBytes,
    pub arg0_explicit: bool,
    pub zsh_argzero: SmallBytes,
    pub script_name: Option<SmallBytes>,
    pub current_source_file: Option<SmallBytes>,
    /// `$$`, which stays the same in subshells. `None` if the session has not recorded it.
    pub shell_pid: Option<Pid>,
    pub command_source: CommandSource,
    pub current_lineno: u32,
    /// How many lines came before the text being run: those already read from standard input, or
    /// those above an `eval`, from which Bash goes on counting.
    pub text_line_base: u32,
    /// What `$0` is in the next function that starts, if not its name. A math function goes by the
    /// name in the expression.
    pub next_arg0: Option<SmallBytes>,
    pub autoloads: AutoloadTable,
    pub zstyles: ZStyleTable,
    pub widgets: WidgetTable,
    pub keymaps: KeymapTable,
    pub compdefs: CompDefTable,
    pub history: HistoryStore,
    pub named_dirs: FxHashMap<SmallBytes, SmallBytes>,
    pub disabled_builtins: EpochSet<SmallBytes>,
    pub disabled_reswords: FxHashSet<SmallBytes>,
    pub disabled_patterns: EpochSet<SmallBytes>,
    pub extra_options: Arc<FxHashMap<SmallBytes, bool>>,
    pub hot_opts: HotOptions,
    pub xtrace_local: bool,
    /// Preserved pre-redirection stderr sink used for `XTRACE` inside redirected builtins.
    pub xtrace_fd: TraceSink,
    pub no_exec: bool,
    pub noerrexit: u32,
    pub noerrreturn: u32,
    pub zerr_already_fired: bool,
    pub func_exit_trap: Option<FuncExitTrap>,
    pub active_trap_fns: Vec<Symbol>,
    pub math_funcs: FxHashMap<SmallBytes, MathFuncSpec>,
    pub last_arith_val: (i64, bool, f64),
    pub rand48_seed: u64,
    pub eval_context: Vec<SmallBytes>,
    pub coproc_fds: Option<(Option<PrivateFdHandle>, Option<PrivateFdHandle>)>,
    pub zpty_table: BTreeMap<SmallBytes, ZptyEntry>,
    pub call_trace: Vec<CallSite>,
    pub active_sticky: Option<Box<StickyEmulation>>,
    pub prompt_cmdstack: Vec<&'static str>,
    pub suppress_next_xtrace: bool,
    pub has_tty: bool,
    pub seconds_start: Instant,
    pub private_fds: PrivateFdTable,
    pub comp: Option<Box<CompletionRuntime>>,
}

impl Default for ShellState {
    fn default() -> Self {
        Self::new(DialectId::Zsh, false)
    }
}

/// Where a function was called or a file was sourced.
#[derive(Clone, Debug)]
pub struct CallSite {
    /// How Zsh names the place.
    pub caller: SmallBytes,
    pub line: u32,
    /// The function, or `None` for a file.
    pub callee: Option<Symbol>,
    /// The file that contains the place.
    pub file: Option<SmallBytes>,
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
            buffer_stack: Vec::new(),
            fpath: Vec::new(),
            last_status: ExitStatus::SUCCESS,
            pipestatus: Vec::new(),
            last_bg_pid: None,
            subshell_depth: 0,
            max_call_depth: DEFAULT_MAX_CALL_DEPTH,
            interactive,
            prompt_subst: false,
            zle_active: false,
            zle_accept_line: false,
            zle_send_break: false,
            zle_fd_handlers: BTreeMap::new(),
            zle_unread_keys: VecDeque::new(),
            zle_status_msg: None,
            zle_invalidate_requested: false,
            zle_redraw_requested: false,
            zle_clear_list_requested: false,
            zle_engine: None,
            zle_line: None,
            cmd_closed_stdout: false,
            arg0: SmallBytes::empty(),
            arg0_explicit: false,
            zsh_argzero: SmallBytes::empty(),
            script_name: None,
            current_source_file: None,
            shell_pid: None,
            command_source: CommandSource::File,
            current_lineno: 0,
            text_line_base: 0,
            next_arg0: None,
            autoloads: AutoloadTable::new(),
            zstyles: ZStyleTable::new(),
            widgets: WidgetTable::new(),
            keymaps: KeymapTable::new(),
            compdefs: CompDefTable::new(),
            history: HistoryStore::new(),
            named_dirs: FxHashMap::default(),
            disabled_builtins: EpochSet::new(),
            disabled_reswords: FxHashSet::default(),
            disabled_patterns: EpochSet::new(),
            extra_options: empty_extra_options(),
            hot_opts: HotOptions::for_dialect(dialect, interactive),
            xtrace_local: false,
            xtrace_fd: TraceSink::CurrentStderr,
            no_exec: false,
            noerrexit: 0,
            noerrreturn: 0,
            zerr_already_fired: false,
            func_exit_trap: None,
            active_trap_fns: Vec::new(),
            math_funcs: FxHashMap::default(),
            last_arith_val: (0, false, 0.0),
            rand48_seed: 0x1234_ABCD_330E,
            eval_context: Vec::new(),
            coproc_fds: None,
            zpty_table: BTreeMap::new(),
            call_trace: Vec::new(),
            active_sticky: None,
            prompt_cmdstack: Vec::new(),
            suppress_next_xtrace: false,
            has_tty: false,
            seconds_start: Instant::now(),
            private_fds: PrivateFdTable::new(),
            comp: None,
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
        state.import_env_bulk(pairs.len(), |insert| {
            for (k, v) in pairs {
                insert(k.as_bytes(), v.as_bytes());
            }
        });
        state
    }

    /// Bulk-imports exported environment `(key, value)` byte slices with pre-sized interner
    /// and global scope tables and a single epoch update.
    pub fn import_env_bulk(
        &mut self,
        expected_len: usize,
        visit: impl FnOnce(&mut dyn FnMut(&[u8], &[u8])),
    ) {
        if expected_len > 0 && self.interner.is_empty() {
            self.interner = Arc::new(Interner::with_capacity(expected_len + 32));
        }
        self.scopes.reserve_global_env(expected_len);
        let strip_nul = self.policy.nul_in_scalar == NulPolicy::StripSilent;
        let interner = Arc::make_mut(&mut self.interner);
        let scopes = &mut self.scopes;
        let mut seeded = false;
        let mut insert = |kb: &[u8], vb: &[u8]| {
            if kb.is_empty() {
                return;
            }
            let sym = interner.intern(kb);
            let val = if strip_nul && vb.contains(&0) {
                let clean: Vec<u8> = vb.iter().copied().filter(|&b| b != 0).collect();
                SmallBytes::from(clean)
            } else {
                SmallBytes::from_slice(vb)
            };
            scopes.seed_global_env_raw(sym, val);
            seeded = true;
        };
        visit(&mut insert);
        if seeded {
            self.scopes.finish_bulk_env_seed();
        }
    }

    pub fn reset_zle_ephemeral(&mut self) {
        self.zle_accept_line = false;
        self.zle_send_break = false;
        self.zle_status_msg = None;
        self.zle_invalidate_requested = false;
        self.zle_redraw_requested = false;
        self.zle_clear_list_requested = false;
        if let Some(comp) = self.comp.as_deref_mut() {
            comp.reset_menu();
        }
    }

    /// Lazily initializes and returns the Zsh programmable completion runtime state.
    pub fn comp_mut(&mut self) -> &mut CompletionRuntime {
        self.comp
            .get_or_insert_with(|| Box::new(CompletionRuntime::default()))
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

    /// Fast single-cycle bitmask lookup for a single hot-path shell option.
    #[inline(always)]
    #[must_use]
    pub const fn hot_opt(&self, flag: HotOptions) -> bool {
        debug_assert!(
            flag.bits().count_ones() == 1,
            "hot_opt expects a single flag; use hot_opt_any for masks"
        );
        self.hot_opts.contains(flag)
    }

    /// Fast single-cycle bitmask lookup returning `true` when any flag in `mask` is enabled.
    #[inline(always)]
    #[must_use]
    pub const fn hot_opt_any(&self, mask: HotOptions) -> bool {
        self.hot_opts.intersects(mask)
    }

    /// Clears extended option overrides and resets `hot_opts` to active dialect defaults.
    pub fn reset_extra_options(&mut self) {
        if !self.extra_options.is_empty() {
            Arc::make_mut(&mut self.extra_options).clear();
        }
        self.scopes.allexport = false;
        self.prompt_subst = false;
        self.sync_hot_options();
    }

    /// Recomputes `hot_opts` from `(policy, syntax, interactive, extra_options)` after a
    /// bulk dialect or emulation mode transition.
    pub fn sync_hot_options(&mut self) {
        let mut opts = HotOptions::for_dialect(self.policy.dialect, self.interactive);
        opts.set(HotOptions::CLOBBER, !self.policy.noclobber);
        opts.set(HotOptions::ERR_EXIT, self.policy.errexit);
        opts.set(HotOptions::PIPE_FAIL, self.policy.pipefail);
        opts.set(HotOptions::SHORT_LOOPS, self.syntax.short_loops);
        opts.set(HotOptions::CSH_JUNKIE_QUOTES, self.syntax.csh_junkie_quotes);
        opts.set(HotOptions::POSIX_IDENTIFIERS, self.syntax.posix_identifiers);
        opts.set(
            HotOptions::NO_MATCH,
            self.policy.glob_nomatch != osh_core::NoMatchPolicy::KeepLiteral,
        );
        for (k, &v) in self.extra_options.iter() {
            if let Ok(s) = std::str::from_utf8(k.as_bytes())
                && let Some(bit) = HotOptions::from_canonical(s)
            {
                opts.set(bit, v);
            }
        }
        self.hot_opts = opts;
        self.scopes.allexport = opts.contains(HotOptions::ALL_EXPORT);
    }

    /// Returns a compact protector key summarizing state checked before Whole-Function JIT entry.
    #[inline]
    #[must_use]
    pub fn jit_protector_key(&self) -> JitProtectorKey {
        let p = &self.policy;
        let dialect = match p.dialect {
            DialectId::Zsh => 0u16,
            DialectId::Posix => 1,
            DialectId::Bash => 2,
            DialectId::Fish => 3,
        };
        let nul = match p.nul_in_scalar {
            NulPolicy::Allow => 0u16,
            NulPolicy::StripSilent => 1,
        };
        let policy_bits = dialect
            | (u16::from(p.array_base == osh_core::ArrayBase::OneBased) << 2)
            | (u16::from(p.word_split_default) << 3)
            | (u16::from(p.glob_on_expansion) << 4)
            | (u16::from(p.scope_mode == ScopeLookupMode::Lexical) << 5)
            | (u16::from(p.glob_nocase) << 6)
            | (u16::from(p.errexit) << 7)
            | (u16::from(p.nounset) << 8)
            | (nul << 9)
            | (u16::from(self.scopes.allexport) << 11)
            | (u16::from(self.xtrace_local) << 12)
            | (u16::from(self.func_exit_trap.is_some()) << 13);
        JitProtectorKey {
            scope_epoch: self.scopes.scope_epoch(),
            func_epoch: self.functions.epoch(),
            trap_epoch: self.traps.epoch(),
            disabled_builtins_epoch: self.disabled_builtins.epoch(),
            disabled_patterns_epoch: self.disabled_patterns.epoch(),
            hot_opts_bits: self.hot_opts.bits(),
            policy_bits,
        }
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
        let saved_extra_options =
            (!self.extra_options.is_empty()).then(|| Arc::clone(&self.extra_options));
        let saved_disabled_patterns = (!self.disabled_patterns.is_empty())
            .then(|| Box::new(self.disabled_patterns.clone_inner()));
        let fn_name = ((name.0 as usize) < self.interner.len())
            .then(|| self.interner.resolve_small(name).clone());
        let saved_script_name = if let Some(ref f) = fn_name {
            self.script_name.replace(f.clone())
        } else {
            self.script_name.clone()
        };
        let function_argzero = self.hot_opt(HotOptions::FUNCTION_ARGZERO);
        let saved_arg0 = self
            .next_arg0
            .take()
            .or_else(|| fn_name.filter(|_| function_argzero))
            .map(|name| std::mem::replace(&mut self.arg0, name));
        let saved_traps = (!self.traps.is_empty()).then(|| Box::new(self.traps.clone()));
        let saved_trap_fns = (!self.active_trap_fns.is_empty()).then(|| {
            Box::new(
                self.active_trap_fns
                    .iter()
                    .map(|&sym| (sym, self.functions.get(sym).cloned()))
                    .collect::<Vec<(Symbol, Option<Arc<FunctionEntry>>)>>(),
            )
        });
        let saved_func_exit_trap = self.func_exit_trap.take().map(Box::new);
        let saved_noerrreturn = std::mem::replace(&mut self.noerrreturn, 0);
        let frame = self.scopes.take_recycled_frame(ScopeKind::Function {
            name,
            dialect,
            positional,
            saved_policy: Some(Arc::clone(&self.policy)),
            saved_syntax: Some(self.syntax),
            saved_traps,
            saved_trap_fns,
            saved_func_exit_trap,
            saved_noerrreturn,
            saved_prompt_subst: self.prompt_subst,
            saved_no_exec: self.no_exec,
            saved_extra_options,
            saved_hot_opts: self.hot_opts,
            saved_disabled_patterns,
            saved_arg0,
            saved_script_name,
            lexical_barrier,
        });
        self.scopes.push_frame(frame);
        if dialect != self.policy.dialect {
            let _ = self.switch_dialect_runtime(dialect);
        }
    }

    /// Pops the current function scope frame and restores saved options/traps if
    /// `LOCAL_OPTIONS` / `LOCAL_TRAPS` is enabled.
    pub fn pop_function_frame(&mut self) -> Option<ScopeFrame> {
        let mut popped = self.scopes.pop_frame()?;
        if let ScopeKind::Function {
            ref mut saved_policy,
            saved_syntax,
            ref mut saved_traps,
            ref mut saved_trap_fns,
            ref mut saved_func_exit_trap,
            saved_noerrreturn,
            saved_prompt_subst,
            saved_no_exec,
            ref mut saved_extra_options,
            saved_hot_opts,
            ref mut saved_disabled_patterns,
            ref mut saved_arg0,
            ref mut saved_script_name,
            ..
        } = popped.kind
        {
            self.script_name = saved_script_name.take();
            if let Some(prev_arg0) = saved_arg0.take() {
                self.arg0 = prev_arg0;
            }
            self.func_exit_trap = saved_func_exit_trap.take().map(|b| *b);
            self.noerrreturn = saved_noerrreturn;
            let restore_options = self.policy.local_options
                || saved_policy
                    .as_ref()
                    .is_some_and(|p| p.dialect != self.policy.dialect);
            let restore_traps = self.policy.local_traps;
            let restore_patterns = (!self.disabled_patterns.is_empty()
                || saved_disabled_patterns.is_some())
                && self.extra_option("localpatterns", false);
            if restore_patterns {
                match saved_disabled_patterns.take() {
                    Some(saved) => self.disabled_patterns.replace_from(&saved),
                    None => self.disabled_patterns.clear(),
                }
            }
            if restore_options {
                if let Some(policy) = saved_policy.take() {
                    self.policy = policy;
                }
                if let Some(syntax) = saved_syntax {
                    self.syntax = syntax;
                }
                self.prompt_subst = saved_prompt_subst;
                self.no_exec = saved_no_exec;
                match saved_extra_options.take() {
                    Some(saved) => self.extra_options = saved,
                    None if !self.extra_options.is_empty() => {
                        Arc::make_mut(&mut self.extra_options).clear();
                    }
                    None => {}
                }
                self.hot_opts = saved_hot_opts;
                self.scopes.allexport = self.hot_opt(HotOptions::ALL_EXPORT);
            }
            if restore_traps {
                let keep_posix_exit = self.hot_opt(HotOptions::POSIX_TRAPS);
                let cur_exit_trap = keep_posix_exit
                    .then(|| self.traps.get(TrapTrigger::Exit).cloned())
                    .flatten();
                let cur_trapexit_fn = keep_posix_exit
                    .then(|| {
                        self.interner
                            .lookup(b"TRAPEXIT")
                            .and_then(|s| self.functions.get(s).cloned().map(|e| (s, e)))
                    })
                    .flatten();
                match saved_traps.take() {
                    Some(traps) => self.traps = *traps,
                    None => self.traps.clear(),
                }
                let prev_active = std::mem::take(&mut self.active_trap_fns);
                let saved_list = saved_trap_fns.take().map(|b| *b).unwrap_or_default();
                for sym in prev_active {
                    if !saved_list.iter().any(|(s, _)| *s == sym) {
                        self.functions_mut().remove(sym);
                    }
                }
                for (sym, entry_opt) in saved_list {
                    if let Some(entry) = entry_opt {
                        self.functions_mut().insert_entry(sym, entry);
                        self.record_trap_fn(sym);
                    } else {
                        self.functions_mut().remove(sym);
                    }
                }
                if let Some(action) = cur_exit_trap {
                    self.traps.set(TrapTrigger::Exit, action);
                }
                if let Some((sym, entry)) = cur_trapexit_fn {
                    self.functions_mut().insert_entry(sym, entry);
                    self.record_trap_fn(sym);
                }
            }
        }
        let slots = std::mem::take(&mut popped.slots);
        let index = popped.index.take();
        self.scopes.recycle_frame_storage(slots, index);
        Some(popped)
    }

    /// Returns `true` when executing inside any active shell function frame.
    #[inline]
    #[must_use]
    pub fn in_function(&self) -> bool {
        self.enclosing_function().is_some()
    }

    /// The name of the innermost shell function being executed.
    #[must_use]
    pub fn enclosing_function(&self) -> Option<Symbol> {
        self.scopes.frames.iter().rev().find_map(|f| match f.kind {
            ScopeKind::Function { name, .. } => Some(name),
            _ => None,
        })
    }

    /// Records `sym` as an active `TRAP*` function so `LOCAL_TRAPS` restores it in O(1) common case.
    pub fn record_trap_fn(&mut self, sym: Symbol) {
        if !self.active_trap_fns.contains(&sym) {
            self.active_trap_fns.push(sym);
        }
    }

    /// Takes out the `ERR` and `DEBUG` traps on entry to a Bash function or subshell.
    pub fn take_uninherited_traps(&mut self) -> TrapTable {
        let errtrace = self.extra_option("errtrace", false);
        let functrace = self.extra_option("functrace", false);
        self.traps.take_uninherited(errtrace, functrace)
    }

    /// Unrecords `sym` from active `TRAP*` functions.
    pub fn unrecord_trap_fn(&mut self, sym: Symbol) {
        self.active_trap_fns.retain(|&s| s != sym);
    }

    /// Resets inherited `EXIT` traps when entering a child subshell, pipeline stage, or `$(...)`.
    pub fn reset_subshell_exit_traps(&mut self) {
        self.traps.remove(TrapTrigger::Exit);
        if self.policy.dialect == DialectId::Bash {
            self.take_uninherited_traps();
        }
        self.func_exit_trap = None;
        self.jobs.mark_inherited_snapshot();
        if let Some(sym) = self.interner.lookup(b"TRAPEXIT") {
            self.functions_mut().remove(sym);
            self.unrecord_trap_fn(sym);
        }
    }

    /// Lazily ties `PATH`/`path` and `FPATH`/`fpath` and populates `fpath` from standard
    /// system Zsh function directories when `fpath` is still empty.
    ///
    /// Safe to call repeatedly: existing `PATH`/`FPATH`/`fpath` bindings are preserved.
    pub fn init_default_fpath(&mut self) {
        let sym_path_upper = self.intern_str("PATH");
        let sym_path_lower = self.intern_str("path");
        let _ = self
            .scopes
            .tie_vars(sym_path_upper, sym_path_lower, b':', false);
        let sym_fpath_upper = self.intern_str("FPATH");
        let sym_fpath_lower = self.intern_str("fpath");
        let get_val = |sym| {
            self.scopes
                .get(sym, ScopeLookupMode::Dynamic)
                .and_then(|s| s.value.as_ref())
        };
        let existing = get_val(sym_fpath_lower)
            .map(Value::as_slice_elements)
            .filter(|v| !v.is_empty())
            .or_else(|| {
                let parts: Vec<_> = get_val(sym_fpath_upper)?
                    .to_scalar_bytes(b':')
                    .as_bytes()
                    .split(|&b| b == b':')
                    .filter(|s| !s.is_empty())
                    .map(SmallBytes::from_slice)
                    .collect();
                (!parts.is_empty()).then_some(parts)
            });
        let policy = Arc::clone(&self.policy);
        let mut sync_lower = existing.is_none();
        if self.fpath.is_empty() {
            self.fpath = existing.unwrap_or_else(crate::zsh_options::discover_system_fpath_dirs);
            sync_lower = sync_lower && !self.fpath.is_empty();
        }
        if sync_lower {
            let _ = self.scopes.set_var(
                sym_fpath_lower,
                Value::DenseArray(self.fpath.clone()),
                AssignScope::Global,
                &policy,
            );
        }
        let _ = self
            .scopes
            .tie_vars(sym_fpath_upper, sym_fpath_lower, b':', false);
    }

    /// Seeds the parameters and aliases that the dialect starts with, preserving any
    /// preexisting environment or alias bindings.
    pub fn init_defaults(&mut self) {
        let shlvl_sym = self.intern_str("SHLVL");
        let cur_shlvl = self
            .scopes
            .get(shlvl_sym, self.policy.scope_mode)
            .and_then(|s| s.value.as_ref())
            .map_or(0, |v| {
                crate::special_vars::parse_shlvl_strtol(v.to_scalar_bytes(b' ').as_bytes())
            });
        let shlvl = i64::from(cur_shlvl.saturating_add(1));
        let policy = Arc::clone(&self.policy);
        let mode = policy.scope_mode;
        let is_zsh = policy.dialect == DialectId::Zsh;
        if is_zsh {
            self.scopes.seed_global_special_int(shlvl_sym, shlvl);
        } else {
            let shlvl = Value::Scalar(SmallBytes::from(shlvl.to_string()));
            self.seed("SHLVL", shlvl, crate::VarFlags::EXPORT);
        }
        let params: &[(&str, &str)] = if is_zsh {
            &[("NULLCMD", "cat"), ("READNULLCMD", "more")]
        } else {
            &[("PS4", "+ ")]
        };
        for &(name, val) in params {
            let sym = self.intern_str(name);
            if self.scopes.get(sym, mode).is_none() {
                let _ = self.scopes.set_var(
                    sym,
                    Value::Scalar(SmallBytes::from(val)),
                    AssignScope::Global,
                    &policy,
                );
            }
        }
        if !is_zsh {
            return;
        }
        for (alias_name, exp) in [("run-help", "man"), ("which-command", "whence")] {
            let sym = self.intern_str(alias_name);
            if self.aliases.get_normal(sym).is_none() {
                self.aliases_mut().set_normal(sym, SmallBytes::from(exp));
            }
        }
    }
}
