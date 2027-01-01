//! I/O builtins: `echo`, `print`, `printf`, and `read`.

#[path = "read.rs"]
mod read;

pub(crate) use read::builtin_read;

/// Zsh `pushln [args...]` — equivalent to `print -nz -- args...`.
pub(crate) fn builtin_pushln<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut forwarded = Vec::with_capacity(args.len() + 2);
    forwarded.push(SmallBytes::from("-nz"));
    forwarded.push(SmallBytes::from("--"));
    forwarded.extend_from_slice(args);
    builtin_print(&forwarded, state, world, host)
}

/// Zsh `getln [args...]` — equivalent to `read -zr args...`.
pub(crate) fn builtin_getln<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut forwarded = Vec::with_capacity(args.len() + 1);
    forwarded.push(SmallBytes::from("-zr"));
    forwarded.extend_from_slice(args);
    builtin_read(&forwarded, state, world, host)
}

use osh_core::{DialectId, ExitStatus, Fd, SmallBytes};
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::ShellState;
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::flags::FlagParser;
use crate::io_columns::format_print_columns;
use crate::printf::run_printf;
use crate::printf::spec::expand_tabs_into;
use crate::util::{
    is_valid_ident, parse_int_arg, unescape_bytes, unescape_bytes_ex, write_all_fd,
    write_builtin_stderr, write_shell_stderr,
};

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
    let mut interpret_escapes = match state.core.options.eval_policy().echo_mode {
        osh_core::EchoMode::PosixLiteral
        | osh_core::EchoMode::BashLiteral
        | osh_core::EchoMode::ZshBsdEcho => false,
        osh_core::EchoMode::DashEscapes
        | osh_core::EchoMode::BashXpgEcho
        | osh_core::EchoMode::ZshEscapes => true,
    };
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
            let allow_bare_octal = !state.core.options.dialect.caps().bash_ext;
            let unescape_quotes = !state.core.options.dialect.caps().bash_ext;
            if unescape_bytes_ex(
                arg.as_bytes(),
                &mut out,
                allow_bare_octal,
                unescape_quotes,
                false,
                None,
            )
            .0
            {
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
    write_print_output(state, world, Fd::STDOUT, &out)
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
    let mut fp = FlagParser::new(args).with_single_dash().skip_dash_digit();
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'-' => fp.stop_after_current_arg(),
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
            b'u' => match fp.take_fd(state, world, "print", b'u') {
                Ok(fd_num) => out_fd = fd_num,
                Err(st) => return Ok(st),
            },
            b'f' => match fp.take_arg_or_err(state, world, "print", b'f') {
                Ok(v) => printf_fmt = Some(SmallBytes::from_slice(v)),
                Err(st) => return Ok(st),
            },
            b'v' => match fp.take_arg_or_err(state, world, "print", b'v') {
                Ok(v) => target_var = Some(SmallBytes::from_slice(v)),
                Err(st) => return Ok(st),
            },
            b'C' => {
                let num_b = fp
                    .take_opt_arg_if(|b| !b.is_empty() && b.iter().all(u8::is_ascii_digit))
                    .unwrap_or(b"1");
                columns = parse_int_arg(num_b).map(|n| n.max(1) as usize);
            }
            b'x' | b'X' => match fp.take_arg_or_err(state, world, "print", c) {
                Ok(num_b) => {
                    tab_expand =
                        Some((parse_int_arg(num_b).unwrap_or(0).max(0) as usize, c == b'X'));
                }
                Err(st) => return Ok(st),
            },
            b'a' => across = true,
            b'p' => {
                let Some(write_fd) = state
                    .session
                    .coproc_fds
                    .as_ref()
                    .and_then(|(_, w)| w.as_ref())
                    .and_then(osh_state::PrivateFdHandle::current)
                else {
                    write_builtin_stderr(state, world, "print", "no coprocess");
                    return Ok(ExitStatus::FAILURE);
                };
                out_fd = write_fd;
            }
            b'c' => {}
            _ => return Ok(fp.bad_option(state, world, "print", c)),
        }
    }

    let mut items: Vec<SmallBytes> = fp.rest().to_vec();
    if filter_match {
        if items.is_empty() {
            return Ok(ExitStatus::SUCCESS);
        }
        let pat_raw = items.remove(0);
        let pat = compile_pattern_bytes(
            pat_raw.as_bytes(),
            PatternOpts::of(&state.syntax_view(), state.core.options.glob_nocase()),
        );
        items.retain(|it| pat.is_match(it.as_bytes()));
        if items.is_empty() {
            return Ok(ExitStatus::SUCCESS);
        }
    }
    if sort_asc || sort_desc {
        let locale_raw = [b"LC_ALL".as_slice(), b"LC_COLLATE", b"LANG"]
            .into_iter()
            .find_map(|k| {
                state
                    .core
                    .interner
                    .lookup(k)
                    .and_then(|s| state.core.scopes.get(s))
                    .and_then(|slot| slot.value.as_ref())
                    .map(|v| v.to_scalar_bytes(b' '))
                    .filter(|b| !b.is_empty())
            });
        let collator = osh_sys::CollateLocale::new(locale_raw.as_ref().map(SmallBytes::as_bytes));
        if sort_ci {
            items.sort_by(|a, b| {
                let al = a.as_bytes().to_ascii_lowercase();
                let bl = b.as_bytes().to_ascii_lowercase();
                let ord = collator
                    .cmp_bytes(&al, &bl)
                    .then_with(|| collator.cmp_bytes(a.as_bytes(), b.as_bytes()));
                if sort_desc { ord.reverse() } else { ord }
            });
        } else {
            items.sort_by(|a, b| {
                let ord = collator.cmp_bytes(a.as_bytes(), b.as_bytes());
                if sort_desc { ord.reverse() } else { ord }
            });
        }
    }
    if dir_replace {
        let home = state
            .core
            .interner
            .lookup(b"HOME")
            .and_then(|s| state.core.scopes.get(s))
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
        return run_printf(&pf_args, state, world, host, out_fd);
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

    if to_history {
        if !items.is_empty() {
            let (ts, _) = world.realtime_now();
            state.session.history.push(ts, SmallBytes::from(out));
        }
        return Ok(ExitStatus::SUCCESS);
    }

    if to_buffer_stack {
        state.session.buffer_stack.push(SmallBytes::from(out));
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
            write_builtin_stderr(state, world, "print", "invalid identifier");
            return Ok(ExitStatus::FAILURE);
        }
        let sym = state.intern(var_name.as_bytes());
        osh_vm::BuiltinServices::store_text(sym, SmallBytes::from(out), state, world, host)?;
    } else {
        return write_print_output(state, world, out_fd, &out);
    }
    Ok(ExitStatus::SUCCESS)
}

fn write_print_output<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    fd: Fd,
    data: &[u8],
) -> Result<ExitStatus, VmError> {
    match write_all_fd(world, fd, data) {
        Ok(()) => Ok(ExitStatus::SUCCESS),
        Err(e) if e.is_bad_fd() => {
            if state.core.options.dialect == DialectId::Bash {
                if !(fd == Fd::STDOUT && state.core.cmd_closed_stdout) {
                    write_builtin_stderr(
                        state,
                        world,
                        "echo",
                        &format!("write error: {}", e.reason()),
                    );
                }
                return Ok(ExitStatus::FAILURE);
            }
            if !(fd == Fd::STDOUT && state.core.cmd_closed_stdout) {
                write_shell_stderr(state, world, "write error: bad file descriptor");
            }
            Ok(ExitStatus::SUCCESS)
        }
        Err(e) if e.is_broken_pipe() => {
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
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_printf(args, state, world, host, Fd::STDOUT)
}

fn expand_print_prompt<W: OsWorld>(
    input: &[u8],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<SmallBytes, VmError> {
    let mut cur = input.to_vec();
    if state.core.options.prompt_subst() {
        let text = SmallBytes::from_slice(&cur);
        if let Ok(expanded) = host.expand_text(state, world, text) {
            cur = expanded.as_bytes().to_vec();
        }
    }
    if state.core.options.get(osh_core::OptId::PromptBang) {
        let hist_num = state.session.history.len().to_string();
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
    if state.core.options.get(osh_core::OptId::PromptPercent) {
        return Ok(osh_vm::BuiltinServices::expand_prompt(
            &cur, state, world, host,
        ));
    }
    Ok(SmallBytes::from(cur))
}
