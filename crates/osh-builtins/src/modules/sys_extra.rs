//! Additional `zsh/system` builtins: `syserror` and `sysseek`.

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{ShellState, Value};
use osh_sys::{OsWorld, SeekWhence, SysError};
use osh_vm::{EvalHost, VmError};

use crate::flags::FlagParser;
use crate::util::{is_valid_ident, parse_int_arg, write_all_fd, write_builtin_stderr};
use crate::zmodload_catalog::POSIX_ERRNOS;

const ERRNO_EBADF: i32 = 9;
const ERRNO_EAGAIN: i32 = 11;

fn set_errno(state: &mut ShellState, errno: i32) {
    let sym = state.intern(b"ERRNO");
    let policy = state.core.options;
    let _ = state.core.scopes.set_var(
        sym,
        Value::Integer(i64::from(errno)),
        AssignScope::Default,
        &policy,
    );
}

fn read_errno_var(state: &ShellState) -> i32 {
    let Some(sym) = state.core.interner.lookup(b"ERRNO") else {
        return 0;
    };
    let Some(val) = state.core.scopes.get(sym).and_then(|s| s.value.as_ref()) else {
        return 0;
    };
    match val {
        Value::Integer(n) => i32::try_from(*n).unwrap_or(0),
        other => parse_int_arg(other.to_scalar_bytes(b' ').as_bytes())
            .and_then(|n| i32::try_from(n).ok())
            .unwrap_or(0),
    }
}

fn resolve_errno_name(name: &[u8]) -> Option<i32> {
    if name == b"EWOULDBLOCK" {
        return Some(ERRNO_EAGAIN);
    }
    POSIX_ERRNOS
        .iter()
        .position(|&entry| entry.as_bytes() == name)
        .and_then(|idx| i32::try_from(idx + 1).ok())
}

/// `syserror [-e var] [-p prefix] [errno|errname]`
pub(crate) fn builtin_syserror<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut target_var: Option<SmallBytes> = None;
    let mut prefix: Option<SmallBytes> = None;
    let mut fp = FlagParser::new(args).skip_dash_digit();
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'e' => match fp.take_arg_or_err(state, world, "syserror", b'e') {
                Ok(v) => target_var = Some(SmallBytes::from_slice(v)),
                Err(st) => return Ok(st),
            },
            b'p' => match fp.take_arg_or_err(state, world, "syserror", b'p') {
                Ok(v) => prefix = Some(SmallBytes::from_slice(v)),
                Err(st) => return Ok(st),
            },
            _ => return Ok(fp.bad_option(state, world, "syserror", c)),
        }
    }

    let rest = fp.rest();
    if rest.len() > 1 {
        write_builtin_stderr(state, world, "syserror", "too many arguments");
        return Ok(ExitStatus::FAILURE);
    }
    let errno = match rest.first() {
        Some(arg) => {
            let raw = arg.as_bytes();
            if let Some(num) = parse_int_arg(raw).and_then(|n| i32::try_from(n).ok()) {
                num
            } else if let Some(num) = resolve_errno_name(raw) {
                num
            } else {
                write_builtin_stderr(
                    state,
                    world,
                    "syserror",
                    &format!("no such error: {}", String::from_utf8_lossy(raw)),
                );
                return Ok(ExitStatus::FAILURE);
            }
        }
        None => read_errno_var(state),
    };

    let reason = SysError::new(errno, "").reason();
    let mut msg = match prefix {
        Some(ref p) => {
            let mut buf = Vec::with_capacity(p.as_bytes().len() + reason.len() + 1);
            buf.extend_from_slice(p.as_bytes());
            buf.extend_from_slice(reason.as_bytes());
            buf
        }
        None => reason.into_bytes(),
    };

    if let Some(ref var_name) = target_var {
        if !is_valid_ident(var_name.as_bytes()) {
            write_builtin_stderr(state, world, "syserror", "invalid variable name");
            return Ok(ExitStatus::FAILURE);
        }
        let sym = state.intern(var_name.as_bytes());
        let policy = state.core.options;
        state.core.scopes.set_var(
            sym,
            Value::Scalar(SmallBytes::from(msg)),
            AssignScope::Default,
            &policy,
        )?;
    } else {
        msg.push(b'\n');
        write_all_fd(world, Fd::STDERR, &msg)?;
    }
    Ok(ExitStatus::SUCCESS)
}

/// `sysseek [-u fd] [-w start|current|end] offset`
pub(crate) fn builtin_sysseek<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut fd = Fd::STDIN;
    let mut whence = SeekWhence::Start;
    let mut fp = FlagParser::new(args).skip_dash_digit();
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'u' => {
                let raw = match fp.take_arg_or_err(state, world, "sysseek", b'u') {
                    Ok(v) => v,
                    Err(st) => return Ok(st),
                };
                let parsed = parse_int_arg(raw)
                    .and_then(|n| i32::try_from(n).ok())
                    .and_then(|n| Fd::new(n).ok());
                let Some(target) = parsed else {
                    set_errno(state, ERRNO_EBADF);
                    write_builtin_stderr(
                        state,
                        world,
                        "sysseek",
                        &format!("bad file number: {}", String::from_utf8_lossy(raw)),
                    );
                    return Ok(ExitStatus::FAILURE);
                };
                if !osh_state::check_user_fd(state, target) {
                    set_errno(state, ERRNO_EBADF);
                    write_builtin_stderr(
                        state,
                        world,
                        "sysseek",
                        &format!("{}: bad file descriptor", target.as_raw()),
                    );
                    return Ok(ExitStatus::FAILURE);
                }
                fd = target;
            }
            b'w' => {
                let raw = match fp.take_arg_or_err(state, world, "sysseek", b'w') {
                    Ok(v) => v,
                    Err(st) => return Ok(st),
                };
                whence = match raw {
                    b"start" => SeekWhence::Start,
                    b"current" => SeekWhence::Current,
                    b"end" => SeekWhence::End,
                    other => {
                        write_builtin_stderr(
                            state,
                            world,
                            "sysseek",
                            &format!("unknown whence: {}", String::from_utf8_lossy(other)),
                        );
                        return Ok(ExitStatus::FAILURE);
                    }
                };
            }
            _ => return Ok(fp.bad_option(state, world, "sysseek", c)),
        }
    }

    let Some(off_arg) = fp.rest().first() else {
        write_builtin_stderr(state, world, "sysseek", "missing offset");
        return Ok(ExitStatus::FAILURE);
    };
    let Some(offset) = parse_int_arg(off_arg.as_bytes()) else {
        write_builtin_stderr(
            state,
            world,
            "sysseek",
            &format!(
                "invalid offset: {}",
                String::from_utf8_lossy(off_arg.as_bytes())
            ),
        );
        return Ok(ExitStatus::FAILURE);
    };

    match world.seek_fd(fd, offset, whence) {
        Ok(_pos) => Ok(ExitStatus::SUCCESS),
        Err(err) => {
            set_errno(state, err.errno());
            write_builtin_stderr(state, world, "sysseek", &err.reason());
            Ok(ExitStatus::FAILURE)
        }
    }
}
