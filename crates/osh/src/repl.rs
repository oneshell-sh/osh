//! Interactive REPL, ZLE host adapter, stdin execution loop, and history/alias hooks.

pub(crate) mod bash_script_hist;
pub mod interactive;
pub(crate) mod preexec_alias;
pub(crate) mod stdin_loop;
pub(crate) mod zle_host;
