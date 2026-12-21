//! Zsh `zsh/net/tcp` module builtin (`ztcp`).

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{ShellState, Value, ZtcpDirection, ZtcpSession};
use osh_sys::{OsWorld, TcpEndpointInfo};
use osh_vm::{EvalHost, VmError};

use crate::flags::FlagParser;
use crate::util::{write_all_fd, write_builtin_stderr};

const DEFAULT_TCP_PORT: u16 = 23;

fn parse_port(raw: &[u8]) -> Option<u16> {
    if raw.is_empty() {
        return None;
    }
    if let Ok(s) = std::str::from_utf8(raw)
        && let Ok(n) = s.parse::<u16>()
    {
        return (n > 0).then_some(n);
    }
    match raw {
        b"ftp-data" => Some(20),
        b"ftp" => Some(21),
        b"ssh" => Some(22),
        b"telnet" => Some(23),
        b"smtp" => Some(25),
        b"domain" => Some(53),
        b"http" => Some(80),
        b"pop3" => Some(110),
        b"imap" => Some(143),
        b"https" => Some(443),
        _ => None,
    }
}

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

fn record_session(
    state: &mut ShellState,
    fd: Fd,
    direction: ZtcpDirection,
    info: &TcpEndpointInfo,
) {
    state.session.ztcp_sessions.insert(
        fd.as_raw(),
        ZtcpSession {
            direction,
            local_ip: info.local_ip.clone(),
            local_port: info.local_port,
            remote_ip: info.remote_ip.clone(),
            remote_port: info.remote_port,
        },
    );
}

fn list_sessions<W: OsWorld>(
    machine: bool,
    state: &ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut out = String::new();
    for (&fd, sess) in &state.session.ztcp_sessions {
        let dir_ch = match sess.direction {
            ZtcpDirection::Listen => 'L',
            ZtcpDirection::Inbound => 'I',
            ZtcpDirection::Outbound => 'O',
        };
        let lip = String::from_utf8_lossy(sess.local_ip.as_bytes());
        let rip = String::from_utf8_lossy(sess.remote_ip.as_bytes());
        if machine {
            out.push_str(&format!(
                "{fd} {dir_ch} {lip} {} {rip} {}\n",
                sess.local_port, sess.remote_port
            ));
        } else {
            let label = match sess.direction {
                ZtcpDirection::Listen => format!("listening on {lip}:{}", sess.local_port),
                ZtcpDirection::Inbound => format!(
                    "inbound from {rip}:{} to {lip}:{}",
                    sess.remote_port, sess.local_port
                ),
                ZtcpDirection::Outbound => format!("outbound to {rip}:{}", sess.remote_port),
            };
            out.push_str(&format!("{fd} {label}\n"));
        }
    }
    write_all_fd(world, Fd::STDOUT, out.as_bytes())?;
    Ok(ExitStatus::SUCCESS)
}

/// `ztcp [-acdflLtv] [-d fd] [args...]`
pub(crate) fn builtin_ztcp<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut listen = false;
    let mut accept = false;
    let mut close = false;
    let mut force = false;
    let mut list_machine = false;
    let mut test_only = false;
    let mut target_fd: Option<Fd> = None;

    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'l' => listen = true,
            b'a' => accept = true,
            b'c' => close = true,
            b'f' => force = true,
            b'L' => list_machine = true,
            b't' => test_only = true,
            b'v' => {}
            b'd' => {
                let Some(val) = fp.take_arg() else {
                    write_builtin_stderr(state, world, "ztcp", "expected fd after -d");
                    return Ok(ExitStatus::FAILURE);
                };
                let Some(fd) = parse_fd_arg(val) else {
                    write_builtin_stderr(
                        state,
                        world,
                        "ztcp",
                        &format!(
                            "{} is an invalid argument to -d",
                            String::from_utf8_lossy(val)
                        ),
                    );
                    return Ok(ExitStatus::FAILURE);
                };
                target_fd = Some(fd);
            }
            _ => return Ok(fp.bad_option(state, world, "ztcp", c)),
        }
    }
    let rest = fp.rest();
    let _ = force;

    if close {
        if rest.is_empty() {
            let fds: Vec<i32> = state.session.ztcp_sessions.keys().copied().collect();
            for raw in fds {
                if let Ok(fd) = Fd::new(raw) {
                    let _ = world.close_fd(fd);
                }
                state.session.ztcp_sessions.remove(&raw);
            }
            return Ok(ExitStatus::SUCCESS);
        }
        let mut status = ExitStatus::SUCCESS;
        for arg in rest {
            let Some(fd) = parse_fd_arg(arg.as_bytes()) else {
                write_builtin_stderr(
                    state,
                    world,
                    "ztcp",
                    &format!(
                        "{} is an invalid argument to -c",
                        String::from_utf8_lossy(arg.as_bytes())
                    ),
                );
                status = ExitStatus::FAILURE;
                continue;
            };
            if world.close_fd(fd).is_err()
                && !state.session.ztcp_sessions.contains_key(&fd.as_raw())
            {
                write_builtin_stderr(
                    state,
                    world,
                    "ztcp",
                    &format!("can't close fd {}", fd.as_raw()),
                );
                status = ExitStatus::FAILURE;
            }
            state.session.ztcp_sessions.remove(&fd.as_raw());
        }
        return Ok(status);
    }

    if list_machine || (!listen && !accept && rest.is_empty()) {
        return list_sessions(list_machine, state, world);
    }

    if listen {
        let Some(port_arg) = rest.first() else {
            write_builtin_stderr(state, world, "ztcp", "not enough arguments");
            return Ok(ExitStatus::FAILURE);
        };
        let Some(port) = parse_port(port_arg.as_bytes()) else {
            write_builtin_stderr(state, world, "ztcp", "bad service name or port number");
            return Ok(ExitStatus::FAILURE);
        };
        return match world.tcp_listen(port, target_fd) {
            Ok((fd, info)) => {
                record_session(state, fd, ZtcpDirection::Listen, &info);
                set_reply_fd(state, fd)?;
                Ok(ExitStatus::SUCCESS)
            }
            Err(err) => {
                write_builtin_stderr(
                    state,
                    world,
                    "ztcp",
                    &format!("could not listen: {}", err.to_io_error()),
                );
                Ok(ExitStatus::FAILURE)
            }
        };
    }

    if accept {
        let Some(fd_arg) = rest.first() else {
            write_builtin_stderr(state, world, "ztcp", "not enough arguments");
            return Ok(ExitStatus::FAILURE);
        };
        let Some(lfd) = parse_fd_arg(fd_arg.as_bytes()) else {
            write_builtin_stderr(
                state,
                world,
                "ztcp",
                &format!(
                    "{} is an invalid argument to -a",
                    String::from_utf8_lossy(fd_arg.as_bytes())
                ),
            );
            return Ok(ExitStatus::FAILURE);
        };
        let timeout = test_only.then_some(0);
        return match world.tcp_accept(lfd, target_fd, timeout) {
            Ok((fd, info)) => {
                record_session(state, fd, ZtcpDirection::Inbound, &info);
                set_reply_fd(state, fd)?;
                Ok(ExitStatus::SUCCESS)
            }
            Err(err) => {
                if !test_only {
                    write_builtin_stderr(
                        state,
                        world,
                        "ztcp",
                        &format!("could not accept: {}", err.to_io_error()),
                    );
                }
                Ok(ExitStatus::FAILURE)
            }
        };
    }

    let host = String::from_utf8_lossy(rest[0].as_bytes()).into_owned();
    let port = if let Some(p) = rest.get(1) {
        let Some(parsed) = parse_port(p.as_bytes()) else {
            write_builtin_stderr(state, world, "ztcp", "bad service name or port number");
            return Ok(ExitStatus::FAILURE);
        };
        parsed
    } else {
        DEFAULT_TCP_PORT
    };
    let timeout = test_only.then_some(0);
    match world.tcp_connect(&host, port, target_fd, timeout) {
        Ok((fd, info)) => {
            record_session(state, fd, ZtcpDirection::Outbound, &info);
            set_reply_fd(state, fd)?;
            Ok(ExitStatus::SUCCESS)
        }
        Err(err) => {
            write_builtin_stderr(
                state,
                world,
                "ztcp",
                &format!("connection failed: {}", err.to_io_error()),
            );
            Ok(ExitStatus::FAILURE)
        }
    }
}
