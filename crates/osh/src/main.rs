#![forbid(unsafe_code)]

//! Thin executable entry point for the `osh` shell binary.

use std::io::Write;
use std::process;

use osh::{RunMode, ShellSession, help_text, parse_args, version_banner};
use osh_core::{ExitStatus, Fd, NulFreeBytes};
use osh_sys::{OsWorld, UnixWorld, os_environ_count, visit_os_environ};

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
    let verified_pwd = resolve_startup_pwd(&world);
    let interactive = match config.interactive_explicit {
        Some(explicit) => explicit,
        None if matches!(config.mode, RunMode::Stdin) => {
            world.isatty(Fd::STDIN) && world.isatty(Fd::STDERR)
        }
        None => false,
    };
    let mut session = ShellSession::new_fast(world, config.dialect, interactive);
    session.set_jit_enabled(config.jit_enabled);
    session.set_disk_cache_enabled(true);
    {
        let mut rc_zdotdir: Option<Vec<u8>> = None;
        let mut rc_home: Option<Vec<u8>> = None;
        let need_rcs = !config.no_rcs;
        let env_count = os_environ_count();
        session.state.import_env_bulk(env_count, |insert| {
            let mut saw_pwd = false;
            let mut saw_oldpwd = false;
            visit_os_environ(|kb, vb| {
                if kb.is_empty() {
                    return;
                }
                if need_rcs && !vb.is_empty() {
                    if kb == b"ZDOTDIR" {
                        rc_zdotdir = Some(vb.to_vec());
                    } else if kb == b"HOME" {
                        rc_home = Some(vb.to_vec());
                    }
                }
                if kb == b"PWD" {
                    saw_pwd = true;
                    if let Some(ref pwd) = verified_pwd {
                        insert(kb, pwd);
                    } else {
                        insert(kb, vb);
                    }
                    return;
                }
                if kb == b"OLDPWD" {
                    saw_oldpwd = true;
                    if let Some(ref pwd) = verified_pwd {
                        insert(kb, pwd);
                    } else {
                        insert(kb, vb);
                    }
                    return;
                }
                insert(kb, vb);
            });
            if !saw_pwd && let Some(ref pwd) = verified_pwd {
                insert(b"PWD", pwd);
            }
            if !saw_oldpwd && let Some(ref pwd) = verified_pwd {
                insert(b"OLDPWD", pwd);
            }
        });
        session.state.init_zsh_defaults();
        if interactive || session.world.isatty(Fd::STDOUT) || session.world.isatty(Fd::STDIN) {
            session.init_terminal_size();
        }
        session.set_invocation_args(config.arg0, config.positional);

        for (flag, enable) in config.short_opts {
            match flag {
                b'e' => {
                    let _ = session.state.set_zsh_option("errexit", enable);
                }
                b'u' => session.state.policy_mut().nounset = enable,
                b'C' => {
                    let _ = session.state.set_zsh_option("clobber", !enable);
                }
                b'n' => session.state.no_exec = enable,
                b'x' => {
                    let _ = session.state.set_zsh_option("xtrace", enable);
                }
                b'a' => {
                    let _ = session.state.set_zsh_option("allexport", enable);
                }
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
        RunMode::Command(cmd) => session.eval_command_string(cmd.as_bytes()),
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

fn resolve_startup_pwd(world: &UnixWorld) -> Option<Vec<u8>> {
    #[cfg(unix)]
    if let Some(env_pwd) = std::env::var_os("PWD") {
        use std::os::unix::ffi::OsStrExt;
        let bytes = env_pwd.as_bytes();
        let clean = bytes.starts_with(b"/")
            && !bytes.split(|&b| b == b'/').any(|c| c == b"." || c == b"..");
        if clean
            && let Ok(pwd_nfb) = NulFreeBytes::new(bytes)
            && let Ok(dot_nfb) = NulFreeBytes::new(b".")
            && let (Ok(pm), Ok(dm)) = (world.stat(&pwd_nfb), world.stat(&dot_nfb))
            && pm.dev == dm.dev
            && pm.ino == dm.ino
        {
            return Some(bytes.to_vec());
        }
    }
    world.getcwd().ok().map(|c| c.as_bytes().to_vec())
}
