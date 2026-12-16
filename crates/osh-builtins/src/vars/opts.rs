//! Variable unset, positional shifting, shell options, and `emulate` builtins.

use std::sync::Arc;

use osh_core::{DialectId, ExitStatus, Fd, SemanticsPolicy, SmallBytes, Symbol, SyntaxOptions};
use osh_hir::AssignScope;
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::{ScopeCell, ShellState, Value, VarFlags};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError};

use crate::util::{is_valid_ident, parse_int_arg, write_all_fd, write_stderr};
use crate::vars::print_vars_matching;

/// Known Zsh options supported by `osh-state` for listing in `setopt` / `set -o`.
const KNOWN_OPTIONS: &[&str] = &[
    "aliases",
    "caseglob",
    "clobber",
    "errexit",
    "extendedglob",
    "globdots",
    "globstar",
    "globsubst",
    "ignorebraces",
    "interactivecomments",
    "ksharrays",
    "kshglob",
    "localoptions",
    "localtraps",
    "multios",
    "nomatch",
    "nullglob",
    "pipefail",
    "promptsubst",
    "rcexpandparam",
    "rcquotes",
    "shnullcmd",
    "shwordsplit",
    "shortloops",
    "unset",
];

/// `unset [-fvm] [name ...]`
pub(crate) fn builtin_unset<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut funcs = false;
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
                        "unset",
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
                for sym in matching {
                    state.functions_mut().remove(sym);
                }
            } else if let Some(sym) = state.interner.lookup(raw) {
                state.functions_mut().remove(sym);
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
                write_stderr(world, "unset", &err.to_string());
                status = ExitStatus::FAILURE;
            }
            if raw == b"PATH" {
                state.path_cache.clear();
            }
        }
    }

    Ok(status)
}

/// `unfunction name ...` (Zsh alias for `unset -f`)
pub(crate) fn builtin_unfunction<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut forwarded = Vec::with_capacity(args.len() + 1);
    forwarded.push(SmallBytes::from("-f"));
    forwarded.extend_from_slice(args);
    builtin_unset(&forwarded, state, world, host)
}

/// `shift [n] [array_name]`
pub(crate) fn builtin_shift<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let (count, target_arr): (usize, Option<&[u8]>) = match args.len() {
        0 => (1, None),
        1 => match parse_int_arg(args[0].as_bytes()) {
            Some(n) if n >= 0 => (n as usize, None),
            Some(_) => {
                write_stderr(world, "shift", "negative shift count");
                return Ok(ExitStatus::FAILURE);
            }
            None => (1, Some(args[0].as_bytes())),
        },
        _ => {
            let Some(n) = parse_int_arg(args[0].as_bytes()).filter(|&n| n >= 0) else {
                write_stderr(world, "shift", "invalid shift count");
                return Ok(ExitStatus::FAILURE);
            };
            (n as usize, Some(args[1].as_bytes()))
        }
    };

    if let Some(arr_name) = target_arr {
        let Some(sym) = state.interner.lookup(arr_name) else {
            return Ok(ExitStatus::FAILURE);
        };
        let Some(mut val) = state
            .scopes
            .get(sym, state.policy.scope_mode)
            .and_then(|s| s.value.clone())
        else {
            return Ok(ExitStatus::FAILURE);
        };
        if let Value::DenseArray(ref mut elems) = val {
            if count > elems.len() {
                return Ok(ExitStatus::FAILURE);
            }
            elems.drain(..count);
            let policy = state.policy.clone();
            state
                .scopes
                .set_var(sym, val, AssignScope::Default, &policy)?;
            return Ok(ExitStatus::SUCCESS);
        }
        return Ok(ExitStatus::FAILURE);
    }

    let params = state.scopes.positional_params();
    if count > params.len() {
        return Ok(ExitStatus::FAILURE);
    }
    let remaining = params[count..].to_vec();
    state.scopes.set_positional_params(remaining);
    Ok(ExitStatus::SUCCESS)
}

/// `set [-+eufxCo ...] [-- args...]`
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
                b'e' => state.policy_mut().errexit = enable,
                b'u' => state.policy_mut().nounset = enable,
                b'f' => state.policy_mut().glob_on_expansion = !enable,
                b'C' => state.policy_mut().noclobber = enable,
                b'x' | b'v' | b'a' | b'h' | b'm' => {}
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
                            for &opt in KNOWN_OPTIONS {
                                let on = state.get_zsh_option(opt).unwrap_or(false);
                                let line = format!("{opt:<22}{}\n", if on { "on" } else { "off" });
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
        let mut out = Vec::new();
        for &opt in KNOWN_OPTIONS {
            let on = state.get_zsh_option(opt).unwrap_or(false);
            if on == enable {
                out.extend_from_slice(opt.as_bytes());
                out.push(b'\n');
            }
        }
        write_all_fd(world, Fd::STDOUT, &out)?;
        return Ok(ExitStatus::SUCCESS);
    }

    let mut status = ExitStatus::SUCCESS;
    for arg in args {
        let b = arg.as_bytes();
        if b == b"--" || b == b"-o" {
            continue;
        }
        let name = String::from_utf8_lossy(b);
        if let Err(err) = state.set_zsh_option(&name, enable) {
            write_stderr(world, cmd_name, &err.to_string());
            status = ExitStatus::FAILURE;
        }
    }
    Ok(status)
}

/// `emulate [-LR] [-o opt] [zsh|sh|ksh|csh] [-c 'code']`
pub(crate) fn builtin_emulate<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut local_mode = false;
    let mut mode: Option<&[u8]> = None;
    let mut eval_code: Option<SmallBytes> = None;
    let mut extra_opts: Vec<(SmallBytes, bool)> = Vec::new();
    let mut idx = 0usize;

    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            break;
        }
        if b.len() >= 2 && (b[0] == b'-' || b[0] == b'+') {
            let enable = b[0] == b'-';
            let mut ci = 1usize;
            let mut consumed_next = false;
            while ci < b.len() {
                match b[ci] {
                    b'L' => local_mode = true,
                    b'R' => {}
                    b'o' => {
                        let opt = if ci + 1 < b.len() {
                            SmallBytes::from_slice(&b[ci + 1..])
                        } else if let Some(next) = args.get(idx + 1) {
                            consumed_next = true;
                            next.clone()
                        } else {
                            write_stderr(world, "emulate", "option requires an argument: -o");
                            return Ok(ExitStatus::FAILURE);
                        };
                        extra_opts.push((opt, enable));
                        break;
                    }
                    b'c' => {
                        let code = if ci + 1 < b.len() {
                            SmallBytes::from_slice(&b[ci + 1..])
                        } else if let Some(next) = args.get(idx + 1) {
                            consumed_next = true;
                            next.clone()
                        } else {
                            write_stderr(world, "emulate", "option requires an argument: -c");
                            return Ok(ExitStatus::FAILURE);
                        };
                        eval_code = Some(code);
                        break;
                    }
                    _ => {}
                }
                ci += 1;
            }
            idx += if consumed_next { 2 } else { 1 };
        } else if mode.is_none() {
            mode = Some(b);
            idx += 1;
        } else {
            break;
        }
    }

    let target_mode = mode.unwrap_or(b"zsh");
    let (target_dialect, ksh_glob) = match target_mode {
        b"zsh" => (DialectId::Zsh, false),
        b"sh" => (DialectId::Posix, false),
        b"ksh" => (DialectId::Posix, true),
        b"csh" => (DialectId::Zsh, false),
        other => {
            write_stderr(
                world,
                "emulate",
                &format!("unknown emulation mode: {}", String::from_utf8_lossy(other)),
            );
            return Ok(ExitStatus::FAILURE);
        }
    };

    if let Some(code) = eval_code {
        let saved_policy = Arc::clone(&state.policy);
        let saved_syntax = state.syntax;
        let saved_traps = state.traps.clone();
        apply_emulation(state, target_dialect, ksh_glob, false, &extra_opts);
        let res = host.eval_bytes(state, world, target_dialect, code.as_bytes());
        state.policy = saved_policy;
        state.syntax = saved_syntax;
        state.traps = saved_traps;
        return res;
    }

    apply_emulation(state, target_dialect, ksh_glob, local_mode, &extra_opts);
    Ok(ExitStatus::SUCCESS)
}

fn apply_emulation(
    state: &mut ShellState,
    dialect: DialectId,
    ksh_glob: bool,
    local_mode: bool,
    extra_opts: &[(SmallBytes, bool)],
) {
    let mut policy = SemanticsPolicy::for_dialect(dialect);
    if local_mode {
        policy.local_options = true;
        policy.local_traps = true;
    }
    let mut syntax = SyntaxOptions::for_dialect(dialect, state.interactive);
    if ksh_glob {
        syntax.ksh_glob = true;
    }
    state.policy = Arc::new(policy);
    state.syntax = syntax;
    for (opt, on) in extra_opts {
        let name = String::from_utf8_lossy(opt.as_bytes());
        let _ = state.set_zsh_option(&name, *on);
    }
}
