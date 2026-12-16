//! Zsh `ZERR` trap dispatch, `ERR_EXIT`/`ERR_RETURN` checks, and function/subshell `EXIT` traps.

use osh_core::{ExitStatus, Signal};
use osh_state::{FuncExitTrap, ShellState, TrapAction, TrapTrigger};
use osh_sys::OsWorld;

use crate::error::{ControlFlow, VmError};
use crate::traits::EvalHost;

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
        && let Some(flow) = try_run_zerr_trap(state, world, host, st)?
    {
        return Ok(flow);
    }

    // 2. Check `ERR_EXIT` (`noerrexit == 0`).
    if state.policy.errexit && state.noerrexit == 0 {
        return Ok(ControlFlow::Exit(st));
    }

    // 3. Check `ERR_RETURN` (`noerrreturn == 0`, reset on function entry).
    if state.extra_option("errreturn", false) && state.noerrreturn == 0 {
        return if state.in_function() {
            Ok(ControlFlow::Return(st))
        } else {
            Ok(ControlFlow::Exit(st))
        };
    }

    Ok(ControlFlow::Normal)
}

fn try_run_zerr_trap<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
    saved_status: ExitStatus,
) -> Result<Option<ControlFlow>, VmError> {
    let trap_cmd = state.traps.get(TrapTrigger::Zerr).cloned();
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

    let res = if let Some(TrapAction::Run { source, dialect }) = trap_cmd {
        match host.eval_bytes(state, world, dialect, source.as_bytes()) {
            Ok(_) => Ok(None),
            Err(VmError::Control(ControlFlow::Return(r))) => Ok(Some(ControlFlow::Return(r))),
            Err(VmError::Exit(e) | VmError::Control(ControlFlow::Exit(e))) => {
                Ok(Some(ControlFlow::Exit(e)))
            }
            Err(e) => Err(e),
        }
    } else if has_fn {
        let dialect = state.policy.dialect;
        match host.eval_bytes(state, world, dialect, b"TRAPZERR") {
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
            Err(VmError::Exit(e) | VmError::Control(ControlFlow::Exit(e))) => {
                Ok(Some(ControlFlow::Exit(e)))
            }
            Err(e) => Err(e),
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
                match host.eval_bytes(state, world, dialect, source.as_bytes()) {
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
            let sym = state.intern_str("__osh_func_exit_trap__");
            let prev = state.functions.get(sym).cloned();
            state.functions_mut().insert_entry(sym, entry);
            let dialect = state.policy.dialect;
            let eval_res = host.eval_bytes(state, world, dialect, b"__osh_func_exit_trap__");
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

/// Runs any `EXIT` trap registered inside a forked subshell, pipeline stage, or `$(...)`.
pub(super) fn run_subshell_exit_traps<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
    status: ExitStatus,
) -> ExitStatus {
    state.last_status = status;
    if let Some(TrapAction::Run { source, dialect }) = state.traps.remove(TrapTrigger::Exit) {
        let res = host.eval_bytes(state, world, dialect, source.as_bytes());
        if let Err(VmError::Exit(e) | VmError::Control(ControlFlow::Exit(e))) = res {
            return e;
        }
    }
    if let Some(sym) = state.interner.lookup(b"TRAPEXIT")
        && (state.functions.contains(sym) || state.autoloads.contains(sym))
    {
        let dialect = state.policy.dialect;
        let res = host.eval_bytes(state, world, dialect, b"TRAPEXIT");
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
