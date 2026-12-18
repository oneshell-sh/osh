//! `zsh/system` builtins: `sysopen`, `sysread`, `syswrite`, and `zsystem`.

use osh_core::{ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{ShellState, Value};
use osh_sys::{OpenFlags, OsWorld};
use osh_vm::{EvalHost, VmError};

use crate::flags::FlagParser;
use crate::util::{is_valid_ident, parse_int_arg, write_all_fd, write_builtin_stderr};

/// `sysopen [-rwacxt] [-o opts] [-m mode] -u var file`
pub(crate) fn builtin_sysopen<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut flags = OpenFlags {
        cloexec: true,
        ..OpenFlags::default()
    };
    let mut mode: u32 = 0o666;
    let mut fd_var: Option<SmallBytes> = None;
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'r' => flags.read = true,
            b'w' => flags.write = true,
            b'a' => {
                flags.write = true;
                flags.append = true;
            }
            b'c' => flags.create = true,
            b'x' => flags.excl = true,
            b't' => flags.trunc = true,
            b'u' => match fp.take_arg_or_err(state, world, "sysopen", b'u') {
                Ok(v) => fd_var = Some(SmallBytes::from_slice(v)),
                Err(st) => return Ok(st),
            },
            b'm' => {
                let v = match fp.take_arg_or_err(state, world, "sysopen", b'm') {
                    Ok(v) => v,
                    Err(st) => return Ok(st),
                };
                let Ok(oct) = u32::from_str_radix(String::from_utf8_lossy(v).trim(), 8) else {
                    write_builtin_stderr(state, world, "sysopen", "invalid octal mode");
                    return Ok(ExitStatus::FAILURE);
                };
                mode = oct;
            }
            b'o' => {
                let v = match fp.take_arg_or_err(state, world, "sysopen", b'o') {
                    Ok(v) => v,
                    Err(st) => return Ok(st),
                };
                for part in String::from_utf8_lossy(v).split(',') {
                    match part.trim() {
                        "rw" => {
                            flags.read = true;
                            flags.write = true;
                        }
                        "ro" => flags.read = true,
                        "wo" => flags.write = true,
                        "creat" | "create" => flags.create = true,
                        "append" => flags.append = true,
                        "trunc" => flags.trunc = true,
                        "excl" => flags.excl = true,
                        "cloexec" => flags.cloexec = true,
                        "nocloexec" => flags.cloexec = false,
                        _ => {}
                    }
                }
            }
            _ => return Ok(fp.bad_option(state, world, "sysopen", c)),
        }
    }

    if !flags.read && !flags.write {
        flags.read = true;
    }

    let Some(var_name) = fd_var else {
        write_builtin_stderr(state, world, "sysopen", "missing -u var");
        return Ok(ExitStatus::FAILURE);
    };
    if !is_valid_ident(var_name.as_bytes()) {
        write_builtin_stderr(state, world, "sysopen", "invalid variable name");
        return Ok(ExitStatus::FAILURE);
    }
    let Some(file) = fp.rest().first() else {
        write_builtin_stderr(state, world, "sysopen", "missing file path");
        return Ok(ExitStatus::FAILURE);
    };
    let Ok(nfb) = NulFreeBytes::new(file.as_bytes()) else {
        write_builtin_stderr(state, world, "sysopen", "invalid file path");
        return Ok(ExitStatus::FAILURE);
    };
    let fd = match world.open_fd(&nfb, flags, mode) {
        Ok(fd) => fd,
        Err(err) => {
            write_builtin_stderr(state, world, "sysopen", &err.to_string());
            return Ok(ExitStatus::FAILURE);
        }
    };
    let sym = state.intern(var_name.as_bytes());
    let policy = state.policy.clone();
    state.scopes.set_var(
        sym,
        Value::Scalar(SmallBytes::from(fd.as_raw().to_string())),
        AssignScope::Default,
        &policy,
    )?;
    Ok(ExitStatus::SUCCESS)
}

/// `sysread [-c count_param] [-i fd] [-o out_fd] [-s bufsize] [-t timeout] [param]`
pub(crate) fn builtin_sysread<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut in_fd = Fd::STDIN;
    let mut out_fd: Option<Fd> = None;
    let mut bufsize: usize = 8192;
    let mut count_param: Option<SmallBytes> = None;
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'i' => match fp.take_fd(state, world, "sysread", b'i') {
                Ok(v) => in_fd = v,
                Err(st) => return Ok(st),
            },
            b'o' => match fp.take_fd(state, world, "sysread", b'o') {
                Ok(v) => out_fd = Some(v),
                Err(st) => return Ok(st),
            },
            b's' => {
                let Some(v) = fp.take_arg().and_then(parse_int_arg).filter(|&n| n >= 0) else {
                    write_builtin_stderr(state, world, "sysread", "invalid buffer size for -s");
                    return Ok(ExitStatus::FAILURE);
                };
                bufsize = (v as usize).min(1_048_576);
            }
            b'c' => match fp.take_arg_or_err(state, world, "sysread", b'c') {
                Ok(v) => count_param = Some(SmallBytes::from_slice(v)),
                Err(st) => return Ok(st),
            },
            b't' => {
                let _ = fp.take_arg();
            }
            _ => return Ok(fp.bad_option(state, world, "sysread", c)),
        }
    }

    let mut buf = vec![0u8; bufsize];
    let n = loop {
        match world.read_fd(in_fd, &mut buf) {
            Ok(n) => break n,
            Err(err) if err.is_interrupted() => continue,
            Err(err) => {
                write_builtin_stderr(state, world, "sysread", &err.to_string());
                return Ok(ExitStatus::FAILURE);
            }
        }
    };
    buf.truncate(n);

    let policy = state.policy.clone();
    if let Some(ref cparam) = count_param
        && is_valid_ident(cparam.as_bytes())
    {
        let sym = state.intern(cparam.as_bytes());
        state
            .scopes
            .set_var(sym, Value::Integer(n as i64), AssignScope::Default, &policy)?;
    }

    if n == 0 {
        return Ok(ExitStatus(5));
    }

    if let Some(ofd) = out_fd {
        write_all_fd(world, ofd, &buf)?;
    } else {
        let param = fp
            .rest()
            .first()
            .map_or(b"REPLY".as_slice(), SmallBytes::as_bytes);
        if !is_valid_ident(param) {
            write_builtin_stderr(state, world, "sysread", "invalid parameter name");
            return Ok(ExitStatus::FAILURE);
        }
        let sym = state.intern(param);
        state.scopes.set_var(
            sym,
            Value::Scalar(SmallBytes::from(buf)),
            AssignScope::Default,
            &policy,
        )?;
    }
    Ok(ExitStatus::SUCCESS)
}

/// `syswrite [-c count_param] [-o fd] data`
pub(crate) fn builtin_syswrite<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut out_fd = Fd::STDOUT;
    let mut count_param: Option<SmallBytes> = None;
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'o' => match fp.take_fd(state, world, "syswrite", b'o') {
                Ok(v) => out_fd = v,
                Err(st) => return Ok(st),
            },
            b'c' => match fp.take_arg_or_err(state, world, "syswrite", b'c') {
                Ok(v) => count_param = Some(SmallBytes::from_slice(v)),
                Err(st) => return Ok(st),
            },
            _ => return Ok(fp.bad_option(state, world, "syswrite", c)),
        }
    }

    let data = fp
        .rest()
        .first()
        .map_or(b"".as_slice(), SmallBytes::as_bytes);
    let written = loop {
        match world.write_fd(out_fd, data) {
            Ok(n) => break n,
            Err(err) if err.is_interrupted() => continue,
            Err(err) => {
                write_builtin_stderr(state, world, "syswrite", &err.to_string());
                return Ok(ExitStatus::FAILURE);
            }
        }
    };

    if let Some(ref cparam) = count_param
        && is_valid_ident(cparam.as_bytes())
    {
        let sym = state.intern(cparam.as_bytes());
        let policy = state.policy.clone();
        state.scopes.set_var(
            sym,
            Value::Integer(written as i64),
            AssignScope::Default,
            &policy,
        )?;
    }
    Ok(ExitStatus::SUCCESS)
}

/// `zsystem supports <subcmd>` | `zsystem flock [-t secs] [-f var] [-r] [-u fd] [file]`
pub(crate) fn builtin_zsystem<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let Some(sub) = args.first().map(SmallBytes::as_bytes) else {
        write_builtin_stderr(state, world, "zsystem", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    };
    match sub {
        b"supports" => {
            let ok = args
                .get(1)
                .is_some_and(|s| matches!(s.as_bytes(), b"flock" | b"supports"));
            Ok(if ok {
                ExitStatus::SUCCESS
            } else {
                ExitStatus::FAILURE
            })
        }
        b"flock" => zsystem_flock(&args[1..], state, world),
        other => {
            write_builtin_stderr(
                state,
                world,
                "zsystem",
                &format!("unknown subcommand: {}", String::from_utf8_lossy(other)),
            );
            Ok(ExitStatus::FAILURE)
        }
    }
}

fn zsystem_flock<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut fd_var: Option<SmallBytes> = None;
    let mut unlock_fd: Option<Fd> = None;
    let mut read_only = false;
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'r' | b'e' => read_only = c == b'r',
            b't' | b'i' => {
                let _ = fp.take_arg();
            }
            b'f' => fd_var = fp.take_arg().map(SmallBytes::from_slice),
            b'u' => {
                unlock_fd = fp
                    .take_arg()
                    .and_then(parse_int_arg)
                    .and_then(|n| i32::try_from(n).ok())
                    .and_then(|n| Fd::new(n).ok());
            }
            _ => {}
        }
    }

    if let Some(fd) = unlock_fd {
        let _ = world.close_fd(fd);
        return Ok(ExitStatus::SUCCESS);
    }

    let Some(path) = fp.rest().first() else {
        write_builtin_stderr(state, world, "zsystem", "flock: missing file path");
        return Ok(ExitStatus::FAILURE);
    };
    let Ok(nfb) = NulFreeBytes::new(path.as_bytes()) else {
        write_builtin_stderr(state, world, "zsystem", "flock: invalid file path");
        return Ok(ExitStatus::FAILURE);
    };
    let open_flags = if read_only {
        OpenFlags::READ_ONLY
    } else {
        OpenFlags {
            read: true,
            write: true,
            create: true,
            cloexec: true,
            ..OpenFlags::default()
        }
    };
    let fd = match world.open_fd(&nfb, open_flags, 0o666) {
        Ok(fd) => fd,
        Err(err) => {
            write_builtin_stderr(state, world, "zsystem", &format!("flock: {err}"));
            return Ok(ExitStatus::FAILURE);
        }
    };
    if let Some(ref var_name) = fd_var
        && is_valid_ident(var_name.as_bytes())
    {
        let sym = state.intern(var_name.as_bytes());
        let policy = state.policy.clone();
        state.scopes.set_var(
            sym,
            Value::Scalar(SmallBytes::from(fd.as_raw().to_string())),
            AssignScope::Default,
            &policy,
        )?;
    } else {
        let _ = world.close_fd(fd);
    }
    Ok(ExitStatus::SUCCESS)
}
