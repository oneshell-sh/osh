//! Variable unset, positional shifting, shell options, and `emulate` builtins.

use osh_core::{ArrayBase, DialectId, ExitStatus, Fd, NulFreeBytes, SmallBytes, Symbol};
use osh_hir::AssignScope;
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::{Message, ScopeCell, ShellState, Value, VarFlags};
use osh_sys::{OpenFlags, OsWorld};
use osh_vm::{EvalHost, VmError};
use std::sync::Arc;

use super::unset::report_unset_err;
use crate::flags::FlagParser;
use crate::util::{CountArg, count_arg, is_valid_ident, write_all_fd, write_builtin_stderr};
use crate::vars::bash_list::list_assignments;
use crate::vars::bash_set::builtin_bash_set;
use crate::vars::print_vars_matching;

#[inline]
fn is_posix_special_fatal(state: &ShellState) -> bool {
    !state.core.interactive && state.core.options.posix_builtins()
}

/// `unset [-fvm] [-n] [name ...]`
pub(crate) fn builtin_unset<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_unset("unset", args, false, state, world, host)
}

fn run_unset<W: OsWorld>(
    cmd_name: &str,
    args: &[SmallBytes],
    default_funcs: bool,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut func_mode: Option<bool> = default_funcs.then_some(true);
    let mut pattern_mode = false;
    let mut unset_nameref = false;
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'f' => {
                if state.core.options.dialect == DialectId::Bash && func_mode == Some(false) {
                    write_builtin_stderr(
                        state,
                        world,
                        cmd_name,
                        "cannot simultaneously unset a function and a variable",
                    );
                    return Ok(ExitStatus::FAILURE);
                }
                func_mode = Some(true);
            }
            b'v' => {
                if state.core.options.dialect == DialectId::Bash && func_mode == Some(true) {
                    write_builtin_stderr(
                        state,
                        world,
                        cmd_name,
                        "cannot simultaneously unset a function and a variable",
                    );
                    return Ok(ExitStatus::FAILURE);
                }
                func_mode = Some(false);
            }
            b'm' => pattern_mode = true,
            b'n' if state.core.options.dialect == DialectId::Bash => unset_nameref = true,
            _ => {
                let st = fp.bad_option(state, world, cmd_name, c);
                if is_posix_special_fatal(state) {
                    state.core.last_status = st;
                    return Err(VmError::Exit(st));
                }
                return Ok(st);
            }
        }
    }
    let funcs = func_mode.unwrap_or(false);

    let no_reexpand_indices = std::mem::take(&mut state.core.scopes.bash_unset_no_reexpand);
    let mut status = ExitStatus::SUCCESS;
    let opts = PatternOpts::of(&state.syntax_view(), state.core.options.glob_nocase());
    let strict_unfunc = state.core.options.strict_unfunc()
        && !state.core.options.get(osh_core::OptId::PosixBuiltins);

    let rest = fp.rest();
    let rest_offset = args.len().saturating_sub(rest.len());
    for (idx, arg) in rest.iter().enumerate() {
        let no_reexpand = no_reexpand_indices.contains(&(rest_offset + idx));
        let raw = arg.as_bytes();
        if funcs {
            if !super::unset::unset_func_arg(
                cmd_name,
                raw,
                pattern_mode,
                opts,
                strict_unfunc,
                state,
                world,
            ) {
                status = ExitStatus::FAILURE;
            }
            continue;
        }

        if pattern_mode {
            let pat = compile_pattern_bytes(raw, opts);
            let mut matching: Vec<Symbol> = Vec::new();
            for frame in &state.core.scopes.frames {
                for cell in &frame.slots {
                    if let ScopeCell::Slot(slot) = cell
                        && let Some(name) = state.core.interner.try_resolve(slot.name)
                        && pat.is_match(name)
                        && !matching.contains(&slot.name)
                    {
                        matching.push(slot.name);
                    }
                }
            }
            for sym in matching {
                if let Err(err) = state.core.scopes.unset_var(sym) {
                    report_unset_err(state, world, "unset", &err);
                    status = ExitStatus::FAILURE;
                }
            }
            continue;
        }

        // Handle array / associative-array element removal: `unset 'a[1]'` / `unset 'map[key]'`.
        if let Some((var_name, key)) = osh_core::split_subscript(raw)
            && is_valid_ident(var_name)
        {
            let sym = state.core.interner.lookup(var_name).or_else(|| {
                (var_name == b"mapfile"
                    && state.core.options.dialect == DialectId::Zsh
                    && state.session.modules.is_param_feature_enabled(b"mapfile"))
                .then(|| state.intern(var_name))
            });
            if let Some(sym) = sym
                && !super::unset::unset_array_element(
                    super::unset::resolve_unset_array_sym(state, sym),
                    key,
                    false,
                    no_reexpand,
                    state,
                    world,
                    host,
                )?
            {
                status = ExitStatus::FAILURE;
            }
            continue;
        }
        if func_mode == Some(false)
            && state.core.options.dialect == DialectId::Bash
            && !is_valid_ident(raw)
        {
            let text = String::from_utf8_lossy(raw);
            let msg = state.message(Message::NotIdentifier { text: &text });
            write_builtin_stderr(state, world, cmd_name, &msg);
            status = ExitStatus::FAILURE;
            continue;
        }

        if super::unset::check_zsh_param_module_unset(raw, state, world) == Some(true) {
            status = ExitStatus::FAILURE;
            continue;
        }

        if state.core.options.dialect == DialectId::Bash
            && matches!(
                raw,
                b"BASH_LINENO" | b"BASH_SOURCE" | b"BASH_ARGC" | b"BASH_ARGV"
            )
        {
            write_builtin_stderr(
                state,
                world,
                cmd_name,
                &format!("{}: cannot unset", String::from_utf8_lossy(raw)),
            );
            status = ExitStatus::FAILURE;
            continue;
        }
        if let Some(sym) = state.core.interner.lookup(raw) {
            if unset_nameref {
                if let Err(err) = state.core.scopes.unset_nameref_self(sym) {
                    report_unset_err(state, world, cmd_name, &err);
                    status = ExitStatus::FAILURE;
                }
                continue;
            }
            if let Ok(Some((target_sym, sub))) = state.core.scopes.resolve_nameref_subscript(sym) {
                if !super::unset::unset_array_element(
                    target_sym,
                    sub.as_bytes(),
                    true,
                    no_reexpand,
                    state,
                    world,
                    host,
                )? {
                    status = ExitStatus::FAILURE;
                }
                continue;
            }
            let has_var = state.core.scopes.try_get(sym).is_ok_and(|s| s.is_some())
                || state.core.scopes.lookup_nameref_cell(sym).is_some();
            if func_mode.is_none() && state.core.options.dialect == DialectId::Bash && !has_var {
                state.functions_mut().remove(sym);
                state.core.scopes.remove_exported_bash_func(sym);
                continue;
            }
            let unset_res = if state.core.options.dialect == DialectId::Bash {
                let reveal_outer = !state.get_bash_shopt("localvar_unset").unwrap_or(false);
                state.core.scopes.unset_var_bash(sym, reveal_outer)
            } else {
                state.core.scopes.unset_var(sym)
            };
            if let Err(err) = unset_res {
                report_unset_err(state, world, cmd_name, &err);
                status = ExitStatus::FAILURE;
            }
            if let Some((peer_name, _)) = super::tied::special_tied_peer(state, raw)
                && !super::tied::is_hidden_special(state, raw)
                && !super::tied::is_hidden_special(state, peer_name)
                && let Some(peer_sym) = state.core.interner.lookup(peer_name)
            {
                let _ = state.core.scopes.unset_var(peer_sym);
            }
            if raw == b"PATH" || raw == b"path" {
                state.core.path_table.clear();
            }
        }
    }

    if is_posix_special_fatal(state) && !status.is_success() {
        state.core.last_status = status;
        return Err(VmError::Exit(status));
    }
    Ok(status)
}

/// `unfunction name ...` (Zsh alias for `unhash -f`)
pub(crate) fn builtin_unfunction<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_unset("unfunction", args, true, state, world, host)
}

/// `shift [-p] [n] [array_name ...]`
/// Returns `true` if `name` is an array that `shift` can take elements from.
fn is_dense_array(state: &ShellState, name: &[u8]) -> bool {
    state
        .core
        .interner
        .lookup(name)
        .and_then(|sym| state.core.scopes.get(sym))
        .is_some_and(|slot| matches!(slot.value, Some(Value::DenseArray(_))))
}

pub(crate) fn builtin_shift<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut pop_end = false;
    let mut fp = FlagParser::new(args).skip_dash_digit();
    while let Some((_, c)) = fp.next_flag() {
        if c == b'p' {
            pop_end = true;
        } else {
            let st = fp.bad_option(state, world, "shift", c);
            if is_posix_special_fatal(state) {
                state.core.last_status = st;
                return Err(VmError::Exit(st));
            }
            return Ok(st);
        }
    }

    let rest = fp.rest();
    let is_zsh = state.core.options.dialect == osh_core::DialectId::Zsh;
    let names_array = rest
        .first()
        .is_some_and(|arg| is_zsh && is_dense_array(state, arg.as_bytes()));
    let count = if names_array {
        CountArg::Absent
    } else {
        count_arg("shift", rest, state, world, host)?
    };
    let posix_fatal = is_posix_special_fatal(state);
    let is_bash_posix =
        state.core.options.dialect == DialectId::Bash && state.core.options.posix_builtins();
    let (count, targets): (usize, &[SmallBytes]) = match count {
        CountArg::Absent => (1, rest),
        CountArg::Number(n) if n >= 0 => (n as usize, &rest[1..]),
        CountArg::Number(_) if is_zsh => {
            write_builtin_stderr(state, world, "shift", "negative shift count");
            if posix_fatal {
                state.core.last_status = ExitStatus::FAILURE;
                return Err(VmError::Exit(ExitStatus::FAILURE));
            }
            return Ok(ExitStatus::FAILURE);
        }
        CountArg::Number(n) => {
            let msg = format!("{n}: shift count out of range");
            write_builtin_stderr(state, world, "shift", &msg);
            if posix_fatal {
                state.core.last_status = ExitStatus::FAILURE;
                return Err(VmError::Exit(ExitStatus::FAILURE));
            }
            return Ok(ExitStatus::FAILURE);
        }
        CountArg::Invalid => {
            if posix_fatal {
                state.core.last_status = ExitStatus::MISUSE;
                return Err(VmError::Exit(ExitStatus::MISUSE));
            }
            return Ok(ExitStatus::MISUSE);
        }
    };

    if targets.is_empty() || !is_zsh {
        let params = state.core.scopes.positional_params();
        if count > params.len() {
            if state.core.options.dialect == DialectId::Bash
                && (state.get_bash_shopt("shift_verbose") == Some(true) || is_bash_posix)
            {
                write_builtin_stderr(
                    state,
                    world,
                    "shift",
                    &format!("{count}: shift count out of range"),
                );
            } else if posix_fatal {
                write_builtin_stderr(state, world, "shift", "can't shift that many");
            }
            if posix_fatal {
                state.core.last_status = ExitStatus::FAILURE;
                return Err(VmError::Exit(ExitStatus::FAILURE));
            }
            return Ok(ExitStatus::FAILURE);
        }
        let remaining = if pop_end {
            params[..params.len() - count].to_vec()
        } else {
            params[count..].to_vec()
        };
        state.core.scopes.set_positional_params(remaining);
        return Ok(ExitStatus::SUCCESS);
    }

    let mut status = ExitStatus::SUCCESS;
    let policy = state.core.options;
    for arr_arg in targets {
        let Some((sym, Value::DenseArray(mut elems))) = state
            .core
            .interner
            .lookup(arr_arg.as_bytes())
            .and_then(|sym| {
                state
                    .core
                    .scopes
                    .get(sym)
                    .and_then(|s| s.value.clone())
                    .map(|v| (sym, v))
            })
        else {
            status = ExitStatus::FAILURE;
            continue;
        };
        if count > elems.len() {
            status = ExitStatus::FAILURE;
            continue;
        }
        if pop_end {
            elems.truncate(elems.len() - count);
        } else {
            elems.drain(..count);
        }
        state
            .core
            .scopes
            .set_var(sym, Value::DenseArray(elems), AssignScope::Default, &policy)?;
    }
    if is_posix_special_fatal(state) && !status.is_success() {
        state.core.last_status = status;
        return Err(VmError::Exit(status));
    }
    Ok(status)
}

/// `set [-+eufxCo ...] [-+A name [val...]] [-- args...]`
pub(crate) fn builtin_set<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if state.core.options.dialect == DialectId::Bash {
        if args.is_empty() {
            return list_assignments(state, world);
        }
        return builtin_bash_set(args, state, world);
    }
    if args.is_empty() {
        return print_vars_matching(state, world, VarFlags::empty(), None, "");
    }
    let mut set_positional = false;
    let mut fp = FlagParser::new(args).with_plus();
    loop {
        if fp.take_raw_if(|b| b == b"--").is_some() {
            set_positional = true;
            break;
        }
        if fp.take_raw_if(|b| b == b"-").is_some() {
            set_positional = !fp.rest().is_empty();
            break;
        }
        let Some((is_plus, c)) = fp.next_flag() else {
            if !fp.rest().is_empty() {
                set_positional = true;
            }
            break;
        };
        let enable = !is_plus;
        match c {
            b'A' => {
                let Some(name_bytes) = fp.take_arg() else {
                    return Ok(ExitStatus::SUCCESS);
                };
                return apply_set_array(name_bytes, enable, fp.rest(), state, world);
            }
            b'o' => match fp.take_arg() {
                None => {
                    write_all_fd(world, Fd::STDOUT, list_set_o(state, enable).as_bytes())?;
                }
                Some(name_b) => {
                    let opt_s = String::from_utf8_lossy(name_b);
                    ensure_tty_probed_for_monitor(state, world, &opt_s);
                    if let Err(err) = state.set_zsh_option(&opt_s, enable) {
                        let msg = format_opt_err(err);
                        write_builtin_stderr(state, world, "set", &msg);
                        let st = if state.core.options.dialect == DialectId::Posix {
                            ExitStatus::MISUSE
                        } else {
                            ExitStatus::FAILURE
                        };
                        if is_posix_special_fatal(state) {
                            state.core.last_status = st;
                            return Err(VmError::Exit(st));
                        }
                        return Ok(st);
                    }
                }
            },
            other => {
                let sh_letters = state.core.options.dialect == DialectId::Posix
                    || state.core.options.get(osh_core::OptId::ShOptionLetters);
                if let Some(opt_name) =
                    osh_state::zsh_options::resolve_short_option(other, sh_letters)
                {
                    ensure_tty_probed_for_monitor(state, world, opt_name);
                    let _ = state.set_zsh_option(opt_name, enable);
                } else {
                    write_builtin_stderr(
                        state,
                        world,
                        "set",
                        &format!(
                            "unknown option: {}{}",
                            if enable { '-' } else { '+' },
                            other as char
                        ),
                    );
                    let st = if state.core.options.dialect == DialectId::Posix {
                        ExitStatus::MISUSE
                    } else {
                        ExitStatus::FAILURE
                    };
                    if is_posix_special_fatal(state) {
                        state.core.last_status = st;
                        return Err(VmError::Exit(st));
                    }
                    return Ok(st);
                }
            }
        }
    }

    if set_positional {
        state.core.scopes.set_positional_params(fp.rest().to_vec());
    }
    Ok(ExitStatus::SUCCESS)
}

fn apply_set_array<W: OsWorld>(
    arr_name: &[u8],
    replace: bool,
    raw_vals: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    if !is_valid_ident(arr_name) {
        write_builtin_stderr(
            state,
            world,
            "set",
            &state.message(Message::NotIdentifier {
                text: &String::from_utf8_lossy(arr_name),
            }),
        );
        return Ok(ExitStatus::FAILURE);
    }
    let vals = if (state.core.options.array_base() == ArrayBase::ZeroBased
        || state.core.options.dialect == DialectId::Posix)
        && raw_vals
            .first()
            .is_some_and(|v| matches!(v.as_bytes(), b"--" | b"-"))
    {
        &raw_vals[1..]
    } else {
        raw_vals
    };

    let sym = state.intern(arr_name);
    let existing = state.core.scopes.get(sym).and_then(|s| s.value.clone());

    let new_val = match existing {
        Some(Value::AssocArray(mut map)) => {
            if replace {
                Arc::make_mut(&mut map).clear();
            }
            for [k, v] in vals.as_chunks::<2>().0 {
                Arc::make_mut(&mut map).insert(k.clone(), v.clone());
            }
            Value::AssocArray(map)
        }
        Some(Value::DenseArray(mut elems)) if !replace => {
            for (i, v) in vals.iter().enumerate() {
                if i < elems.len() {
                    elems[i] = v.clone();
                } else {
                    elems.push(v.clone());
                }
            }
            Value::DenseArray(elems)
        }
        _ => Value::DenseArray(vals.to_vec()),
    };

    let policy = state.core.options;
    state
        .core
        .scopes
        .set_var(sym, new_val, AssignScope::Default, &policy)?;
    if arr_name == b"PATH" || arr_name == b"path" {
        state.core.path_table.clear();
    }
    Ok(ExitStatus::SUCCESS)
}

/// `setopt [options...]`
pub(crate) fn builtin_setopt<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_setopt("setopt", args, true, state, world)
}

/// `unsetopt [options...]`
pub(crate) fn builtin_unsetopt<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_setopt("unsetopt", args, false, state, world)
}

fn run_setopt<W: OsWorld>(
    cmd_name: &str,
    args: &[SmallBytes],
    enable: bool,
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    if args.is_empty() {
        let out = if state.core.options.get(osh_core::OptId::KshOptionPrint) {
            list_set_o(state, true)
        } else {
            list_setopt(state, enable)
        };
        write_all_fd(world, Fd::STDOUT, out.as_bytes())?;
        return Ok(ExitStatus::SUCCESS);
    }

    let mut pattern_mode = false;
    let mut idx = 0usize;
    let mut status = ExitStatus::SUCCESS;
    let mut end_flags = false;
    while idx < args.len() {
        let b = args[idx].as_bytes();
        if !end_flags {
            if b == b"--" {
                end_flags = true;
                idx += 1;
                continue;
            }
            if b == b"-m" {
                pattern_mode = true;
                idx += 1;
                continue;
            }
            if b == b"-o" || b == b"+o" {
                let effective = if b == b"-o" { enable } else { !enable };
                idx += 1;
                if let Some(opt_arg) = args.get(idx) {
                    let name = String::from_utf8_lossy(opt_arg.as_bytes());
                    if let Err(err) = state
                        .set_zsh_option(&name, effective)
                        .map_err(format_opt_err)
                    {
                        write_builtin_stderr(state, world, cmd_name, &err);
                        status = ExitStatus::FAILURE;
                    }
                    idx += 1;
                }
                continue;
            }
        }

        if pattern_mode {
            let pat = compile_pattern_bytes(b, PatternOpts::of(&state.syntax_view(), true));
            let matching: Vec<SmallBytes> = state
                .list_zsh_options()
                .into_iter()
                .filter_map(|(opt, _)| pat.is_match(opt.as_bytes()).then_some(opt))
                .collect();
            if matching.is_empty() {
                status = ExitStatus::FAILURE;
            } else {
                for opt in matching {
                    let name = String::from_utf8_lossy(opt.as_bytes());
                    ensure_tty_probed_for_monitor(state, world, &name);
                    let _ = state.set_zsh_option(&name, enable);
                }
            }
        } else {
            let name = String::from_utf8_lossy(b);
            ensure_tty_probed_for_monitor(state, world, &name);
            if let Err(err) = state.set_zsh_option(&name, enable).map_err(format_opt_err) {
                write_builtin_stderr(state, world, cmd_name, &err);
                status = ExitStatus::FAILURE;
            }
        }
        idx += 1;
    }
    if state.core.options.dialect == DialectId::Bash
        && (state.core.options.get(osh_core::OptId::PosixBuiltins)
            || state.core.options.get(osh_core::OptId::BashPosix))
        && !status.is_success()
    {
        return Err(VmError::Exit(status));
    }
    Ok(status)
}

pub(super) fn ensure_tty_probed_for_monitor<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    name: &str,
) {
    if state.core.interactive || state.core.has_tty.is_some() {
        return;
    }
    let norm: String = name
        .chars()
        .filter(|&c| c != '_')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if norm.strip_prefix("no").unwrap_or(&norm) != "monitor" {
        return;
    }
    let dev_tty = NulFreeBytes::new(b"/dev/tty")
        .ok()
        .and_then(|p| world.open_fd(&p, OpenFlags::READ_ONLY, 0).ok())
        .map(|fd| {
            let _ = world.close_fd(fd);
        })
        .is_some();
    let tty = world.isatty(Fd::STDIN) || world.isatty(Fd::STDERR) || dev_tty;
    state.core.has_tty = Some(tty);
}

fn format_opt_err(err: osh_state::StateError) -> String {
    match err {
        osh_state::StateError::UnknownOption { name } => format!("no such option: {name}"),
        other => other.to_string(),
    }
}

/// What `set -o` prints, or `set +o` if not `enable`. An option that is on by default goes by the
/// name that turns it off, as in Zsh.
fn list_set_o(state: &ShellState, enable: bool) -> String {
    let mut out = String::new();
    for (name, on, default_on) in state.options_and_defaults() {
        let name = if default_on {
            format!("no{name}")
        } else {
            name.to_owned()
        };
        let changed = on != default_on;
        if enable {
            let value = if changed { "on" } else { "off" };
            out.push_str(&format!("{name:<22}{value}\n"));
        } else {
            let sign = if changed { '-' } else { '+' };
            out.push_str(&format!("set {sign}o {name}\n"));
        }
    }
    out
}

/// What `setopt` prints, which is the options that differ from their default, or `unsetopt` if not
/// `enable`, which is the rest. Both write the arguments that would lead to that.
fn list_setopt(state: &ShellState, enable: bool) -> String {
    let mut out = String::new();
    for (name, on, default_on) in state.options_and_defaults() {
        if (on != default_on) == enable {
            out.push_str(if on == enable { "" } else { "no" });
            out.push_str(name);
            out.push('\n');
        }
    }
    out
}
