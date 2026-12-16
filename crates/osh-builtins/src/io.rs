//! I/O builtins: `echo`, `print`, `printf`, and `read`.

#[path = "read.rs"]
mod read;

pub(crate) use read::builtin_read;

use osh_core::{DialectId, ExitStatus, Fd, SmallBytes};
use osh_hir::AssignScope;
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::{ShellState, Value};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError, expand_prompt_with_host};

use crate::io_columns::format_print_columns;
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
            if unescape_bytes(arg.as_bytes(), &mut out, true, false) {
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
    write_print_output(world, Fd::STDOUT, &out, "echo", state.cmd_closed_stdout)
}

/// `print [-rRnNlPuofz] [args...]`
pub(crate) fn builtin_print<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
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
    let mut columns: Option<usize> = None;
    let mut across = false;
    let mut out_fd = Fd::STDOUT;
    let mut printf_fmt: Option<SmallBytes> = None;
    let mut target_var: Option<SmallBytes> = None;
    let mut to_buffer_stack = false;
    let mut to_history = false;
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
                b'z' => to_buffer_stack = true,
                b's' => to_history = true,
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
                    let num_b = if ci + 1 < bytes.len() {
                        &bytes[ci + 1..]
                    } else if let Some(next) = args.get(idx + 1)
                        && !next.is_empty()
                        && next.as_bytes().iter().all(u8::is_ascii_digit)
                    {
                        consumed_next = true;
                        next.as_bytes()
                    } else {
                        b"1"
                    };
                    columns = parse_int_arg(num_b).map(|n| n.max(1) as usize);
                    break;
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
                b'a' => across = true,
                b'p' => {
                    let Some((_, write_fd)) = state.coproc_fds else {
                        write_stderr(world, "print", "no coprocess");
                        return Ok(ExitStatus::FAILURE);
                    };
                    out_fd = write_fd;
                }
                b'c' => {}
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

    if to_history {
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
                pf_args.push(expand_print_prompt(arg.as_bytes(), state, world, host)?);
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
    if let Some(cols) = columns {
        let mut rendered = Vec::with_capacity(items.len());
        for item in &items {
            let mut expanded = Vec::with_capacity(item.len());
            if raw {
                expanded.extend_from_slice(item.as_bytes());
            } else if unescape_bytes(item.as_bytes(), &mut expanded, true, true) {
                stopped = true;
            }
            if prompt_expand {
                expanded = expand_print_prompt(&expanded, state, world, host)?
                    .as_bytes()
                    .to_vec();
            }
            rendered.push(expanded);
            if stopped {
                break;
            }
        }
        format_print_columns(&rendered, cols, across, &mut out);
        stopped = true;
    } else {
        for (pos, item) in items.iter().enumerate() {
            if pos > 0 {
                out.push(sep);
            }
            let mut expanded = Vec::with_capacity(item.len());
            if raw {
                expanded.extend_from_slice(item.as_bytes());
            } else if unescape_bytes(item.as_bytes(), &mut expanded, true, true) {
                if prompt_expand {
                    let p = expand_print_prompt(&expanded, state, world, host)?;
                    out.extend_from_slice(p.as_bytes());
                } else {
                    out.extend_from_slice(&expanded);
                }
                stopped = true;
                break;
            }
            if prompt_expand {
                let p = expand_print_prompt(&expanded, state, world, host)?;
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
    }

    if to_buffer_stack {
        state.buffer_stack.push(SmallBytes::from(out));
        return Ok(ExitStatus::SUCCESS);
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
        return write_print_output(world, out_fd, &out, "print", state.cmd_closed_stdout);
    }
    Ok(ExitStatus::SUCCESS)
}

fn write_print_output<W: OsWorld>(
    world: &mut W,
    fd: Fd,
    data: &[u8],
    cmd: &str,
    cmd_closed_stdout: bool,
) -> Result<ExitStatus, VmError> {
    match write_all_fd(world, fd, data) {
        Ok(()) => Ok(ExitStatus::SUCCESS),
        Err(e) if e.errno() == crate::util::ERRNO_EBADF => {
            if !(fd == Fd::STDOUT && cmd_closed_stdout) {
                write_stderr(world, cmd, "write error: bad file descriptor");
            }
            Ok(ExitStatus::SUCCESS)
        }
        Err(e) if e.errno() == crate::util::ERRNO_EPIPE => {
            Err(VmError::Exit(ExitStatus::from_signal(osh_core::Signal(13))))
        }
        Err(e) => Err(VmError::Sys(e)),
    }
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

fn expand_print_prompt<W: OsWorld>(
    input: &[u8],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<SmallBytes, VmError> {
    let mut cur = input.to_vec();
    if state.prompt_subst {
        let mut script = Vec::with_capacity(cur.len() + 48);
        script.extend_from_slice(b"builtin print -rn -v __osh_psubst_tmp -- \"");
        for &b in &cur {
            if b == b'"' {
                script.push(b'\\');
            }
            script.push(b);
        }
        script.push(b'"');
        let dialect = state.policy.dialect;
        let sym = state.intern_str("__osh_psubst_tmp");
        let saved = state
            .scopes
            .get(sym, state.policy.scope_mode)
            .and_then(|s| s.value.clone());
        let eval_res = host.eval_bytes(state, world, dialect, &script);
        let expanded = state
            .scopes
            .get(sym, state.policy.scope_mode)
            .and_then(|s| s.value.as_ref())
            .map(|v| v.to_scalar_bytes(b' ').as_bytes().to_vec());
        match saved {
            Some(prev) => {
                let policy = state.policy.clone();
                let _ = state
                    .scopes
                    .set_var(sym, prev, AssignScope::Default, &policy);
            }
            None => {
                let _ = state.scopes.unset_var(sym, state.policy.scope_mode);
            }
        }
        if eval_res.is_ok()
            && let Some(val) = expanded
        {
            cur = val;
        }
    }
    if state.hot_opt(osh_state::HotOptions::PROMPT_BANG) {
        let hist_num = state.history.len().to_string();
        let mut out = Vec::with_capacity(cur.len());
        let mut i = 0;
        while i < cur.len() {
            if cur[i] == b'!' {
                if cur.get(i + 1) == Some(&b'!') {
                    out.push(b'!');
                    i += 2;
                } else {
                    out.extend_from_slice(hist_num.as_bytes());
                    i += 1;
                }
            } else {
                out.push(cur[i]);
                i += 1;
            }
        }
        cur = out;
    }
    if state.hot_opt(osh_state::HotOptions::PROMPT_PERCENT) {
        return Ok(expand_prompt_with_host(&cur, state, world, host));
    }
    Ok(SmallBytes::from(cur))
}
