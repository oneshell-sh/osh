//! Control-flow, evaluation, alias, trap, test, and `let` builtins.

use osh_core::{ExitStatus, Fd, NulFreeBytes, SmallBytes, Symbol};
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::{ShellState, TrapAction, TrapTrigger};
use osh_sys::{OsWorld, SigDisp};
use osh_vm::{ControlFlow, EvalHost, VmError};

use crate::test_expr::run_test;
use crate::util::{
    get_var_scalar, parse_int_arg, parse_signal, signal_name, single_quote_bytes, write_all_fd,
    write_stderr,
};

/// `:` (null utility)
pub(crate) fn builtin_colon<W: OsWorld>(
    _args: &[SmallBytes],
    _state: &mut ShellState,
    _world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    Ok(ExitStatus::SUCCESS)
}

/// `true`
pub(crate) fn builtin_true<W: OsWorld>(
    _args: &[SmallBytes],
    _state: &mut ShellState,
    _world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    Ok(ExitStatus::SUCCESS)
}

/// `false`
pub(crate) fn builtin_false<W: OsWorld>(
    _args: &[SmallBytes],
    _state: &mut ShellState,
    _world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    Ok(ExitStatus::FAILURE)
}

/// `exit [n]`
pub(crate) fn builtin_exit<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let code = match args.first() {
        None => state.last_status,
        Some(arg) => match parse_int_arg(arg.as_bytes()) {
            Some(n) => ExitStatus((n & 0xff) as i32),
            None => {
                write_stderr(world, "exit", "numeric argument required");
                ExitStatus::MISUSE
            }
        },
    };
    state.last_status = code;
    Err(VmError::Exit(code))
}

/// `return [n]`
pub(crate) fn builtin_return<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let code = match args.first() {
        None => state.last_status,
        Some(arg) => match parse_int_arg(arg.as_bytes()) {
            Some(n) => ExitStatus((n & 0xff) as i32),
            None => {
                write_stderr(world, "return", "numeric argument required");
                return Ok(ExitStatus::FAILURE);
            }
        },
    };
    state.last_status = code;
    Err(VmError::Control(ControlFlow::Return(code)))
}

/// `break [n]`
pub(crate) fn builtin_break<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let levels = match args.first() {
        None => 1u32,
        Some(arg) => match parse_int_arg(arg.as_bytes()) {
            Some(n) if n >= 1 => u32::try_from(n).unwrap_or(u32::MAX),
            _ => {
                write_stderr(world, "break", "invalid loop count");
                return Ok(ExitStatus::FAILURE);
            }
        },
    };
    state.last_status = ExitStatus::SUCCESS;
    Err(VmError::Control(ControlFlow::Break(levels)))
}

/// `continue [n]`
pub(crate) fn builtin_continue<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let levels = match args.first() {
        None => 1u32,
        Some(arg) => match parse_int_arg(arg.as_bytes()) {
            Some(n) if n >= 1 => u32::try_from(n).unwrap_or(u32::MAX),
            _ => {
                write_stderr(world, "continue", "invalid loop count");
                return Ok(ExitStatus::FAILURE);
            }
        },
    };
    state.last_status = ExitStatus::SUCCESS;
    Err(VmError::Control(ControlFlow::Continue(levels)))
}

/// `eval [arg ...]`
pub(crate) fn builtin_eval<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if args.is_empty() {
        return Ok(ExitStatus::SUCCESS);
    }
    let total: usize = args.iter().map(SmallBytes::len).sum::<usize>() + args.len();
    let mut joined = Vec::with_capacity(total);
    for (idx, a) in args.iter().enumerate() {
        if idx > 0 {
            joined.push(b' ');
        }
        joined.extend_from_slice(a.as_bytes());
    }
    if joined.iter().all(u8::is_ascii_whitespace) {
        return Ok(ExitStatus::SUCCESS);
    }
    let dialect = state.policy.dialect;
    host.eval_bytes(state, world, dialect, &joined)
}

/// `. file [args...]` (searches `$PATH` first unless path contains `/`, then current dir).
pub(crate) fn builtin_dot<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_source(".", args, false, state, world, host)
}

/// `source file [args...]` (searches current dir first, then `$PATH`).
pub(crate) fn builtin_source<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_source("source", args, true, state, world, host)
}

fn run_source<W: OsWorld>(
    cmd_name: &str,
    args: &[SmallBytes],
    cwd_first: bool,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let Some(file) = args.first() else {
        write_stderr(world, cmd_name, "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    };
    let Some(resolved) = resolve_source_path(state, world, file.as_bytes(), cwd_first) else {
        write_stderr(
            world,
            cmd_name,
            &format!(
                "no such file or directory: {}",
                String::from_utf8_lossy(file.as_bytes())
            ),
        );
        return Ok(ExitStatus::FAILURE);
    };
    let script_args = &args[1..];
    let saved_pos = if !script_args.is_empty() {
        let prev = state.scopes.positional_params().to_vec();
        state.scopes.set_positional_params(script_args.to_vec());
        Some(prev)
    } else {
        None
    };

    let res = host.source_file(state, world, &resolved, None, script_args);
    if let Some(prev) = saved_pos {
        state.scopes.set_positional_params(prev);
    }
    match res {
        Err(VmError::Control(ControlFlow::Return(st))) => {
            state.last_status = st;
            Ok(st)
        }
        other => other,
    }
}

fn resolve_source_path<W: OsWorld>(
    state: &ShellState,
    world: &W,
    file: &[u8],
    cwd_first: bool,
) -> Option<SmallBytes> {
    if file.is_empty() || file.contains(&0) {
        return None;
    }
    if file.contains(&b'/') {
        let nfb = NulFreeBytes::new(file).ok()?;
        return world.stat(&nfb).ok().map(|_| SmallBytes::from_slice(file));
    }
    if cwd_first
        && let Ok(nfb) = NulFreeBytes::new(file)
        && world.stat(&nfb).is_ok_and(|m| m.is_file)
    {
        return Some(SmallBytes::from_slice(file));
    }
    if let Some(path_val) = get_var_scalar(state, b"PATH") {
        for dir in path_val.as_bytes().split(|&b| b == b':') {
            let mut cand = Vec::with_capacity(dir.len() + 1 + file.len());
            if dir.is_empty() {
                cand.push(b'.');
            } else {
                cand.extend_from_slice(dir);
            }
            if !cand.ends_with(b"/") {
                cand.push(b'/');
            }
            cand.extend_from_slice(file);
            if let Ok(nfb) = NulFreeBytes::new(cand.as_slice())
                && world.stat(&nfb).is_ok_and(|m| m.is_file)
            {
                return Some(SmallBytes::from(cand));
            }
        }
    }
    if !cwd_first
        && let Ok(nfb) = NulFreeBytes::new(file)
        && world.stat(&nfb).is_ok_and(|m| m.is_file)
    {
        return Some(SmallBytes::from_slice(file));
    }
    None
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum AliasKind {
    Normal,
    Global,
    Suffix,
}

/// `alias [-gsrLm] [name[=value] ...]`
pub(crate) fn builtin_alias<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut kind = AliasKind::Normal;
    let mut reusable = false;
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
                b'g' => kind = AliasKind::Global,
                b's' => kind = AliasKind::Suffix,
                b'r' => kind = AliasKind::Normal,
                b'L' => reusable = true,
                b'm' => {}
                _ => {
                    write_stderr(
                        world,
                        "alias",
                        &format!("bad option: {}", String::from_utf8_lossy(b)),
                    );
                    return Ok(ExitStatus::FAILURE);
                }
            }
        }
        idx += 1;
    }

    let rest = &args[idx..];
    if rest.is_empty() {
        return print_aliases(state, world, kind, reusable);
    }

    let mut status = ExitStatus::SUCCESS;
    for arg in rest {
        let b = arg.as_bytes();
        if let Some(eq) = b.iter().position(|&c| c == b'=') {
            let name = &b[..eq];
            let val = SmallBytes::from_slice(&b[eq + 1..]);
            let sym = state.intern(name);
            let tbl = state.aliases_mut();
            match kind {
                AliasKind::Normal => {
                    tbl.set_normal(sym, val);
                }
                AliasKind::Global => {
                    tbl.set_global(sym, val);
                }
                AliasKind::Suffix => {
                    tbl.set_suffix(sym, val);
                }
            }
        } else {
            let found = state.interner.lookup(b).and_then(|sym| match kind {
                AliasKind::Normal => state.aliases.get_normal(sym),
                AliasKind::Global => state.aliases.get_global(sym),
                AliasKind::Suffix => state.aliases.get_suffix(sym),
            });
            if let Some(val) = found {
                let mut line = Vec::new();
                format_alias_line(b, val.as_bytes(), kind, reusable, &mut line);
                write_all_fd(world, Fd::STDOUT, &line)?;
            } else {
                status = ExitStatus::FAILURE;
            }
        }
    }
    Ok(status)
}

fn print_aliases<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    kind: AliasKind,
    reusable: bool,
) -> Result<ExitStatus, VmError> {
    let map = match kind {
        AliasKind::Normal => &state.aliases.normal,
        AliasKind::Global => &state.aliases.global,
        AliasKind::Suffix => &state.aliases.suffix,
    };
    let mut items: Vec<(&[u8], &[u8])> = map
        .iter()
        .filter_map(|(&sym, val)| {
            let name = state.interner.try_resolve(sym)?;
            Some((name, val.as_bytes()))
        })
        .collect();
    items.sort_unstable_by_key(|(k, _)| *k);

    let mut out = Vec::new();
    for (k, v) in items {
        format_alias_line(k, v, kind, reusable, &mut out);
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(ExitStatus::SUCCESS)
}

fn format_alias_line(name: &[u8], val: &[u8], kind: AliasKind, reusable: bool, out: &mut Vec<u8>) {
    if reusable {
        out.extend_from_slice(b"alias ");
        match kind {
            AliasKind::Global => out.extend_from_slice(b"-g "),
            AliasKind::Suffix => out.extend_from_slice(b"-s "),
            AliasKind::Normal => {}
        }
    }
    out.extend_from_slice(name);
    out.push(b'=');
    out.extend_from_slice(&single_quote_bytes(val));
    out.push(b'\n');
}

/// `unalias [-agsm] [name ...]`
pub(crate) fn builtin_unalias<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut all = false;
    let mut pattern_mode = false;
    let mut kind = AliasKind::Normal;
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
                b'a' => all = true,
                b'm' => pattern_mode = true,
                b'g' => kind = AliasKind::Global,
                b's' => kind = AliasKind::Suffix,
                _ => {
                    write_stderr(
                        world,
                        "unalias",
                        &format!("bad option: {}", String::from_utf8_lossy(b)),
                    );
                    return Ok(ExitStatus::FAILURE);
                }
            }
        }
        idx += 1;
    }

    if all {
        state.aliases_mut().clear();
        return Ok(ExitStatus::SUCCESS);
    }

    let opts = PatternOpts {
        extended_glob: state.syntax.extended_glob,
        ksh_glob: state.syntax.ksh_glob,
        nocase: state.policy.glob_nocase,
    };

    let mut status = ExitStatus::SUCCESS;
    for arg in &args[idx..] {
        let raw = arg.as_bytes();
        if pattern_mode {
            let pat = compile_pattern_bytes(raw, opts);
            let syms: Vec<Symbol> = match kind {
                AliasKind::Normal => &state.aliases.normal,
                AliasKind::Global => &state.aliases.global,
                AliasKind::Suffix => &state.aliases.suffix,
            }
            .keys()
            .copied()
            .filter(|&sym| {
                state
                    .interner
                    .try_resolve(sym)
                    .is_some_and(|n| pat.is_match(n))
            })
            .collect();
            let tbl = state.aliases_mut();
            for sym in syms {
                match kind {
                    AliasKind::Normal => {
                        tbl.remove_normal(sym);
                    }
                    AliasKind::Global => {
                        tbl.remove_global(sym);
                    }
                    AliasKind::Suffix => {
                        tbl.remove_suffix(sym);
                    }
                }
            }
        } else if let Some(sym) = state.interner.lookup(raw) {
            let tbl = state.aliases_mut();
            let removed = tbl.remove_normal(sym).is_some()
                || tbl.remove_global(sym).is_some()
                || tbl.remove_suffix(sym).is_some();
            if !removed {
                write_stderr(
                    world,
                    "unalias",
                    &format!(
                        "no such hash table element: {}",
                        String::from_utf8_lossy(raw)
                    ),
                );
                status = ExitStatus::FAILURE;
            }
        } else {
            write_stderr(
                world,
                "unalias",
                &format!(
                    "no such hash table element: {}",
                    String::from_utf8_lossy(raw)
                ),
            );
            status = ExitStatus::FAILURE;
        }
    }
    Ok(status)
}

/// `trap [action] [signal ...]`
pub(crate) fn builtin_trap<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if args.is_empty() || (args.len() == 1 && args[0].as_bytes() == b"-p") {
        let mut entries: Vec<(TrapTrigger, &TrapAction)> =
            state.traps.iter().map(|(&t, a)| (t, a)).collect();
        entries.sort_unstable_by_key(|(t, _)| *t);
        let mut out = Vec::new();
        for (trigger, action) in entries {
            out.extend_from_slice(b"trap -- ");
            match action {
                TrapAction::Default => out.push(b'-'),
                TrapAction::Ignore => out.extend_from_slice(b"''"),
                TrapAction::Run { source, .. } => {
                    out.extend_from_slice(&single_quote_bytes(source.as_bytes()));
                }
            }
            out.push(b' ');
            out.extend_from_slice(format_trigger(trigger).as_bytes());
            out.push(b'\n');
        }
        write_all_fd(world, Fd::STDOUT, &out)?;
        return Ok(ExitStatus::SUCCESS);
    }

    let (action_opt, sig_args): (Option<&[u8]>, &[SmallBytes]) = if args.len() == 1 {
        (None, args)
    } else if args[0].as_bytes() == b"-" {
        (None, &args[1..])
    } else {
        (Some(args[0].as_bytes()), &args[1..])
    };

    for sig_arg in sig_args {
        let spec = String::from_utf8_lossy(sig_arg.as_bytes());
        let Some(trigger) = parse_trigger(&spec) else {
            write_stderr(world, "trap", &format!("undefined signal: {spec}"));
            return Ok(ExitStatus::FAILURE);
        };
        match action_opt {
            None => {
                state.traps.remove(trigger);
                if let TrapTrigger::Signal(sig) = trigger {
                    let _ = world.set_signal_disposition(sig, SigDisp::Default);
                }
            }
            Some(b"") => {
                state.traps.set(trigger, TrapAction::Ignore);
                if let TrapTrigger::Signal(sig) = trigger {
                    let _ = world.set_signal_disposition(sig, SigDisp::Ignore);
                }
            }
            Some(code) => {
                state.traps.set(
                    trigger,
                    TrapAction::Run {
                        source: SmallBytes::from_slice(code),
                        dialect: state.policy.dialect,
                    },
                );
                if let TrapTrigger::Signal(sig) = trigger {
                    let _ = world.set_signal_disposition(sig, SigDisp::Catch);
                }
            }
        }
    }
    Ok(ExitStatus::SUCCESS)
}

fn parse_trigger(spec: &str) -> Option<TrapTrigger> {
    let upper = spec.to_ascii_uppercase();
    let stripped = upper.strip_prefix("SIG").unwrap_or(&upper);
    match stripped {
        "EXIT" | "0" => Some(TrapTrigger::Exit),
        "ZERR" => Some(TrapTrigger::Zerr),
        "ERR" => Some(TrapTrigger::Err),
        "DEBUG" => Some(TrapTrigger::Debug),
        "RETURN" => Some(TrapTrigger::Return),
        _ => parse_signal(spec).map(TrapTrigger::Signal),
    }
}

fn format_trigger(trigger: TrapTrigger) -> String {
    match trigger {
        TrapTrigger::Exit => "EXIT".to_owned(),
        TrapTrigger::Err => "ERR".to_owned(),
        TrapTrigger::Zerr => "ZERR".to_owned(),
        TrapTrigger::Debug => "DEBUG".to_owned(),
        TrapTrigger::Return => "RETURN".to_owned(),
        TrapTrigger::Signal(sig) => signal_name(sig)
            .map(str::to_owned)
            .unwrap_or_else(|| sig.0.to_string()),
    }
}

/// `test expr...`
pub(crate) fn builtin_test<W: OsWorld>(
    args: &[SmallBytes],
    _state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_test(args, world, false)
}

/// `[ expr... ]`
pub(crate) fn builtin_bracket<W: OsWorld>(
    args: &[SmallBytes],
    _state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_test(args, world, true)
}

/// `let expr [expr ...]`
pub(crate) fn builtin_let<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if args.is_empty() {
        return Ok(ExitStatus::FAILURE);
    }
    let dialect = state.policy.dialect;
    let mut last = ExitStatus::FAILURE;
    for expr in args {
        let mut snippet = Vec::with_capacity(expr.len() + 6);
        snippet.extend_from_slice(b"(( ");
        snippet.extend_from_slice(expr.as_bytes());
        snippet.extend_from_slice(b" ))");
        last = host.eval_bytes(state, world, dialect, &snippet)?;
    }
    Ok(last)
}
