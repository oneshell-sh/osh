//! I/O builtins: `echo`, `print`, `printf`, and `read`.

use osh_core::{DialectId, ExitStatus, Fd, SmallBytes};
use osh_hir::AssignScope;
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::{ShellState, Value};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError, expand_prompt};

use crate::printf::run_printf;
use crate::printf::spec::expand_tabs_into;
use crate::util::{is_valid_ident, parse_int_arg, unescape_bytes, write_all_fd, write_stderr};

/// `echo [-neE] [args...]`
///
/// Matches Zsh default escape interpretation unless `-E` is passed or POSIX emulation is active.
pub(crate) fn builtin_echo<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut no_newline = false;
    let mut interpret_escapes = state.policy.dialect != DialectId::Posix
        && !state.get_zsh_option("bsdecho").unwrap_or(false);
    let mut idx = 0usize;

    while idx < args.len() {
        let bytes = args[idx].as_bytes();
        if bytes.len() >= 2
            && bytes[0] == b'-'
            && bytes[1..].iter().all(|&b| matches!(b, b'n' | b'e' | b'E'))
        {
            for &flag in &bytes[1..] {
                match flag {
                    b'n' => no_newline = true,
                    b'e' => interpret_escapes = true,
                    b'E' => interpret_escapes = false,
                    _ => {}
                }
            }
            idx += 1;
        } else {
            break;
        }
    }

    let mut out = Vec::new();
    let mut stopped = false;
    for (pos, arg) in args[idx..].iter().enumerate() {
        if pos > 0 {
            out.push(b' ');
        }
        if interpret_escapes {
            if unescape_bytes(arg.as_bytes(), &mut out, true) {
                stopped = true;
                break;
            }
        } else {
            out.extend_from_slice(arg.as_bytes());
        }
    }
    if !no_newline && !stopped {
        out.push(b'\n');
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(ExitStatus::SUCCESS)
}

/// `print [-rRnNlPuofz] [args...]`
pub(crate) fn builtin_print<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut raw = false;
    let mut no_newline = false;
    let mut per_line = false;
    let mut nul_sep = false;
    let mut prompt_expand = false;
    let mut sort_asc = false;
    let mut sort_desc = false;
    let mut sort_ci = false;
    let mut filter_match = false;
    let mut dir_replace = false;
    let mut tab_expand: Option<(usize, bool)> = None;
    let mut out_fd = Fd::STDOUT;
    let mut printf_fmt: Option<SmallBytes> = None;
    let mut target_var: Option<SmallBytes> = None;
    let mut to_buffer = false;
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
        let mut valid_cluster = true;
        while ci < bytes.len() {
            match bytes[ci] {
                b'r' | b'R' => raw = true,
                b'n' => no_newline = true,
                b'l' => per_line = true,
                b'N' => nul_sep = true,
                b'P' => prompt_expand = true,
                b'o' => {
                    sort_asc = true;
                    sort_desc = false;
                }
                b'O' => {
                    sort_desc = true;
                    sort_asc = false;
                }
                b'i' => sort_ci = true,
                b'm' => filter_match = true,
                b'D' => dir_replace = true,
                b'z' | b's' => to_buffer = true,
                b'u' => {
                    let fd_bytes = if ci + 1 < bytes.len() {
                        &bytes[ci + 1..]
                    } else if let Some(next) = args.get(idx + 1) {
                        consumed_next = true;
                        next.as_bytes()
                    } else {
                        write_stderr(world, "print", "option requires an argument: -u");
                        return Ok(ExitStatus::FAILURE);
                    };
                    let Some(fd_num) = parse_int_arg(fd_bytes)
                        .and_then(|n| i32::try_from(n).ok())
                        .and_then(|n| Fd::new(n).ok())
                    else {
                        write_stderr(world, "print", "bad file descriptor");
                        return Ok(ExitStatus::FAILURE);
                    };
                    out_fd = fd_num;
                    break;
                }
                b'f' => {
                    let fmt_val = if ci + 1 < bytes.len() {
                        SmallBytes::from_slice(&bytes[ci + 1..])
                    } else if let Some(next) = args.get(idx + 1) {
                        consumed_next = true;
                        next.clone()
                    } else {
                        write_stderr(world, "print", "option requires an argument: -f");
                        return Ok(ExitStatus::FAILURE);
                    };
                    printf_fmt = Some(fmt_val);
                    break;
                }
                b'v' => {
                    let var_val = if ci + 1 < bytes.len() {
                        SmallBytes::from_slice(&bytes[ci + 1..])
                    } else if let Some(next) = args.get(idx + 1) {
                        consumed_next = true;
                        next.clone()
                    } else {
                        write_stderr(world, "print", "option requires an argument: -v");
                        return Ok(ExitStatus::FAILURE);
                    };
                    target_var = Some(var_val);
                    break;
                }
                b'C' => {
                    if ci + 1 < bytes.len() {
                        break;
                    }
                    if let Some(next) = args.get(idx + 1)
                        && !next.is_empty()
                        && next.as_bytes().iter().all(u8::is_ascii_digit)
                    {
                        consumed_next = true;
                    }
                }
                b'x' | b'X' => {
                    let all_tabs = bytes[ci] == b'X';
                    let num_b = if ci + 1 < bytes.len() {
                        &bytes[ci + 1..]
                    } else if let Some(next) = args.get(idx + 1) {
                        consumed_next = true;
                        next.as_bytes()
                    } else {
                        write_stderr(world, "print", "option requires an argument");
                        return Ok(ExitStatus::FAILURE);
                    };
                    let tab = parse_int_arg(num_b).unwrap_or(0).max(0) as usize;
                    tab_expand = Some((tab, all_tabs));
                    break;
                }
                b'a' | b'c' | b'p' => {}
                _ => {
                    valid_cluster = false;
                    break;
                }
            }
            ci += 1;
        }
        if !valid_cluster {
            write_stderr(
                world,
                "print",
                &format!("bad option: {}", String::from_utf8_lossy(bytes)),
            );
            return Ok(ExitStatus::FAILURE);
        }
        idx += if consumed_next { 2 } else { 1 };
    }

    if to_buffer {
        return Ok(ExitStatus::SUCCESS);
    }

    let mut items: Vec<SmallBytes> = args[idx..].to_vec();
    if filter_match {
        if items.is_empty() {
            return Ok(ExitStatus::SUCCESS);
        }
        let pat_raw = items.remove(0);
        let pat = compile_pattern_bytes(
            pat_raw.as_bytes(),
            PatternOpts {
                extended_glob: state.syntax.extended_glob,
                ksh_glob: state.syntax.ksh_glob,
                nocase: state.policy.glob_nocase,
            },
        );
        items.retain(|it| pat.is_match(it.as_bytes()));
        if items.is_empty() {
            return Ok(ExitStatus::SUCCESS);
        }
    }
    if sort_asc || sort_desc {
        if sort_ci {
            items.sort_by(|a, b| {
                let ord = a
                    .as_bytes()
                    .to_ascii_lowercase()
                    .cmp(&b.as_bytes().to_ascii_lowercase())
                    .then_with(|| a.cmp(b));
                if sort_desc { ord.reverse() } else { ord }
            });
        } else if sort_desc {
            items.sort_by(|a, b| b.cmp(a));
        } else {
            items.sort();
        }
    }
    if dir_replace {
        let home = state
            .interner
            .lookup(b"HOME")
            .and_then(|s| state.scopes.get(s, state.policy.scope_mode))
            .and_then(|slot| slot.value.as_ref())
            .map(|v| v.to_scalar_bytes(b' '));
        for item in &mut items {
            let b = item.as_bytes();
            if let Some(ref h) = home
                && !h.is_empty()
                && h.as_bytes() != b"/"
                && let Some(rest) = b.strip_prefix(h.as_bytes())
                && (rest.is_empty() || rest.starts_with(b"/"))
            {
                let mut v = Vec::with_capacity(1 + rest.len());
                v.push(b'~');
                v.extend_from_slice(rest);
                *item = SmallBytes::from(v);
            }
        }
    }

    if let Some(fmt_val) = printf_fmt {
        let mut pf_args = Vec::with_capacity(items.len() + 4);
        if let Some(var_name) = target_var {
            pf_args.push(SmallBytes::from("-v"));
            pf_args.push(var_name);
        }
        pf_args.push(SmallBytes::from("--"));
        pf_args.push(fmt_val);
        for arg in items {
            if prompt_expand {
                pf_args.push(expand_prompt(arg.as_bytes(), state, world));
            } else {
                pf_args.push(arg);
            }
        }
        return run_printf(&pf_args, state, world, out_fd);
    }

    let sep: u8 = if nul_sep {
        0
    } else if per_line {
        b'\n'
    } else {
        b' '
    };

    let mut out = Vec::new();
    let mut stopped = false;
    for (pos, item) in items.iter().enumerate() {
        if pos > 0 {
            out.push(sep);
        }
        let mut expanded = Vec::with_capacity(item.len());
        if raw {
            expanded.extend_from_slice(item.as_bytes());
        } else if unescape_bytes(item.as_bytes(), &mut expanded, true) {
            if prompt_expand {
                let p = expand_prompt(&expanded, state, world);
                out.extend_from_slice(p.as_bytes());
            } else {
                out.extend_from_slice(&expanded);
            }
            stopped = true;
            break;
        }
        if prompt_expand {
            let p = expand_prompt(&expanded, state, world);
            expanded = p.as_bytes().to_vec();
        }
        if let Some((tab_stop, all_tabs)) = tab_expand
            && tab_stop > 0
        {
            expand_tabs_into(&expanded, tab_stop, all_tabs, &mut out);
        } else {
            out.extend_from_slice(&expanded);
        }
    }

    if !no_newline && !stopped {
        if nul_sep {
            if !items.is_empty() {
                out.push(0);
            }
        } else if target_var.is_none() || per_line {
            out.push(b'\n');
        }
    }

    if let Some(var_name) = target_var {
        if !is_valid_ident(var_name.as_bytes()) {
            write_stderr(world, "print", "invalid identifier");
            return Ok(ExitStatus::FAILURE);
        }
        let sym = state.intern(var_name.as_bytes());
        let policy = state.policy.clone();
        state.scopes.set_var(
            sym,
            Value::Scalar(SmallBytes::from(out)),
            AssignScope::Default,
            &policy,
        )?;
    } else {
        write_all_fd(world, out_fd, &out)?;
    }
    Ok(ExitStatus::SUCCESS)
}

/// `printf [-v var] format [args...]`
pub(crate) fn builtin_printf<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_printf(args, state, world, Fd::STDOUT)
}

/// `read [-r] [-p] [-k [n]] [-d delim] [-A arr] [-u fd] [names...]`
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
                b'p' | b's' | b'e' | b'E' => {}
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
                    if ci + 1 == bytes.len()
                        && let Some(next) = args.get(idx + 1)
                        && parse_int_arg(next.as_bytes()).is_some()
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

    let (line, hit_eof) = if let Some(count) = read_chars {
        read_n_bytes(world, in_fd, count)?
    } else {
        read_until_delim(world, in_fd, delim, raw)?
    };

    let policy = state.policy.clone();

    if array_mode {
        let target = var_names.first().copied().unwrap_or(b"reply");
        if !is_valid_ident(target) {
            write_stderr(world, "read", "invalid identifier");
            return Ok(ExitStatus::FAILURE);
        }
        let ifs = get_ifs(state);
        let fields = split_ifs_all(&line, &ifs);
        let sym = state.intern(target);
        state.scopes.set_var(
            sym,
            Value::DenseArray(fields),
            AssignScope::Default,
            &policy,
        )?;
        return Ok(if hit_eof {
            ExitStatus::FAILURE
        } else {
            ExitStatus::SUCCESS
        });
    }

    if var_names.is_empty() {
        let sym = state.intern_str("REPLY");
        state.scopes.set_var(
            sym,
            Value::Scalar(SmallBytes::from(line)),
            AssignScope::Default,
            &policy,
        )?;
        return Ok(if hit_eof {
            ExitStatus::FAILURE
        } else {
            ExitStatus::SUCCESS
        });
    }

    if var_names.len() == 1 {
        let name = var_names[0];
        if !is_valid_ident(name) {
            write_stderr(world, "read", "invalid identifier");
            return Ok(ExitStatus::FAILURE);
        }
        let ifs = get_ifs(state);
        let trimmed = trim_ifs_ws(&line, ifs.as_bytes());
        let sym = state.intern(name);
        state.scopes.set_var(
            sym,
            Value::Scalar(SmallBytes::from_slice(trimmed)),
            AssignScope::Default,
            &policy,
        )?;
    } else {
        let ifs = get_ifs(state);
        let parts = split_ifs_n(&line, &ifs, var_names.len());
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

    Ok(if hit_eof {
        ExitStatus::FAILURE
    } else {
        ExitStatus::SUCCESS
    })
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

fn get_ifs(state: &ShellState) -> SmallBytes {
    match state
        .interner
        .lookup(b"IFS")
        .and_then(|s| state.scopes.get(s, state.policy.scope_mode))
    {
        Some(slot) => match slot.value.as_ref() {
            Some(v) => v.to_scalar_bytes(b' '),
            None => SmallBytes::from(" \t\n\0"),
        },
        None => SmallBytes::from(" \t\n\0"),
    }
}

fn is_ifs_ws(b: u8, ifs: &[u8]) -> bool {
    matches!(b, b' ' | b'\t' | b'\n') && ifs.contains(&b)
}

fn trim_ifs_ws<'a>(mut s: &'a [u8], ifs: &[u8]) -> &'a [u8] {
    while let Some(&first) = s.first() {
        if is_ifs_ws(first, ifs) {
            s = &s[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = s.last() {
        if is_ifs_ws(last, ifs) {
            s = &s[..s.len() - 1];
        } else {
            break;
        }
    }
    s
}

fn split_ifs_all(line: &[u8], ifs: &SmallBytes) -> Vec<SmallBytes> {
    let ifs_b = ifs.as_bytes();
    if ifs_b.is_empty() {
        return if line.is_empty() {
            Vec::new()
        } else {
            vec![SmallBytes::from_slice(line)]
        };
    }
    let mut fields = Vec::new();
    let mut i = 0;
    while i < line.len() && is_ifs_ws(line[i], ifs_b) {
        i += 1;
    }
    while i < line.len() {
        let start = i;
        while i < line.len() && !ifs_b.contains(&line[i]) {
            i += 1;
        }
        fields.push(SmallBytes::from_slice(&line[start..i]));
        let mut saw_non_ws = false;
        while i < line.len() && ifs_b.contains(&line[i]) {
            if !is_ifs_ws(line[i], ifs_b) {
                if saw_non_ws {
                    fields.push(SmallBytes::empty());
                }
                saw_non_ws = true;
            }
            i += 1;
        }
    }
    fields
}

fn split_ifs_n(line: &[u8], ifs: &SmallBytes, n: usize) -> Vec<SmallBytes> {
    let ifs_b = ifs.as_bytes();
    if ifs_b.is_empty() {
        return vec![SmallBytes::from_slice(line)];
    }
    let mut fields = Vec::with_capacity(n);
    let mut i = 0;
    while i < line.len() && is_ifs_ws(line[i], ifs_b) {
        i += 1;
    }
    while fields.len() + 1 < n && i < line.len() {
        let start = i;
        while i < line.len() && !ifs_b.contains(&line[i]) {
            i += 1;
        }
        fields.push(SmallBytes::from_slice(&line[start..i]));
        let mut consumed_non_ws = false;
        while i < line.len() && ifs_b.contains(&line[i]) {
            if !is_ifs_ws(line[i], ifs_b) {
                if consumed_non_ws {
                    break;
                }
                consumed_non_ws = true;
            }
            i += 1;
        }
    }
    if i < line.len() {
        let rest = trim_ifs_ws(&line[i..], ifs_b);
        fields.push(SmallBytes::from_slice(rest));
    }
    fields
}
