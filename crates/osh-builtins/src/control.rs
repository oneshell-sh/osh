//! Control-flow, evaluation, alias, trap, test, and `let` builtins.

mod alias;

pub(crate) use alias::{builtin_alias, builtin_unalias};

use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_state::{CallSite, Message, ShellState, TrapTrigger};
use osh_sys::{OsWorld, SysError};
use osh_vm::{ControlFlow, EvalHost, VmError};

use crate::test_expr::run_test;
use crate::util::{
    CountArg, count_arg, get_var_scalar, write_all_fd, write_builtin_stderr, write_shell_stderr,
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
    let code = match count_arg("exit", args, state, world, host)? {
        CountArg::Absent => match state.trap_run.innermost() {
            Some(trap) if trap.trigger == TrapTrigger::Exit => trap.status,
            _ => state.last_status,
        },
        CountArg::Number(n) => ExitStatus((n & 0xff) as i32),
        CountArg::Invalid => ExitStatus::MISUSE,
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
    let code = match count_arg("return", args, state, world, host)? {
        CountArg::Absent => match state.trap_run.innermost() {
            // A `return` of the trap itself, not of a function that it calls.
            Some(trap)
                if trap.trigger != TrapTrigger::Debug
                    && trap.call_depth == state.call_trace.len() =>
            {
                trap.status
            }
            _ => state.last_status,
        },
        CountArg::Number(n) if state.policy.dialect == DialectId::Zsh => {
            // The result of a function that `functions -M` made callable in arithmetic.
            state.last_arith_val = (n, false, 0.0);
            ExitStatus(n as i32)
        }
        CountArg::Number(n) => ExitStatus((n & 0xff) as i32),
        CountArg::Invalid => ExitStatus::MISUSE,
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
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let levels = match count_arg(cmd, args, state, world, host)? {
        CountArg::Absent => 1u32,
        CountArg::Number(n) if n >= 1 => u32::try_from(n).unwrap_or(u32::MAX),
        CountArg::Number(n) if state.policy.dialect == DialectId::Zsh => {
            let msg = format!("argument is not positive: {n}");
            write_builtin_stderr(state, world, cmd, &msg);
            state.last_status = ExitStatus::FAILURE;
            return Err(VmError::Exit(ExitStatus::FAILURE));
        }
        CountArg::Number(n) => {
            let msg = format!("{n}: loop count out of range");
            write_builtin_stderr(state, world, cmd, &msg);
            state.last_status = ExitStatus::FAILURE;
            return Err(VmError::Control(ControlFlow::Break(u32::MAX)));
        }
        CountArg::Invalid if state.interactive => {
            return Err(VmError::Aborted(ExitStatus::MISUSE));
        }
        CountArg::Invalid => return Err(VmError::Exit(ExitStatus::MISUSE)),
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
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_loop_flow("break", args, true, state, world, host)
}

/// `continue [n]`
pub(crate) fn builtin_continue<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_loop_flow("continue", args, false, state, world, host)
}

/// `eval [arg ...]`
pub(crate) fn builtin_eval<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let is_zsh = state.policy.dialect == DialectId::Zsh;
    let args = match args.first().map(SmallBytes::as_bytes) {
        Some(b"--") => &args[1..],
        Some(b"-") if is_zsh => &args[1..],
        _ => args,
    };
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
    let eval_lineno = is_zsh && state.hot_opt(osh_state::HotOptions::EVAL_LINENO);
    let line_base = if is_zsh {
        0
    } else {
        prev_lineno.saturating_sub(1)
    };
    let prev_line_base = std::mem::replace(&mut state.text_line_base, line_base);
    if eval_lineno {
        let caller = eval_caller_label(state);
        state.call_trace.push(CallSite {
            caller,
            line: prev_lineno,
            callee: None,
            file: None,
        });
        state.current_lineno = 1;
    }
    state.eval_context.push(SmallBytes::from("eval"));
    let res = host.eval_bytes(state, world, dialect, &joined);
    let outcome = match res {
        Ok(status) => Ok(status),
        Err(VmError::Aborted(status)) => Ok(status),
        Err(err @ (VmError::Exit(_) | VmError::Control(_))) => Err(err),
        Err(VmError::Runtime(msg) | VmError::Arith(msg)) => {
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
    let is_zsh = state.policy.dialect == DialectId::Zsh;
    let exprs = match args {
        [first, rest @ ..] if !is_zsh && first.as_bytes() == b"--" => rest,
        _ => args,
    };
    if exprs.is_empty() {
        let msg = if is_zsh {
            "not enough arguments"
        } else {
            "expression expected"
        };
        write_builtin_stderr(state, world, "let", msg);
        return Ok(ExitStatus::FAILURE);
    }
    let mut last = ExitStatus::FAILURE;
    for expr in exprs {
        match host.eval_arith(state, world, expr.as_bytes()) {
            Ok(val) => last = ExitStatus(i32::from(!val.is_truthy())),
            Err(err) => {
                osh_vm::report_arith_error(state, world, "let", err)?;
                return Ok(ExitStatus::FAILURE);
            }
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
