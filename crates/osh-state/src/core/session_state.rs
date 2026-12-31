//! Process/interactive session state (`SessionState`) with zero heap allocation for
//! line-editor and completion subsystems in non-interactive shells.

use std::collections::{BTreeMap, BTreeSet};

use osh_core::SmallBytes;
use osh_pattern::regex::{PcreSpec, RegexCache};
use rustc_hash::FxHashMap;

use crate::comp_state::CompletionState;
use crate::histfile::HistFileTracker;
use crate::private_fd::PrivateFdHandle;
use crate::tables::{JobTable, ModuleRegistry, ZshHookTable};
use crate::zcurses::ZcursesState;
use crate::zftp::ZftpState;
use crate::zgdbm::ZgdbmState;
use crate::zle_state::ZleState;
use crate::zprof::ZprofState;
use crate::zpty::ZptyEntry;
use crate::zsh_tables::{AutoloadTable, HistoryStore, MathFuncSpec, ZStyleTable};

/// Direction of an open `zsh/net/tcp` session.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ZtcpDirection {
    Listen,
    Inbound,
    Outbound,
}

/// Metadata tracked for an open `ztcp` descriptor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZtcpSession {
    pub direction: ZtcpDirection,
    pub local_ip: SmallBytes,
    pub local_port: u16,
    pub remote_ip: SmallBytes,
    pub remote_port: u16,
}

/// One pending entry registered via Zsh's `sched` builtin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SchedEvent {
    pub timestamp: i64,
    pub flags: SmallBytes,
    pub command: SmallBytes,
}

/// Session-scoped and interactive state owned by [`crate::ShellState`].
///
/// `zle` and `completion` remain `None` (zero heap allocation) until lazily initialized
/// by [`Self::ensure_zle_mut`] / [`Self::ensure_completion_mut`].
#[derive(Clone, Debug, Default)]
pub struct SessionState {
    pub jobs: JobTable,
    pub dir_stack: Vec<SmallBytes>,
    pub buffer_stack: Vec<SmallBytes>,
    pub history: HistoryStore,
    pub histfile: HistFileTracker,
    pub modules: ModuleRegistry,
    pub autoloads: AutoloadTable,
    pub zstyles: ZStyleTable,
    pub hooks: ZshHookTable,
    pub named_dirs: FxHashMap<SmallBytes, SmallBytes>,
    pub math_funcs: FxHashMap<SmallBytes, MathFuncSpec>,
    pub zpty_table: BTreeMap<SmallBytes, ZptyEntry>,
    pub coproc_fds: Option<(Option<PrivateFdHandle>, Option<PrivateFdHandle>)>,
    /// Line-editor state, lazily allocated only when interactive mode or ZLE builtins run.
    pub zle: Option<Box<ZleState>>,
    /// Programmable completion state, lazily allocated only when completion builtins run.
    pub completion: Option<Box<CompletionState>>,
    /// Ephemeral associative-array keys referenced by `__oshk_<idx>` during Bash dynamic
    /// arithmetic evaluation.
    pub bash_arith_keys: Vec<SmallBytes>,
    /// Compiled `zsh/pcre` pattern state for `pcre_compile`/`pcre_study`/`pcre_match`.
    pub pcre_spec: Option<PcreSpec>,
    /// Bounded per-session LRU cache for compiled `[[ =~ ]]` and PCRE regular expressions.
    pub regex_cache: RegexCache,
    /// Whether `ttyctl -f` has frozen the terminal modes for this session.
    pub tty_frozen: bool,
    /// Bash dynamic variables explicitly disabled via `unset`.
    pub bash_unset_dynamic: BTreeSet<SmallBytes>,
    /// Scheduled commands registered via `zsh/sched`.
    pub sched_events: Vec<SchedEvent>,
    /// Function call profiler state, allocated only while `zsh/zprof` is loaded.
    pub zprof: Option<Box<ZprofState>>,
    /// Open `zsh/net/tcp` socket sessions keyed by raw FD.
    pub ztcp_sessions: BTreeMap<i32, ZtcpSession>,
    /// Multi-session `zsh/zftp` FTP client state, allocated only while `zsh/zftp` is loaded.
    pub zftp: Option<Box<ZftpState>>,
    /// Screen/window state for `zsh/curses`, allocated only while `zsh/curses` is loaded.
    pub zcurses: Option<Box<ZcursesState>>,
    /// Active `zsh/db/gdbm` file-backed associative-array bindings.
    pub zgdbm: ZgdbmState,
}

impl SessionState {
    /// Creates an empty session state with zero heap allocation for `zle`/`completion`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Borrows the line editor state if it has been initialized.
    #[inline]
    #[must_use]
    pub fn zle_ref(&self) -> Option<&ZleState> {
        self.zle.as_deref()
    }

    /// Lazily initializes and returns a mutable reference to the line editor state.
    #[inline]
    pub fn ensure_zle_mut(&mut self) -> &mut ZleState {
        self.zle.get_or_insert_with(Default::default)
    }

    /// Borrows the completion state if it has been initialized.
    #[inline]
    #[must_use]
    pub fn completion_ref(&self) -> Option<&CompletionState> {
        self.completion.as_deref()
    }

    /// Lazily initializes and returns a mutable reference to the completion state.
    #[inline]
    pub fn ensure_completion_mut(&mut self) -> &mut CompletionState {
        self.completion.get_or_insert_with(Default::default)
    }

    /// Clones session state for a logical subshell, omitting ephemeral arithmetic key scratch.
    #[must_use]
    pub fn fork_logical(&self) -> Self {
        let mut child = self.clone();
        child.bash_arith_keys = Vec::new();
        child
    }
}
