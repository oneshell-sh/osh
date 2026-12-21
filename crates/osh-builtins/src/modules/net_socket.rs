//! Zsh `zsh/net/socket` module builtin (`zsocket`).

use osh_core::{ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{ShellState, Value};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::flags::FlagParser;
use crate::util::write_builtin_stderr;

fn parse_fd_arg(raw: &[u8]) -> Option<Fd> {
    let s = std::str::from_utf8(raw).ok()?;
    let n = s.parse::<i32>().ok()?;
    Fd::new(n).ok()
}

fn set_reply_fd(state: &mut ShellState, fd: Fd) -> Result<(), VmError> {
    let sym = state.intern_str("REPLY");
    let policy = state.core.options;
    state.core.scopes.set_var(
        sym,
        Value::Scalar(SmallBytes::from(fd.as_raw().to_string())),
        AssignScope::Default,
        &policy,
    )?;
    Ok(())
}

/// `zsocket [-a | -l] [-d fd] [-t] [-v] arg`
pub(crate) fn builtin_zsocket<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut listen = false;
    let mut accept = false;
    let mut test_only = false;
    let mut target_fd: Option<Fd> = None;

    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'l' => listen = true,
            b'a' => accept = true,
            b't' => test_only = true,
            b'v' => {}
            b'd' => {
                let Some(val) = fp.take_arg() else {
                    write_builtin_stderr(state, world, "zsocket", "expected fd after -d");
                    return Ok(ExitStatus::FAILURE);
                };
                let Some(fd) = parse_fd_arg(val) else {
                    write_builtin_stderr(
                        state,
                        world,
                        "zsocket",
                        &format!(
                            "{} is an invalid argument to -d",
                            String::from_utf8_lossy(val)
                        ),
                    );
                    return Ok(ExitStatus::FAILURE);
                };
                target_fd = Some(fd);
            }
            _ => return Ok(fp.bad_option(state, world, "zsocket", c)),
        }
    }
    let rest = fp.rest();
    if rest.is_empty() {
        write_builtin_stderr(state, world, "zsocket", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    }

    if accept {
        let Some(lfd) = parse_fd_arg(rest[0].as_bytes()) else {
            write_builtin_stderr(
                state,
                world,
                "zsocket",
                &format!(
                    "{} is an invalid argument to -a",
                    String::from_utf8_lossy(rest[0].as_bytes())
                ),
            );
            return Ok(ExitStatus::FAILURE);
        };
        let timeout = test_only.then_some(0);
        return match world.unix_accept(lfd, target_fd, timeout) {
            Ok(fd) => {
                set_reply_fd(state, fd)?;
                Ok(ExitStatus::SUCCESS)
            }
            Err(err) => {
                if !test_only {
                    write_builtin_stderr(
                        state,
                        world,
                        "zsocket",
                        &format!("could not accept: {}", err.to_io_error()),
                    );
                }
                Ok(ExitStatus::FAILURE)
            }
        };
    }

    let Ok(path) = NulFreeBytes::new(rest[0].as_bytes().to_vec()) else {
        write_builtin_stderr(state, world, "zsocket", "invalid socket path");
        return Ok(ExitStatus::FAILURE);
    };
    let res = if listen {
        world.unix_listen(&path, target_fd)
    } else {
        world.unix_connect(&path, target_fd)
    };
    match res {
        Ok(fd) => {
            set_reply_fd(state, fd)?;
            Ok(ExitStatus::SUCCESS)
        }
        Err(err) => {
            write_builtin_stderr(
                state,
                world,
                "zsocket",
                &format!(
                    "{}: {}",
                    String::from_utf8_lossy(rest[0].as_bytes()),
                    err.to_io_error()
                ),
            );
            Ok(ExitStatus::FAILURE)
        }
    }
}
