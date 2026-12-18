#![forbid(unsafe_code)]

//! Composition root and CLI library for the `osh` shell binary.
//!
//! Wires `osh-state`, `osh-parse-zsh`, `osh-vm`, `osh-builtins`, and `osh-sys` into
//! [`ShellSession`] with zero process-global shell state and sub-millisecond cold startup.

mod alias_snapshot;
pub mod bc_cache;
pub mod cli;
pub mod dialect_dispatch;
mod histfile;
pub mod interactive;
pub mod session;
mod session_host;
mod session_host_eval;
mod zle_host;

pub use cli::{CliConfig, CliError, RunMode, help_text, parse_args, version_banner};
pub use dialect_dispatch::{AnyFrontend, DialectHost};
pub use session::{AliasAdapter, ShellSession};

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use osh_core::{DialectId, ExitStatus, SmallBytes};
    use osh_sys::MockWorld;

    use super::*;

    fn os_args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn cli_parses_clustered_flags_options_and_positionals() {
        let cfg = parse_args(os_args(&["osh", "-fc", "print hi", "my0", "a", "b"])).unwrap();
        assert!(cfg.no_rcs);
        assert_eq!(cfg.mode, RunMode::Command(SmallBytes::from("print hi")));
        assert_eq!(cfg.arg0, SmallBytes::from("my0"));
        assert_eq!(
            cfg.positional,
            vec![SmallBytes::from("a"), SmallBytes::from("b")]
        );

        let cfg2 = parse_args(os_args(&[
            "osh",
            "--dialect",
            "posix",
            "--no-jit",
            "-o",
            "pipefail",
            "script.sh",
            "x",
        ]))
        .unwrap();
        assert_eq!(cfg2.dialect, DialectId::Posix);
        assert!(!cfg2.jit_enabled);
        assert_eq!(cfg2.named_opts, vec![("pipefail".to_owned(), true)]);
        assert_eq!(cfg2.mode, RunMode::Script(SmallBytes::from("script.sh")));
        assert_eq!(cfg2.positional, vec![SmallBytes::from("x")]);

        let cfg_sh = parse_args(os_args(&["/bin/sh", "-c", ":"])).unwrap();
        assert_eq!(cfg_sh.dialect, DialectId::Posix);
        assert!(!cfg_sh.login);

        let cfg_login_sh = parse_args(os_args(&["-sh"])).unwrap();
        assert_eq!(cfg_login_sh.dialect, DialectId::Posix);
        assert!(cfg_login_sh.login);

        let cfg_bash = parse_args(os_args(&["-bash", "--dialect", "zsh", "-c", ":"])).unwrap();
        assert_eq!(cfg_bash.dialect, DialectId::Zsh);
        assert!(cfg_bash.login);
    }

    #[test]
    fn session_executes_incremental_aliases_functions_and_exit_traps() {
        let world = MockWorld::new();
        let mut sess = ShellSession::new_fast(world, DialectId::Zsh, false);

        let status = sess.eval_source(
            b"alias greet='print hello'\n\
              greet world\n\
              trap 'print bye' EXIT\n",
        );
        assert_eq!(status, ExitStatus::SUCCESS);
        let final_st = sess.run_exit_traps();
        assert_eq!(final_st, ExitStatus::SUCCESS);
        assert_eq!(sess.world.stdout_bytes(), b"hello world\nbye\n");
    }
}
