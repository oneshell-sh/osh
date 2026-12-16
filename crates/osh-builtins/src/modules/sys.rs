//! `zsh/system` builtins: `sysopen`, `sysread`, `syswrite`, and `zsystem`.

use osh_core::{ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{ShellState, Value};
use osh_sys::{OpenFlags, OsWorld};
use osh_vm::{EvalHost, VmError};

use crate::util::{is_valid_ident, parse_int_arg, write_all_fd, write_stderr};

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
    let mut idx = 0usize;

    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            idx += 1;
            break;
        }
        if b.len() < 2 || b[0] != b'-' {
            break;
        }
        let mut ci = 1usize;
        let mut consumed_next = false;
        while ci < b.len() {
            match b[ci] {
                b'r' => flags.read = true,
                b'w' => flags.write = true,
                b'a' => {
                    flags.write = true;
                    flags.append = true;
                }
                b'c' => flags.create = true,
                b'x' => flags.excl = true,
                b't' => flags.trunc = true,
                b'u' => {
                    let Some(v) = next_opt_arg(args, idx, b, ci, &mut consumed_next) else {
                        write_stderr(world, "sysopen", "option requires an argument: -u");
                        return Ok(ExitStatus::FAILURE);
                    };
                    fd_var = Some(v);
                    break;
                }
                b'm' => {
                    let Some(v) = next_opt_arg(args, idx, b, ci, &mut consumed_next) else {
                        write_stderr(world, "sysopen", "option requires an argument: -m");
                        return Ok(ExitStatus::FAILURE);
                    };
                    let s = String::from_utf8_lossy(v.as_bytes());
                    let Ok(oct) = u32::from_str_radix(s.trim(), 8) else {
                        write_stderr(world, "sysopen", "invalid octal mode");
                        return Ok(ExitStatus::FAILURE);
                    };
                    mode = oct;
                    break;
                }
                b'o' => {
                    let Some(v) = next_opt_arg(args, idx, b, ci, &mut consumed_next) else {
                        write_stderr(world, "sysopen", "option requires an argument: -o");
                        return Ok(ExitStatus::FAILURE);
                    };
                    for part in String::from_utf8_lossy(v.as_bytes()).split(',') {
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
                    break;
                }
                _ => {
                    write_stderr(
                        world,
                        "sysopen",
                        &format!("bad option: {}", String::from_utf8_lossy(b)),
                    );
                    return Ok(ExitStatus::FAILURE);
                }
            }
            ci += 1;
        }
        idx += if consumed_next { 2 } else { 1 };
    }

    if !flags.read && !flags.write {
        flags.read = true;
    }

    let Some(var_name) = fd_var else {
        write_stderr(world, "sysopen", "missing -u var");
        return Ok(ExitStatus::FAILURE);
    };
    if !is_valid_ident(var_name.as_bytes()) {
        write_stderr(world, "sysopen", "invalid variable name");
        return Ok(ExitStatus::FAILURE);
    }
    let Some(file) = args.get(idx) else {
        write_stderr(world, "sysopen", "missing file path");
        return Ok(ExitStatus::FAILURE);
    };
    let Ok(nfb) = NulFreeBytes::new(file.as_bytes()) else {
        write_stderr(world, "sysopen", "invalid file path");
        return Ok(ExitStatus::FAILURE);
    };
    let fd = match world.open_fd(&nfb, flags, mode) {
        Ok(fd) => fd,
        Err(err) => {
            write_stderr(world, "sysopen", &err.to_string());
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
    let mut idx = 0usize;

    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            idx += 1;
            break;
        }
        if b.len() < 2 || b[0] != b'-' {
            break;
        }
        let mut consumed_next = false;
        match b[1] {
            b'i' => {
                let Some(v) = next_opt_arg(args, idx, b, 1, &mut consumed_next)
                    .and_then(|s| parse_fd_arg(s.as_bytes()))
                else {
                    write_stderr(world, "sysread", "bad file descriptor for -i");
                    return Ok(ExitStatus::FAILURE);
                };
                in_fd = v;
            }
            b'o' => {
                let Some(v) = next_opt_arg(args, idx, b, 1, &mut consumed_next)
                    .and_then(|s| parse_fd_arg(s.as_bytes()))
                else {
                    write_stderr(world, "sysread", "bad file descriptor for -o");
                    return Ok(ExitStatus::FAILURE);
                };
                out_fd = Some(v);
            }
            b's' => {
                let Some(v) = next_opt_arg(args, idx, b, 1, &mut consumed_next)
                    .and_then(|s| parse_int_arg(s.as_bytes()))
                    .filter(|&n| n >= 0)
                else {
                    write_stderr(world, "sysread", "invalid buffer size for -s");
                    return Ok(ExitStatus::FAILURE);
                };
                bufsize = (v as usize).min(1_048_576);
            }
            b'c' => {
                let Some(v) = next_opt_arg(args, idx, b, 1, &mut consumed_next) else {
                    write_stderr(world, "sysread", "option requires an argument: -c");
                    return Ok(ExitStatus::FAILURE);
                };
                count_param = Some(v);
            }
            b't' => {
                let _ = next_opt_arg(args, idx, b, 1, &mut consumed_next);
            }
            _ => {
                write_stderr(
                    world,
                    "sysread",
                    &format!("bad option: {}", String::from_utf8_lossy(b)),
                );
                return Ok(ExitStatus::FAILURE);
            }
        }
        idx += if consumed_next { 2 } else { 1 };
    }

    let mut buf = vec![0u8; bufsize];
    let n = loop {
        match world.read_fd(in_fd, &mut buf) {
            Ok(n) => break n,
            Err(err) if err.is_interrupted() => continue,
            Err(err) => {
                write_stderr(world, "sysread", &err.to_string());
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
        let param = args
            .get(idx)
            .map_or(b"REPLY".as_slice(), SmallBytes::as_bytes);
        if !is_valid_ident(param) {
            write_stderr(world, "sysread", "invalid parameter name");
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
    let mut idx = 0usize;

    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            idx += 1;
            break;
        }
        if b.len() < 2 || b[0] != b'-' {
            break;
        }
        let mut consumed_next = false;
        match b[1] {
            b'o' => {
                let Some(v) = next_opt_arg(args, idx, b, 1, &mut consumed_next)
                    .and_then(|s| parse_fd_arg(s.as_bytes()))
                else {
                    write_stderr(world, "syswrite", "bad file descriptor for -o");
                    return Ok(ExitStatus::FAILURE);
                };
                out_fd = v;
            }
            b'c' => {
                let Some(v) = next_opt_arg(args, idx, b, 1, &mut consumed_next) else {
                    write_stderr(world, "syswrite", "option requires an argument: -c");
                    return Ok(ExitStatus::FAILURE);
                };
                count_param = Some(v);
            }
            _ => {
                write_stderr(
                    world,
                    "syswrite",
                    &format!("bad option: {}", String::from_utf8_lossy(b)),
                );
                return Ok(ExitStatus::FAILURE);
            }
        }
        idx += if consumed_next { 2 } else { 1 };
    }

    let data = args.get(idx).map_or(b"".as_slice(), SmallBytes::as_bytes);
    let written = loop {
        match world.write_fd(out_fd, data) {
            Ok(n) => break n,
            Err(err) if err.is_interrupted() => continue,
            Err(err) => {
                write_stderr(world, "syswrite", &err.to_string());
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
        write_stderr(world, "zsystem", "not enough arguments");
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
            write_stderr(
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
    let mut idx = 0usize;

    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            idx += 1;
            break;
        }
        if b.len() < 2 || b[0] != b'-' {
            break;
        }
        let mut ci = 1usize;
        let mut consumed_next = false;
        while ci < b.len() {
            match b[ci] {
                b'r' | b'e' => read_only = b[ci] == b'r',
                b't' | b'i' => {
                    let _ = next_opt_arg(args, idx, b, ci, &mut consumed_next);
                    break;
                }
                b'f' => {
                    fd_var = next_opt_arg(args, idx, b, ci, &mut consumed_next);
                    break;
                }
                b'u' => {
                    unlock_fd = next_opt_arg(args, idx, b, ci, &mut consumed_next)
                        .and_then(|s| parse_fd_arg(s.as_bytes()));
                    break;
                }
                _ => {}
            }
            ci += 1;
        }
        idx += if consumed_next { 2 } else { 1 };
    }

    if let Some(fd) = unlock_fd {
        let _ = world.close_fd(fd);
        return Ok(ExitStatus::SUCCESS);
    }

    let Some(path) = args.get(idx) else {
        write_stderr(world, "zsystem", "flock: missing file path");
        return Ok(ExitStatus::FAILURE);
    };
    let Ok(nfb) = NulFreeBytes::new(path.as_bytes()) else {
        write_stderr(world, "zsystem", "flock: invalid file path");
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
            write_stderr(world, "zsystem", &format!("flock: {err}"));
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

fn next_opt_arg(
    args: &[SmallBytes],
    idx: usize,
    b: &[u8],
    ci: usize,
    consumed_next: &mut bool,
) -> Option<SmallBytes> {
    if ci + 1 < b.len() {
        Some(SmallBytes::from_slice(&b[ci + 1..]))
    } else if let Some(next) = args.get(idx + 1) {
        *consumed_next = true;
        Some(next.clone())
    } else {
        None
    }
}

fn parse_fd_arg(bytes: &[u8]) -> Option<Fd> {
    let n = parse_int_arg(bytes)?;
    let raw = i32::try_from(n).ok()?;
    Fd::new(raw).ok()
}
