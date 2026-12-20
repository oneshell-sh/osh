//! Variable unset, positional shifting, shell options, and `emulate` builtins.

use osh_core::{ArrayBase, DialectId, ExitStatus, Fd, NulFreeBytes, SmallBytes, Symbol};
use osh_hir::AssignScope;
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::{Message, ScopeCell, ShellState, Value, VarFlags};
use osh_sys::{OpenFlags, OsWorld};
use osh_vm::{EvalHost, VmError};

use crate::flags::FlagParser;
use crate::util::{
    CountArg, count_arg, is_valid_ident, write_all_fd, write_builtin_stderr, write_shell_stderr,
};
use crate::vars::bash_list::list_assignments;
use crate::vars::bash_set::builtin_bash_set;
use crate::vars::print_vars_matching;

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
    let mut funcs = default_funcs;
    let mut pattern_mode = false;
    let mut unset_nameref = false;
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'f' => funcs = true,
            b'v' => funcs = false,
            b'm' => pattern_mode = true,
            b'n' if state.policy.dialect == DialectId::Bash => unset_nameref = true,
            _ => return Ok(fp.bad_option(state, world, cmd_name, c)),
        }
    }

    let mut status = ExitStatus::SUCCESS;
    let opts = PatternOpts::of(&state.syntax, state.policy.glob_nocase);
    let strict_unfunc = state.policy.dialect == DialectId::Zsh
        && !state.hot_opt(osh_state::HotOptions::POSIX_BUILTINS);

    for arg in fp.rest() {
        let raw = arg.as_bytes();
        if funcs {
            if pattern_mode {
                let pat = compile_pattern_bytes(raw, opts);
                let collect_syms = |iter: &mut dyn Iterator<Item = Symbol>| -> Vec<Symbol> {
                    iter.filter(|&sym| {
                        state
                            .interner
                            .try_resolve(sym)
                            .is_some_and(|n| pat.is_match(n))
                    })
                    .collect()
                };
                let matching = collect_syms(&mut state.functions.iter().map(|(&s, _)| s));
                let auto_matching = collect_syms(&mut state.autoloads.iter().map(|(&s, _)| s));
                if matching.is_empty() && auto_matching.is_empty() && strict_unfunc {
                    status = ExitStatus::FAILURE;
                }
                for sym in matching {
                    state.functions_mut().remove(sym);
                    state.unrecord_trap_fn(sym);
                }
                for sym in auto_matching {
                    state.autoloads.remove(sym);
                }
            } else if raw == b"TRAPEXIT"
                && state.in_function()
                && !state.hot_opt(osh_state::HotOptions::POSIX_TRAPS)
            {
                state.func_exit_trap = None;
            } else {
                let mut existed = false;
                if let Some(sym) = state.interner.lookup(raw) {
                    if state.functions_mut().remove(sym).is_some() {
                        existed = true;
                    }
                    if state.autoloads.remove(sym).is_some() {
                        existed = true;
                    }
                    state.unrecord_trap_fn(sym);
                }
                if !existed && strict_unfunc {
                    write_builtin_stderr(
                        state,
                        world,
                        cmd_name,
                        &format!(
                            "no such hash table element: {}",
                            String::from_utf8_lossy(raw)
                        ),
                    );
                    status = ExitStatus::FAILURE;
                }
            }
            continue;
        }

        if pattern_mode {
            let pat = compile_pattern_bytes(raw, opts);
            let mut matching: Vec<Symbol> = Vec::new();
            for frame in &state.scopes.frames {
                for cell in &frame.slots {
                    if let ScopeCell::Slot(slot) = cell
                        && let Some(name) = state.interner.try_resolve(slot.name)
                        && pat.is_match(name)
                        && !matching.contains(&slot.name)
                    {
                        matching.push(slot.name);
                    }
                }
            }
            for sym in matching {
                if let Err(err) = state.scopes.unset_var(sym, state.policy.scope_mode) {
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
            if let Some(sym) = state.interner.lookup(var_name)
                && !super::unset::unset_array_element(
                    super::unset::resolve_unset_array_sym(state, sym),
                    key,
                    false,
                    state,
                    world,
                    host,
                )?
            {
                status = ExitStatus::FAILURE;
            }
            continue;
        }

        if state.modules.is_loaded(b"zsh/parameter") && state.modules.is_param_feature_enabled(raw)
        {
            if matches!(
                raw,
                b"builtins"
                    | b"reswords"
                    | b"dis_reswords"
                    | b"patchars"
                    | b"dis_patchars"
                    | b"funcstack"
                    | b"functrace"
                    | b"funcfiletrace"
                    | b"funcsourcetrace"
                    | b"parameters"
                    | b"modules"
                    | b"history"
                    | b"historywords"
                    | b"jobtexts"
                    | b"jobdirs"
                    | b"jobstates"
                    | b"userdirs"
            ) {
                write_shell_stderr(
                    state,
                    world,
                    &state.message(Message::Readonly {
                        name: &String::from_utf8_lossy(raw),
                    }),
                );
                status = ExitStatus::FAILURE;
                continue;
            }
            if matches!(
                raw,
                b"options"
                    | b"aliases"
                    | b"galiases"
                    | b"saliases"
                    | b"dis_aliases"
                    | b"dis_galiases"
                    | b"dis_saliases"
                    | b"functions"
                    | b"dis_functions"
                    | b"functions_source"
                    | b"commands"
                    | b"nameddirs"
                    | b"usergroups"
            ) {
                let mut cur =
                    crate::zmodload_features::current_enabled_features(state, b"zsh/parameter")
                        .unwrap_or_default();
                cur.retain(|f| {
                    !(f.kind == osh_state::ModuleFeatureKind::Param && f.name.as_bytes() == raw)
                });
                state
                    .modules
                    .features
                    .set_enabled_features(SmallBytes::from("zsh/parameter"), cur);
            }
        }

        if let Some(sym) = state.interner.lookup(raw) {
            if unset_nameref {
                if let Err(err) = state
                    .scopes
                    .unset_nameref_self(sym, state.policy.scope_mode)
                {
                    report_unset_err(state, world, cmd_name, &err);
                    status = ExitStatus::FAILURE;
                }
                continue;
            }
            if let Ok(Some((target_sym, sub))) = state
                .scopes
                .resolve_nameref_subscript(sym, state.policy.scope_mode)
            {
                if !super::unset::unset_array_element(
                    target_sym,
                    sub.as_bytes(),
                    true,
                    state,
                    world,
                    host,
                )? {
                    status = ExitStatus::FAILURE;
                }
                continue;
            }
            let unset_res = if state.policy.dialect == DialectId::Bash {
                let reveal_outer = !state.get_bash_shopt("localvar_unset").unwrap_or(false);
                state
                    .scopes
                    .unset_var_bash(sym, state.policy.scope_mode, reveal_outer)
            } else {
                state.scopes.unset_var(sym, state.policy.scope_mode)
            };
            if let Err(err) = unset_res {
                report_unset_err(state, world, cmd_name, &err);
                status = ExitStatus::FAILURE;
            }
            if let Some((peer_name, _)) = super::tied::special_tied_peer(state, raw)
                && !super::tied::is_hidden_special(state, raw)
                && !super::tied::is_hidden_special(state, peer_name)
                && let Some(peer_sym) = state.interner.lookup(peer_name)
            {
                let _ = state.scopes.unset_var(peer_sym, state.policy.scope_mode);
            }
            if raw == b"PATH" || raw == b"path" {
                state.path_cache.clear();
            }
        }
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
        .interner
        .lookup(name)
        .and_then(|sym| state.scopes.get(sym, state.policy.scope_mode))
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
            return Ok(fp.bad_option(state, world, "shift", c));
        }
    }

    let rest = fp.rest();
    let is_zsh = state.policy.dialect == osh_core::DialectId::Zsh;
    let names_array = rest
        .first()
        .is_some_and(|arg| is_zsh && is_dense_array(state, arg.as_bytes()));
    let count = if names_array {
        CountArg::Absent
    } else {
        count_arg("shift", rest, state, world, host)?
    };
    let (count, targets): (usize, &[SmallBytes]) = match count {
        CountArg::Absent => (1, rest),
        CountArg::Number(n) if n >= 0 => (n as usize, &rest[1..]),
        CountArg::Number(_) if is_zsh => {
            write_builtin_stderr(state, world, "shift", "negative shift count");
            return Ok(ExitStatus::FAILURE);
        }
        CountArg::Number(n) => {
            let msg = format!("{n}: shift count out of range");
            write_builtin_stderr(state, world, "shift", &msg);
            return Ok(ExitStatus::FAILURE);
        }
        CountArg::Invalid => return Ok(ExitStatus::MISUSE),
    };

    if targets.is_empty() || !is_zsh {
        let params = state.scopes.positional_params();
        if count > params.len() {
            return Ok(ExitStatus::FAILURE);
        }
        let remaining = if pop_end {
            params[..params.len() - count].to_vec()
        } else {
            params[count..].to_vec()
        };
        state.scopes.set_positional_params(remaining);
        return Ok(ExitStatus::SUCCESS);
    }

    let mut status = ExitStatus::SUCCESS;
    let policy = state.policy.clone();
    for arr_arg in targets {
        let Some((sym, Value::DenseArray(mut elems))) =
            state.interner.lookup(arr_arg.as_bytes()).and_then(|sym| {
                state
                    .scopes
                    .get(sym, state.policy.scope_mode)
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
            .scopes
            .set_var(sym, Value::DenseArray(elems), AssignScope::Default, &policy)?;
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
    if state.policy.dialect == DialectId::Bash {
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
                    let mut out = Vec::new();
                    for (opt, on) in state.list_zsh_options() {
                        let raw_name = String::from_utf8_lossy(opt.as_bytes());
                        let (disp_name, disp_on) = format_set_o_option(&raw_name, on, state);
                        out.extend_from_slice(
                            format!("{disp_name:<22}{}\n", if disp_on { "on" } else { "off" })
                                .as_bytes(),
                        );
                    }
                    write_all_fd(world, Fd::STDOUT, &out)?;
                }
                Some(name_b) => {
                    let opt_s = String::from_utf8_lossy(name_b);
                    ensure_tty_probed_for_monitor(state, world, &opt_s);
                    if let Err(err) = state.set_zsh_option(&opt_s, enable) {
                        let msg = format_opt_err(err);
                        write_builtin_stderr(state, world, "set", &msg);
                        return Ok(ExitStatus::FAILURE);
                    }
                }
            },
            other => {
                let sh_letters = state.policy.dialect == DialectId::Posix
                    || state.extra_option("shoptionletters", false);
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
                    return Ok(ExitStatus::FAILURE);
                }
            }
        }
    }

    if set_positional {
        state.scopes.set_positional_params(fp.rest().to_vec());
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
    let vals = if (state.policy.array_base == ArrayBase::ZeroBased
        || state.policy.dialect == DialectId::Posix)
        && raw_vals
            .first()
            .is_some_and(|v| matches!(v.as_bytes(), b"--" | b"-"))
    {
        &raw_vals[1..]
    } else {
        raw_vals
    };

    let sym = state.intern(arr_name);
    let existing = state
        .scopes
        .get(sym, state.policy.scope_mode)
        .and_then(|s| s.value.clone());

    let new_val = match existing {
        Some(Value::AssocArray(mut map)) => {
            if replace {
                map.clear();
            }
            for [k, v] in vals.as_chunks::<2>().0 {
                map.insert(k.clone(), v.clone());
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

    let policy = state.policy.clone();
    state
        .scopes
        .set_var(sym, new_val, AssignScope::Default, &policy)?;
    if arr_name == b"PATH" || arr_name == b"path" {
        state.path_cache.clear();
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
        let ksh_print = state.hot_opt(osh_state::HotOptions::KSH_OPTION_PRINT);
        let mut out = Vec::new();
        for (opt, on) in state.list_zsh_options() {
            if ksh_print {
                let name = String::from_utf8_lossy(opt.as_bytes());
                let shown = if on == enable { "on" } else { "off" };
                let line = format!("{name:<22}{shown}\n");
                out.extend_from_slice(line.as_bytes());
            } else if on == enable {
                out.extend_from_slice(opt.as_bytes());
                out.push(b'\n');
            }
        }
        write_all_fd(world, Fd::STDOUT, &out)?;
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
                    if let Err(err) = set_option_checked(state, &name, effective) {
                        write_builtin_stderr(state, world, cmd_name, &err);
                        status = ExitStatus::FAILURE;
                    }
                    idx += 1;
                }
                continue;
            }
        }

        if pattern_mode {
            let pat = compile_pattern_bytes(b, PatternOpts::of(&state.syntax, true));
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
            if let Err(err) = set_option_checked(state, &name, enable) {
                write_builtin_stderr(state, world, cmd_name, &err);
                status = ExitStatus::FAILURE;
            }
        }
        idx += 1;
    }
    Ok(status)
}

pub(super) fn report_unset_err<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    cmd_name: &str,
    err: &osh_state::StateError,
) {
    if state.policy.dialect == DialectId::Bash
        && let osh_state::StateError::ReadonlyVariable { name } = err
    {
        let vname = state
            .interner
            .try_resolve(*name)
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .unwrap_or_default();
        write_builtin_stderr(
            state,
            world,
            cmd_name,
            &format!("{vname}: cannot unset: readonly variable"),
        );
        return;
    }
    let msg = state.describe_error(err);
    if matches!(err, osh_state::StateError::ReadonlyVariable { .. }) {
        write_shell_stderr(state, world, &msg);
    } else {
        write_builtin_stderr(state, world, cmd_name, &msg);
    }
}

pub(super) fn ensure_tty_probed_for_monitor<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    name: &str,
) {
    if state.interactive || state.has_tty.is_some() {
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
    state.has_tty = Some(tty);
}

fn format_opt_err(err: osh_state::StateError) -> String {
    match err {
        osh_state::StateError::UnknownOption { name } => format!("no such option: {name}"),
        other => other.to_string(),
    }
}

fn set_option_checked(state: &mut ShellState, name: &str, enable: bool) -> Result<(), String> {
    let norm: String = name
        .chars()
        .filter(|&c| c != '_')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let (base, target_on) = if let Some(rest) = norm.strip_prefix("no") {
        (rest, !enable)
    } else {
        (norm.as_str(), enable)
    };
    if base == "restricted" && !target_on && state.hot_opt(osh_state::HotOptions::RESTRICTED) {
        return Err("can't change option: restricted".to_owned());
    }
    state.set_zsh_option(name, enable).map_err(format_opt_err)
}

/// Formats a `set -o` option line matching Zsh's `options.c` convention: options whose default
/// state in the active emulation mode is ON are displayed negated (`no<opt>`) with inverted state.
fn format_set_o_option(name: &str, on: bool, state: &ShellState) -> (String, bool) {
    let is_sh = state.policy.dialect == DialectId::Posix
        || state.active_sticky.as_ref().is_some_and(|s| {
            matches!(
                s.mode,
                osh_state::EmulationMode::Sh | osh_state::EmulationMode::Ksh
            )
        });
    let default_on = match name {
        "aliases" | "badpattern" | "bareglobqual" | "caseglob" | "casematch" | "clobber"
        | "evallineno" | "exec" | "functionargzero" | "glob" | "multibyte" | "multios"
        | "nomatch" | "promptpercent" | "shortloops" | "unset" => true,
        "posixtraps" | "posixbuiltins" | "shwordsplit" | "bsdecho" | "globsubst"
        | "ignorebraces" | "cprecedences" | "ksharrays" => is_sh,
        _ => false,
    };
    if default_on {
        (format!("no{name}"), !on)
    } else {
        (name.to_owned(), on)
    }
}
