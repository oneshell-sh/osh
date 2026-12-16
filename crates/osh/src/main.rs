#![forbid(unsafe_code)]

//! Thin executable entry point for the `osh` shell binary.

use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::process;

use osh::{RunMode, ShellSession, help_text, parse_args, version_banner};
use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_sys::{OsWorld, UnixWorld};

fn main() {
    let config = match parse_args(std::env::args_os()) {
        Ok(cfg) => cfg,
        Err(err) => {
            let _ = writeln!(std::io::stderr(), "osh: {err}");
            process::exit(ExitStatus::MISUSE.code());
        }
    };

    match config.mode {
        RunMode::Version => {
            let _ = std::io::stdout().write_all(version_banner().as_bytes());
            process::exit(0);
        }
        RunMode::Help => {
            let _ = std::io::stdout().write_all(help_text().as_bytes());
            process::exit(0);
        }
        _ => {}
    }

    let world = UnixWorld::new();
    let interactive = match config.interactive_explicit {
        Some(explicit) => explicit,
        None if matches!(config.mode, RunMode::Stdin) => {
            world.isatty(Fd::STDIN) && world.isatty(Fd::STDERR)
        }
        None => false,
    };
    let mut session = ShellSession::new_fast(world, config.dialect, interactive);
    session.set_jit_enabled(config.jit_enabled);
    {
        let mut rc_zdotdir: Option<Vec<u8>> = None;
        let mut rc_home: Option<Vec<u8>> = None;
        let policy = session.state.policy.clone();
        let strip_nul = policy.nul_in_scalar == osh_core::NulPolicy::StripSilent;
        for (k, v) in std::env::vars_os() {
            let kb = k.as_bytes();
            if kb.is_empty() {
                continue;
            }
            let vb = v.as_bytes();
            if !config.no_rcs {
                if kb == b"ZDOTDIR" && !vb.is_empty() {
                    rc_zdotdir = Some(vb.to_vec());
                } else if kb == b"HOME" && !vb.is_empty() {
                    rc_home = Some(vb.to_vec());
                }
            }
            let sym = session.state.intern(kb);
            let val = if strip_nul && vb.contains(&0) {
                let clean: Vec<u8> = vb.iter().copied().filter(|&b| b != 0).collect();
                SmallBytes::from(clean)
            } else {
                SmallBytes::from_slice(vb)
            };
            let _ = session.state.scopes.set_var(
                sym,
                osh_state::Value::Scalar(val),
                osh_hir::AssignScope::Export,
                &policy,
            );
        }
        session.set_invocation_args(config.arg0, config.positional);

        for (flag, enable) in config.short_opts {
            match flag {
                b'e' => session.state.policy_mut().errexit = enable,
                b'u' => session.state.policy_mut().nounset = enable,
                b'C' => session.state.policy_mut().noclobber = enable,
                _ => {}
            }
        }
        for (opt_name, enable) in config.named_opts {
            if let Err(err) = session.state.set_zsh_option(&opt_name, enable) {
                let _ = writeln!(std::io::stderr(), "osh: {err}");
                process::exit(ExitStatus::FAILURE.code());
            }
        }

        if !config.no_rcs
            && let Some(dir) = rc_zdotdir.or(rc_home)
        {
            session.source_rc_if_exists(&join_rc(&dir, b".zshenv"));
            if config.login {
                session.source_rc_if_exists(&join_rc(&dir, b".zprofile"));
            }
            if interactive {
                session.source_rc_if_exists(&join_rc(&dir, b".zshrc"));
            }
        }
    }

    let _ = match config.mode {
        RunMode::Command(cmd) => session.eval_source(cmd.as_bytes()),
        RunMode::Script(path) => session.run_file(path.as_bytes()),
        RunMode::Stdin if interactive && session.world.isatty(Fd::STDIN) => {
            session.run_interactive_zle()
        }
        RunMode::Stdin => session.run_stdin(),
        RunMode::Version | RunMode::Help => ExitStatus::SUCCESS,
    };

    let final_status = session.run_exit_traps();
    process::exit(final_status.code());
}

fn join_rc(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(dir.len() + 1 + name.len());
    out.extend_from_slice(dir);
    if !out.ends_with(b"/") {
        out.push(b'/');
    }
    out.extend_from_slice(name);
    out
}
