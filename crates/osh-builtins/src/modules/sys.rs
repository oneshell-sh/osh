//! `zsh/system` and `zsh/zselect` builtins: `sysopen`, `sysread`, `syswrite`, `zsystem`, `zselect`.

use std::time::{Duration, Instant};

use osh_core::{ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{PrivateFdKind, ShellState, Value, check_user_fd};
use osh_sys::{OpenFlags, OsWorld};
use osh_vm::{EvalHost, VmError};

use crate::exec_policy_fs::{check_network_path, check_write_path};
use crate::flags::FlagParser;
use crate::util::{is_valid_ident, parse_int_arg, write_all_fd, write_builtin_stderr};

const MAX_FLOCK_SECS: f64 = 1_073_741_824.0;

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
    enum SysopenTarget<'a> {
        NumericFd(Fd),
        VarName(&'a [u8]),
    }

    let target = if !var_name.is_empty() && var_name.as_bytes().iter().all(u8::is_ascii_digit) {
        let Ok(parsed_fd) = std::str::from_utf8(var_name.as_bytes())
            .ok()
            .and_then(|s| s.parse::<i32>().ok())
            .and_then(|raw| Fd::new(raw).ok())
            .ok_or(())
        else {
            write_builtin_stderr(state, world, "sysopen", "invalid file descriptor");
            return Ok(ExitStatus::FAILURE);
        };
        SysopenTarget::NumericFd(parsed_fd)
    } else if is_valid_ident(var_name.as_bytes()) {
        SysopenTarget::VarName(var_name.as_bytes())
    } else {
        write_builtin_stderr(state, world, "sysopen", "invalid variable name");
        return Ok(ExitStatus::FAILURE);
    };
    let Some(file) = fp.rest().first() else {
        write_builtin_stderr(state, world, "sysopen", "missing file path");
        return Ok(ExitStatus::FAILURE);
    };
    let is_write = flags.write || flags.create || flags.trunc || flags.append;
    let pol_res = if is_write {
        check_write_path(state, world, "sysopen", file.as_bytes())
    } else {
        check_network_path(state, world, "sysopen", file.as_bytes())
    };
    if let Err(st) = pol_res {
        return Ok(st);
    }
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
    match target {
        SysopenTarget::NumericFd(target_fd) => {
            if !check_user_fd(state, target_fd) {
                let _ = world.close_fd(fd);
                write_builtin_stderr(
                    state,
                    world,
                    "sysopen",
                    &format!("{}: bad file descriptor", target_fd.as_raw()),
                );
                return Ok(ExitStatus::FAILURE);
            }
            if fd != target_fd {
                let dup_res = world.dup2(fd, target_fd);
                let _ = world.close_fd(fd);
                if let Err(err) = dup_res {
                    write_builtin_stderr(state, world, "sysopen", &err.to_string());
                    return Ok(ExitStatus::FAILURE);
                }
            }
        }
        SysopenTarget::VarName(name) => {
            let sym = state.intern(name);
            let policy = state.core.options;
            if let Err(err) = state.core.scopes.set_var(
                sym,
                Value::Scalar(SmallBytes::from(fd.as_raw().to_string())),
                AssignScope::Default,
                &policy,
            ) {
                let _ = world.close_fd(fd);
                return Err(err.into());
            }
        }
    }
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
    let mut timeout_secs: Option<f64> = None;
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
            b't' => match fp.take_arg_or_err(state, world, "sysread", b't') {
                Ok(v) => {
                    let s = String::from_utf8_lossy(v);
                    let Ok(secs) = s.trim().parse::<f64>() else {
                        write_builtin_stderr(state, world, "sysread", "invalid timeout");
                        return Ok(ExitStatus::FAILURE);
                    };
                    if !secs.is_finite() || secs < 0.0 {
                        write_builtin_stderr(state, world, "sysread", "invalid timeout");
                        return Ok(ExitStatus::FAILURE);
                    }
                    timeout_secs = Some(secs);
                }
                Err(st) => return Ok(st),
            },
            _ => return Ok(fp.bad_option(state, world, "sysread", c)),
        }
    }

    let policy = state.core.options;
    if let Some(secs) = timeout_secs {
        let timeout_ms = (secs * 1000.0).clamp(0.0, f64::from(i32::MAX)) as i32;
        if let Ok(ready) = world.poll_readable(&[in_fd], timeout_ms)
            && ready.is_empty()
        {
            return Ok(ExitStatus(4));
        }
    }

    let mut buf = vec![0u8; bufsize];
    let n = loop {
        match world.read_fd(in_fd, &mut buf) {
            Ok(n) => break n,
            Err(err) if err.is_interrupted() => continue,
            Err(_) => {
                if let Some(ref cparam) = count_param
                    && is_valid_ident(cparam.as_bytes())
                {
                    let sym = state.intern(cparam.as_bytes());
                    state.core.scopes.set_var(
                        sym,
                        Value::Integer(-1),
                        AssignScope::Default,
                        &policy,
                    )?;
                }
                return Ok(ExitStatus(2));
            }
        }
    };
    buf.truncate(n);

    if let Some(ref cparam) = count_param
        && is_valid_ident(cparam.as_bytes())
    {
        let sym = state.intern(cparam.as_bytes());
        state
            .core
            .scopes
            .set_var(sym, Value::Integer(n as i64), AssignScope::Default, &policy)?;
    }

    if n == 0 {
        return Ok(ExitStatus(5));
    }

    if let Some(ofd) = out_fd {
        if write_all_fd(world, ofd, &buf).is_err() {
            if let Some(param) = fp.rest().first()
                && is_valid_ident(param.as_bytes())
            {
                let sym = state.intern(param.as_bytes());
                state.core.scopes.set_var(
                    sym,
                    Value::Scalar(SmallBytes::from(buf)),
                    AssignScope::Default,
                    &policy,
                )?;
            }
            return Ok(ExitStatus(3));
        }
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
        state.core.scopes.set_var(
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
        let policy = state.core.options;
        state.core.scopes.set_var(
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

fn parse_flock_time(raw: &[u8], allow_zero: bool) -> Option<f64> {
    let s = std::str::from_utf8(raw).ok()?.trim();
    let v = s.parse::<f64>().ok()?;
    let low_ok = if allow_zero { v >= 0.0 } else { v > 0.0 };
    (v.is_finite() && low_ok && v < MAX_FLOCK_SECS).then_some(v)
}

fn acquire_fd_lock<W: OsWorld>(
    world: &mut W,
    fd: Fd,
    read_only: bool,
    timeout_secs: Option<f64>,
    interval_secs: Option<f64>,
) -> Result<bool, osh_sys::SysError> {
    let exclusive = !read_only;
    match timeout_secs {
        None => world.fcntl_lock_fd(fd, exclusive, true),
        Some(timeout) => {
            let interval = interval_secs.unwrap_or(1.0);
            let deadline = Duration::from_secs_f64(timeout);
            let step_dur = Duration::from_secs_f64(interval);
            let start = Instant::now();
            loop {
                if world.fcntl_lock_fd(fd, exclusive, false)? {
                    return Ok(true);
                }
                let elapsed = start.elapsed();
                if elapsed >= deadline {
                    return Ok(false);
                }
                let rem = deadline.saturating_sub(elapsed);
                std::thread::sleep(step_dur.min(rem));
            }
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
    let mut timeout_secs: Option<f64> = None;
    let mut interval_secs: Option<f64> = None;
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'r' | b'e' => read_only = c == b'r',
            b't' => match fp.take_arg_or_err(state, world, "zsystem", b't') {
                Ok(v) => {
                    let Some(secs) = parse_flock_time(v, true) else {
                        write_builtin_stderr(
                            state,
                            world,
                            "zsystem",
                            &format!(
                                "flock: invalid timeout value: '{}'",
                                String::from_utf8_lossy(v)
                            ),
                        );
                        return Ok(ExitStatus::FAILURE);
                    };
                    timeout_secs = Some(secs);
                }
                Err(st) => return Ok(st),
            },
            b'i' => match fp.take_arg_or_err(state, world, "zsystem", b'i') {
                Ok(v) => {
                    let Some(secs) = parse_flock_time(v, false) else {
                        write_builtin_stderr(
                            state,
                            world,
                            "zsystem",
                            &format!(
                                "flock: invalid interval value: '{}'",
                                String::from_utf8_lossy(v)
                            ),
                        );
                        return Ok(ExitStatus::FAILURE);
                    };
                    interval_secs = Some(secs);
                }
                Err(st) => return Ok(st),
            },
            b'f' => fd_var = fp.take_arg().map(SmallBytes::from_slice),
            b'u' => {
                unlock_fd = fp
                    .take_arg()
                    .and_then(parse_int_arg)
                    .and_then(|n| i32::try_from(n).ok())
                    .and_then(|n| Fd::new(n).ok());
            }
            _ => return Ok(fp.bad_option(state, world, "zsystem", c)),
        }
    }

    if let Some(fd) = unlock_fd {
        if !osh_state::check_user_fd(state, fd) {
            write_builtin_stderr(
                state,
                world,
                "zsystem",
                &format!("flock: {}: bad file descriptor", fd.as_raw()),
            );
            return Ok(ExitStatus::FAILURE);
        }
        let _ = state.core.private_fds.take_proc_sub_by_fd(fd);
        let _ = world.close_fd(fd);
        return Ok(ExitStatus::SUCCESS);
    }

    let Some(path) = fp.rest().first() else {
        write_builtin_stderr(state, world, "zsystem", "flock: missing file path");
        return Ok(ExitStatus::FAILURE);
    };
    if !read_only && let Err(st) = check_write_path(state, world, "zsystem", path.as_bytes()) {
        return Ok(st);
    }
    let Ok(nfb) = NulFreeBytes::new(path.as_bytes()) else {
        write_builtin_stderr(state, world, "zsystem", "flock: invalid file path");
        return Ok(ExitStatus::FAILURE);
    };
    let rw_create = OpenFlags {
        read: true,
        write: true,
        create: true,
        trunc: false,
        append: false,
        excl: false,
        cloexec: true,
        nonblock: false,
    };
    let raw_fd = if read_only {
        world.open_fd(&nfb, OpenFlags::READ_ONLY, 0o666)
    } else {
        world
            .open_fd(&nfb, rw_create, 0o666)
            .or_else(|_| world.open_fd(&nfb, OpenFlags::WRITE_CREATE, 0o666))
    };
    let raw_fd = match raw_fd {
        Ok(fd) => fd,
        Err(err) => {
            write_builtin_stderr(state, world, "zsystem", &format!("flock: {err}"));
            return Ok(ExitStatus::FAILURE);
        }
    };
    // Lift to final protected high slot BEFORE acquiring the POSIX fcntl lock so closing
    // `raw_fd` during promotion cannot drop the newly acquired record lock.
    let lock_fd = match osh_state::lift_to_protected_slot(state, world, raw_fd) {
        Ok(fd) => fd,
        Err(err) => {
            write_builtin_stderr(state, world, "zsystem", &format!("flock: {err}"));
            return Ok(ExitStatus::FAILURE);
        }
    };
    match acquire_fd_lock(world, lock_fd, read_only, timeout_secs, interval_secs) {
        Ok(true) => {}
        Ok(false) => {
            let _ = world.close_fd(lock_fd);
            return Ok(ExitStatus(2));
        }
        Err(err) => {
            let _ = world.close_fd(lock_fd);
            write_builtin_stderr(state, world, "zsystem", &format!("flock: {err}"));
            return Ok(ExitStatus::FAILURE);
        }
    }
    if let Some(ref var_name) = fd_var
        && is_valid_ident(var_name.as_bytes())
    {
        let sym = state.intern(var_name.as_bytes());
        let policy = state.core.options;
        if let Err(err) = state.core.scopes.set_var(
            sym,
            Value::Scalar(SmallBytes::from(lock_fd.as_raw().to_string())),
            AssignScope::Default,
            &policy,
        ) {
            let _ = world.close_fd(lock_fd);
            return Err(err.into());
        }
    } else {
        let _ = state
            .core
            .private_fds
            .register(PrivateFdKind::FlockLock, lock_fd);
    }
    Ok(ExitStatus::SUCCESS)
}

/// `zselect [-rwe] [-t timeout] [-a array] [-A assoc] [fd ...]` (`zsh/zselect`).
pub(crate) fn builtin_zselect<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut timeout_cs: Option<u64> = None;
    let mut array_name = SmallBytes::from("reply");
    let mut read_fds: Vec<Fd> = Vec::new();
    let mut mode = b'r';
    let mut stop_flags = false;
    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].as_bytes();
        if !stop_flags && arg == b"--" {
            stop_flags = true;
            idx += 1;
            continue;
        }
        if !stop_flags && arg.len() >= 2 && arg[0] == b'-' {
            let mut j = 1usize;
            while j < arg.len() {
                match arg[j] {
                    b'r' | b'w' | b'e' => mode = arg[j],
                    b't' => {
                        let raw = if j + 1 < arg.len() {
                            &arg[j + 1..]
                        } else if idx + 1 < args.len() {
                            idx += 1;
                            args[idx].as_bytes()
                        } else {
                            write_builtin_stderr(
                                state,
                                world,
                                "zselect",
                                "argument expected after -t",
                            );
                            return Ok(ExitStatus::FAILURE);
                        };
                        let Some(cs) = parse_int_arg(raw).filter(|&n| n >= 0) else {
                            write_builtin_stderr(state, world, "zselect", "invalid timeout");
                            return Ok(ExitStatus::FAILURE);
                        };
                        timeout_cs = Some(cs as u64);
                        break;
                    }
                    b'a' => {
                        let raw = if j + 1 < arg.len() {
                            &arg[j + 1..]
                        } else if idx + 1 < args.len() {
                            idx += 1;
                            args[idx].as_bytes()
                        } else {
                            write_builtin_stderr(
                                state,
                                world,
                                "zselect",
                                "argument expected after -a",
                            );
                            return Ok(ExitStatus::FAILURE);
                        };
                        array_name = SmallBytes::from_slice(raw);
                        break;
                    }
                    b'A' => {
                        if j + 1 >= arg.len() {
                            idx += 1;
                        }
                        break;
                    }
                    other => {
                        write_builtin_stderr(
                            state,
                            world,
                            "zselect",
                            &format!("bad option: -{}", other as char),
                        );
                        return Ok(ExitStatus::FAILURE);
                    }
                }
                j += 1;
            }
            idx += 1;
            continue;
        }
        if let Some(n) = parse_int_arg(arg)
            && let Ok(fd_i32) = i32::try_from(n)
            && let Ok(fd) = Fd::new(fd_i32)
            && osh_state::check_user_fd(state, fd)
            && mode == b'r'
        {
            read_fds.push(fd);
        }
        idx += 1;
    }

    if read_fds.is_empty() {
        if let Some(cs) = timeout_cs
            && cs > 0
        {
            std::thread::sleep(Duration::from_millis(cs.saturating_mul(10)));
        }
        return Ok(ExitStatus::FAILURE);
    }

    let timeout_ms = match timeout_cs {
        Some(cs) => cs.saturating_mul(10).min(i32::MAX as u64) as i32,
        None => -1,
    };
    let ready = world
        .poll_readable(&read_fds, timeout_ms)
        .unwrap_or_default();
    if ready.is_empty() {
        return Ok(ExitStatus::FAILURE);
    }
    if is_valid_ident(array_name.as_bytes()) {
        let mut elems = Vec::with_capacity(ready.len() + 1);
        elems.push(SmallBytes::from("-r"));
        for r in &ready {
            elems.push(SmallBytes::from(r.fd.as_raw().to_string()));
        }
        let sym = state.intern(array_name.as_bytes());
        let policy = state.core.options;
        state
            .core
            .scopes
            .set_var(sym, Value::DenseArray(elems), AssignScope::Default, &policy)?;
    }
    Ok(ExitStatus::SUCCESS)
}
