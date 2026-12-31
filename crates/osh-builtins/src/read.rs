//! `read` builtin (`read [-rpkqszeEA] [-d delim] [-u fd] [-t [timeout]] [names...]`).

use osh_core::{DialectId, ExitStatus, Fd, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{ShellState, StateError, Value, VarFlags};
use osh_sys::{CtypeLocale, OsWorld, SavedTermios, SysError};
use osh_vm::{BuiltinServices, EvalHost, VmError};

use crate::flags::FlagParser;
use crate::io_columns::{get_ifs, split_ifs_all_escaped, split_ifs_n_escaped, trim_ifs_ws};
use crate::read_stream::{
    ctype_locale, first_delim_unit, is_timeout_arg, parse_bash_timeout_ms, parse_timeout_ms,
    read_n_chars, read_one_char, read_tty_line_edited, read_until_byte_into, read_until_delim,
    restore_read_scratch,
};
use crate::util::{
    is_valid_ident, parse_int_arg, write_all_fd, write_builtin_stderr, write_shell_stderr,
};
use crate::var_target::{assign_target, check_target};

struct EchoGuard<'a, W: OsWorld> {
    world: &'a mut W,
    fd: Fd,
    saved: Option<SavedTermios>,
}

impl<'a, W: OsWorld> EchoGuard<'a, W> {
    fn enter(world: &'a mut W, fd: Fd, silent: bool) -> Self {
        let saved = if silent && world.isatty(fd) {
            world.tty_echo_disable(fd).ok()
        } else {
            None
        };
        Self { world, fd, saved }
    }
}

impl<W: OsWorld> Drop for EchoGuard<'_, W> {
    fn drop(&mut self) {
        if let Some(saved) = self.saved.take() {
            let _ = self.world.raw_mode_restore(self.fd, &saved);
        }
    }
}

/// `read [-rpkqszeEA] [-d delim] [-u fd] [-t [timeout]] [names...]`
pub(crate) fn builtin_read<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut raw = false;
    let mut read_chars: Option<usize> = None;
    let mut exact_nchars = false;
    let mut delim: SmallBytes = SmallBytes::from("\n");
    let mut array_mode = false;
    let mut bash_array_name: Option<SmallBytes> = None;
    let mut yes_no_mode = false;
    let mut from_buffer_stack = false;
    let mut echo_output = false;
    let mut silent = false;
    let mut no_assign = false;
    let mut use_readline = false;
    let mut bash_prompt: Option<SmallBytes> = None;
    let mut initial_text: Option<SmallBytes> = None;
    let mut in_fd = Fd::STDIN;
    let mut timeout_ms: Option<i32> = None;
    let mut locale_cached: Option<CtypeLocale> = None;
    fn get_locale<'a>(cached: &'a mut Option<CtypeLocale>, st: &ShellState) -> &'a CtypeLocale {
        cached.get_or_insert_with(|| ctype_locale(st))
    }
    let bash = state.core.options.dialect == DialectId::Bash;
    let multibyte = state.core.options.get(osh_core::OptId::Multibyte);
    let mut fp = FlagParser::new(args).with_single_dash().skip_dash_digit();
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'r' => raw = true,
            b'A' => array_mode = true,
            b'a' if bash => match fp.take_arg_or_err(state, world, "read", b'a') {
                Ok(name) => {
                    array_mode = true;
                    bash_array_name = Some(SmallBytes::from_slice(name));
                }
                Err(st) => return Ok(st),
            },
            b'n' | b'N' if bash => match fp.take_arg_or_err(state, world, "read", c) {
                Ok(raw_n) => match parse_int_arg(raw_n) {
                    Some(n) if n >= 0 => {
                        read_chars = Some(n as usize);
                        exact_nchars = c == b'N';
                    }
                    _ => {
                        let s = String::from_utf8_lossy(raw_n);
                        write_builtin_stderr(state, world, "read", &format!("{s}: invalid number"));
                        return Ok(ExitStatus::FAILURE);
                    }
                },
                Err(st) => return Ok(st),
            },
            b'q' => yes_no_mode = true,
            b'z' => from_buffer_stack = true,
            b'e' => {
                if bash {
                    use_readline = true;
                } else {
                    echo_output = true;
                    no_assign = true;
                }
            }
            b'E' => {
                if !bash {
                    echo_output = true;
                }
            }
            b'i' if bash => match fp.take_arg_or_err(state, world, "read", b'i') {
                Ok(text) => initial_text = Some(SmallBytes::from_slice(text)),
                Err(_) => return Ok(ExitStatus::MISUSE),
            },
            b'p' if bash => match fp.take_arg_or_err(state, world, "read", b'p') {
                Ok(prompt) => bash_prompt = Some(SmallBytes::from_slice(prompt)),
                Err(st) => return Ok(st),
            },
            b'p' => {
                let Some(read_fd) = state
                    .session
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
            b's' => silent = true,
            b'k' => {
                read_chars = match fp.take_opt_arg_if(|b| parse_int_arg(b).is_some()) {
                    Some(raw_n) => parse_int_arg(raw_n).map(|n| n.max(0) as usize),
                    None => Some(1),
                };
            }
            b'd' => match fp.take_arg_or_err(state, world, "read", b'd') {
                Ok(dbytes) => {
                    if dbytes.iter().any(|&b| b >= 0x80) {
                        let loc = get_locale(&mut locale_cached, state);
                        delim = first_delim_unit(dbytes, loc);
                    } else {
                        delim = first_delim_unit(dbytes, &CtypeLocale::single_byte());
                    }
                }
                Err(st) => return Ok(st),
            },
            b'u' => match fp.take_fd(state, world, "read", b'u') {
                Ok(fd_val) => in_fd = fd_val,
                Err(st) => return Ok(st),
            },
            b't' => {
                if bash {
                    let raw_t = match fp.take_arg_or_err(state, world, "read", b't') {
                        Ok(t) => t,
                        Err(st) => return Ok(st),
                    };
                    match parse_bash_timeout_ms(raw_t) {
                        Some(ms) => timeout_ms = Some(ms),
                        None => {
                            let s = String::from_utf8_lossy(raw_t);
                            write_builtin_stderr(
                                state,
                                world,
                                "read",
                                &format!("{s}: invalid timeout specification"),
                            );
                            return Ok(ExitStatus::FAILURE);
                        }
                    }
                } else {
                    let ms = match fp.take_opt_arg_if(is_timeout_arg) {
                        Some(raw_t) => parse_timeout_ms(raw_t),
                        None => 0,
                    };
                    timeout_ms = Some(ms);
                }
            }
            _ => return Ok(fp.bad_option(state, world, "read", c)),
        }
    }

    let var_specs = fp.rest();
    let args_offset = args.len() - var_specs.len();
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
            if state.core.interactive {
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

    let tty_edit =
        bash && use_readline && !from_buffer_stack && read_chars.is_none() && world.isatty(in_fd);
    let pr = bash_prompt
        .as_ref()
        .map_or(b"".as_slice(), SmallBytes::as_bytes);
    if !tty_edit && state.core.interactive && !pr.is_empty() {
        let _ = write_all_fd(world, Fd::STDERR, pr);
    }
    let echo_guard = EchoGuard::enter(world, in_fd, silent && !from_buffer_stack && !tty_edit);
    let world = &mut *echo_guard.world;

    if !from_buffer_stack && let Some(ms) = timeout_ms {
        let ready = world.poll_readable(&[in_fd], ms).unwrap_or_default();
        if !ready.iter().any(|r| r.readable || r.hangup || r.error) {
            if bash && !no_assign {
                if array_mode {
                    let target = single_var.unwrap_or(b"reply");
                    if is_valid_ident(target) {
                        let sym = state.intern(target);
                        let policy = state.core.options;
                        let _ = state.core.scopes.set_var(
                            sym,
                            Value::indexed(Vec::new(), state.core.options.sparse_arrays()),
                            AssignScope::Default,
                            &policy,
                        );
                    }
                } else if let Some(first_var) = single_var {
                    for (idx_v, name) in std::iter::once(first_var)
                        .chain(extra_vars.iter().copied())
                        .enumerate()
                    {
                        if check_bash_target("read", name, Some(args_offset + idx_v), state, world)
                        {
                            let _ = assign_target(name, SmallBytes::empty(), state, world, host);
                        }
                    }
                } else {
                    let sym = state.intern_str("REPLY");
                    let _ =
                        BuiltinServices::store_text(sym, SmallBytes::empty(), state, world, host);
                }
            }
            return Ok(if bash && ms > 0 {
                ExitStatus(142)
            } else {
                ExitStatus::FAILURE
            });
        }
    }

    if yes_no_mode {
        let loc = get_locale(&mut locale_cached, state);
        let (buf, hit_eof) = match read_one_char(world, in_fd, loc) {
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
            if !check_bash_target(
                "read",
                target,
                single_var.map(|_| args_offset),
                state,
                world,
            ) {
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

    let ifs = validate_ifs(state, world, multibyte, bash, &mut locale_cached);
    let loc = get_locale(&mut locale_cached, state);

    let mut scratch_owned: Option<Vec<u8>> = None;
    let mut escaped_mask: Vec<bool> = Vec::new();
    let (line_vec, hit_eof) = if from_buffer_stack {
        match state.session.buffer_stack.pop() {
            Some(buf) => (buf.as_bytes().to_vec(), false),
            None => return Ok(ExitStatus::FAILURE),
        }
    } else if tty_edit {
        let init = initial_text
            .as_ref()
            .map_or(b"".as_slice(), SmallBytes::as_bytes);
        match read_tty_line_edited(world, in_fd, pr, init, silent, raw, &mut escaped_mask) {
            Ok(Some(pair)) => pair,
            Ok(None) => return Ok(ExitStatus(130)),
            Err(err) => return Ok(read_failed(state, world, in_fd, err)),
        }
    } else if read_chars.is_none() && delim.len() == 1 && raw {
        let mut scratch = std::mem::take(&mut state.core.read_scratch);
        scratch.clear();
        let res = read_until_byte_into(
            world,
            in_fd,
            delim.as_bytes()[0],
            true,
            loc,
            &mut scratch,
            None,
        );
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
    } else if read_chars.is_none() && delim.len() == 1 {
        let mut scratch = std::mem::take(&mut state.core.read_scratch);
        scratch.clear();
        let res = read_until_byte_into(
            world,
            in_fd,
            delim.as_bytes()[0],
            false,
            loc,
            &mut scratch,
            Some(&mut escaped_mask),
        );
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
            Some(count) => read_n_chars(
                world,
                in_fd,
                count,
                loc,
                (!exact_nchars).then_some(delim.as_bytes()),
                raw,
                (!raw).then_some(&mut escaped_mask),
            ),
            None => read_until_delim(
                world,
                in_fd,
                delim.as_bytes(),
                raw,
                loc,
                (!raw).then_some(&mut escaped_mask),
            ),
        };
        match input {
            Ok(pair) => pair,
            Err(err) => return Ok(read_failed(state, world, in_fd, err)),
        }
    };
    let line: &[u8] = scratch_owned.as_deref().unwrap_or(&line_vec);

    if array_mode {
        let target = single_var.unwrap_or(b"reply");
        if !no_assign && !is_valid_ident(target) {
            if let Some(s) = scratch_owned {
                restore_read_scratch(state, s);
            }
            if bash {
                let s = String::from_utf8_lossy(target);
                write_builtin_stderr(
                    state,
                    world,
                    "read",
                    &format!("`{s}': not a valid identifier"),
                );
            } else {
                write_builtin_stderr(state, world, "read", "invalid identifier");
            }
            return Ok(ExitStatus::FAILURE);
        }
        if !no_assign && bash {
            let sym = state.intern(target);
            if let Ok((tsym, Some(sub), _, _)) = state
                .core
                .scopes
                .resolve_nameref_for_declare(sym, false, false)
            {
                if let Some(s) = scratch_owned {
                    restore_read_scratch(state, s);
                }
                let tname = state.core.interner.try_resolve(tsym).unwrap_or(target);
                write_builtin_stderr(
                    state,
                    world,
                    "read",
                    &format!(
                        "`{}[{}]': not a valid identifier",
                        String::from_utf8_lossy(tname),
                        String::from_utf8_lossy(sub.as_bytes()),
                    ),
                );
                return Ok(ExitStatus::FAILURE);
            }
            if let Some(slot) = state.core.scopes.get(sym)
                && (slot.flags.contains(VarFlags::ASSOC)
                    || matches!(slot.value, Some(Value::AssocArray(_))))
            {
                if let Some(s) = scratch_owned {
                    restore_read_scratch(state, s);
                }
                write_builtin_stderr(
                    state,
                    world,
                    "read",
                    &format!("{}: not an indexed array", String::from_utf8_lossy(target)),
                );
                return Ok(ExitStatus::FAILURE);
            }
        }
        let fields = split_ifs_all_escaped(line, &ifs, loc, bash, &escaped_mask);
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
                elements.push(BuiltinServices::element_text(
                    sym, field, state, world, host,
                )?);
            }
            let policy = state.core.options;
            state.core.scopes.set_var(
                sym,
                Value::indexed(elements, state.core.options.sparse_arrays()),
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
            BuiltinServices::store_text(sym, v, state, world, host)?;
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
                if state.core.options.dialect == DialectId::Zsh {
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
        } else if !no_assign && !check_bash_target("read", name, Some(args_offset), state, world) {
            if let Some(s) = scratch_owned {
                restore_read_scratch(state, s);
            }
            return Ok(ExitStatus::FAILURE);
        }
        let trimmed = if ifs.is_empty() {
            SmallBytes::from_slice(line)
        } else if bash {
            let mut parts = split_ifs_n_escaped(line, &ifs, 1, loc, true, &escaped_mask);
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
            if let Err(err) = BuiltinServices::store_text(sym, trimmed, state, world, host) {
                return handle_read_assign_err(err, bash, true, state, world);
            }
        } else if !no_assign {
            match assign_target(name, trimmed, state, world, host) {
                Ok(true) => {}
                Ok(false) => return Ok(ExitStatus::FAILURE),
                Err(err) => return handle_read_assign_err(err, bash, true, state, world),
            }
        }
    } else {
        let total_vars = 1 + extra_vars.len();
        let parts = split_ifs_n_escaped(line, &ifs, total_vars, loc, bash, &escaped_mask);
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
                if !check_bash_target("read", name, Some(args_offset + idx_v), state, world) {
                    return Ok(ExitStatus::FAILURE);
                }
                let val = parts.get(idx_v).cloned().unwrap_or_default();
                let is_last_var = idx_v == extra_vars.len();
                match assign_target(name, val, state, world, host) {
                    Ok(true) => {}
                    Ok(false) => return Ok(ExitStatus::FAILURE),
                    Err(err) => {
                        return handle_read_assign_err(err, bash, is_last_var, state, world);
                    }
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

fn check_bash_target<W: OsWorld>(
    cmd: &str,
    target: &[u8],
    arg_idx: Option<usize>,
    state: &ShellState,
    world: &mut W,
) -> bool {
    if !state.core.options.dialect.caps().bash_ext
        || !target.contains(&b'[')
        || (state.get_bash_shopt("assoc_expand_once") == Some(true)
            && arg_idx.is_some_and(|idx| state.is_bash_unquoted_array_ref(idx)))
    {
        return check_target(cmd, target, state, world);
    }
    let valid = if let Some((base, _)) = osh_core::split_subscript(target)
        && is_valid_ident(base)
    {
        valid_bash_subscript_syntax(target, base.len())
    } else {
        false
    };
    if !valid {
        let text = String::from_utf8_lossy(target);
        write_builtin_stderr(
            state,
            world,
            cmd,
            &format!("`{text}': not a valid identifier"),
        );
    }
    valid
}

fn valid_bash_subscript_syntax(target: &[u8], open_idx: usize) -> bool {
    let mut i = open_idx + 1;
    let mut depth = 1usize;
    let mut in_sq = false;
    let mut in_dq = false;
    let mut esc = false;
    while i < target.len() {
        let b = target[i];
        i += 1;
        if esc {
            esc = false;
            continue;
        }
        if !in_sq && b == b'\\' {
            esc = true;
            continue;
        }
        if !in_dq && b == b'\'' {
            in_sq = !in_sq;
            continue;
        }
        if !in_sq && b == b'"' {
            in_dq = !in_dq;
            continue;
        }
        if !in_sq && !in_dq {
            if b == b'[' {
                depth += 1;
            } else if b == b']' {
                depth -= 1;
                if depth == 0 {
                    return i == target.len();
                }
            }
        }
    }
    false
}

/// Reports that the input could not be read. Zsh only returns the status.
fn read_failed<W: OsWorld>(state: &ShellState, world: &mut W, fd: Fd, err: SysError) -> ExitStatus {
    if state.core.options.dialect.caps().diag_style == osh_core::DiagStyle::PosixBash
        && !err.is_bad_fd()
    {
        let text = format!("{}: read error: {}", fd.as_raw(), err.reason());
        write_builtin_stderr(state, world, "read", &text);
    }
    ExitStatus::FAILURE
}

fn validate_ifs<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    multibyte: bool,
    bash: bool,
    locale_cached: &mut Option<CtypeLocale>,
) -> SmallBytes {
    let ifs = get_ifs(state);
    if bash || !multibyte || ifs.is_empty() || ifs.as_bytes().is_ascii() {
        return ifs;
    }
    let loc = locale_cached.get_or_insert_with(|| ctype_locale(state));
    if !loc.validate_bytes(ifs.as_bytes()) {
        write_builtin_stderr(
            state,
            world,
            "read",
            "IFS has an invalid character; resetting IFS to default",
        );
        let default_ifs = SmallBytes::from(" \t\n\0");
        let sym = state.intern_str("IFS");
        let policy = state.core.options;
        let _ = state.core.scopes.set_var(
            sym,
            Value::Scalar(default_ifs.clone()),
            AssignScope::Default,
            &policy,
        );
        return default_ifs;
    }
    ifs
}

fn handle_read_assign_err<W: OsWorld>(
    err: VmError,
    bash: bool,
    is_last_var: bool,
    state: &ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    if bash && let VmError::State(StateError::ReadonlyVariable { name: sym }) = err {
        let name = state.core.interner.try_resolve(sym).map_or_else(
            || "variable".to_owned(),
            |b| String::from_utf8_lossy(b).into_owned(),
        );
        write_shell_stderr(state, world, &format!("{name}: readonly variable"));
        return Ok(if is_last_var {
            ExitStatus::FAILURE
        } else {
            ExitStatus::MISUSE
        });
    }
    Err(err)
}
