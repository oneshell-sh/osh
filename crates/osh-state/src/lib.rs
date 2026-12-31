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
//! use osh_state::{ShellState, Value};
//!
//! let mut sh = ShellState::new(DialectId::Zsh, false);
//! let sym_path = sh.intern_str("PATH");
//! let sym_arr = sh.intern_str("path");
//! sh.core.scopes.tie_vars(sym_path, sym_arr, b':', false).unwrap();
//!
//! let options = sh.core.options;
//! sh.core
//!     .scopes
//!     .set_var(
//!         sym_path,
//!         Value::Scalar(SmallBytes::from("/usr/bin:/bin")),
//!         AssignScope::Default,
//!         &options,
//!     )
//!     .unwrap();
//!
//! let arr = sh
//!     .core
//!     .scopes
//!     .get(sym_arr)
//!     .and_then(|s| s.value.as_ref())
//!     .unwrap();
//! assert_eq!(
//!     arr.as_slice_elements(),
//!     vec![SmallBytes::from("/usr/bin"), SmallBytes::from("/bin")]
//! );
//! ```

pub mod bash_complete;
pub mod bash_hash;
pub mod bash_options;
pub mod bash_params;
mod bash_set;
pub mod comp_state;
pub mod core_state;
pub mod cwd;
mod diag;
mod emulation;
pub mod epoch_set;
pub mod exec_policy;
mod exec_tables;
pub mod fd_ops;
pub mod file_test;
pub mod histfile;
pub mod job_ops;
mod jobs;
pub mod launch_error;
pub mod module_features;
pub mod number_format;
mod option_table;
pub mod private_fd;
pub mod rng;
pub mod scope;
mod scope_export_diff;
mod scope_frame;
mod scope_nameref;
mod scope_ops;
pub mod session_state;
pub mod shell_state;
mod special_vars;
pub mod tables;
pub mod terminfo_db;
mod trap_run;
pub mod value;
mod var_attrs;
pub mod zcurses;
pub mod zftp;
pub mod zgdbm;
mod zle_engine;
pub mod zle_state;
pub mod zprof;
pub mod zpty;
pub mod zsh_ext;
pub mod zsh_options;
mod zsh_zle;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_zsh;

pub use bash_complete::{
    BASH_COMPOPT_NAMES, BashCompletionSpec, BashCompletions, is_valid_compopt,
};
pub use bash_hash::{
    ALIAS_HASH_BUCKETS, ASSOC_HASH_BUCKETS, BashRandom, DEFAULT_HASH_BUCKETS,
    FILENAME_HASH_BUCKETS, hash_string, sort_assoc_pairs_bash, sorted_assoc_entries,
};
pub use cwd::logical_cwd;
pub use diag::{Message, format_zsh_visible_bytes, write_diag_stderr, zsh_diag_prefix};
pub use emulation::StickyEmulation;
pub use epoch_set::{EpochSet, JitProtectorKey};
pub use exec_policy::ExecPolicy;
pub use fd_ops::{
    ForkChildPolicy, PRIVATE_FD_MIN, check_user_fd, close_private_handle, dup_high_unreserved,
    dup_protected_slot, lift_to_protected_slot, prepare_forked_child_fds,
};
pub use file_test::{eval_file_binary, eval_file_unary, is_nameref};
pub use histfile::{HistDiskKind, HistFileTracker, HistObserver, HistObserverSlot, HistTraceEvent};
pub use job_ops::{
    check_interactive_exit_jobs, format_job_state_label, notify_done_jobs, reap_all_nonblocking,
    reap_and_notify_bg_jobs, reap_completed_bg_jobs, reap_detached_procsubs,
    reap_inherited_zombies, record_reaped_child, signal_arg,
};
pub use launch_error::{LaunchError, read_shebang};
pub use module_features::{ModuleFeature, ModuleFeatureKind, ModuleFeatureRegistry};
pub use osh_core::{EmulationMode, EvalPolicy, OptId, OptionBits, ShellOptions, strip_nul_bytes};
pub use private_fd::{ActiveProcSub, PrivateFdHandle, PrivateFdKind, PrivateFdTable, TraceSink};
pub use rng::RngState;
pub use scope::{
    FuncExitTrap, GLOBAL_FRAME_IDX, MAX_NAMEREF_HOPS, ScopeCell, ScopeFrame, ScopeKind, ScopeStack,
    StateError, VarSlot,
};
pub use scope_ops::InPlaceOutcome;
pub use session_state::{SchedEvent, ZtcpDirection, ZtcpSession};
pub use shell_state::{
    CallSite, CommandSource, CoreState, DEFAULT_MAX_CALL_DEPTH, PathEntry, ResolvedOption,
    SessionState, ShellState, resolve_option,
};
pub use tables::{
    AliasChangeKind, AliasTable, FuncTable, FunctionEntry, JobEntry, JobState, JobTable,
    ModuleRegistry, ModuleState, TrapAction, TrapTable, TrapTrigger, ZshHookKind, ZshHookTable,
};
pub use trap_run::{RunningTrap, TrapRun};
pub use value::{Value, VarFlags, check_dense_subscript, resolve_sparse_index};
pub use var_attrs::{CaseMap, adopt_text_base, bash_attribute_letters};
pub use zcurses::ZcursesState;
pub use zftp::{ZftpSessionData, ZftpState};
pub use zgdbm::{ZgdbmBinding, ZgdbmState};
pub use zle_engine::{SharedZleEngine, ZleEngine, ZleLineVars};
pub use zle_state::{DisplayRequest, LineEnd, ZleState};
pub use zprof::{ZprofArcStats, ZprofFuncStats, ZprofState, monotonic_to_ns};
pub use zpty::ZptyEntry;
pub use zsh_ext::{
    AutoloadSpec, AutoloadTable, CompDefTable, HistoryEntry, HistoryStore, KeyBinding, KeymapTable,
    MathFuncSpec, WidgetKind, WidgetTable, ZStyleRule, ZStyleTable,
};
