//! Zsh `ZERR` trap dispatch, `ERR_EXIT`/`ERR_RETURN` checks, and function/subshell `EXIT` traps.

use osh_core::{DialectId, ExitStatus, Signal, SmallBytes};
use osh_state::{FuncExitTrap, RunningTrap, ShellState, TrapAction, TrapTrigger};
use osh_sys::OsWorld;

use crate::error::{ControlFlow, VmError};
use crate::traits::EvalHost;

/// Runs the text of the trap for `trigger`.
///
/// In Bash, a trap does not set itself off. It leaves `PIPESTATUS` alone, and the traps that
/// belong to a command count their lines from it.
///
/// # Errors
///
/// Returns what ends the text early, such as `exit` or a fatal error.
pub fn run_trap_text<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
    trigger: TrapTrigger,
    dialect: DialectId,
    source: &SmallBytes,
) -> Result<ExitStatus, VmError> {
    if state.policy.dialect == DialectId::Zsh {
        let line_base = std::mem::take(&mut state.text_line_base);
        let result = host.eval_bytes(state, world, dialect, source.as_bytes());
        state.text_line_base = line_base;
        return result;
    }
    if !matches!(trigger, TrapTrigger::Signal(_)) && state.trap_run.is_running(trigger) {
        return Ok(state.last_status);
    }
    let line = state.current_lineno;
    let belongs_to_command = matches!(
        trigger,
        TrapTrigger::Debug | TrapTrigger::Err | TrapTrigger::Zerr | TrapTrigger::Return
    );
    let line_base = if belongs_to_command {
        line.saturating_sub(1)
    } else {
        0
    };
    let line_base = std::mem::replace(&mut state.text_line_base, line_base);
    let pipestatus = state.pipestatus.clone();
    state.trap_run.enter(RunningTrap {
        trigger,
        status: state.last_status,
        call_depth: state.call_trace.len(),
    });
    state.eval_context.push(SmallBytes::from("trap"));
    let result = host.eval_bytes(state, world, dialect, source.as_bytes());
    state.eval_context.pop();
    state.trap_run.leave();
    state.pipestatus = pipestatus;
    state.text_line_base = line_base;
    state.current_lineno = line;
    result
}

/// Evaluates `ZERR` trap + `ERR_EXIT` + `ERR_RETURN` after a command or function finishes.
pub(super) fn check_err_action<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ControlFlow, VmError> {
    let st = state.last_status;
    if st.is_success() {
        state.zerr_already_fired = false;
        return Ok(ControlFlow::Normal);
    }

    // 1. Dispatch `ZERR` trap once per failing command when not suppressed.
    if state.noerrexit == 0
        && !state.zerr_already_fired
        && !state.trap_run.is_running(TrapTrigger::Err)
        && let Some(flow) = try_run_zerr_trap(state, world, host, st)?
    {
        return Ok(flow);
    }

    // 2. Check `ERR_EXIT` (`noerrexit == 0`).
    if state.hot_opt(osh_state::HotOptions::ERR_EXIT) && state.noerrexit == 0 {
        return Ok(ControlFlow::Exit(st));
    }

    // 3. Check `ERR_RETURN` (`noerrreturn == 0`, reset on function entry).
    if state.hot_opt(osh_state::HotOptions::ERR_RETURN) && state.noerrreturn == 0 {
        return if state.in_function() {
            Ok(ControlFlow::Return(st))
        } else {
            Ok(ControlFlow::Exit(st))
        };
    }

    Ok(ControlFlow::Normal)
}

pub(super) fn has_zerr_trap(state: &ShellState) -> bool {
    state.traps.get(TrapTrigger::Zerr).is_some()
        || state.traps.get(TrapTrigger::Err).is_some()
        || state
            .interner
            .lookup(b"TRAPZERR")
            .is_some_and(|sym| state.functions.contains(sym))
}

pub(super) fn try_run_zerr_trap<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
    saved_status: ExitStatus,
) -> Result<Option<ControlFlow>, VmError> {
    let trap_cmd = state
        .traps
        .get(TrapTrigger::Zerr)
        .or_else(|| state.traps.get(TrapTrigger::Err))
        .cloned();
    let has_fn = state
        .interner
        .lookup(b"TRAPZERR")
        .is_some_and(|sym| state.functions.contains(sym));

    if trap_cmd.is_none() && !has_fn {
        return Ok(None);
    }

    state.zerr_already_fired = true;
    let prev_noerr = state.noerrexit;
    let prev_noerrret = state.noerrreturn;
    state.noerrexit += 1;
    state.noerrreturn += 1;
    let _ = crate::vm::unwind::take_last_err_aborted();

    let res = if let Some(TrapAction::Run { source, dialect }) = trap_cmd {
        match run_trap_text(state, world, host, TrapTrigger::Err, dialect, &source) {
            Ok(_) => Ok(None),
            Err(VmError::Control(ControlFlow::Return(r))) => Ok(Some(ControlFlow::Return(r))),
            Err(VmError::Exit(e)) => {
                if crate::vm::unwind::take_last_err_aborted() {
                    Ok(None)
                } else {
                    Ok(Some(ControlFlow::Exit(e)))
                }
            }
            Err(VmError::Control(ControlFlow::Exit(e))) => Ok(Some(ControlFlow::Exit(e))),
            Err(err) => {
                let msg = crate::vm::unwind::format_vm_err(state, &err);
                let _ = osh_sys::write_all_fd(world, osh_core::Fd::STDERR, &msg);
                Ok(None)
            }
        }
    } else if has_fn {
        match host.call_function(state, world, b"TRAPZERR", &[signal_arg(SIG_ZERR)]) {
            Ok(fn_st) => {
                if !fn_st.is_success() {
                    Ok(Some(ControlFlow::Return(fn_st)))
                } else {
                    Ok(None)
                }
            }
            Err(VmError::Control(ControlFlow::Return(r))) => {
                if !r.is_success() {
                    Ok(Some(ControlFlow::Return(r)))
                } else {
                    Ok(None)
                }
            }
            Err(VmError::Exit(e)) => {
                if crate::vm::unwind::take_last_err_aborted() {
                    Ok(None)
                } else {
                    Ok(Some(ControlFlow::Exit(e)))
                }
            }
            Err(VmError::Control(ControlFlow::Exit(e))) => Ok(Some(ControlFlow::Exit(e))),
            Err(err) => {
                let msg = crate::vm::unwind::format_vm_err(state, &err);
                let _ = osh_sys::write_all_fd(world, osh_core::Fd::STDERR, &msg);
                Ok(None)
            }
        }
    } else {
        Ok(None)
    };

    state.noerrexit = prev_noerr;
    state.noerrreturn = prev_noerrret;
    state.zerr_already_fired = true;
    match res {
        Ok(Some(ControlFlow::Return(r))) => {
            state.last_status = r;
            Ok(Some(ControlFlow::Return(r)))
        }
        Ok(Some(ControlFlow::Exit(e))) => {
            state.last_status = e;
            Ok(Some(ControlFlow::Exit(e)))
        }
        Ok(other) => {
            state.last_status = saved_status;
            Ok(other)
        }
        Err(e) => {
            state.last_status = saved_status;
            Err(e)
        }
    }
}

/// Runs a native Zsh function-local `EXIT` trap after the function's local scope has popped
/// (matching Zsh semantics where `EXIT` traps see the caller's variable environment).
///
/// Returns `Some(ControlFlow::Return(r))` if a ksh-style `trap '...' EXIT` executed `return r`,
/// which forces the enclosing caller function to return `r`.
pub(super) fn run_func_exit_trap<W: OsWorld>(
    trap: FuncExitTrap,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<Option<ControlFlow>, VmError> {
    let saved_status = state.last_status;
    let prev_noerr = state.noerrexit;
    let prev_noerrret = state.noerrreturn;
    state.noerrexit += 1;
    state.noerrreturn += 1;

    let res = match trap {
        FuncExitTrap::Cmd { source, dialect } => {
            if source.is_empty() {
                Ok(None)
            } else {
                match run_trap_text(state, world, host, TrapTrigger::Exit, dialect, &source) {
                    Ok(_) => Ok(None),
                    Err(VmError::Control(ControlFlow::Return(r))) => {
                        Ok(Some(ControlFlow::Return(r)))
                    }
                    Err(VmError::Exit(e) | VmError::Control(ControlFlow::Exit(e))) => {
                        Ok(Some(ControlFlow::Exit(e)))
                    }
                    Err(e) => Err(e),
                }
            }
        }
        FuncExitTrap::Fn(entry) => {
            let sym = state.intern_str("TRAPEXIT");
            let prev = state.functions.get(sym).cloned();
            state.functions_mut().insert_entry(sym, entry);
            let eval_res = host.call_function(state, world, b"TRAPEXIT", &[signal_arg(SIG_EXIT)]);
            match prev {
                Some(p) => state.functions_mut().insert_entry(sym, p),
                None => {
                    state.functions_mut().remove(sym);
                }
            }
            match eval_res {
                Ok(_) => Ok(None),
                Err(VmError::Exit(e) | VmError::Control(ControlFlow::Exit(e))) => {
                    Ok(Some(ControlFlow::Exit(e)))
                }
                Err(VmError::Control(ControlFlow::Return(_))) => Ok(None),
                Err(e) => Err(e),
            }
        }
    };

    state.noerrexit = prev_noerr;
    state.noerrreturn = prev_noerrret;
    match res {
        Ok(Some(ControlFlow::Return(r))) => {
            state.last_status = r;
            Ok(Some(ControlFlow::Return(r)))
        }
        Ok(Some(ControlFlow::Exit(e))) => {
            state.last_status = e;
            Ok(Some(ControlFlow::Exit(e)))
        }
        Ok(other) => {
            state.last_status = saved_status;
            Ok(other)
        }
        Err(e) => {
            state.last_status = saved_status;
            Err(e)
        }
    }
}

/// Runs a Bash `RETURN` trap on function or sourced-file exit, preserving `state.last_status`
/// unless the trap explicitly executes `return` or `exit`.
///
/// # Errors
///
/// Returns fatal VM errors encountered while running the trap body.
pub fn run_return_trap<W: OsWorld>(
    action: TrapAction,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<Option<ControlFlow>, VmError> {
    if state.trap_run.is_running(TrapTrigger::Debug) {
        return Ok(None);
    }
    let TrapAction::Run { source, dialect } = action else {
        return Ok(None);
    };
    let saved_status = state.last_status;
    let res = match run_trap_text(state, world, host, TrapTrigger::Return, dialect, &source) {
        Ok(_) => Ok(None),
        Err(VmError::Control(cf)) => Ok(Some(cf)),
        Err(VmError::Exit(code)) => Ok(Some(ControlFlow::Exit(code))),
        Err(e) => Err(e),
    };
    match res {
        Ok(Some(ControlFlow::Return(r))) => {
            state.last_status = r;
            Ok(Some(ControlFlow::Return(r)))
        }
        Ok(Some(ControlFlow::Exit(e))) => {
            state.last_status = e;
            Ok(Some(ControlFlow::Exit(e)))
        }
        Ok(other) => {
            state.last_status = saved_status;
            Ok(other)
        }
        Err(e) => {
            state.last_status = saved_status;
            Err(e)
        }
    }
}

/// Runs any `EXIT` trap registered inside a forked subshell, pipeline stage, or `$(...)`.
pub(super) fn run_subshell_exit_traps<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
    status: ExitStatus,
) -> ExitStatus {
    state.last_status = status;
    if let Some(func_trap) = state.func_exit_trap.take()
        && let Ok(Some(ControlFlow::Exit(e))) = run_func_exit_trap(func_trap, state, world, host)
    {
        return e;
    }
    if let Some(TrapAction::Run { source, dialect }) = state.traps.remove(TrapTrigger::Exit) {
        let res = run_trap_text(state, world, host, TrapTrigger::Exit, dialect, &source);
        if let Err(VmError::Exit(e) | VmError::Control(ControlFlow::Exit(e))) = res {
            return e;
        }
    }
    if let Some(sym) = state.interner.lookup(b"TRAPEXIT")
        && (state.functions.contains(sym) || state.autoloads.contains(sym))
    {
        let res = host.call_function(state, world, b"TRAPEXIT", &[signal_arg(SIG_EXIT)]);
        if let Err(VmError::Exit(e) | VmError::Control(ControlFlow::Exit(e))) = res {
            return e;
        }
    }
    status
}

/// Recognizes Zsh `TRAP<NAME>` function names and maps them to [`TrapTrigger`].
pub(super) fn parse_trap_fn_trigger(name: &[u8]) -> Option<TrapTrigger> {
    let suffix = name.strip_prefix(b"TRAP")?;
    if suffix.is_empty() {
        return None;
    }
    match suffix {
        b"EXIT" => Some(TrapTrigger::Exit),
        b"ZERR" => Some(TrapTrigger::Zerr),
        b"ERR" => Some(TrapTrigger::Err),
        b"DEBUG" => Some(TrapTrigger::Debug),
        b"RETURN" => Some(TrapTrigger::Return),
        b"HUP" => Some(TrapTrigger::Signal(Signal(1))),
        b"INT" => Some(TrapTrigger::Signal(Signal(2))),
        b"QUIT" => Some(TrapTrigger::Signal(Signal(3))),
        b"ABRT" => Some(TrapTrigger::Signal(Signal(6))),
        b"ALRM" => Some(TrapTrigger::Signal(Signal(14))),
        b"TERM" => Some(TrapTrigger::Signal(Signal(15))),
        b"USR1" => Some(TrapTrigger::Signal(Signal(10))),
        b"USR2" => Some(TrapTrigger::Signal(Signal(12))),
        b"WINCH" => Some(TrapTrigger::Signal(Signal(28))),
        b"CHLD" => Some(TrapTrigger::Signal(Signal(17))),
        b"PIPE" => Some(TrapTrigger::Signal(Signal(13))),
        _ => None,
    }
}

/// Maps a signal number back to its canonical Zsh `TRAP<NAME>` function name.
pub(super) const fn trap_fn_name_for_signal(sig: Signal) -> Option<&'static [u8]> {
    match sig.0 {
        1 => Some(b"TRAPHUP"),
        2 => Some(b"TRAPINT"),
        3 => Some(b"TRAPQUIT"),
        6 => Some(b"TRAPABRT"),
        10 => Some(b"TRAPUSR1"),
        12 => Some(b"TRAPUSR2"),
        13 => Some(b"TRAPPIPE"),
        14 => Some(b"TRAPALRM"),
        15 => Some(b"TRAPTERM"),
        17 => Some(b"TRAPCHLD"),
        28 => Some(b"TRAPWINCH"),
        _ => None,
    }
}

const SIG_CHLD: Signal = Signal(17);

/// The numbers that Zsh gives to the traps which are not signals.
pub const SIG_EXIT: Signal = Signal(0);
const SIG_ZERR: Signal = Signal(32);
pub(super) const SIG_DEBUG: Signal = Signal(33);

/// The argument with which Zsh calls the function that traps `signal`.
#[must_use]
pub fn signal_arg(signal: Signal) -> SmallBytes {
    SmallBytes::from(signal.0.to_string())
}

/// Reaps any finished `Running` background jobs with `WNOHANG`, returning how many jobs completed.
pub fn reap_completed_bg_jobs<W: OsWorld>(state: &mut ShellState, world: &mut W) -> usize {
    if state.jobs.is_inherited_snapshot() {
        return 0;
    }
    let running: Vec<(osh_core::JobId, Vec<osh_core::Pid>)> = state
        .jobs
        .iter()
        .filter(|(_, entry)| matches!(entry.state, osh_state::JobState::Running))
        .map(|(&id, entry)| (id, entry.pids.clone()))
        .collect();
    let opts = osh_sys::WaitOpts {
        nohang: true,
        untraced: false,
    };
    let mut completed = 0usize;
    for (id, pids) in running {
        let mut all_done = true;
        let mut last_st = ExitStatus::SUCCESS;
        let mut last_sig: Option<Signal> = None;
        for pid in pids {
            match world.wait_pid(pid, opts) {
                Ok(osh_sys::WaitStatus::Exited(st)) => {
                    last_st = st;
                    last_sig = None;
                }
                Ok(osh_sys::WaitStatus::Signaled(sig)) => {
                    last_st = ExitStatus::from_signal(sig);
                    last_sig = Some(sig);
                }
                Ok(osh_sys::WaitStatus::Running | osh_sys::WaitStatus::Stopped(_)) => {
                    all_done = false;
                }
                Err(_) => {}
            }
        }
        if all_done {
            state.jobs.update_done(id, last_st, last_sig);
            completed += 1;
        }
    }
    completed
}

/// Polls async-signal-safe pending signals and runs any registered signal traps or `TRAP<SIG>` functions.
pub(crate) fn poll_signal_traps<W: OsWorld, B: crate::traits::BuiltinDispatcher<W>>(
    ctx: &mut crate::vm::ExecCtx<'_, W, B>,
) -> Result<(), VmError> {
    poll_signal_traps_inner(ctx, false)
}

/// Like [`poll_signal_traps`], accounting for a foreground child that just exited.
pub(crate) fn poll_signal_traps_after_fg_child<
    W: OsWorld,
    B: crate::traits::BuiltinDispatcher<W>,
>(
    ctx: &mut crate::vm::ExecCtx<'_, W, B>,
) -> Result<(), VmError> {
    poll_signal_traps_inner(ctx, true)
}

fn poll_signal_traps_inner<W: OsWorld, B: crate::traits::BuiltinDispatcher<W>>(
    ctx: &mut crate::vm::ExecCtx<'_, W, B>,
    fg_child_exited: bool,
) -> Result<(), VmError> {
    let pending = ctx.world.take_pending_signals();
    if pending.is_empty() {
        return Ok(());
    }
    let saved_status = ctx.state.last_status;
    let mut interrupt_unhandled = false;
    for sig in pending {
        let runs = if sig == SIG_CHLD {
            let jobs = reap_completed_bg_jobs(ctx.state, ctx.world);
            // Bash runs the trap for foreground children as well as completed background jobs.
            if ctx.state.policy.dialect != DialectId::Zsh {
                if fg_child_exited {
                    jobs + 1
                } else {
                    jobs.max(1)
                }
            } else {
                jobs
            }
        } else {
            1
        };
        for _ in 0..runs {
            let action = ctx.state.traps.get(TrapTrigger::Signal(sig)).cloned();
            if let Some(TrapAction::Run { source, dialect }) = action {
                let trigger = TrapTrigger::Signal(sig);
                run_trap_text(ctx.state, ctx.world, ctx.host, trigger, dialect, &source)?;
            } else if let Some(fn_name) = trap_fn_name_for_signal(sig)
                && let Some(sym) = ctx.state.interner.lookup(fn_name)
                && ctx.state.functions.contains(sym)
            {
                let _ =
                    ctx.host
                        .call_function(ctx.state, ctx.world, fn_name, &[signal_arg(sig)])?;
            } else if sig == Signal(2)
                && ctx.state.interactive
                && !matches!(action, Some(TrapAction::Ignore))
            {
                interrupt_unhandled = true;
            }
        }
    }
    if interrupt_unhandled {
        let status = ExitStatus(130);
        ctx.state.last_status = status;
        return Err(VmError::Aborted(status));
    }
    ctx.state.last_status = saved_status;
    Ok(())
}
