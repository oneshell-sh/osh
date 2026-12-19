//! Control-flow, evaluation, alias, trap, test, and `let` builtins.

mod alias;

pub(crate) use alias::{builtin_alias, builtin_unalias};

use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_state::{Message, ShellState, TrapAction, TrapTrigger};
use osh_sys::{OsWorld, SigDisp, SysError};
use osh_vm::{ControlFlow, EvalHost, VmError};

use crate::test_expr::run_test;
use crate::util::{
    eval_arith_int_arg, get_var_scalar, parse_int_arg, parse_signal, signal_name,
    single_quote_bytes, write_all_fd, write_builtin_stderr, write_shell_stderr,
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
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let code = match args.first() {
        None => state.last_status,
        Some(arg) => {
            let parsed = if state.policy.dialect == DialectId::Zsh {
                eval_arith_int_arg(arg.as_bytes(), state, world, host)?
            } else {
                parse_int_arg(arg.as_bytes())
            };
            match parsed {
                Some(n) => ExitStatus((n & 0xff) as i32),
                None => {
                    write_builtin_stderr(state, world, "exit", "numeric argument required");
                    ExitStatus::MISUSE
                }
            }
        }
    };
    if state.interactive
        && state.subshell_depth == 0
        && !osh_vm::check_interactive_exit_jobs(state, world, true)
    {
        return Ok(ExitStatus::FAILURE);
    }
    state.last_status = code;
    Err(VmError::Exit(code))
}

/// `return [n]`
pub(crate) fn builtin_return<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let in_func_or_source =
        state.in_function() || state.eval_context.iter().any(|c| c.as_bytes() == b"file");
    if state.policy.dialect == osh_core::DialectId::Bash && !in_func_or_source {
        write_builtin_stderr(
            state,
            world,
            "return",
            "can only `return' from a function or sourced script",
        );
        state.last_status = ExitStatus(2);
        return Ok(ExitStatus(2));
    }
    let code = match args.first() {
        None => state.last_status,
        Some(arg) => match eval_arith_int_arg(arg.as_bytes(), state, world, host)? {
            Some(n) => ExitStatus(n as i32),
            None => {
                write_builtin_stderr(state, world, "return", "numeric argument required");
                return Ok(ExitStatus::FAILURE);
            }
        },
    };
    state.last_status = code;
    Err(VmError::Control(ControlFlow::Return(code)))
}

fn run_loop_flow<W: OsWorld>(
    cmd: &str,
    args: &[SmallBytes],
    is_break: bool,
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let levels = match args.first() {
        None => 1u32,
        Some(arg) => match parse_int_arg(arg.as_bytes()) {
            Some(n) if n >= 1 => u32::try_from(n).unwrap_or(u32::MAX),
            _ => {
                write_builtin_stderr(
                    state,
                    world,
                    cmd,
                    &format!(
                        "argument is not positive: {}",
                        String::from_utf8_lossy(arg.as_bytes())
                    ),
                );
                state.last_status = ExitStatus::FAILURE;
                return Err(VmError::Exit(ExitStatus::FAILURE));
            }
        },
    };
    state.last_status = ExitStatus::SUCCESS;
    Err(VmError::Control(if is_break {
        ControlFlow::Break(levels)
    } else {
        ControlFlow::Continue(levels)
    }))
}

/// `break [n]`
pub(crate) fn builtin_break<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_loop_flow("break", args, true, state, world)
}

/// `continue [n]`
pub(crate) fn builtin_continue<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_loop_flow("continue", args, false, state, world)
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
    let prev_script_name = state.script_name.replace(SmallBytes::from("(eval)"));
    let prev_lineno = state.current_lineno;
    let is_zsh = state.policy.dialect == DialectId::Zsh;
    let eval_lineno = is_zsh && state.hot_opt(osh_state::HotOptions::EVAL_LINENO);
    let line_base = if is_zsh {
        0
    } else {
        prev_lineno.saturating_sub(1)
    };
    let prev_line_base = std::mem::replace(&mut state.text_line_base, line_base);
    if eval_lineno {
        let caller = eval_caller_label(state);
        state.call_trace.push((caller, prev_lineno));
        state.current_lineno = 1;
    }
    state.eval_context.push(SmallBytes::from("eval"));
    let res = host.eval_bytes(state, world, dialect, &joined);
    let outcome = match res {
        Ok(status) => Ok(status),
        Err(VmError::Aborted(status)) => Ok(status),
        Err(err @ (VmError::Exit(_) | VmError::Control(_))) => Err(err),
        Err(VmError::Runtime(msg)) => {
            write_shell_stderr(state, world, &msg);
            Ok(ExitStatus::FAILURE)
        }
        Err(VmError::State(se)) => {
            let msg = state.describe_error(&se);
            write_shell_stderr(state, world, &msg);
            Ok(ExitStatus::FAILURE)
        }
        Err(VmError::SyntaxError(msg)) => {
            if msg.starts_with("(eval):") {
                let mut line = Vec::with_capacity(msg.len() + 1);
                line.extend_from_slice(msg.as_bytes());
                line.push(b'\n');
                let _ = write_all_fd(world, Fd::STDERR, &line);
            } else {
                write_shell_stderr(state, world, &msg);
            }
            Ok(ExitStatus::FAILURE)
        }
        Err(err) => Err(err),
    };
    state.eval_context.pop();
    state.text_line_base = prev_line_base;
    if eval_lineno {
        state.call_trace.pop();
    }
    state.current_lineno = prev_lineno;
    state.script_name = prev_script_name;
    outcome
}

fn eval_caller_label(state: &ShellState) -> SmallBytes {
    if let Some(last_ctx) = state.eval_context.last().map(SmallBytes::as_bytes) {
        if last_ctx == b"eval" && state.hot_opt(osh_state::HotOptions::EVAL_LINENO) {
            return SmallBytes::from("(eval)");
        }
        if last_ctx == b"file"
            && let Some(ref sf) = state.current_source_file
        {
            return sf.clone();
        }
    }
    if let Some(fn_sym) = state.scopes.frames.iter().rev().find_map(|f| match f.kind {
        osh_state::ScopeKind::Function { name, .. } => {
            ((name.0 as usize) < state.interner.len()).then_some(name)
        }
        _ => None,
    }) {
        return state.interner.resolve_small(fn_sym).clone();
    }
    state
        .current_source_file
        .clone()
        .or_else(|| (!state.arg0.is_empty()).then(|| state.arg0.clone()))
        .unwrap_or_else(|| SmallBytes::from("osh"))
}

/// `. file [args...]` (searches `$PATH` first unless path contains `/`, then current dir).
pub(crate) fn builtin_dot<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_source(".", args, false, true, state, world, host)
}

/// `source file [args...]` (searches current dir first, then `$PATH`).
pub(crate) fn builtin_source<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_source("source", args, true, true, state, world, host)
}

/// Runs `.` or `source` under `command` prefix, suppressing POSIX special-builtin shell abort.
pub(crate) fn run_source_nonfatal<W: OsWorld>(
    is_source: bool,
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let cmd_name = if is_source { "source" } else { "." };
    run_source(cmd_name, args, is_source, false, state, world, host)
}

fn run_source<W: OsWorld>(
    cmd_name: &str,
    args: &[SmallBytes],
    cwd_first: bool,
    fatal_on_missing: bool,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let posix_fatal = fatal_on_missing
        && !state.interactive
        && (state.policy.dialect == DialectId::Posix
            || state.hot_opt(osh_state::HotOptions::POSIX_BUILTINS));
    let mut arg_idx = 0usize;
    let mut explicit_dialect = None;
    if let Some(first) = args.first() {
        if let Some(rest) = first.as_bytes().strip_prefix(b"--dialect=") {
            explicit_dialect = match rest {
                b"zsh" => Some(DialectId::Zsh),
                b"bash" => Some(DialectId::Bash),
                b"posix" | b"sh" => Some(DialectId::Posix),
                _ => {
                    write_builtin_stderr(
                        state,
                        world,
                        cmd_name,
                        &format!("unknown dialect: {}", String::from_utf8_lossy(rest)),
                    );
                    return Ok(ExitStatus::FAILURE);
                }
            };
            arg_idx = 1;
        } else if first.as_bytes() == b"--" {
            arg_idx = 1;
        }
    }
    let Some(file) = args.get(arg_idx) else {
        write_builtin_stderr(state, world, cmd_name, "not enough arguments");
        if posix_fatal {
            state.last_status = ExitStatus::FAILURE;
            return Err(VmError::Exit(ExitStatus::FAILURE));
        }
        return Ok(ExitStatus::FAILURE);
    };
    let Some(resolved) = resolve_source_path(state, world, file.as_bytes(), cwd_first) else {
        let is_zsh = state.policy.dialect == DialectId::Zsh;
        let text = state.message(Message::System {
            subject: &String::from_utf8_lossy(file.as_bytes()),
            reason: &SysError::NOT_FOUND.reason(),
        });
        if is_zsh {
            write_builtin_stderr(state, world, cmd_name, &text);
        } else {
            write_shell_stderr(state, world, &text);
        }
        if posix_fatal {
            state.last_status = ExitStatus::FAILURE;
            return Err(VmError::Exit(ExitStatus::FAILURE));
        }
        return Ok(if is_zsh {
            ExitStatus::NOT_FOUND
        } else {
            ExitStatus::FAILURE
        });
    };
    let is_empty_source = NulFreeBytes::new(resolved.as_bytes())
        .ok()
        .and_then(|p| world.stat(&p).ok())
        .is_some_and(|m| m.size == 0);
    let script_args = &args[arg_idx + 1..];
    let saved_pos = if !script_args.is_empty() {
        let prev = state.scopes.positional_params().to_vec();
        state.scopes.set_positional_params(script_args.to_vec());
        Some(prev)
    } else {
        None
    };

    if is_empty_source {
        state.last_status = ExitStatus::SUCCESS;
    }
    let res = host.source_file(state, world, &resolved, explicit_dialect, script_args);
    if let Some(prev) = saved_pos {
        state.scopes.set_positional_params(prev);
    }
    match res {
        Err(VmError::Control(ControlFlow::Return(st))) => {
            state.last_status = st;
            Ok(st)
        }
        Err(VmError::SyntaxError(msg)) => {
            let mut line = Vec::with_capacity(msg.len() + 1);
            line.extend_from_slice(msg.as_bytes());
            line.push(b'\n');
            let _ = write_all_fd(world, Fd::STDERR, &line);
            let st = ExitStatus(126);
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
    let is_file = |p: &[u8]| {
        NulFreeBytes::new(p)
            .ok()
            .is_some_and(|n| world.stat(&n).is_ok_and(|m| m.is_file))
    };
    if cwd_first && is_file(file) {
        return Some(SmallBytes::from_slice(file));
    }
    if let Some(path_val) = get_var_scalar(state, b"PATH") {
        for dir in path_val.as_bytes().split(|&b| b == b':') {
            let mut cand = Vec::with_capacity(dir.len() + 1 + file.len());
            cand.extend_from_slice(if dir.is_empty() { b"." } else { dir });
            if !cand.ends_with(b"/") {
                cand.push(b'/');
            }
            cand.extend_from_slice(file);
            if is_file(&cand) {
                return Some(SmallBytes::from(cand));
            }
        }
    }
    (!cwd_first && is_file(file)).then(|| SmallBytes::from_slice(file))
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
                    out.extend_from_slice(&format_trap_code(source.as_bytes()));
                }
            }
            out.push(b' ');
            out.extend_from_slice(format_trigger(trigger).as_bytes());
            out.push(b'\n');
        }
        if let Some(ref func_exit) = state.func_exit_trap {
            match func_exit {
                osh_state::FuncExitTrap::Cmd { source, .. } => {
                    out.extend_from_slice(b"trap -- ");
                    out.extend_from_slice(&format_trap_code(source.as_bytes()));
                    out.extend_from_slice(b" EXIT\n");
                }
                osh_state::FuncExitTrap::Fn(entry) => {
                    format_trap_fn_body(b"TRAPEXIT", entry, &mut out);
                }
            }
        }
        for &sym in &state.active_trap_fns {
            if let Some(entry) = state.functions.get(sym)
                && let Some(name) = state.interner.try_resolve(sym)
            {
                format_trap_fn_body(name, entry, &mut out);
            }
        }
        write_all_fd(world, Fd::STDOUT, &out)?;
        return Ok(ExitStatus::SUCCESS);
    }

    if args.len() == 1 && args[0].as_bytes() == b"-" {
        let triggers: Vec<TrapTrigger> = state.traps.iter().map(|(&t, _)| t).collect();
        for trigger in triggers {
            if let TrapTrigger::Signal(sig) = trigger {
                let _ = world.set_signal_disposition(sig, SigDisp::Default);
            }
        }
        state.traps.clear();
        state.func_exit_trap = None;
        let trap_syms = std::mem::take(&mut state.active_trap_fns);
        for sym in trap_syms {
            state.functions_mut().remove(sym);
        }
        return Ok(ExitStatus::SUCCESS);
    }

    let (action_opt, sig_args): (Option<&[u8]>, &[SmallBytes]) = if args.len() == 1 {
        (None, args)
    } else if args[0].as_bytes() == b"-" {
        (None, &args[1..])
    } else {
        (Some(args[0].as_bytes()), &args[1..])
    };

    let posix_traps = state.hot_opt(osh_state::HotOptions::POSIX_TRAPS);
    let in_fn = state.in_function();

    for sig_arg in sig_args {
        let spec = String::from_utf8_lossy(sig_arg.as_bytes());
        let Some(trigger) = parse_trigger(&spec) else {
            write_builtin_stderr(state, world, "trap", &format!("undefined signal: {spec}"));
            return Ok(ExitStatus::FAILURE);
        };
        if trigger == TrapTrigger::Exit && in_fn && !posix_traps {
            state.func_exit_trap = action_opt.map(|code| osh_state::FuncExitTrap::Cmd {
                source: SmallBytes::from_slice(code),
                dialect: state.policy.dialect,
            });
            continue;
        }
        let trap_fn_name = format!("TRAP{}", format_trigger(trigger));
        if let Some(sym) = state.interner.lookup(trap_fn_name.as_bytes()) {
            state.functions_mut().remove(sym);
            state.unrecord_trap_fn(sym);
        }
        let disp = match action_opt {
            None => {
                state.traps.remove(trigger);
                SigDisp::Default
            }
            Some(b"") => {
                state.traps.set(trigger, TrapAction::Ignore);
                SigDisp::Ignore
            }
            Some(code) => {
                state.traps.set(
                    trigger,
                    TrapAction::Run {
                        source: SmallBytes::from_slice(code),
                        dialect: state.policy.dialect,
                    },
                );
                SigDisp::Catch
            }
        };
        if let TrapTrigger::Signal(sig) = trigger {
            if sig == osh_core::Signal(17) && matches!(disp, SigDisp::Catch) {
                let _ = osh_vm::reap_completed_bg_jobs(state, world);
            }
            let _ = world.set_signal_disposition(sig, disp);
        }
    }
    Ok(ExitStatus::SUCCESS)
}

fn format_trap_code(code: &[u8]) -> Vec<u8> {
    let simple = !code.is_empty()
        && code
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/'));
    if simple {
        code.to_vec()
    } else {
        single_quote_bytes(code)
    }
}

fn format_trap_fn_body(name: &[u8], entry: &osh_state::FunctionEntry, out: &mut Vec<u8>) {
    out.extend_from_slice(name);
    out.extend_from_slice(b" () {\n");
    if let Some(ref src) = entry.source_text {
        let trimmed = src.trim();
        let inner = trimmed
            .strip_prefix('{')
            .and_then(|s| s.strip_suffix('}'))
            .unwrap_or(trimmed);
        for line in inner.lines() {
            let l = line.trim();
            if l.is_empty() {
                continue;
            }
            let l = l.strip_suffix(';').map(str::trim_end).unwrap_or(l);
            out.push(b'\t');
            out.extend_from_slice(l.as_bytes());
            out.push(b'\n');
        }
    }
    out.extend_from_slice(b"}\n");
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
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_test(args, state, world, host, false)
}

/// `[ expr... ]`
pub(crate) fn builtin_bracket<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_test(args, state, world, host, true)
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
    let saved_lineno = state.current_lineno;
    let pad_lines = if saved_lineno > 1 && saved_lineno <= 4096 {
        (saved_lineno - 1) as usize
    } else {
        0
    };
    let mut last = ExitStatus::FAILURE;
    for expr in args {
        let mut snippet = Vec::with_capacity(pad_lines + expr.len() + 6);
        snippet.resize(pad_lines, b'\n');
        snippet.extend_from_slice(b"(( ");
        snippet.extend_from_slice(expr.as_bytes());
        snippet.extend_from_slice(b" ))");
        let res = host.eval_bytes(state, world, dialect, &snippet);
        state.current_lineno = saved_lineno;
        last = res?;
        if !last.is_success() {
            last = ExitStatus::FAILURE;
        }
    }
    Ok(last)
}

#[cfg(test)]
mod tests {
    use osh_core::{DialectId, ExitStatus, SmallBytes};
    use osh_state::ShellState;
    use osh_sys::MockWorld;
    use osh_vm::{NoopEvalHost, VmError};

    use super::{builtin_dot, run_source_nonfatal};

    #[test]
    fn dot_aborts_shell_under_posix_builtins_but_command_dot_does_not() {
        let mut state = ShellState::new(DialectId::Zsh, false);
        state
            .set_zsh_option("posixbuiltins", true)
            .expect("posixbuiltins option should exist");
        let mut world = MockWorld::new();
        let mut host = NoopEvalHost;

        let err = builtin_dot(
            &[SmallBytes::from("./nonexistent/file")],
            &mut state,
            &mut world,
            &mut host,
        );
        assert!(matches!(err, Err(VmError::Exit(ExitStatus::FAILURE))));

        let res = run_source_nonfatal(
            false,
            &[SmallBytes::from("./nonexistent/file")],
            &mut state,
            &mut world,
            &mut host,
        )
        .expect("command . should not abort shell");
        assert_eq!(res, ExitStatus::NOT_FOUND);
    }
}
