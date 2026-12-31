#![forbid(unsafe_code)]

//! Instantiable runtime state, dense variable scopes, Zsh options, and shell tables
//! for `osh`.
//!
//! Zero process-global mutable state exists in this crate: each [`ShellState`] owns its
//! own [`osh_core::Interner`], [`ScopeStack`], policy, alias/function/trap/job/module
//! tables, and can be cloned into an isolated logical subshell via
//! [`ShellState::fork_logical`].
//!
//! # Examples
//!
//! ```
//! use osh_core::{DialectId, SmallBytes};
//! use osh_hir::AssignScope;
//! use osh_state::ShellState;
//!
//! let mut sh = ShellState::new(DialectId::Zsh, false);
//! let sym_path = sh.intern_str("PATH");
//! let sym_arr = sh.intern_str("path");
//! sh.core.scopes.tie_vars(sym_path, sym_arr, b':', false).unwrap();
//!
//! sh.vars_mut()
//!     .set_scalar(
//!         sym_path,
//!         SmallBytes::from("/usr/bin:/bin"),
//!         AssignScope::Default,
//!     )
//!     .unwrap();
//!
//! let arr = sh.vars().get_value(sym_arr).unwrap();
//! assert_eq!(
//!     arr.as_slice_elements(),
//!     vec![SmallBytes::from("/usr/bin"), SmallBytes::from("/bin")]
//! );
//! ```

pub mod core;
pub mod histfile;
pub mod modules;
pub mod options;
pub mod proc;
pub mod scope;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_zsh;

pub use core::cwd::logical_cwd;
pub use core::diag::{Message, format_zsh_visible_bytes, write_diag_stderr, zsh_diag_prefix};
pub use core::epoch_set::{EpochSet, JitProtectorKey};
pub use core::exec_policy::ExecPolicy;
pub use core::file_test::{eval_file_binary, eval_file_unary, is_nameref};
pub use core::rng::RngState;
pub use core::session_state::{SchedEvent, ZtcpDirection, ZtcpSession};
pub use core::shell_state::{
    CallSite, CommandSource, CoreState, DEFAULT_MAX_CALL_DEPTH, PathEntry, ResolvedOption,
    SessionState, ShellState, resolve_option,
};
pub use core::tables::{
    AliasChangeKind, AliasTable, FuncTable, FunctionEntry, JobEntry, JobState, JobTable,
    ModuleRegistry, ModuleState, TrapAction, TrapTable, TrapTrigger, ZshHookKind, ZshHookTable,
};
pub use core::trap_run::{RunningTrap, TrapRun};
pub use core::{
    core_state, cwd, epoch_set, exec_policy, file_test, number_format, rng, session_state,
    shell_state, tables,
};
pub(crate) use core::{diag, exec_tables, trap_run};
pub use histfile::{HistDiskKind, HistFileTracker, HistObserver, HistObserverSlot, HistTraceEvent};
pub use modules::bash_complete::{
    BASH_COMPOPT_NAMES, BashCompletionSpec, BashCompletions, is_valid_compopt,
};
pub use modules::bash_hash::{
    ALIAS_HASH_BUCKETS, ASSOC_HASH_BUCKETS, BashRandom, DEFAULT_HASH_BUCKETS,
    FILENAME_HASH_BUCKETS, hash_string, sort_assoc_pairs_bash, sorted_assoc_entries,
};
pub use modules::module_features::{ModuleFeature, ModuleFeatureKind, ModuleFeatureRegistry};
pub use modules::zcurses::ZcursesState;
pub use modules::zftp::{ZftpSessionData, ZftpState};
pub use modules::zgdbm::{ZgdbmBinding, ZgdbmState};
pub use modules::zle_engine::{SharedZleEngine, ZleEngine, ZleLineVars};
pub use modules::zle_state::{DisplayRequest, LineEnd, ZleState};
pub use modules::zprof::{ZprofArcStats, ZprofFuncStats, ZprofState, monotonic_to_ns};
pub use modules::zpty::ZptyEntry;
pub use modules::zsh_tables::{
    AutoloadSpec, AutoloadTable, CompDefTable, HistoryEntry, HistoryStore, KeyBinding, KeymapTable,
    MathFuncSpec, WidgetKind, WidgetTable, ZStyleRule, ZStyleTable,
};
pub use modules::{
    bash_complete, bash_hash, comp_state, module_features, terminfo_db, zcurses, zftp, zgdbm,
    zle_state, zprof, zpty, zsh_tables,
};
pub(crate) use modules::{zle_engine, zsh_zle};
pub use options::emulation::StickyEmulation;
pub use options::{bash_options, bash_params, zsh_options};
pub(crate) use options::{emulation, option_table};
pub use osh_core::{EmulationMode, EvalPolicy, OptId, OptionBits, ShellOptions, strip_nul_bytes};
pub use proc::fd_ops::{
    ForkChildPolicy, PRIVATE_FD_MIN, check_user_fd, close_private_handle, dup_high_unreserved,
    dup_protected_slot, lift_to_protected_slot, prepare_forked_child_fds,
};
pub use proc::job_ops::{
    check_interactive_exit_jobs, format_job_state_label, notify_done_jobs, reap_all_nonblocking,
    reap_and_notify_bg_jobs, reap_completed_bg_jobs, reap_detached_procsubs,
    reap_inherited_zombies, record_reaped_child, signal_arg,
};
pub(crate) use proc::jobs;
pub use proc::launch_error::{LaunchError, read_shebang};
pub use proc::private_fd::{
    ActiveProcSub, PrivateFdHandle, PrivateFdKind, PrivateFdTable, TraceSink,
};
pub use proc::{fd_ops, job_ops, launch_error, private_fd};
pub use scope::scope_ops::InPlaceOutcome;
pub use scope::stack::{
    FuncExitTrap, GLOBAL_FRAME_IDX, MAX_NAMEREF_HOPS, ScopeCell, ScopeFrame, ScopeKind, ScopeStack,
    StateError, VarSlot,
};
pub use scope::value;
pub use scope::value::{Value, VarFlags, check_dense_subscript, resolve_sparse_index};
pub use scope::var_attrs::{CaseMap, adopt_text_base, bash_attribute_letters};
pub use scope::var_store::{VarStore, VarStoreRef};
pub(crate) use scope::{scope_export_diff, scope_frame, scope_ops, special_vars};
