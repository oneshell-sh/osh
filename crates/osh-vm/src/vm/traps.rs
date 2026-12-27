//! Zsh `ZERR` trap dispatch, `ERR_EXIT`/`ERR_RETURN` checks, and function/subshell `EXIT` traps.

use osh_core::{DialectId, ExitStatus, Signal, SmallBytes};
use osh_state::{
    FuncExitTrap, RunningTrap, ShellState, TrapAction, TrapTrigger, reap_completed_bg_jobs,
    signal_arg,
};
use osh_sys::OsWorld;

use crate::error::{ControlFlow, VmError};
use crate::traits::EvalHost;
use crate::vm::ShellVm;

/// Returns `true` when the active host deadline or cancellation signal has fired,
/// latching `timed_out` (124) or `cancelled` (130) accordingly.
pub(crate) fn check_deadline_expired<W: OsWorld>(state: &mut ShellState, world: &W) -> bool {
    if state.core.timed_out || state.core.cancelled {
        return true;
    }
    if let Some(sig) = state.core.cancel_sig
        && (world
            .pending_signals_atomic()
            .load(std::sync::atomic::Ordering::Relaxed)
            & (1u64 << u32::from(sig)))
            != 0
    {
        state.core.cancelled = true;
        state.core.last_status = ExitStatus(130);
        return true;
    }
    let Some(deadline_ns) = state.core.deadline_ns else {
        return false;
    };
    let now_ns =
        i64::try_from(osh_state::monotonic_to_ns(world.monotonic_now())).unwrap_or(i64::MAX);
    if now_ns >= deadline_ns {
        state.core.timed_out = true;
        state.core.last_status = ExitStatus(124);
        return true;
    }
    false
}

/// Returns the exit status for the latched host abort reason (`130` cancelled, `124` timed out).
#[inline]
pub(crate) const fn host_abort_status(state: &ShellState) -> ExitStatus {
    if state.core.cancelled {
        ExitStatus(130)
    } else {
        ExitStatus(124)
    }
}

/// Returns `Some(Pgid(0))` when a host abort hook is active and no interactive foreground job exists.
pub(crate) fn deadline_spawn_pgid(
    state: &ShellState,
    fg: Option<osh_core::Pgid>,
) -> Option<osh_core::Pgid> {
    fg.or_else(|| state.core.has_host_abort().then_some(osh_core::Pgid(0)))
}

fn is_sigint_untrapped(state: &ShellState) -> bool {
    state.core.interactive
        && matches!(
            state.core.traps.get(TrapTrigger::Signal(Signal::INT)),
            None | Some(TrapAction::Default)
        )
}

fn has_untrapped_pending_sigint<W: OsWorld>(state: &ShellState, world: &W) -> bool {
    is_sigint_untrapped(state)
        && (world
            .pending_signals_atomic()
            .load(std::sync::atomic::Ordering::Relaxed)
            & (1u64 << (Signal::INT.0 as u32)))
            != 0
}

fn signal_child_int<W: OsWorld>(world: &mut W, pid: osh_core::Pid, own_pgrp: bool) {
    if own_pgrp {
        let _ = world.send_signal(
            osh_sys::KillTarget::Pgid(osh_core::Pgid(pid.0)),
            Signal::INT,
        );
    }
    let _ = world.send_signal(osh_sys::KillTarget::Pid(pid), Signal::INT);
}

fn kill_deadline_child<W: OsWorld>(world: &mut W, pid: osh_core::Pid, own_pgrp: bool) {
    if own_pgrp {
        let _ = world.send_signal(osh_sys::KillTarget::Pgid(osh_core::Pgid(pid.0)), Signal(9));
    }
    let _ = world.send_signal(osh_sys::KillTarget::Pid(pid), Signal(9));
}

/// Waits for `pid`, killing it (and its process group if `own_pgrp`) when a host abort fires,
/// and latching `sigint_abort` on interactive untrapped `SIGINT` (without conflating explicit `exit 130`).
pub(crate) fn wait_pid_deadline<W: OsWorld>(
    world: &mut W,
    state: &mut ShellState,
    pid: osh_core::Pid,
    own_pgrp: bool,
) -> ExitStatus {
    if !state.core.has_host_abort() && !is_sigint_untrapped(state) {
        return crate::vm::pipeline::wait_for_exit_status(world, pid);
    }
    let opts = osh_sys::WaitOpts {
        nohang: false,
        untraced: false,
    };
    loop {
        match world.wait_pid(pid, opts) {
            Ok(osh_sys::WaitStatus::Exited(st)) => {
                if st.code() == 130 && has_untrapped_pending_sigint(state, world) {
                    state.core.sigint_abort = true;
                }
                return st;
            }
            Ok(osh_sys::WaitStatus::Signaled(sig)) => {
                if sig == Signal::INT && is_sigint_untrapped(state) {
                    state.core.sigint_abort = true;
                }
                return ExitStatus::from_signal(sig);
            }
            Ok(osh_sys::WaitStatus::Stopped(sig)) => {
                return ExitStatus::from_signal(sig);
            }
            Ok(osh_sys::WaitStatus::Running) => return ExitStatus::SUCCESS,
            Err(err) if err.is_interrupted() => {
                if check_deadline_expired(state, world) {
                    kill_deadline_child(world, pid, own_pgrp);
                    let _ = crate::vm::pipeline::wait_for_exit_status(world, pid);
                    return host_abort_status(state);
                }
                if has_untrapped_pending_sigint(state, world) {
                    state.core.sigint_abort = true;
                    signal_child_int(world, pid, own_pgrp);
                    let _ = crate::vm::pipeline::wait_for_exit_status(world, pid);
                    return ExitStatus::from_signal(Signal::INT);
                }
            }
            Err(_) => return ExitStatus::FAILURE,
        }
    }
}

/// Reads `fd` to EOF, stopping and killing `child` if `deadline_ns` expires or untrapped `SIGINT` arrives on `EINTR`.
pub(crate) fn read_all_fd_deadline<W: OsWorld>(
    world: &mut W,
    state: &mut ShellState,
    fd: osh_core::Fd,
    child: Option<(osh_core::Pid, bool)>,
) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 16384];
    loop {
        match world.read_fd(fd, &mut buf) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(err) if err.is_interrupted() => {
                if check_deadline_expired(state, world) {
                    if let Some((pid, own_pgrp)) = child {
                        kill_deadline_child(world, pid, own_pgrp);
                    }
                    break;
                }
                if has_untrapped_pending_sigint(state, world) {
                    state.core.sigint_abort = true;
                    if let Some((pid, own_pgrp)) = child {
                        signal_child_int(world, pid, own_pgrp);
                    }
                    break;
                }
            }
            Err(_) => break,
        }
    }
    out
}

pub(crate) fn attach_deadline_pgrp<W: OsWorld>(
    world: &mut W,
    child: osh_core::Pid,
    own_pgrp: bool,
) {
    if own_pgrp {
        let _ = world.setpgid(child, osh_core::Pgid(child.0));
    }
}

/// Runs the text of the trap for `trigger`.
///
/// In Bash, a trap does not set itself off. It leaves `PIPESTATUS` alone, and the traps that
/// belong to a command count their lines from it.
///
/// # Errors
///
/// Returns what ends the text early, such as `exit` or a fatal error.
pub fn run_trap_text<W: OsWorld, H: EvalHost<W> + ?Sized>(
    state: &mut ShellState,
    world: &mut W,
    host: &mut H,
    trigger: TrapTrigger,
    dialect: DialectId,
    source: &SmallBytes,
) -> Result<ExitStatus, VmError> {
    if state.core.options.dialect == DialectId::Zsh {
        let line_base = std::mem::take(&mut state.core.text_line_base);
        let result = host.eval_bytes(state, world, dialect, source.as_bytes());
        state.core.text_line_base = line_base;
        return result;
    }
    if !matches!(trigger, TrapTrigger::Signal(_)) && state.core.trap_run.is_running(trigger) {
        return Ok(state.core.last_status);
    }
    let line = state.core.current_lineno;
    let belongs_to_command = matches!(
        trigger,
        TrapTrigger::Debug | TrapTrigger::Err | TrapTrigger::Zerr | TrapTrigger::Return
    );
    let line_base = if belongs_to_command {
        line.saturating_sub(1)
    } else {
        0
    };
    let line_base = std::mem::replace(&mut state.core.text_line_base, line_base);
    let pipestatus = state.core.pipestatus.clone();
    state.core.trap_run.enter(RunningTrap {
        trigger,
        status: state.core.last_status,
        call_depth: state.core.call_trace.len(),
    });
    state.core.eval_context.push(SmallBytes::from("trap"));
    let result = host.eval_bytes(state, world, dialect, source.as_bytes());
    state.core.eval_context.pop();
    state.core.trap_run.leave();
    state.core.pipestatus = pipestatus;
    state.core.text_line_base = line_base;
    state.core.current_lineno = line;
    result
}

/// Evaluates `ZERR` trap + `ERR_EXIT` + `ERR_RETURN` after a command or function finishes.
pub(super) fn check_err_action<W: OsWorld>(
    vm: &mut ShellVm,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ControlFlow, VmError> {
    let st = state.core.last_status;
    if st.is_success() {
        state.core.zerr_already_fired = false;
        return Ok(ControlFlow::Normal);
    }

    // 1. Dispatch `ZERR` trap once per failing command when not suppressed.
    if state.core.noerrexit == 0
        && !state.core.zerr_already_fired
        && !state.core.trap_run.is_running(TrapTrigger::Err)
        && let Some(flow) = try_run_zerr_trap(vm, state, world, host, st)?
    {
        return Ok(flow);
    }

    // 2. Check `ERR_EXIT` (`noerrexit == 0`).
    if state.core.options.get(osh_core::OptId::ErrExit) && state.core.noerrexit == 0 {
        return Ok(ControlFlow::Exit(st));
    }

    // 3. Check `ERR_RETURN` (`noerrreturn == 0`, reset on function entry).
    if state.core.options.get(osh_core::OptId::ErrReturn) && state.core.noerrreturn == 0 {
        return if state.in_function() {
            Ok(ControlFlow::Return(st))
        } else {
            Ok(ControlFlow::Exit(st))
        };
    }

    Ok(ControlFlow::Normal)
}

pub(super) fn has_zerr_trap(state: &ShellState) -> bool {
    state.core.traps.get(TrapTrigger::Zerr).is_some()
        || state.core.traps.get(TrapTrigger::Err).is_some()
        || state
            .core
            .interner
            .lookup(b"TRAPZERR")
            .is_some_and(|sym| state.core.functions.contains(sym))
}

pub(super) fn try_run_zerr_trap<W: OsWorld>(
    vm: &mut ShellVm,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
    saved_status: ExitStatus,
) -> Result<Option<ControlFlow>, VmError> {
    let trap_cmd = state
        .core
        .traps
        .get(TrapTrigger::Zerr)
        .or_else(|| state.core.traps.get(TrapTrigger::Err))
        .cloned();
    let has_fn = state
        .core
        .interner
        .lookup(b"TRAPZERR")
        .is_some_and(|sym| state.core.functions.contains(sym));

    if trap_cmd.is_none() && !has_fn {
        return Ok(None);
    }

    state.core.zerr_already_fired = true;
    let prev_noerr = state.core.noerrexit;
    let prev_noerrret = state.core.noerrreturn;
    state.core.noerrexit += 1;
    state.core.noerrreturn += 1;
    let _ = std::mem::take(&mut vm.last_err_aborted);

    let res = if let Some(TrapAction::Run { source, dialect }) = trap_cmd {
        match run_trap_text(state, world, host, TrapTrigger::Err, dialect, &source) {
            Ok(_) => Ok(None),
            Err(VmError::Control(ControlFlow::Return(r))) => Ok(Some(ControlFlow::Return(r))),
            Err(VmError::Exit(e)) => {
                if std::mem::take(&mut vm.last_err_aborted) {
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
                if std::mem::take(&mut vm.last_err_aborted) {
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

    state.core.noerrexit = prev_noerr;
    state.core.noerrreturn = prev_noerrret;
    state.core.zerr_already_fired = true;
    match res {
        Ok(Some(ControlFlow::Return(r))) => {
            state.core.last_status = r;
            Ok(Some(ControlFlow::Return(r)))
        }
        Ok(Some(ControlFlow::Exit(e))) => {
            state.core.last_status = e;
            Ok(Some(ControlFlow::Exit(e)))
        }
        Ok(other) => {
            state.core.last_status = saved_status;
            Ok(other)
        }
        Err(e) => {
            state.core.last_status = saved_status;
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
    let saved_status = state.core.last_status;
    let prev_noerr = state.core.noerrexit;
    let prev_noerrret = state.core.noerrreturn;
    state.core.noerrexit += 1;
    state.core.noerrreturn += 1;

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
            let prev = state.core.functions.get(sym).cloned();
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

    state.core.noerrexit = prev_noerr;
    state.core.noerrreturn = prev_noerrret;
    match res {
        Ok(Some(ControlFlow::Return(r))) => {
            state.core.last_status = r;
            Ok(Some(ControlFlow::Return(r)))
        }
        Ok(Some(ControlFlow::Exit(e))) => {
            state.core.last_status = e;
            Ok(Some(ControlFlow::Exit(e)))
        }
        Ok(other) => {
            state.core.last_status = saved_status;
            Ok(other)
        }
        Err(e) => {
            state.core.last_status = saved_status;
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
    if state.core.trap_run.is_running(TrapTrigger::Debug) {
        return Ok(None);
    }
    let TrapAction::Run { source, dialect } = action else {
        return Ok(None);
    };
    let saved_status = state.core.last_status;
    let res = match run_trap_text(state, world, host, TrapTrigger::Return, dialect, &source) {
        Ok(_) => Ok(None),
        Err(VmError::Control(cf)) => Ok(Some(cf)),
        Err(VmError::Exit(code)) => Ok(Some(ControlFlow::Exit(code))),
        Err(e) => Err(e),
    };
    match res {
        Ok(Some(ControlFlow::Return(r))) => {
            state.core.last_status = r;
            Ok(Some(ControlFlow::Return(r)))
        }
        Ok(Some(ControlFlow::Exit(e))) => {
            state.core.last_status = e;
            Ok(Some(ControlFlow::Exit(e)))
        }
        Ok(other) => {
            state.core.last_status = saved_status;
            Ok(other)
        }
        Err(e) => {
            state.core.last_status = saved_status;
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
    if state.core.suppress_exit_trap {
        return status;
    }
    state.core.last_status = status;
    if let Some(func_trap) = state.core.func_exit_trap.take()
        && let Ok(Some(ControlFlow::Exit(e))) = run_func_exit_trap(func_trap, state, world, host)
    {
        return e;
    }
    if let Some(TrapAction::Run { source, dialect }) = state.core.traps.remove(TrapTrigger::Exit) {
        let res = run_trap_text(state, world, host, TrapTrigger::Exit, dialect, &source);
        if let Err(VmError::Exit(e) | VmError::Control(ControlFlow::Exit(e))) = res {
            return e;
        }
    }
    if let Some(sym) = state.core.interner.lookup(b"TRAPEXIT")
        && (state.core.functions.contains(sym) || state.session.autoloads.contains(sym))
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
    match suffix {
        b"EXIT" => Some(TrapTrigger::Exit),
        b"ZERR" => Some(TrapTrigger::Zerr),
        b"ERR" => Some(TrapTrigger::Err),
        b"DEBUG" => Some(TrapTrigger::Debug),
        b"RETURN" => Some(TrapTrigger::Return),
        _ => Signal::from_name(suffix).map(TrapTrigger::Signal),
    }
}

/// The numbers that Zsh gives to the traps which are not signals.
pub const SIG_EXIT: Signal = Signal(0);
const SIG_ZERR: Signal = Signal(32);
pub(super) const SIG_DEBUG: Signal = Signal(33);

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
    let saved_status = ctx.state.core.last_status;
    let mut interrupt_unhandled = false;
    for sig in pending {
        let runs = if sig == Signal::CHLD {
            let jobs = reap_completed_bg_jobs(ctx.state, ctx.world);
            // Bash runs the trap for foreground children as well as completed background jobs.
            if !ctx.state.core.options.dialect.caps().zsh_ext {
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
            let action = ctx.state.core.traps.get(TrapTrigger::Signal(sig)).cloned();
            if let Some(TrapAction::Run { source, dialect }) = action {
                let trigger = TrapTrigger::Signal(sig);
                run_trap_text(ctx.state, ctx.world, ctx.host, trigger, dialect, &source)?;
            } else if let Some(sym) = ctx.state.trap_fn(sig) {
                let fn_name = ctx.state.core.interner.resolve_small(sym).clone();
                let _ = ctx.host.call_function(
                    ctx.state,
                    ctx.world,
                    fn_name.as_bytes(),
                    &[signal_arg(sig)],
                )?;
            } else if sig == Signal::INT
                && ctx.state.core.interactive
                && !matches!(action, Some(TrapAction::Ignore))
            {
                interrupt_unhandled = true;
            }
        }
    }
    if interrupt_unhandled {
        let status = ExitStatus(130);
        ctx.state.core.last_status = status;
        return Err(VmError::Aborted(status));
    }
    ctx.state.core.last_status = saved_status;
    Ok(())
}
