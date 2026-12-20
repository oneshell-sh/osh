//! `read` builtin (`read [-rpkqszeEA] [-d delim] [-u fd] [-t [timeout]] [names...]`).

use osh_core::{DialectId, ExitStatus, Fd, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{ShellState, Value};
use osh_sys::{OsWorld, SysError};
use osh_vm::{EvalHost, VmError, element_text, store_text};

use crate::flags::FlagParser;
use crate::io_columns::{get_ifs, split_ifs_all, split_ifs_n, trim_ifs_ws};
use crate::util::{
    ERRNO_EBADF, is_utf8_locale, is_valid_ident, parse_int_arg, write_all_fd, write_builtin_stderr,
};
use crate::var_target::{assign_target, check_target};

/// `read [-rpkqszeEA] [-d delim] [-u fd] [-t [timeout]] [names...]`
pub(crate) fn builtin_read<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut raw = false;
    let mut read_chars: Option<usize> = None;
    let mut delim: SmallBytes = SmallBytes::from("\n");
    let mut array_mode = false;
    let mut bash_array_name: Option<SmallBytes> = None;
    let mut yes_no_mode = false;
    let mut from_buffer_stack = false;
    let mut echo_output = false;
    let mut no_assign = false;
    let mut in_fd = Fd::STDIN;
    let mut timeout_ms: Option<i32> = None;
    let mut utf8_cached: Option<bool> = None;
    let mut is_utf8 = |st: &ShellState| *utf8_cached.get_or_insert_with(|| is_utf8_locale(st));
    let bash = state.policy.dialect == DialectId::Bash;
    let multibyte = state.hot_opt(osh_state::HotOptions::MULTIBYTE);
    let mut fp = FlagParser::new(args).with_single_dash().skip_dash_digit();
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'r' => raw = true,
            b'A' => array_mode = true,
            b'a' if state.policy.dialect == DialectId::Bash => {
                match fp.take_arg_or_err(state, world, "read", b'a') {
                    Ok(name) => {
                        array_mode = true;
                        bash_array_name = Some(SmallBytes::from_slice(name));
                    }
                    Err(st) => return Ok(st),
                }
            }
            b'n' if state.policy.dialect == DialectId::Bash => {
                match fp.take_arg_or_err(state, world, "read", b'n') {
                    Ok(raw_n) => {
                        read_chars = parse_int_arg(raw_n).map(|n| n.max(0) as usize);
                    }
                    Err(st) => return Ok(st),
                }
            }
            b'q' => yes_no_mode = true,
            b'z' => from_buffer_stack = true,
            b'e' => {
                echo_output = true;
                no_assign = true;
            }
            b'E' => echo_output = true,
            b'p' if state.policy.dialect == DialectId::Bash => {
                match fp.take_arg_or_err(state, world, "read", b'p') {
                    Ok(prompt) => {
                        if state.interactive {
                            let _ = write_all_fd(world, Fd::STDERR, prompt);
                        }
                    }
                    Err(st) => return Ok(st),
                }
            }
            b'p' => {
                let Some(read_fd) = state
                    .coproc_fds
                    .as_ref()
                    .and_then(|(r, _)| r.as_ref())
                    .and_then(osh_state::PrivateFdHandle::current)
                else {
                    write_builtin_stderr(state, world, "read", "no coprocess");
                    return Ok(ExitStatus::FAILURE);
                };
                in_fd = read_fd;
            }
            b's' => {}
            b'k' => {
                read_chars = match fp.take_opt_arg_if(|b| parse_int_arg(b).is_some()) {
                    Some(raw_n) => parse_int_arg(raw_n).map(|n| n.max(0) as usize),
                    None => Some(1),
                };
            }
            b'd' => match fp.take_arg_or_err(state, world, "read", b'd') {
                Ok(dbytes) => {
                    let utf8 = dbytes.iter().any(|&b| b >= 0x80) && is_utf8(state);
                    delim = first_delim_unit(dbytes, utf8);
                }
                Err(st) => return Ok(st),
            },
            b'u' => match fp.take_fd(state, world, "read", b'u') {
                Ok(fd_val) => in_fd = fd_val,
                Err(st) => return Ok(st),
            },
            b't' => {
                let ms = match fp.take_opt_arg_if(is_timeout_arg) {
                    Some(raw_t) => parse_timeout_ms(raw_t),
                    None => 0,
                };
                timeout_ms = Some(ms);
            }
            _ => return Ok(fp.bad_option(state, world, "read", c)),
        }
    }

    let var_specs = fp.rest();
    let mut single_var: Option<&[u8]> = None;
    let mut extra_vars: Vec<&[u8]> = Vec::new();
    if let Some(ref arr_name) = bash_array_name {
        single_var = Some(arr_name.as_bytes());
    }
    for (pos, spec) in var_specs.iter().enumerate() {
        let b = spec.as_bytes();
        let name = if pos == 0
            && let Some(qpos) = b.iter().position(|&c| c == b'?')
        {
            if state.interactive {
                let _ = write_all_fd(world, Fd::STDERR, &b[qpos + 1..]);
            }
            &b[..qpos]
        } else {
            b
        };
        if single_var.is_none() {
            single_var = Some(name);
        } else {
            extra_vars.push(name);
        }
    }

    if !from_buffer_stack && let Some(ms) = timeout_ms {
        let ready = world.poll_readable(&[in_fd], ms).unwrap_or_default();
        if !ready.iter().any(|r| r.readable || r.hangup || r.error) {
            return Ok(ExitStatus::FAILURE);
        }
    }

    if yes_no_mode {
        let utf8 = is_utf8(state);
        let (buf, hit_eof) = match read_one_char(world, in_fd, utf8) {
            Ok(pair) => pair,
            Err(err) => return Ok(read_failed(state, world, in_fd, err)),
        };
        let is_yes = !hit_eof && buf.len() == 1 && matches!(buf[0], b'y' | b'Y');
        let answer: &[u8] = if is_yes { b"y" } else { b"n" };
        if echo_output {
            let mut out = answer.to_vec();
            out.push(b'\n');
            write_all_fd(world, Fd::STDOUT, &out)?;
        }
        if !no_assign {
            let target = single_var.unwrap_or(b"REPLY");
            if !check_target("read", target, state, world) {
                return Ok(ExitStatus::FAILURE);
            }
            if !assign_target(target, SmallBytes::from_slice(answer), state, world, host)? {
                return Ok(ExitStatus::FAILURE);
            }
        }
        return Ok(if hit_eof {
            ExitStatus(2)
        } else if is_yes {
            ExitStatus::SUCCESS
        } else {
            ExitStatus::FAILURE
        });
    }

    let ifs = validate_ifs(state, world, multibyte, &mut is_utf8);

    let mut scratch_owned: Option<Vec<u8>> = None;
    let (line_vec, hit_eof) = if from_buffer_stack {
        match state.buffer_stack.pop() {
            Some(buf) => (buf.as_bytes().to_vec(), false),
            None => return Ok(ExitStatus::FAILURE),
        }
    } else if read_chars.is_none() && delim.len() == 1 {
        let mut scratch = std::mem::take(&mut state.read_scratch);
        scratch.clear();
        let res = read_until_byte_into(world, in_fd, delim.as_bytes()[0], raw, &mut scratch);
        match res {
            Ok(hit_eof) => {
                scratch_owned = Some(scratch);
                (Vec::new(), hit_eof)
            }
            Err(err) => {
                restore_read_scratch(state, scratch);
                return Ok(read_failed(state, world, in_fd, err));
            }
        }
    } else {
        let input = match read_chars {
            Some(count) => read_n_chars(world, in_fd, count, is_utf8(state)),
            None => read_until_delim(world, in_fd, delim.as_bytes(), raw),
        };
        match input {
            Ok(pair) => pair,
            Err(err) => return Ok(read_failed(state, world, in_fd, err)),
        }
    };
    let line: &[u8] = scratch_owned.as_deref().unwrap_or(&line_vec);

    if array_mode {
        let utf8 = is_utf8(state);
        let target = single_var.unwrap_or(b"reply");
        if !no_assign && !is_valid_ident(target) {
            if let Some(s) = scratch_owned {
                restore_read_scratch(state, s);
            }
            write_builtin_stderr(state, world, "read", "invalid identifier");
            return Ok(ExitStatus::FAILURE);
        }
        let fields = split_ifs_all(line, &ifs, utf8);
        if echo_output {
            let mut out = Vec::new();
            for elem in &fields {
                out.extend_from_slice(elem.as_bytes());
                out.push(b'\n');
            }
            if let Some(s) = scratch_owned.take() {
                restore_read_scratch(state, s);
            }
            write_all_fd(world, Fd::STDOUT, &out)?;
        }
        if let Some(s) = scratch_owned.take() {
            restore_read_scratch(state, s);
        }
        if !no_assign {
            let sym = state.intern(target);
            let mut elements = Vec::with_capacity(fields.len());
            for field in fields {
                elements.push(element_text(sym, field, state, world, host)?);
            }
            let policy = state.policy.clone();
            state.scopes.set_var(
                sym,
                Value::indexed(elements, state.policy.sparse_arrays),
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

    let Some(first_var) = single_var else {
        if echo_output {
            let mut out = line.to_vec();
            out.push(b'\n');
            write_all_fd(world, Fd::STDOUT, &out)?;
        }
        let val = (!no_assign).then(|| SmallBytes::from_slice(line));
        if let Some(s) = scratch_owned {
            restore_read_scratch(state, s);
        }
        if let Some(v) = val {
            let sym = state.intern_str("REPLY");
            store_text(sym, v, state, world, host)?;
        }
        return Ok(if hit_eof {
            ExitStatus::FAILURE
        } else {
            ExitStatus::SUCCESS
        });
    };

    if extra_vars.is_empty() {
        let name = first_var;
        let plain_var = !no_assign && !name.contains(&b'[');
        if plain_var {
            if !is_valid_ident(name) {
                if let Some(s) = scratch_owned {
                    restore_read_scratch(state, s);
                }
                let text = String::from_utf8_lossy(name);
                if state.policy.dialect == DialectId::Zsh {
                    crate::util::write_shell_stderr(
                        state,
                        world,
                        &format!("not an identifier: {text}"),
                    );
                } else {
                    write_builtin_stderr(
                        state,
                        world,
                        "read",
                        &format!("`{text}': not a valid identifier"),
                    );
                }
                return Ok(ExitStatus::FAILURE);
            }
        } else if !no_assign && !check_target("read", name, state, world) {
            if let Some(s) = scratch_owned {
                restore_read_scratch(state, s);
            }
            return Ok(ExitStatus::FAILURE);
        }
        let trimmed = if ifs.is_empty() {
            SmallBytes::from_slice(line)
        } else if bash {
            let utf8 = is_utf8(state);
            let mut parts = split_ifs_n(line, &ifs, 1, utf8, true);
            parts.pop().unwrap_or_default()
        } else {
            SmallBytes::from_slice(trim_ifs_ws(line, ifs.as_bytes()))
        };
        if let Some(s) = scratch_owned {
            restore_read_scratch(state, s);
        }
        if echo_output {
            let mut out = trimmed.as_bytes().to_vec();
            out.push(b'\n');
            write_all_fd(world, Fd::STDOUT, &out)?;
        }
        if plain_var {
            let sym = state.intern(name);
            store_text(sym, trimmed, state, world, host)?;
        } else if !no_assign && !assign_target(name, trimmed, state, world, host)? {
            return Ok(ExitStatus::FAILURE);
        }
    } else {
        let total_vars = 1 + extra_vars.len();
        let utf8 = is_utf8(state);
        let parts = split_ifs_n(line, &ifs, total_vars, utf8, bash);
        if let Some(s) = scratch_owned {
            restore_read_scratch(state, s);
        }
        if echo_output {
            let mut out = Vec::new();
            for part in &parts {
                out.extend_from_slice(part.as_bytes());
                out.push(b'\n');
            }
            write_all_fd(world, Fd::STDOUT, &out)?;
        }
        if !no_assign {
            for (idx_v, name) in std::iter::once(first_var)
                .chain(extra_vars.iter().copied())
                .enumerate()
            {
                if !check_target("read", name, state, world) {
                    return Ok(ExitStatus::FAILURE);
                }
                let val = parts.get(idx_v).cloned().unwrap_or_default();
                if !assign_target(name, val, state, world, host)? {
                    return Ok(ExitStatus::FAILURE);
                }
            }
        }
    }

    Ok(if hit_eof {
        ExitStatus::FAILURE
    } else {
        ExitStatus::SUCCESS
    })
}

/// Reports that the input could not be read. Zsh only returns the status.
fn read_failed<W: OsWorld>(state: &ShellState, world: &mut W, fd: Fd, err: SysError) -> ExitStatus {
    if state.policy.dialect != DialectId::Zsh && err.errno() != ERRNO_EBADF {
        let text = format!("{}: read error: {}", fd.as_raw(), err.reason());
        write_builtin_stderr(state, world, "read", &text);
    }
    ExitStatus::FAILURE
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

fn first_delim_unit(dbytes: &[u8], utf8: bool) -> SmallBytes {
    if dbytes.is_empty() {
        return SmallBytes::from_slice(&[0]);
    }
    if utf8
        && let Ok(s) = std::str::from_utf8(dbytes)
        && let Some(ch) = s.chars().next()
    {
        return SmallBytes::from_slice(&dbytes[..ch.len_utf8()]);
    }
    SmallBytes::from_slice(&dbytes[..1])
}

fn validate_ifs<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    multibyte: bool,
    is_utf8: &mut impl FnMut(&ShellState) -> bool,
) -> SmallBytes {
    let ifs = get_ifs(state);
    if !multibyte || ifs.is_empty() || ifs.as_bytes().is_ascii() {
        return ifs;
    }
    let invalid = if is_utf8(state) {
        std::str::from_utf8(ifs.as_bytes()).is_err()
    } else {
        true
    };
    if invalid {
        write_builtin_stderr(
            state,
            world,
            "read",
            "IFS has an invalid character; resetting IFS to default",
        );
        let default_ifs = SmallBytes::from(" \t\n\0");
        let sym = state.intern_str("IFS");
        let policy = state.policy.clone();
        let _ = state.scopes.set_var(
            sym,
            Value::Scalar(default_ifs.clone()),
            AssignScope::Default,
            &policy,
        );
        return default_ifs;
    }
    ifs
}

fn utf8_seq_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if (first & 0xe0) == 0xc0 {
        2
    } else if (first & 0xf0) == 0xe0 {
        3
    } else if (first & 0xf8) == 0xf0 {
        4
    } else {
        1
    }
}

fn read_one_char<W: OsWorld>(
    world: &mut W,
    fd: Fd,
    utf8: bool,
) -> Result<(Vec<u8>, bool), SysError> {
    let mut byte = [0u8; 1];
    let first = loop {
        match world.read_fd(fd, &mut byte) {
            Ok(0) => return Ok((Vec::new(), true)),
            Ok(_) => break byte[0],
            Err(e) if e.is_interrupted() => continue,
            Err(e) => return Err(e),
        }
    };
    let mut out = vec![first];
    if utf8 {
        let want = utf8_seq_len(first);
        for _ in 1..want {
            loop {
                match world.read_fd(fd, &mut byte) {
                    Ok(0) => return Ok((out, false)),
                    Ok(_) => {
                        out.push(byte[0]);
                        break;
                    }
                    Err(e) if e.is_interrupted() => continue,
                    Err(e) => return Err(e),
                }
            }
        }
    }
    Ok((out, false))
}

fn read_n_chars<W: OsWorld>(
    world: &mut W,
    fd: Fd,
    count: usize,
    utf8: bool,
) -> Result<(Vec<u8>, bool), SysError> {
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let (ch, hit_eof) = read_one_char(world, fd, utf8)?;
        if hit_eof {
            return Ok((out, true));
        }
        out.extend_from_slice(&ch);
    }
    Ok((out, false))
}

const READ_SCRATCH_MAX_CAP: usize = 65_536;

#[inline]
fn restore_read_scratch(state: &mut ShellState, mut buf: Vec<u8>) {
    if buf.capacity() > READ_SCRATCH_MAX_CAP {
        buf = Vec::new();
    }
    state.read_scratch = buf;
}

fn read_until_byte_into<W: OsWorld>(
    world: &mut W,
    fd: Fd,
    delim: u8,
    raw: bool,
    out: &mut Vec<u8>,
) -> Result<bool, SysError> {
    if let Some(hit_eof) = world.read_until_byte_buffered(fd, delim, raw, out)? {
        return Ok(hit_eof);
    }
    if world.seek_fd_rel(fd, 0).is_ok() {
        return read_until_delim_seekable_into(world, fd, delim, raw, out);
    }
    let mut byte = [0u8; 1];
    let mut escaped = false;
    loop {
        match world.read_fd(fd, &mut byte) {
            Ok(0) => return Ok(true),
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
                    return Ok(false);
                }
                out.push(b);
            }
            Err(e) if e.is_interrupted() => continue,
            Err(e) => return Err(e),
        }
    }
}

fn read_until_delim<W: OsWorld>(
    world: &mut W,
    fd: Fd,
    delim: &[u8],
    raw: bool,
) -> Result<(Vec<u8>, bool), SysError> {
    if delim.len() == 1 {
        let mut buf = Vec::new();
        let hit_eof = read_until_byte_into(world, fd, delim[0], raw, &mut buf)?;
        return Ok((buf, hit_eof));
    }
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
                out.push(b);
                if !delim.is_empty() && out.ends_with(delim) {
                    out.truncate(out.len() - delim.len());
                    return Ok((out, false));
                }
            }
            Err(e) if e.is_interrupted() => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Chunked 4 KiB reader for seekable regular files, rewinding unread bytes via `SEEK_CUR`.
fn read_until_delim_seekable_into<W: OsWorld>(
    world: &mut W,
    fd: Fd,
    delim: u8,
    raw: bool,
    out: &mut Vec<u8>,
) -> Result<bool, SysError> {
    let mut buf = [0u8; 4096];
    let mut escaped = false;
    loop {
        let n = match world.read_fd(fd, &mut buf) {
            Ok(0) => return Ok(true),
            Ok(n) => n,
            Err(e) if e.is_interrupted() => continue,
            Err(e) => return Err(e),
        };
        let chunk = &buf[..n];
        if raw {
            if let Some(pos) = chunk.iter().position(|&b| b == delim) {
                out.extend_from_slice(&chunk[..pos]);
                let unread = n - (pos + 1);
                if unread > 0 {
                    let _ = world.seek_fd_rel(fd, -(unread as i64));
                }
                return Ok(false);
            }
            out.extend_from_slice(chunk);
            continue;
        }
        for (idx, &b) in chunk.iter().enumerate() {
            if escaped {
                escaped = false;
                if b != b'\n' {
                    out.push(b);
                }
                continue;
            }
            if b == b'\\' {
                escaped = true;
                continue;
            }
            if b == delim {
                let unread = n - (idx + 1);
                if unread > 0 {
                    let _ = world.seek_fd_rel(fd, -(unread as i64));
                }
                return Ok(false);
            }
            out.push(b);
        }
    }
}

fn parse_timeout_ms(raw: &[u8]) -> i32 {
    let Ok(s) = std::str::from_utf8(raw) else {
        return 0;
    };
    let Ok(secs) = s.trim().parse::<f64>() else {
        return 0;
    };
    if !secs.is_finite() || secs <= 0.0 {
        return 0;
    }
    let ms = (secs * 1000.0).ceil();
    if ms >= f64::from(i32::MAX) {
        i32::MAX
    } else {
        ms as i32
    }
}
