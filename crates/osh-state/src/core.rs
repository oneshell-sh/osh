//! Core lifecycle-split shell state, tables, policies, and diagnostics.

pub mod core_state;
pub mod cwd;
pub(crate) mod diag;
pub mod epoch_set;
pub mod exec_policy;
pub(crate) mod exec_tables;
pub mod file_test;
pub mod number_format;
pub mod rng;
pub mod session_state;
pub mod shell_state;
pub mod tables;
pub(crate) mod trap_run;
