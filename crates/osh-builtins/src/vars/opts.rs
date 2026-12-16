//! Variable unset, positional shifting, shell options, and `emulate` builtins.

use std::sync::Arc;

use osh_core::{
    ArrayBase, DialectId, ExitStatus, Fd, SemanticsPolicy, SmallBytes, Symbol, SyntaxOptions,
};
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
                            for (opt, on) in state.list_zsh_options() {
                                let name = String::from_utf8_lossy(opt.as_bytes());
                                let line = format!("{name:<22}{}\n", if on { "on" } else { "off" });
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
        let mut out = Vec::new();
        for (opt, on) in state.list_zsh_options() {
            if on == enable {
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
                    if let Err(err) = state.set_zsh_option(&name, effective) {
                        write_stderr(world, cmd_name, &err.to_string());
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
            if let Err(err) = state.set_zsh_option(&name, enable) {
                write_stderr(world, cmd_name, &err.to_string());
                status = ExitStatus::FAILURE;
            }
        }
        idx += 1;
    }
    Ok(status)
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
enum EmulMode {
    Zsh,
    Sh,
    Ksh,
    Csh,
}

impl EmulMode {
    fn as_bytes(self) -> &'static [u8] {
        match self {
            Self::Zsh => b"zsh",
            Self::Sh => b"sh",
            Self::Ksh => b"ksh",
            Self::Csh => b"csh",
        }
    }

    fn dialect(self) -> DialectId {
        match self {
            Self::Zsh | Self::Csh => DialectId::Zsh,
            Self::Sh | Self::Ksh => DialectId::Posix,
        }
    }

    fn parse(raw: &[u8]) -> Option<Self> {
        match raw {
            b"zsh" => Some(Self::Zsh),
            b"sh" => Some(Self::Sh),
            b"ksh" => Some(Self::Ksh),
            b"csh" => Some(Self::Csh),
            _ => None,
        }
    }
}

fn current_emulation_mode(state: &ShellState) -> EmulMode {
    if state.get_zsh_option("cshjunkiequotes") == Some(true) {
        return EmulMode::Csh;
    }
    if state.policy.dialect == DialectId::Posix {
        if state.syntax.ksh_glob {
            return EmulMode::Ksh;
        }
        return EmulMode::Sh;
    }
    EmulMode::Zsh
}

/// `emulate [-LR] [-o opt] [zsh|sh|ksh|csh] [-c 'code']`
pub(crate) fn builtin_emulate<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if args.is_empty() {
        let mut line = current_emulation_mode(state).as_bytes().to_vec();
        line.push(b'\n');
        write_all_fd(world, Fd::STDOUT, &line)?;
        return Ok(ExitStatus::SUCCESS);
    }

    let mut local_mode = false;
    let mut reset_all = false;
    let mut mode: Option<&[u8]> = None;
    let mut eval_code: Option<SmallBytes> = None;
    let mut extra_opts: Vec<(SmallBytes, bool)> = Vec::new();
    let mut idx = 0usize;

    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            idx += 1;
            if mode.is_none() && idx < args.len() {
                mode = Some(args[idx].as_bytes());
            }
            break;
        }
        if b.len() >= 2 && (b[0] == b'-' || b[0] == b'+') {
            let enable = b[0] == b'-';
            let mut ci = 1usize;
            let mut consumed_next = false;
            while ci < b.len() {
                match b[ci] {
                    b'L' => local_mode = true,
                    b'R' => reset_all = true,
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

    let parsed_mode = match mode {
        Some(raw) => match EmulMode::parse(raw) {
            Some(m) => Some(m),
            None => {
                write_stderr(
                    world,
                    "emulate",
                    &format!("unknown emulation mode: {}", String::from_utf8_lossy(raw)),
                );
                return Ok(ExitStatus::FAILURE);
            }
        },
        None => None,
    };

    if let Some(code) = eval_code {
        let target = parsed_mode.unwrap_or_else(|| current_emulation_mode(state));
        let saved_policy = Arc::clone(&state.policy);
        let saved_syntax = state.syntax;
        let saved_traps = state.traps.clone();
        let saved_extra = state.extra_options.clone();
        let saved_prompt_subst = state.prompt_subst;
        apply_emulation(state, target, false, reset_all, &extra_opts);
        let res = host.eval_bytes(state, world, target.dialect(), code.as_bytes());
        state.policy = saved_policy;
        state.syntax = saved_syntax;
        state.traps = saved_traps;
        state.extra_options = saved_extra;
        state.prompt_subst = saved_prompt_subst;
        return res;
    }

    match parsed_mode {
        Some(target) => apply_emulation(state, target, local_mode, reset_all, &extra_opts),
        None => {
            if reset_all {
                let target = current_emulation_mode(state);
                apply_emulation(state, target, local_mode, true, &extra_opts);
            } else {
                if local_mode {
                    let policy = state.policy_mut();
                    policy.local_options = true;
                    policy.local_traps = true;
                }
                for (opt, on) in &extra_opts {
                    let name = String::from_utf8_lossy(opt.as_bytes());
                    let _ = state.set_zsh_option(&name, *on);
                }
            }
        }
    }
    Ok(ExitStatus::SUCCESS)
}

fn apply_emulation(
    state: &mut ShellState,
    mode: EmulMode,
    local_mode: bool,
    reset_all: bool,
    extra_opts: &[(SmallBytes, bool)],
) {
    let dialect = mode.dialect();
    let mut policy = SemanticsPolicy::for_dialect(dialect);
    if mode == EmulMode::Ksh {
        policy.array_base = ArrayBase::ZeroBased;
    }
    if local_mode {
        policy.local_options = true;
        policy.local_traps = true;
    }
    let mut syntax = SyntaxOptions::for_dialect(dialect, state.interactive);
    if mode == EmulMode::Ksh {
        syntax.ksh_glob = true;
    }
    state.policy = Arc::new(policy);
    state.syntax = syntax;
    if reset_all {
        state.extra_options.clear();
        state.prompt_subst = false;
    }
    if mode == EmulMode::Csh {
        let _ = state.set_zsh_option("cshjunkiequotes", true);
        let _ = state.set_zsh_option("cshjunkieloops", true);
        let _ = state.set_zsh_option("cshnullglob", true);
    } else {
        let _ = state.set_zsh_option("cshjunkiequotes", false);
        let _ = state.set_zsh_option("cshjunkieloops", false);
        let _ = state.set_zsh_option("cshnullglob", false);
    }
    for (opt, on) in extra_opts {
        let name = String::from_utf8_lossy(opt.as_bytes());
        let _ = state.set_zsh_option(&name, *on);
    }
}
