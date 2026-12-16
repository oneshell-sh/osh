//! Variable unset, positional shifting, shell options, and `emulate` builtins.

use osh_core::{ArrayBase, DialectId, ExitStatus, Fd, SmallBytes, Symbol};
use osh_hir::AssignScope;
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::{ScopeCell, ShellState, Value, VarFlags};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::util::{eval_shift_count, is_valid_ident, write_all_fd, write_stderr};
use crate::vars::print_vars_matching;

/// `unset [-fvm] [name ...]`
pub(crate) fn builtin_unset<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_unset("unset", args, false, state, world)
}

fn run_unset<W: OsWorld>(
    cmd_name: &str,
    args: &[SmallBytes],
    default_funcs: bool,
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut funcs = default_funcs;
    let mut pattern_mode = false;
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
        for &c in &b[1..] {
            match c {
                b'f' => funcs = true,
                b'v' => funcs = false,
                b'm' => pattern_mode = true,
                _ => {
                    write_stderr(
                        world,
                        cmd_name,
                        &format!("bad option: {}", String::from_utf8_lossy(b)),
                    );
                    return Ok(ExitStatus::FAILURE);
                }
            }
        }
        idx += 1;
    }

    let mut status = ExitStatus::SUCCESS;
    let opts = PatternOpts {
        extended_glob: state.syntax.extended_glob,
        ksh_glob: state.syntax.ksh_glob,
        nocase: state.policy.glob_nocase,
    };
    let strict_unfunc = state.policy.dialect == DialectId::Zsh
        && !state.hot_opt(osh_state::HotOptions::POSIX_BUILTINS);

    for arg in &args[idx..] {
        let raw = arg.as_bytes();
        if funcs {
            if pattern_mode {
                let pat = compile_pattern_bytes(raw, opts);
                let matching: Vec<Symbol> = state
                    .functions
                    .iter()
                    .filter_map(|(&sym, _)| {
                        let name = state.interner.try_resolve(sym)?;
                        pat.is_match(name).then_some(sym)
                    })
                    .collect();
                let auto_matching: Vec<Symbol> = state
                    .autoloads
                    .iter()
                    .filter_map(|(&sym, _)| {
                        let name = state.interner.try_resolve(sym)?;
                        pat.is_match(name).then_some(sym)
                    })
                    .collect();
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
                    write_stderr(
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
                    write_stderr(world, "unset", &err.to_string());
                    status = ExitStatus::FAILURE;
                }
            }
            continue;
        }

        // Handle associative array element removal: `unset 'map[key]'`.
        if let Some(lb) = raw.iter().position(|&b| b == b'[')
            && raw.ends_with(b"]")
            && is_valid_ident(&raw[..lb])
        {
            let var_name = &raw[..lb];
            let key = &raw[lb + 1..raw.len() - 1];
            if let Some(sym) = state.interner.lookup(var_name)
                && let Some(mut val) = state
                    .scopes
                    .get(sym, state.policy.scope_mode)
                    .and_then(|s| s.value.clone())
                && let Value::AssocArray(ref mut map) = val
            {
                map.remove(key);
                let policy = state.policy.clone();
                if let Err(err) = state
                    .scopes
                    .set_var(sym, val, AssignScope::Default, &policy)
                {
                    write_stderr(world, "unset", &err.to_string());
                    status = ExitStatus::FAILURE;
                }
            }
            continue;
        }

        if let Some(sym) = state.interner.lookup(raw) {
            if let Err(err) = state.scopes.unset_var(sym, state.policy.scope_mode) {
                write_stderr(world, cmd_name, &err.to_string());
                status = ExitStatus::FAILURE;
            }
            if let Some((peer_name, _)) = super::tied::special_tied_peer(raw)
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
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_unset("unfunction", args, true, state, world)
}

/// `shift [-p] [n] [array_name ...]`
pub(crate) fn builtin_shift<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut pop_end = false;
    let mut idx = 0usize;
    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            idx += 1;
            break;
        }
        if b == b"-p" {
            pop_end = true;
            idx += 1;
            continue;
        }
        if b.len() >= 2 && b[0] == b'-' && !b[1].is_ascii_digit() {
            write_stderr(
                world,
                "shift",
                &format!("bad option: {}", String::from_utf8_lossy(b)),
            );
            return Ok(ExitStatus::FAILURE);
        }
        break;
    }

    let rest = &args[idx..];
    let (count, targets): (usize, &[SmallBytes]) = if rest.is_empty() {
        (1, &[])
    } else if let Some(n) = eval_shift_count(rest[0].as_bytes(), state, world, host)? {
        if n < 0 {
            write_stderr(world, "shift", "negative shift count");
            return Ok(ExitStatus::FAILURE);
        }
        (n as usize, &rest[1..])
    } else {
        (1, rest)
    };

    if targets.is_empty() {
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
        let arr_name = arr_arg.as_bytes();
        let Some(sym) = state.interner.lookup(arr_name) else {
            status = ExitStatus::FAILURE;
            continue;
        };
        let Some(mut val) = state
            .scopes
            .get(sym, state.policy.scope_mode)
            .and_then(|s| s.value.clone())
        else {
            status = ExitStatus::FAILURE;
            continue;
        };
        let Value::DenseArray(ref mut elems) = val else {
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
            .set_var(sym, val, AssignScope::Default, &policy)?;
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
    if args.is_empty() {
        return print_vars_matching(state, world, VarFlags::empty(), None, "");
    }
    let mut idx = 0usize;
    let mut set_positional = false;

    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            idx += 1;
            set_positional = true;
            break;
        }
        if b == b"-" {
            idx += 1;
            if idx < args.len() {
                set_positional = true;
            }
            break;
        }
        if b.len() < 2 || (b[0] != b'-' && b[0] != b'+') {
            set_positional = true;
            break;
        }
        let enable = b[0] == b'-';
        let mut ci = 1usize;
        let mut consumed_next = false;
        while ci < b.len() {
            match b[ci] {
                b'A' => {
                    let (arr_name, vals_start) = if ci + 1 < b.len() {
                        (Some(&b[ci + 1..]), idx + 1)
                    } else if let Some(next) = args.get(idx + 1) {
                        (Some(next.as_bytes()), idx + 2)
                    } else {
                        (None, idx + 1)
                    };
                    let Some(name_bytes) = arr_name else {
                        return Ok(ExitStatus::SUCCESS);
                    };
                    return apply_set_array(
                        name_bytes,
                        enable,
                        &args[vals_start.min(args.len())..],
                        state,
                        world,
                    );
                }
                b'e' => {
                    let _ = state.set_zsh_option("errexit", enable);
                }
                b'u' => state.policy_mut().nounset = enable,
                b'f' => state.policy_mut().glob_on_expansion = !enable,
                b'C' => {
                    let _ = state.set_zsh_option("clobber", !enable);
                }
                b'n' => state.no_exec = enable,
                b'x' => {
                    let _ = state.set_zsh_option("xtrace", enable);
                }
                b'a' => {
                    let _ = state.set_zsh_option("allexport", enable);
                }
                b'v' | b'h' | b'm' => {}
                b'o' => {
                    let opt_name = if ci + 1 < b.len() {
                        Some(&b[ci + 1..])
                    } else if let Some(next) = args.get(idx + 1) {
                        consumed_next = true;
                        Some(next.as_bytes())
                    } else {
                        None
                    };
                    match opt_name {
                        None => {
                            let mut out = Vec::new();
                            for (opt, on) in state.list_zsh_options() {
                                let raw_name = String::from_utf8_lossy(opt.as_bytes());
                                let (disp_name, disp_on) =
                                    format_set_o_option(&raw_name, on, state);
                                let line = format!(
                                    "{disp_name:<22}{}\n",
                                    if disp_on { "on" } else { "off" }
                                );
                                out.extend_from_slice(line.as_bytes());
                            }
                            write_all_fd(world, Fd::STDOUT, &out)?;
                        }
                        Some(name_b) => {
                            let name = String::from_utf8_lossy(name_b);
                            if let Err(err) = state.set_zsh_option(&name, enable) {
                                write_stderr(world, "set", &err.to_string());
                                return Ok(ExitStatus::FAILURE);
                            }
                        }
                    }
                    break;
                }
                other => {
                    write_stderr(world, "set", &format!("unknown option: -{}", other as char));
                    return Ok(ExitStatus::FAILURE);
                }
            }
            ci += 1;
        }
        idx += if consumed_next { 2 } else { 1 };
    }

    if set_positional {
        state.scopes.set_positional_params(args[idx..].to_vec());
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
        write_stderr(
            world,
            "set",
            &format!("not an identifier: {}", String::from_utf8_lossy(arr_name)),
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
                        write_stderr(world, cmd_name, &err);
                        status = ExitStatus::FAILURE;
                    }
                    idx += 1;
                }
                continue;
            }
        }

        if pattern_mode {
            let pat = compile_pattern_bytes(
                b,
                PatternOpts {
                    extended_glob: state.syntax.extended_glob,
                    ksh_glob: state.syntax.ksh_glob,
                    nocase: true,
                },
            );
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
                    let _ = state.set_zsh_option(&name, enable);
                }
            }
        } else {
            let name = String::from_utf8_lossy(b);
            if let Err(err) = set_option_checked(state, &name, enable) {
                write_stderr(world, cmd_name, &err);
                status = ExitStatus::FAILURE;
            }
        }
        idx += 1;
    }
    Ok(status)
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
    state
        .set_zsh_option(name, enable)
        .map_err(|e| e.to_string())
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
