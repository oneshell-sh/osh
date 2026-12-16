//! `read` builtin (`read [-rpkqszeEA] [-d delim] [-u fd] [-t [timeout]] [names...]`).

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{ShellState, Value};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::io_columns::{get_ifs, split_ifs_all, split_ifs_n, trim_ifs_ws};
use crate::util::{is_valid_ident, parse_int_arg, write_all_fd, write_stderr};

/// `read [-rpkqszeEA] [-d delim] [-u fd] [-t [timeout]] [names...]`
pub(crate) fn builtin_read<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut raw = false;
    let mut read_chars: Option<usize> = None;
    let mut delim: u8 = b'\n';
    let mut array_mode = false;
    let mut yes_no_mode = false;
    let mut from_buffer_stack = false;
    let mut echo_output = false;
    let mut no_assign = false;
    let mut in_fd = Fd::STDIN;
    let mut idx = 0usize;

    while idx < args.len() {
        let bytes = args[idx].as_bytes();
        if bytes == b"--" || bytes == b"-" {
            idx += 1;
            break;
        }
        if bytes.len() < 2 || bytes[0] != b'-' || bytes[1].is_ascii_digit() {
            break;
        }
        let mut ci = 1usize;
        let mut consumed_next = false;
        while ci < bytes.len() {
            match bytes[ci] {
                b'r' => raw = true,
                b'A' => array_mode = true,
                b'q' => yes_no_mode = true,
                b'z' => from_buffer_stack = true,
                b'e' => {
                    echo_output = true;
                    no_assign = true;
                }
                b'E' => {
                    echo_output = true;
                }
                b'p' | b's' => {}
                b'k' => {
                    if ci + 1 < bytes.len() {
                        read_chars = parse_int_arg(&bytes[ci + 1..]).map(|n| n.max(0) as usize);
                        break;
                    } else if let Some(next) = args.get(idx + 1)
                        && let Some(n) = parse_int_arg(next.as_bytes())
                    {
                        read_chars = Some(n.max(0) as usize);
                        consumed_next = true;
                        break;
                    } else {
                        read_chars = Some(1);
                    }
                }
                b'd' => {
                    let dbytes = if ci + 1 < bytes.len() {
                        &bytes[ci + 1..]
                    } else if let Some(next) = args.get(idx + 1) {
                        consumed_next = true;
                        next.as_bytes()
                    } else {
                        write_stderr(world, "read", "option requires an argument: -d");
                        return Ok(ExitStatus::FAILURE);
                    };
                    delim = dbytes.first().copied().unwrap_or(0);
                    break;
                }
                b'u' => {
                    let fd_bytes = if ci + 1 < bytes.len() {
                        &bytes[ci + 1..]
                    } else if let Some(next) = args.get(idx + 1) {
                        consumed_next = true;
                        next.as_bytes()
                    } else {
                        write_stderr(world, "read", "option requires an argument: -u");
                        return Ok(ExitStatus::FAILURE);
                    };
                    let Some(fd_val) = parse_int_arg(fd_bytes)
                        .and_then(|n| i32::try_from(n).ok())
                        .and_then(|n| Fd::new(n).ok())
                    else {
                        write_stderr(world, "read", "bad file descriptor");
                        return Ok(ExitStatus::FAILURE);
                    };
                    in_fd = fd_val;
                    break;
                }
                b't' => {
                    if ci + 1 < bytes.len() {
                        break;
                    }
                    if let Some(next) = args.get(idx + 1)
                        && is_timeout_arg(next.as_bytes())
                    {
                        consumed_next = true;
                    }
                    break;
                }
                _ => {
                    write_stderr(
                        world,
                        "read",
                        &format!("bad option: {}", String::from_utf8_lossy(bytes)),
                    );
                    return Ok(ExitStatus::FAILURE);
                }
            }
            ci += 1;
        }
        idx += if consumed_next { 2 } else { 1 };
    }

    let var_specs = &args[idx..];
    let mut var_names: Vec<&[u8]> = Vec::with_capacity(var_specs.len());
    for (pos, spec) in var_specs.iter().enumerate() {
        let b = spec.as_bytes();
        if pos == 0
            && let Some(qpos) = b.iter().position(|&c| c == b'?')
        {
            if state.interactive {
                let _ = write_all_fd(world, Fd::STDERR, &b[qpos + 1..]);
            }
            var_names.push(&b[..qpos]);
        } else {
            var_names.push(b);
        }
    }

    let policy = state.policy.clone();

    if yes_no_mode {
        let (buf, hit_eof) = read_n_bytes(world, in_fd, 1)?;
        let is_yes = !hit_eof && matches!(buf.first().copied(), Some(b'y' | b'Y'));
        let answer: &[u8] = if is_yes { b"y" } else { b"n" };
        if echo_output {
            let mut out = answer.to_vec();
            out.push(b'\n');
            write_all_fd(world, Fd::STDOUT, &out)?;
        }
        if !no_assign {
            let target = var_names.first().copied().unwrap_or(b"REPLY");
            if !is_valid_ident(target) {
                write_stderr(world, "read", "invalid identifier");
                return Ok(ExitStatus::FAILURE);
            }
            let sym = state.intern(target);
            state.scopes.set_var(
                sym,
                Value::Scalar(SmallBytes::from_slice(answer)),
                AssignScope::Default,
                &policy,
            )?;
        }
        return Ok(if is_yes {
            ExitStatus::SUCCESS
        } else {
            ExitStatus::FAILURE
        });
    }

    let (line, hit_eof) = if from_buffer_stack {
        match state.buffer_stack.pop() {
            Some(buf) => (buf.as_bytes().to_vec(), false),
            None => return Ok(ExitStatus::FAILURE),
        }
    } else if let Some(count) = read_chars {
        read_n_bytes(world, in_fd, count)?
    } else {
        read_until_delim(world, in_fd, delim, raw)?
    };

    if array_mode {
        let target = var_names.first().copied().unwrap_or(b"reply");
        if !no_assign && !is_valid_ident(target) {
            write_stderr(world, "read", "invalid identifier");
            return Ok(ExitStatus::FAILURE);
        }
        let ifs = get_ifs(state);
        let fields = split_ifs_all(&line, &ifs);
        if echo_output {
            let mut out = Vec::new();
            for elem in &fields {
                out.extend_from_slice(elem.as_bytes());
                out.push(b'\n');
            }
            write_all_fd(world, Fd::STDOUT, &out)?;
        }
        if !no_assign {
            let sym = state.intern(target);
            state.scopes.set_var(
                sym,
                Value::DenseArray(fields),
                AssignScope::Default,
                &policy,
            )?;
        }
        return Ok(if hit_eof {
            ExitStatus::FAILURE
        } else {
            ExitStatus::SUCCESS
        });
    }

    if var_names.is_empty() {
        if echo_output {
            let mut out = line.clone();
            out.push(b'\n');
            write_all_fd(world, Fd::STDOUT, &out)?;
        }
        if !no_assign {
            let sym = state.intern_str("REPLY");
            state.scopes.set_var(
                sym,
                Value::Scalar(SmallBytes::from(line)),
                AssignScope::Default,
                &policy,
            )?;
        }
        return Ok(if hit_eof {
            ExitStatus::FAILURE
        } else {
            ExitStatus::SUCCESS
        });
    }

    if var_names.len() == 1 {
        let name = var_names[0];
        if !no_assign && !is_valid_ident(name) {
            write_stderr(world, "read", "invalid identifier");
            return Ok(ExitStatus::FAILURE);
        }
        let ifs = get_ifs(state);
        let trimmed = trim_ifs_ws(&line, ifs.as_bytes());
        if echo_output {
            let mut out = trimmed.to_vec();
            out.push(b'\n');
            write_all_fd(world, Fd::STDOUT, &out)?;
        }
        if !no_assign {
            let sym = state.intern(name);
            state.scopes.set_var(
                sym,
                Value::Scalar(SmallBytes::from_slice(trimmed)),
                AssignScope::Default,
                &policy,
            )?;
        }
    } else {
        let ifs = get_ifs(state);
        let parts = split_ifs_n(&line, &ifs, var_names.len());
        if echo_output {
            let mut out = Vec::new();
            for part in &parts {
                out.extend_from_slice(part.as_bytes());
                out.push(b'\n');
            }
            write_all_fd(world, Fd::STDOUT, &out)?;
        }
        if !no_assign {
            for (idx_v, &name) in var_names.iter().enumerate() {
                if !is_valid_ident(name) {
                    write_stderr(world, "read", "invalid identifier");
                    return Ok(ExitStatus::FAILURE);
                }
                let val = parts.get(idx_v).cloned().unwrap_or_default();
                let sym = state.intern(name);
                state
                    .scopes
                    .set_var(sym, Value::Scalar(val), AssignScope::Default, &policy)?;
            }
        }
    }

    Ok(if hit_eof {
        ExitStatus::FAILURE
    } else {
        ExitStatus::SUCCESS
    })
}

fn is_timeout_arg(raw: &[u8]) -> bool {
    if raw.is_empty() {
        return false;
    }
    let Ok(s) = std::str::from_utf8(raw) else {
        return false;
    };
    s.parse::<f64>().is_ok()
}

fn read_n_bytes<W: OsWorld>(
    world: &mut W,
    fd: Fd,
    count: usize,
) -> Result<(Vec<u8>, bool), VmError> {
    let mut out = Vec::with_capacity(count);
    let mut byte = [0u8; 1];
    for _ in 0..count {
        loop {
            match world.read_fd(fd, &mut byte) {
                Ok(0) => return Ok((out, true)),
                Ok(_) => {
                    out.push(byte[0]);
                    break;
                }
                Err(e) if e.is_interrupted() => continue,
                Err(e) => return Err(VmError::Sys(e)),
            }
        }
    }
    Ok((out, false))
}

fn read_until_delim<W: OsWorld>(
    world: &mut W,
    fd: Fd,
    delim: u8,
    raw: bool,
) -> Result<(Vec<u8>, bool), VmError> {
    let mut out = Vec::new();
    let mut byte = [0u8; 1];
    let mut escaped = false;
    loop {
        match world.read_fd(fd, &mut byte) {
            Ok(0) => return Ok((out, true)),
            Ok(_) => {
                let b = byte[0];
                if escaped {
                    escaped = false;
                    if b != b'\n' {
                        out.push(b);
                    }
                    continue;
                }
                if !raw && b == b'\\' {
                    escaped = true;
                    continue;
                }
                if b == delim {
                    return Ok((out, false));
                }
                out.push(b);
            }
            Err(e) if e.is_interrupted() => continue,
            Err(e) => return Err(VmError::Sys(e)),
        }
    }
}
