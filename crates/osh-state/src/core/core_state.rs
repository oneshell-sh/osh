//! Subshell-CoW execution state (`CoreState`) and `PATH` lookup cache entry.

use std::sync::Arc;
use std::time::Instant;

use osh_core::{
    DialectId, ExitStatus, Interner, NulFreeBytes, Pid, ShellOptions, SmallBytes, Symbol,
};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::emulation::StickyEmulation;
use crate::epoch_set::EpochSet;
use crate::exec_policy::ExecPolicy;
use crate::private_fd::{PrivateFdTable, TraceSink};
use crate::rng::RngState;
use crate::scope::{FuncExitTrap, ScopeStack};
use crate::tables::{AliasTable, FuncTable, FunctionEntry, TrapTable};
use crate::trap_run::TrapRun;

/// Default recursion limit for shell function calls (matches Zsh `FUNCNEST` safety guard).
pub const DEFAULT_MAX_CALL_DEPTH: u32 = 1000;

/// Where the shell was told to read its commands from.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum CommandSource {
    #[default]
    File,
    /// The text after `-c`.
    Argument,
    Stdin,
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

/// Cached `PATH` lookup entry uniting the resolved executable path and hit count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathEntry {
    pub path: NulFreeBytes,
    pub hits: u32,
}

impl PathEntry {
    /// Creates a new cached path entry with `0` hits.
    #[must_use]
    pub const fn new(path: NulFreeBytes) -> Self {
        Self { path, hits: 0 }
    }
}

/// Subshell-CoW hot execution state cloned on logical subshells via [`crate::ShellState::fork_logical`].
///
/// Heavy shared tables (`interner`, `aliases`, `functions`) sit behind `Arc` for O(1)
/// copy-on-write cloning.
#[derive(Clone, Debug)]
pub struct CoreState {
    pub interner: Arc<Interner>,
    pub scopes: ScopeStack,
    pub options: ShellOptions,
    pub aliases: Arc<AliasTable>,
    pub functions: Arc<FuncTable>,
    pub traps: TrapTable,
    pub private_fds: PrivateFdTable,
    pub path_table: FxHashMap<Symbol, PathEntry>,
    pub rng: RngState,
    pub fpath: Vec<SmallBytes>,
    pub last_status: ExitStatus,
    pub pipestatus: Vec<ExitStatus>,
    pub last_bg_pid: Option<Pid>,
    pub subshell_depth: u32,
    pub max_call_depth: u32,
    pub interactive: bool,
    pub has_tty: Option<bool>,
    pub arg0: SmallBytes,
    pub arg0_explicit: bool,
    pub zsh_argzero: SmallBytes,
    pub zsh_name: SmallBytes,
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
    pub disabled_builtins: EpochSet<SmallBytes>,
    pub disabled_reswords: FxHashSet<SmallBytes>,
    pub disabled_patterns: EpochSet<SmallBytes>,
    pub disabled_functions: FxHashMap<Symbol, Arc<FunctionEntry>>,
    pub disabled_aliases: FxHashMap<Symbol, SmallBytes>,
    pub disabled_galiases: FxHashMap<Symbol, SmallBytes>,
    pub disabled_saliases: FxHashMap<Symbol, SmallBytes>,
    pub active_sticky: Option<Box<StickyEmulation>>,
    pub seconds_start: Instant,
    pub stdin_from_pipeline: bool,
    pub inherited_bash_exit_epoch: Option<u64>,
    // Cross-VM / builtin-visible execution state kept here because `osh-builtins`,
    // `expand_prompt`, `JitProtectorKey`, and pooled nested `ShellVm` instances read or
    // mutate these without a shared `&mut ShellVm`.
    pub read_scratch: Vec<u8>,
    pub cmd_closed_stdout: bool,
    pub zerr_already_fired: bool,
    pub suppress_next_xtrace: bool,
    pub last_arith_val: (i64, bool, f64),
    /// Preserved pre-redirection stderr sink used for `XTRACE` inside redirected builtins.
    pub xtrace_fd: TraceSink,
    pub xtrace_local: bool,
    pub noerrexit: u32,
    pub noerrreturn: u32,
    pub suppress_exit_trap: bool,
    pub async_ignore_int_quit: bool,
    pub eval_context: Vec<SmallBytes>,
    pub call_trace: Vec<CallSite>,
    pub prompt_cmdstack: Vec<&'static str>,
    pub trap_run: TrapRun,
    pub func_exit_trap: Option<FuncExitTrap>,
    pub active_trap_fns: Vec<Symbol>,
    pub exec_policy: Option<Arc<ExecPolicy>>,
    pub last_policy_denied: Option<String>,
    pub deadline_ns: Option<i64>,
    pub timed_out: bool,
    pub cancel_sig: Option<u8>,
    pub cancelled: bool,
    pub sigint_abort: bool,
    pub audit_spawned: Option<Vec<String>>,
}

impl Default for CoreState {
    fn default() -> Self {
        Self::new(DialectId::Zsh, false)
    }
}

impl CoreState {
    /// Returns the active [`ShellOptions`].
    #[inline]
    #[must_use]
    pub const fn options(&self) -> &ShellOptions {
        &self.options
    }

    /// Returns a mutable reference to the active [`ShellOptions`].
    #[inline]
    pub const fn options_mut(&mut self) -> &mut ShellOptions {
        &mut self.options
    }

    /// Returns a zero-allocation [`osh_core::EvalPolicy`] snapshot for the active options.
    #[inline]
    #[must_use]
    pub const fn eval_policy(&self) -> osh_core::EvalPolicy {
        self.options.eval_policy()
    }

    /// Returns a read-only [`crate::VarStoreRef`] facade over variables and options.
    #[inline]
    #[must_use]
    pub const fn vars(&self) -> crate::VarStoreRef<'_> {
        crate::VarStoreRef::new(self)
    }

    /// Returns an exclusive [`crate::VarStore`] facade over variables and options.
    #[inline]
    pub const fn vars_mut(&mut self) -> crate::VarStore<'_> {
        crate::VarStore::new(self)
    }

    /// Creates a minimal, lazily initialized core state for `dialect` and `interactive`.
    #[must_use]
    pub fn new(dialect: DialectId, interactive: bool) -> Self {
        Self {
            interner: Arc::new(Interner::new()),
            scopes: ScopeStack::new(),
            options: ShellOptions::for_dialect(dialect, interactive),
            aliases: Arc::new(AliasTable::new()),
            functions: Arc::new(FuncTable::new()),
            traps: TrapTable::new(),
            private_fds: PrivateFdTable::new(),
            path_table: FxHashMap::default(),
            rng: RngState::new(),
            fpath: Vec::new(),
            last_status: ExitStatus::SUCCESS,
            pipestatus: Vec::new(),
            last_bg_pid: None,
            subshell_depth: 0,
            max_call_depth: DEFAULT_MAX_CALL_DEPTH,
            interactive,
            has_tty: None,
            arg0: SmallBytes::empty(),
            arg0_explicit: false,
            zsh_argzero: SmallBytes::empty(),
            zsh_name: SmallBytes::empty(),
            script_name: None,
            current_source_file: None,
            shell_pid: None,
            command_source: CommandSource::File,
            current_lineno: 0,
            text_line_base: 0,
            next_arg0: None,
            disabled_builtins: EpochSet::new(),
            disabled_reswords: FxHashSet::default(),
            disabled_patterns: EpochSet::new(),
            disabled_functions: FxHashMap::default(),
            disabled_aliases: FxHashMap::default(),
            disabled_galiases: FxHashMap::default(),
            disabled_saliases: FxHashMap::default(),
            active_sticky: None,
            seconds_start: Instant::now(),
            stdin_from_pipeline: false,
            inherited_bash_exit_epoch: None,
            read_scratch: Vec::new(),
            cmd_closed_stdout: false,
            zerr_already_fired: false,
            suppress_next_xtrace: false,
            last_arith_val: (0, false, 0.0),
            xtrace_fd: TraceSink::CurrentStderr,
            xtrace_local: false,
            noerrexit: 0,
            noerrreturn: 0,
            suppress_exit_trap: false,
            async_ignore_int_quit: false,
            eval_context: Vec::new(),
            call_trace: Vec::new(),
            prompt_cmdstack: Vec::new(),
            trap_run: TrapRun::default(),
            func_exit_trap: None,
            active_trap_fns: Vec::new(),
            exec_policy: None,
            last_policy_denied: None,
            deadline_ns: None,
            timed_out: false,
            cancel_sig: None,
            cancelled: false,
            sigint_abort: false,
            audit_spawned: None,
        }
    }

    /// Returns `true` when either a host deadline or cancellation signal is armed.
    #[must_use]
    pub const fn has_host_abort(&self) -> bool {
        self.deadline_ns.is_some() || self.cancel_sig.is_some()
    }

    /// Records a resolved external executable path into `audit_spawned` (capped at 256 entries).
    pub fn record_spawned(&mut self, program: &str) {
        if let Some(ref mut list) = self.audit_spawned
            && list.len() < 256
        {
            list.push(program.to_owned());
        }
    }

    /// Clones this core state for an isolated logical subshell, dropping ephemeral read
    /// scratch and incrementing `subshell_depth`.
    #[must_use]
    pub fn fork_logical(&self) -> Self {
        let mut child = self.clone();
        if let Some(functions) = self.functions.detach_unloaded_lazy() {
            child.functions = Arc::new(functions);
        }
        child.read_scratch = Vec::new();
        child.subshell_depth = child.subshell_depth.saturating_add(1);
        child
    }
}
