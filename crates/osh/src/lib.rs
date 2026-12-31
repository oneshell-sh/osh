#![forbid(unsafe_code)]

//! Composition root and CLI library for the `osh` shell binary.
//!
//! Wires `osh-state`, `osh-parse`, `osh-vm`, `osh-builtins`, and `osh-sys` into
//! [`ShellSession`] with zero process-global shell state and sub-millisecond cold startup.

pub mod agent;
pub mod cli;
pub mod host;
pub mod repl;
pub mod runtime;

pub use agent::{agent_cli, agent_exec, agent_inspect, agent_json, agent_mcp};
pub(crate) use cli::cli_text;
pub use cli::invocation;
pub(crate) use host::manage;
pub use host::{login_shell, setup, shims, startup};
pub use repl::interactive;
pub(crate) use repl::{bash_script_hist, preexec_alias, stdin_loop, zle_host};
pub(crate) use runtime::{alias_snapshot, eval_cache, session_host};
pub use runtime::{bc_cache, dialect_dispatch, histfile_trace, session};

pub use agent_cli::{McpCommand, parse_mcp_args, run_mcp_command, run_mcp_command_and_exit};
pub use agent_exec::{
    AgentSessionConfig, DEFAULT_MAX_JOB_OUTPUT, DEFAULT_MAX_OUTPUT, ExecOutcome, TruncateMode,
    build_agent_session, exec_in_session,
};
pub use agent_inspect::{
    InspectCommand, InspectFeatures, InspectPolicyResult, InspectRedir, InspectReport,
    inspect_source,
};
pub use agent_json::{JsonValue, JsonWriter, parse_json};
pub use agent_mcp::{run_mcp_server, run_mcp_server_and_exit};
pub use cli::{
    CliConfig, CliError, CliOption, RunMode, help_text, help_text_for, parse_args, version_banner,
    version_banner_for,
};
pub use dialect_dispatch::AnyFrontend;
pub use histfile_trace::{HistDiskKind, HistObserver, HistTraceEvent};
pub use invocation::{
    EntryKind, InvocationIdentity, argv0_basename, env_disables_jit, env_disables_jit_value,
    resolve_applet, resolve_invocation, resolve_shell_program_path,
    resolve_shell_program_path_with_host, resolve_shims_dir,
};
pub use login_shell::{LoginDialect, LoginShellAction, run_login_shell};
pub use manage::{CacheAction, format_doctor_report, quick_start_hint, run_cache, run_doctor};
pub use session::{AliasAdapter, ShellSession};
pub use setup::{SetupAction, SetupOptions, run_setup};
pub use shims::{SHIM_NAMES, canonicalize_prospective_dir, install_shims};
pub use startup::{
    RcStage, resolve_argv0_emulation, resolve_startup_pwd, run_cli, run_cli_and_exit,
};

static RUNTIME_HOOKS_INIT: std::sync::Once = std::sync::Once::new();

/// Registers cross-crate Bash runtime callbacks once per process.
///
/// Called automatically by [`ShellSession`] construction so library callers get the same
/// runtime hooks as the CLI binary entry point.
pub fn ensure_runtime_hooks_registered() {
    RUNTIME_HOOKS_INIT.call_once(|| {
        osh_sys::register_bash_strmatch(osh_builtins::bash_strmatch);
        osh_builtins::modules::register_bash_hist_expander(|line, history, cwd, hc| {
            osh_zle::history_expand::expand_bash_history_line_mut(line, history, cwd, hc)
                .map(|r| (r.line, r.expanded, r.print_only))
                .map_err(|e| e.message)
        });
    });
}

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
        let cfg = parse_args(os_args(&["osh", "zsh", "-fc", "print hi", "my0", "a", "b"])).unwrap();
        assert!(cfg.no_rcs);
        assert_eq!(cfg.dialect, DialectId::Zsh);
        assert_eq!(cfg.invocation.entry, EntryKind::Applet);
        assert_eq!(cfg.host_argv0, SmallBytes::from("osh"));
        assert_eq!(cfg.raw_argv0, SmallBytes::from("zsh"));
        assert_eq!(cfg.mode, RunMode::Command(SmallBytes::from("print hi")));
        assert_eq!(cfg.arg0, SmallBytes::from("my0"));
        assert_eq!(
            cfg.positional,
            vec![SmallBytes::from("a"), SmallBytes::from("b")]
        );

        let cfg2 = parse_args(os_args(&[
            "osh",
            "--no-jit",
            "dash",
            "-o",
            "pipefail",
            "script.sh",
            "x",
        ]))
        .unwrap();
        assert_eq!(cfg2.dialect, DialectId::Posix);
        assert_eq!(cfg2.invocation.entry, EntryKind::Applet);
        assert!(!cfg2.jit_enabled);
        assert_eq!(
            cfg2.cli_opts,
            vec![CliOption::Named("pipefail".to_owned(), true)]
        );
        assert_eq!(cfg2.mode, RunMode::Script(SmallBytes::from("script.sh")));
        assert_eq!(cfg2.positional, vec![SmallBytes::from("x")]);

        let cfg_sh = parse_args(os_args(&["/bin/sh", "-c", ":"])).unwrap();
        assert_eq!(cfg_sh.dialect, DialectId::Posix);
        assert!(!cfg_sh.login);

        let cfg_login_sh = parse_args(os_args(&["-sh"])).unwrap();
        assert_eq!(cfg_login_sh.dialect, DialectId::Posix);
        assert!(cfg_login_sh.login);

        let err_bash = parse_args(os_args(&["-bash", "--dialect", "zsh", "-c", ":"])).unwrap_err();
        assert_eq!(err_bash.exit_code, 2);

        let cfg_help = parse_args(os_args(&["osh"])).unwrap();
        assert_eq!(cfg_help.mode, RunMode::Help);
        assert_eq!(cfg_help.invocation.entry, EntryKind::MulticallHost);

        let err_bare = parse_args(os_args(&["osh", "-fc", ":"])).unwrap_err();
        assert_eq!(err_bare.exit_code, 2);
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

    #[test]
    fn fstat_failure_fails_closed_for_histfile_and_fc_write() {
        let mut world = MockWorld::new();
        let seed = b"echo keep_protected\n";
        world.add_file("/hist_protected", seed.to_vec());
        assert!(world.set_file_dev_ino("/hist_protected", 42, 777));

        let mut sess = ShellSession::new_fast(world, DialectId::Zsh, true);
        assert_eq!(
            sess.eval_source(
                b"HISTFILE=/hist_protected\nHISTSIZE=100\nSAVEHIST=100\nsetopt SHARE_HISTORY\n"
            ),
            ExitStatus::SUCCESS
        );
        sess.state
            .session
            .histfile
            .record_unreadable(Some((42, 777)), b"/hist_protected");

        // Inject `fstat_fd` failure: neither `on_startup` (`inspect_disk_hist`) nor
        // `on_pre_prompt` (`sync_locked`) may clear inode `(42, 777)` protection.
        sess.world.set_fail_fstat(true);
        sess.state.session.histfile.on_startup(
            &sess.state.core,
            &mut sess.state.session.history,
            &mut sess.world,
        );
        assert!(
            sess.state
                .session
                .histfile
                .is_write_protected(Some((42, 777)), b"/hist_protected"),
            "inspect_disk_hist must fail closed and retain inode protection when fstat_fd fails"
        );
        sess.state.session.histfile.on_pre_prompt(
            &sess.state.core,
            &mut sess.state.session.history,
            &mut sess.world,
        );
        assert!(
            sess.state
                .session
                .histfile
                .is_write_protected(Some((42, 777)), b"/hist_protected"),
            "sync_locked must fail closed and retain inode protection when fstat_fd fails"
        );

        // `fc -W` must also fail closed when `fstat_fd` errors, refusing to truncate or overwrite.
        let rc = sess.eval_source(b"fc -W /hist_protected");
        assert_eq!(
            rc,
            ExitStatus::FAILURE,
            "fc -W must fail closed when fstat_fd fails"
        );
        assert_eq!(
            sess.world.virtual_file("/hist_protected"),
            Some(seed.as_slice()),
            "fc -W must not truncate or overwrite file bytes when fstat_fd fails"
        );
    }

    #[cfg(unix)]
    #[test]
    fn histfile_fifo_does_not_block_startup_sync_or_exit() {
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = std::env::temp_dir().join(format!("osh-w16-fifo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let fifo = dir.join("hist.fifo");
        let mkfifo = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(mkfifo.success(), "mkfifo failed");

        let fifo_clone = fifo.clone();
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let mut sess = ShellSession::new_fast(osh_sys::UnixWorld::new(), DialectId::Zsh, true);
            let setup = format!(
                "HISTFILE='{}'\nHISTSIZE=100\nSAVEHIST=100\nsetopt SHARE_HISTORY\n",
                fifo_clone.display()
            );
            assert_eq!(sess.eval_source(setup.as_bytes()), ExitStatus::SUCCESS);
            // None of startup (`inspect_disk_hist`), pre-prompt sync (`sync_locked`), or
            // exit (`inspect_disk_hist`) may block on a writerless FIFO.
            sess.state.session.histfile.on_startup(
                &sess.state.core,
                &mut sess.state.session.history,
                &mut sess.world,
            );
            sess.state.session.histfile.on_pre_prompt(
                &sess.state.core,
                &mut sess.state.session.history,
                &mut sess.world,
            );
            sess.state
                .session
                .history
                .push(0, SmallBytes::from("echo after_fifo"));
            sess.state.session.histfile.on_exit(
                &sess.state.core,
                &mut sess.state.session.history,
                &mut sess.world,
            );
            let _ = tx.send(());
        });

        assert!(
            rx.recv_timeout(Duration::from_secs(3)).is_ok(),
            "HISTFILE pointing to a writerless FIFO blocked startup/sync/exit"
        );
        handle.join().expect("fifo test thread panicked");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn library_session_registers_bash_history_expander() {
        let mut sess = ShellSession::new_fast(MockWorld::new(), DialectId::Bash, false);
        sess.state
            .session
            .history
            .push(0, SmallBytes::from("echo from_lib"));
        let status = sess.eval_command_string(b"history -p '!!'");
        assert_eq!(status, ExitStatus::SUCCESS);
        assert_eq!(sess.world.stdout_bytes(), b"echo from_lib\n");
    }
}
