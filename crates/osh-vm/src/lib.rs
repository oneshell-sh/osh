#![forbid(unsafe_code)]

//! Tier-1 register/slot bytecode compiler and virtual machine for `osh`.
//!
//! Executes verified [`osh_hir::HirUnit`] trees through an explicit heap-allocated
//! call frame stack (zero Rust recursion across shell function calls), attributed
//! 2-stage word expansion, Zsh/POSIX arithmetic and `[[ ... ]]` conditional evaluators,
//! CLOEXEC-safe redirections with Zsh `MULTIOS`, pipelines, subshells, and an optional
//! Tier-2 [`osh_jit_forge::JitBackend`] integration hook.
//!
//! # Examples
//!
//! ```
//! use osh_core::{DialectId, ExitStatus, SourceId, Span};
//! use osh_hir::{ArithBinOp, ArithExpr, HirUnit, Stmt};
//! use osh_state::ShellState;
//! use osh_sys::MockWorld;
//! use osh_vm::{NoopBuiltins, NoopEvalHost, ShellVm};
//! use smallvec::smallvec;
//!
//! let span = Span::new(SourceId(0), 0, 1);
//! let mut unit = HirUnit::new(DialectId::Zsh);
//! let a = unit.alloc_arith(ArithExpr::Int(20), span);
//! let b = unit.alloc_arith(ArithExpr::Int(22), span);
//! let sum = unit.alloc_arith(ArithExpr::Binary { op: ArithBinOp::Add, lhs: a, rhs: b }, span);
//! let root = unit.alloc_stmt(Stmt::ArithCmd { expr: sum, redirs: smallvec![] }, span);
//! unit.set_root(root);
//!
//! let mut state = ShellState::new(DialectId::Zsh, false);
//! let mut world = MockWorld::new();
//! let mut builtins = NoopBuiltins;
//! let mut host = NoopEvalHost;
//! let mut vm = ShellVm::new(None);
//!
//! let status = vm.exec_hir(&mut state, &mut world, &mut builtins, &mut host, &unit).unwrap();
//! assert_eq!(status, ExitStatus::SUCCESS);
//! ```

pub mod arith;
pub mod bytecode;
pub mod cond;
mod cond_regex;
mod cwd;
pub mod error;
pub mod expand;
pub mod osr;
pub mod redir;
mod store_attr;
pub mod traits;
pub mod vm;

#[cfg(test)]
mod tests;

pub use arith::store::adopt_text_base;
pub use arith::{ArithVal, eval_arith, eval_math_func};
pub use bytecode::codec::{
    BYTECODE_CACHE_MAGIC, BYTECODE_CACHE_VERSION, BYTECODE_SCHEMA_HASH, BytecodeCodecError,
    CachedChunk, CachedChunkRef, FileStamp, decode_bytecode_bundle, encode_bytecode_bundle,
    fast_hash64, verify_bytecode_bundle_header,
};
pub use bytecode::{
    BytecodeChunk, DEFAULT_HOTNESS_THRESHOLD, LoopMeta, Op, UnwindEntry, UnwindKind, compile_hir,
    compile_hir_with_id,
};
pub use cond::{eval_cond, eval_file_binary, eval_file_unary, is_nameref};
pub use cwd::logical_cwd;
pub use error::{ControlFlow, VmError};
pub use expand::param::label::name_element;
pub use expand::{
    Segment, WordFragment, expand_prompt, expand_prompt_with_host, expand_word_fields,
    expand_word_pattern, expand_word_scalar,
};
pub use osr::{JitDisableReason, OSR_THRESHOLD, SharedJitRuntime};
pub use redir::{SavedFdFrame, apply_redirs};
pub use store_attr::{StoreAttr, element_text, store_text};
pub use traits::{
    BuiltinDispatcher, BuiltinHandler, BuiltinLookup, EvalHost, NoopBuiltins, NoopEvalHost,
};
pub use vm::diag::report_arith_error;
pub use vm::fd_ops::{
    ForkChildPolicy, check_user_fd, close_private_handle, discard_live_temp_dirfds,
    dup_protected_slot, lift_to_protected_slot, prepare_forked_child_fds, promote_private_fd,
    relocate_private_fd,
};
pub use vm::launch_error::LaunchError;
pub use vm::trace::{
    FgJobObserver, FgJobTraceEvent, OsrExitKind, OsrIntVarSnapshot, OsrObserver, OsrTraceEvent,
    PipeObserver, PipeTraceEvent,
};
pub use vm::{
    ExecCtx, SIG_EXIT, ShellVm, check_interactive_exit_jobs, format_job_state_label,
    notify_done_jobs, reap_and_notify_bg_jobs, reap_completed_bg_jobs, report_no_exec_bad_subst,
    run_return_trap, run_trap_text, signal_arg,
};
