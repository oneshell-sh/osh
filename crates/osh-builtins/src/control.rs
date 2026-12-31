//! Control-flow, evaluation, alias, trap, test, and `let` builtins.

mod alias;

pub(crate) use alias::{builtin_alias, builtin_unalias};

use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, OptId, SmallBytes};
use osh_state::{CallSite, Message, ShellState, TrapAction, TrapTrigger};
use osh_sys::{OsWorld, SysError};
use osh_vm::{BuiltinServices, ControlFlow, EvalHost, VmError};

use crate::flags::FlagParser;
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
        CountArg::Absent => match state.core.trap_run.innermost() {
            Some(trap) if trap.trigger == TrapTrigger::Exit => trap.status,
            _ => state.core.last_status,
        },
        CountArg::Number(n) => ExitStatus((n & 0xff) as i32),
        CountArg::Invalid => {
            if state.core.options.dialect == DialectId::Bash
                && !state.core.options.get(osh_core::OptId::PosixBuiltins)
                && !state.core.options.get(osh_core::OptId::BashPosix)
            {
                state.core.last_status = ExitStatus::MISUSE;
                return Ok(ExitStatus::MISUSE);
            }
            ExitStatus::MISUSE
        }
    };
    if state.core.interactive
        && state.core.subshell_depth == 0
        && !osh_state::check_interactive_exit_jobs(state, world, true)
    {
        return Ok(ExitStatus::FAILURE);
    }
    state.core.last_status = code;
    if state.core.options.dialect == DialectId::Bash
        && !state.core.trap_run.is_running(TrapTrigger::Exit)
        && state.should_run_subshell_exit_trap()
        && let Some(TrapAction::Run { source, dialect }) =
            state.core.traps.remove(TrapTrigger::Exit)
    {
        let res =
            BuiltinServices::run_trap_text(state, world, host, TrapTrigger::Exit, dialect, &source);
        let _ = state.core.traps.remove(TrapTrigger::Exit);
        if let Err(VmError::Exit(ex) | VmError::Control(ControlFlow::Exit(ex))) = res {
            state.core.last_status = ex;
            return Err(VmError::Exit(ex));
        }
        state.core.last_status = code;
    }
    Err(VmError::Exit(code))
}

/// Bash `logout [n]`
pub(crate) fn builtin_logout<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if !state.core.options.get(osh_core::OptId::Login) {
        write_builtin_stderr(state, world, "logout", "not login shell: use `exit'");
        return Ok(ExitStatus::FAILURE);
    }
    builtin_exit(args, state, world, host)
}

/// `return [n]`
pub(crate) fn builtin_return<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if state.core.options.dialect == DialectId::Bash && args.len() > 1 {
        let _ = count_arg("return", args, state, world, host)?;
    }
    let core = &state.core;
    let in_func_or_source =
        state.in_function() || core.eval_context.iter().any(|c| c.as_bytes() == b"file");
    if state.core.options.dialect == osh_core::DialectId::Bash && !in_func_or_source {
        write_builtin_stderr(
            state,
            world,
            "return",
            "can only `return' from a function or sourced script",
        );
        state.core.last_status = ExitStatus(2);
        if !state.core.interactive && state.core.options.get(osh_core::OptId::BashPosix) {
            return Err(VmError::Exit(ExitStatus(2)));
        }
        return Ok(ExitStatus(2));
    }
    let code = match count_arg("return", args, state, world, host)? {
        CountArg::Absent => match state.core.trap_run.innermost() {
            // A `return` of the trap itself, not of a function that it calls.
            Some(trap)
                if trap.trigger != TrapTrigger::Debug
                    && trap.call_depth == state.core.call_trace.len() =>
            {
                trap.status
            }
            _ => state.core.last_status,
        },
        CountArg::Number(n)
            if state.core.options.dialect == DialectId::Zsh
                && state.core.options.emulation != osh_state::EmulationMode::Sh =>
        {
            // The result of a function that `functions -M` made callable in arithmetic.
            state.core.last_arith_val = (n, false, 0.0);
            ExitStatus(n as i32)
        }
        CountArg::Number(n) => ExitStatus((n & 0xff) as i32),
        CountArg::Invalid => {
            if !state.core.interactive && state.core.options.posix_mode() {
                state.core.last_status = ExitStatus::MISUSE;
                return Err(VmError::Exit(ExitStatus::MISUSE));
            }
            ExitStatus::MISUSE
        }
    };
    state.core.last_status = code;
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
        CountArg::Number(n) if state.core.options.dialect == DialectId::Zsh => {
            let msg = format!("argument is not positive: {n}");
            write_builtin_stderr(state, world, cmd, &msg);
            state.core.last_status = ExitStatus::FAILURE;
            return Err(VmError::Exit(ExitStatus::FAILURE));
        }
        CountArg::Number(n) => {
            let msg = format!("{n}: loop count out of range");
            write_builtin_stderr(state, world, cmd, &msg);
            state.core.last_status = ExitStatus::FAILURE;
            return Err(VmError::Control(ControlFlow::Break(u32::MAX)));
        }
        CountArg::Invalid if state.core.interactive => {
            return Err(VmError::Aborted(ExitStatus::MISUSE));
        }
        CountArg::Invalid => return Err(VmError::Exit(ExitStatus::MISUSE)),
    };
    state.core.last_status = ExitStatus::SUCCESS;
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
    let is_zsh = state.core.options.dialect == DialectId::Zsh;
    let is_bash = state.core.options.dialect == DialectId::Bash;
    let args = if is_bash {
        let mut fp = FlagParser::new(args).with_single_dash();
        if let Some((_, c)) = fp.next_flag() {
            let st = fp.bad_option(state, world, "eval", c);
            state.core.last_status = st;
            if !state.core.interactive && state.core.options.get(osh_core::OptId::BashPosix) {
                return Err(VmError::Exit(st));
            }
            return Ok(st);
        }
        fp.rest()
    } else {
        match args.first().map(SmallBytes::as_bytes) {
            Some(b"--") => &args[1..],
            Some(b"-") if is_zsh => &args[1..],
            _ => args,
        }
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
    let dialect = state.core.options.dialect;
    let prev_script_name = state.core.script_name.replace(SmallBytes::from("(eval)"));
    let prev_lineno = state.core.current_lineno;
    let eval_lineno = is_zsh && state.core.options.get(osh_core::OptId::EvalLineno);
    let line_base = if is_zsh {
        0
    } else {
        prev_lineno.saturating_sub(1)
    };
    let prev_line_base = std::mem::replace(&mut state.core.text_line_base, line_base);
    if eval_lineno {
        let caller = eval_caller_label(state);
        state.core.call_trace.push(CallSite {
            caller,
            line: prev_lineno,
            callee: None,
            file: None,
        });
        state.core.current_lineno = 1;
    }
    state.core.eval_context.push(SmallBytes::from("eval"));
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
            write_shell_stderr(state, world, &state.describe_error(&se));
            Ok(ExitStatus::FAILURE)
        }
        Err(VmError::SyntaxError(msg)) => {
            let line =
                (!msg.ends_with('\n') && msg.starts_with("(eval):")).then(|| format!("{msg}\n"));
            if let Some(buf) = line {
                let _ = write_all_fd(world, Fd::STDERR, buf.as_bytes());
            } else if msg.ends_with('\n') {
                let _ = write_all_fd(world, Fd::STDERR, msg.as_bytes());
            } else {
                write_shell_stderr(state, world, &msg);
            }
            let o = state.core.options;
            let sh = o.emulation == osh_state::EmulationMode::Sh;
            if !state.core.interactive && (o.posix_mode() || sh) {
                state.core.last_status = ExitStatus::MISUSE;
                Err(VmError::Exit(ExitStatus::MISUSE))
            } else {
                Ok(ExitStatus(if is_bash { 2 } else { 1 }))
            }
        }
        Err(err) => Err(err),
    };
    state.core.eval_context.pop();
    state.core.text_line_base = prev_line_base;
    if eval_lineno {
        state.core.call_trace.pop();
    }
    state.core.current_lineno = prev_lineno;
    state.core.script_name = prev_script_name;
    outcome
}

fn eval_caller_label(state: &ShellState) -> SmallBytes {
    if let Some(last_ctx) = state.core.eval_context.last().map(SmallBytes::as_bytes) {
        if last_ctx == b"eval" && state.core.options.get(osh_core::OptId::EvalLineno) {
            return SmallBytes::from("(eval)");
        }
        if last_ctx == b"file"
            && let Some(ref sf) = state.core.current_source_file
        {
            return sf.clone();
        }
    }
    let core = &state.core;
    if let Some(fn_sym) = core.scopes.frames.iter().rev().find_map(|f| match f.kind {
        osh_state::ScopeKind::Function { name, .. } => {
            ((name.0 as usize) < core.interner.len()).then_some(name)
        }
        _ => None,
    }) {
        return core.interner.resolve_small(fn_sym).clone();
    }
    core.current_source_file
        .clone()
        .or_else(|| (!core.arg0.is_empty()).then(|| core.arg0.clone()))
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
    let is_posix_mode = state.core.options.posix_builtins();
    let posix_fatal = fatal_on_missing && !state.core.interactive && is_posix_mode;
    let mut arg_idx = 0usize;
    let mut explicit_dialect = None;
    let mut explicit_path: Option<SmallBytes> = None;
    let restricted = state.core.options.get(OptId::Restricted);
    while let Some(arg) = args.get(arg_idx) {
        let b = arg.as_bytes();
        if let Some(rest) = b.strip_prefix(b"--dialect=") {
            if restricted {
                write_builtin_stderr(state, world, cmd_name, "--dialect: restricted");
                return Ok(ExitStatus::FAILURE);
            }
            explicit_dialect = match rest {
                b"zsh" => Some(DialectId::Zsh),
                b"bash" => Some(DialectId::Bash),
                b"posix" | b"sh" => Some(DialectId::Posix),
                _ => {
                    let msg = format!("unknown dialect: {}", String::from_utf8_lossy(rest));
                    write_builtin_stderr(state, world, cmd_name, &msg);
                    return Ok(ExitStatus::FAILURE);
                }
            };
            arg_idx += 1;
            continue;
        }
        if state.core.options.dialect == DialectId::Bash && b == b"-p" {
            if restricted {
                write_builtin_stderr(state, world, cmd_name, "-p: restricted");
                return Ok(ExitStatus::FAILURE);
            }
            let Some(p) = args.get(arg_idx + 1) else {
                write_builtin_stderr(state, world, cmd_name, "-p: option requires an argument");
                return Ok(ExitStatus::MISUSE);
            };
            explicit_path = Some(p.clone());
            arg_idx += 2;
            continue;
        }
        if b == b"--" {
            arg_idx += 1;
            break;
        }
        if state.core.options.dialect == DialectId::Bash && b.starts_with(b"-") && b.len() > 1 {
            let flag = b[1];
            let fp = FlagParser::new(&args[arg_idx..arg_idx + 1]);
            let st = fp.bad_option(state, world, cmd_name, flag);
            if posix_fatal {
                state.core.last_status = st;
                return Err(VmError::Exit(st));
            }
            return Ok(st);
        }
        break;
    }
    let Some(file) = args.get(arg_idx) else {
        let st = if state.core.options.dialect == DialectId::Bash {
            write_builtin_stderr(state, world, cmd_name, "filename argument required");
            crate::usage::report_usage(cmd_name, state, world)
        } else {
            write_builtin_stderr(state, world, cmd_name, "not enough arguments");
            ExitStatus::FAILURE
        };
        if posix_fatal {
            state.core.last_status = st;
            return Err(VmError::Exit(st));
        }
        return Ok(st);
    };
    if restricted && file.as_bytes().contains(&b'/') {
        let msg = format!("{}: restricted", String::from_utf8_lossy(file.as_bytes()));
        write_builtin_stderr(state, world, cmd_name, &msg);
        return Ok(ExitStatus::FAILURE);
    }
    let Some(resolved) = resolve_source_path(
        state,
        world,
        file.as_bytes(),
        cwd_first,
        explicit_path.as_ref(),
        is_posix_mode,
    ) else {
        let is_zsh = state.core.options.dialect == DialectId::Zsh;
        if is_zsh {
            let text = state.message(Message::System {
                subject: &String::from_utf8_lossy(file.as_bytes()),
                reason: &SysError::NOT_FOUND.reason(),
            });
            write_builtin_stderr(state, world, cmd_name, &text);
        } else if (is_posix_mode && !file.as_bytes().contains(&b'/')) || explicit_path.is_some() {
            let text = format!(
                "{}: file not found",
                String::from_utf8_lossy(file.as_bytes())
            );
            write_builtin_stderr(state, world, cmd_name, &text);
        } else {
            let text = state.message(Message::System {
                subject: &String::from_utf8_lossy(file.as_bytes()),
                reason: &SysError::NOT_FOUND.reason(),
            });
            write_shell_stderr(state, world, &text);
        }
        if posix_fatal {
            state.core.last_status = ExitStatus::FAILURE;
            return Err(VmError::Exit(ExitStatus::FAILURE));
        }
        return Ok(if is_zsh {
            ExitStatus::NOT_FOUND
        } else {
            ExitStatus::FAILURE
        });
    };
    let is_dir_source = !state.core.options.dialect.caps().zsh_ext
        && NulFreeBytes::new(resolved.as_bytes())
            .ok()
            .and_then(|p| world.stat(&p).ok())
            .is_some_and(|m| m.is_dir);
    if is_dir_source {
        let msg = format!(
            "{}: is a directory",
            String::from_utf8_lossy(resolved.as_bytes())
        );
        write_builtin_stderr(state, world, cmd_name, &msg);
        if posix_fatal {
            state.core.last_status = ExitStatus::FAILURE;
            return Err(VmError::Exit(ExitStatus::FAILURE));
        }
        return Ok(ExitStatus::FAILURE);
    }
    if state.core.options.dialect == DialectId::Bash
        && let Ok(nfb) = NulFreeBytes::new(resolved.as_bytes())
        && world.stat(&nfb).is_ok_and(|m| m.is_file)
        && let Ok(fd) = world.open_fd(&nfb, osh_sys::OpenFlags::READ_ONLY, 0)
    {
        let mut head = [0u8; 256];
        let n = world.read_fd(fd, &mut head).unwrap_or(0);
        let _ = world.close_fd(fd);
        if head[..n].contains(&0) {
            let p = String::from_utf8_lossy(resolved.as_bytes());
            write_builtin_stderr(
                state,
                world,
                cmd_name,
                &format!("{p}: cannot execute binary file"),
            );
            let st = ExitStatus(126);
            state.core.last_status = st;
            return Ok(st);
        }
    }
    let is_empty_source = NulFreeBytes::new(resolved.as_bytes())
        .ok()
        .and_then(|p| world.stat(&p).ok())
        .is_some_and(|m| m.size == 0);
    let script_args = &args[arg_idx + 1..];
    let saved_pos = if !script_args.is_empty() {
        let scopes = &mut state.core.scopes;
        let prev = scopes.positional_params().to_vec();
        scopes.set_positional_params(script_args.to_vec());
        Some(prev)
    } else {
        None
    };

    if is_empty_source {
        state.core.last_status = ExitStatus::SUCCESS;
    }
    let res = host.source_file(state, world, &resolved, explicit_dialect, script_args);
    if let Some(prev) = saved_pos {
        let after = state.core.scopes.positional_params();
        if after == script_args || (after.len() < script_args.len() && script_args.ends_with(after))
        {
            state.core.scopes.set_positional_params(prev);
        }
    }
    match res {
        Err(VmError::Control(ControlFlow::Return(st))) => {
            state.core.last_status = st;
            Ok(st)
        }
        Err(VmError::SyntaxError(msg)) => {
            let _ = write_all_fd(world, Fd::STDERR, format!("{msg}\n").as_bytes());
            let st = ExitStatus(126);
            state.core.last_status = st;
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
    explicit_path: Option<&SmallBytes>,
    is_posix: bool,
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
    if let Some(p) = explicit_path {
        for dir in p.as_bytes().split(|&b| b == b':') {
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
        return None;
    }
    let use_path = !state.core.options.dialect.caps().bash_ext
        || state.get_bash_shopt("sourcepath").unwrap_or(true);
    if cwd_first && use_path && is_file(file) {
        return Some(SmallBytes::from_slice(file));
    }
    if use_path && let Some(path_val) = get_var_scalar(state, b"PATH") {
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
    let cwd_fallback = !state.core.options.dialect.caps().bash_ext || !is_posix;
    (!cwd_first && cwd_fallback && is_file(file)).then(|| SmallBytes::from_slice(file))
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
    let is_zsh = state.core.options.dialect == DialectId::Zsh;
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
                let is_sub_err = !is_zsh
                    && matches!(
                        &err,
                        VmError::Arith(msg) if is_let_subscript_arith_err(expr.as_bytes(), msg)
                    );
                let cmd_prefix = if is_sub_err { "" } else { "let" };
                BuiltinServices::report_arith_error(state, world, cmd_prefix, err)?;
                if is_sub_err {
                    return Err(VmError::Aborted(ExitStatus::FAILURE));
                }
                return Ok(ExitStatus::FAILURE);
            }
        }
    }
    Ok(last)
}

fn is_let_subscript_arith_err(expr: &[u8], msg: &str) -> bool {
    if msg.ends_with(": bad array subscript") {
        return true;
    }
    let Some(head) = [
        ": arithmetic syntax error",
        ": division by 0",
        ": exponent less than 0",
        ": value too great for base",
    ]
    .into_iter()
    .find_map(|pat| msg.split_once(pat).map(|(h, _)| h)) else {
        return false;
    };
    let expr_t = expr.trim_ascii();
    let head_t = head.as_bytes().trim_ascii();
    expr_t.contains(&b'[')
        && !expr_t.starts_with(b"'")
        && !expr_t.starts_with(b"\"")
        && head_t != expr_t
}

#[cfg(test)]
mod tests {
    use {
        super::{builtin_dot, run_source_nonfatal},
        osh_core::{DialectId, ExitStatus, SmallBytes},
        osh_state::ShellState,
        osh_sys::MockWorld,
        osh_vm::{NoopEvalHost, VmError},
    };

    #[test]
    fn dot_aborts_shell_under_posix_builtins_but_command_dot_does_not() {
        let mut state = ShellState::new(DialectId::Zsh, false);
        state.set_zsh_option("posixbuiltins", true).expect("opt");
        let (mut world, mut host) = (MockWorld::new(), NoopEvalHost);
        let p = [SmallBytes::from("./nonexistent/file")];
        let e = builtin_dot(&p, &mut state, &mut world, &mut host);
        assert!(matches!(e, Err(VmError::Exit(ExitStatus::FAILURE))));
        let r = run_source_nonfatal(false, &p, &mut state, &mut world, &mut host).expect("ok");
        assert_eq!(r, ExitStatus::NOT_FOUND);
    }
}
