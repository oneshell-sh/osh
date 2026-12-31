//! Shell session composition root, evaluation host, bytecode cache, and dialect dispatch.

pub(crate) mod alias_snapshot;
pub mod bc_cache;
pub mod dialect_dispatch;
pub(crate) mod eval_cache;
pub mod histfile_trace;
pub mod session;
pub(crate) mod session_host;
pub(crate) mod session_host_batch;
pub(crate) mod session_host_eval;
