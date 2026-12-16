//! Static PC-range unwind engine for `osh-vm` (`return`, `break`, `continue`, `exit`, `always`).

use osh_core::ExitStatus;
use osh_hir::AssignScope;
use osh_state::{ShellState, Value};
use osh_sys::OsWorld;

use crate::bytecode::{BytecodeChunk, UnwindKind};
use crate::error::{ControlFlow, VmError};
use crate::traits::EvalHost;
use crate::vm::traps::{check_err_action, run_func_exit_trap};
use crate::vm::{CallFrame, PendingAlways};

/// Unwinds active frames using the static PC-range unwind table, running any enclosing Zsh
/// `always` blocks and restoring redirections, lexical scopes, and function frames.
pub(super) fn unwind_frames<W: OsWorld>(
    frames: &mut Vec<CallFrame>,
    mut flow: ControlFlow,
    mut pending_err: Option<VmError>,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<(), VmError> {
    while let Some(frame) = frames.last_mut() {
        let cur_pc = frame.pc.saturating_sub(1) as u32;

        // First check if an `always` block covers `cur_pc` inside this frame.
        if let Some((always_idx, always_pc, after_pc)) = find_enclosing_always(&frame.chunk, cur_pc)
        {
            unwind_inner_entries_before(frame, cur_pc, Some(always_idx), state, world)?;
            let saved_status = state.last_status;
            if let Some(ref err) = pending_err
                && !matches!(err, VmError::Exit(_) | VmError::Control(_))
            {
                let msg = format!("osh: {err}\n");
                let _ = crate::redir::write_all_fd(world, osh_core::Fd::STDERR, msg.as_bytes());
                pending_err = Some(VmError::Exit(ExitStatus::FAILURE));
            }
            let _ = set_try_block_error(state, i64::from(pending_err.is_some()));
            frame.always_stack.push(PendingAlways {
                flow,
                pending_err,
                saved_status,
                after_pc,
            });
            frame.pc = always_pc as usize;
            return Ok(());
        }

        // Handle `break` / `continue` targeting a loop inside this frame.
        match flow {
            ControlFlow::Break(levels) if !frame.loop_stack.is_empty() => {
                let take = (levels as usize).min(frame.loop_stack.len());
                let target_idx = frame.loop_stack.len() - take;
                let target_loop = frame.loop_stack[target_idx];
                unwind_frame_to_depths(
                    frame,
                    target_loop.redir_depth,
                    target_loop.lexical_depth,
                    target_loop.case_depth,
                    state,
                    world,
                )?;
                frame.loop_stack.truncate(target_idx + 1);
                frame.loop_stack[target_idx].last_body_status = ExitStatus::SUCCESS;
                frame.loop_stack[target_idx].ran_body = true;
                frame.iter_stack.truncate(target_loop.iter_depth);
                state.last_status = ExitStatus::SUCCESS;
                frame.pc = target_loop.break_pc as usize;
                return Ok(());
            }
            ControlFlow::Continue(levels) if !frame.loop_stack.is_empty() => {
                let take = (levels as usize).min(frame.loop_stack.len());
                let target_idx = frame.loop_stack.len() - take;
                let target_loop = frame.loop_stack[target_idx];
                unwind_frame_to_depths(
                    frame,
                    target_loop.redir_depth,
                    target_loop.lexical_depth,
                    target_loop.case_depth,
                    state,
                    world,
                )?;
                frame.loop_stack.truncate(target_idx + 1);
                frame.loop_stack[target_idx].last_body_status = ExitStatus::SUCCESS;
                frame.iter_stack.truncate(target_loop.continue_iter_depth);
                state.last_status = ExitStatus::SUCCESS;
                frame.pc = target_loop.continue_pc as usize;
                return Ok(());
            }
            ControlFlow::Break(levels) => {
                let finished = frames.pop().expect("active frame");
                let was_fn = finished.is_function;
                unwind_inner_entries_before_drop(&finished, cur_pc, state);
                let _ = cleanup_finished_frame(finished, state, world, host)?;
                if was_fn && state.hot_opt(osh_state::HotOptions::LOCAL_LOOPS) {
                    let _ = crate::redir::write_all_fd(
                        world,
                        osh_core::Fd::STDERR,
                        b"osh: `break' active at end of function scope\n",
                    );
                    state.last_status = ExitStatus::SUCCESS;
                    return Ok(());
                }
                flow = ControlFlow::Break(levels);
                continue;
            }
            ControlFlow::Continue(levels) => {
                let finished = frames.pop().expect("active frame");
                let was_fn = finished.is_function;
                unwind_inner_entries_before_drop(&finished, cur_pc, state);
                let _ = cleanup_finished_frame(finished, state, world, host)?;
                if was_fn && state.hot_opt(osh_state::HotOptions::LOCAL_LOOPS) {
                    let _ = crate::redir::write_all_fd(
                        world,
                        osh_core::Fd::STDERR,
                        b"osh: `continue' active at end of function scope\n",
                    );
                    state.last_status = ExitStatus::SUCCESS;
                    return Ok(());
                }
                flow = ControlFlow::Continue(levels);
                continue;
            }
            ControlFlow::Return(st) => {
                let finished = frames.pop().expect("active frame");
                unwind_inner_entries_before_drop(&finished, cur_pc, state);
                let was_fn = finished.is_function;
                state.last_status = st;
                let trap_flow = cleanup_finished_frame(finished, state, world, host)?;
                if let Some(tf) = trap_flow {
                    flow = tf;
                    continue;
                }
                state.last_status = st;
                if was_fn {
                    if !frames.is_empty() {
                        let err_flow = check_err_action(state, world, host)?;
                        if !matches!(err_flow, ControlFlow::Normal) {
                            flow = err_flow;
                            continue;
                        }
                    }
                    return Ok(());
                }
                continue;
            }
            ControlFlow::Exit(st) => {
                let finished = frames.pop().expect("active frame");
                unwind_inner_entries_before_drop(&finished, cur_pc, state);
                state.last_status = st;
                let _ = cleanup_finished_frame(finished, state, world, host)?;
                if frames.is_empty() {
                    return Err(VmError::Exit(state.last_status));
                }
                continue;
            }
            ControlFlow::Normal => {
                let finished = frames.pop().expect("active frame");
                unwind_inner_entries_before_drop(&finished, cur_pc, state);
                let _ = cleanup_finished_frame(finished, state, world, host)?;
                if frames.is_empty() {
                    return match pending_err.take() {
                        Some(err) => Err(err),
                        None => Ok(()),
                    };
                }
            }
        }
    }

    if let Some(err) = pending_err {
        return Err(err);
    }
    match flow {
        ControlFlow::Normal => Ok(()),
        ControlFlow::Exit(st) => Err(VmError::Exit(st)),
        other => Err(VmError::Control(other)),
    }
}

pub(super) fn cleanup_finished_frame<W: OsWorld>(
    mut frame: CallFrame,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<Option<ControlFlow>, VmError> {
    let mut first_err: Option<VmError> = None;
    let mut trap_flow: Option<ControlFlow> = None;
    while let Some(saved) = frame.saved_redirs.pop() {
        if let Err(err) = saved.restore(world)
            && first_err.is_none()
        {
            first_err = Some(err);
        }
    }
    while frame.lexical_scopes > 0 {
        frame.lexical_scopes -= 1;
        let _ = state.scopes.pop_frame();
    }
    if frame.is_function {
        let exit_trap = state.func_exit_trap.take();
        let _ = state.pop_function_frame();
        if let Some(trap) = exit_trap {
            match run_func_exit_trap(trap, state, world, host) {
                Ok(tf) => trap_flow = tf,
                Err(err) if first_err.is_none() => first_err = Some(err),
                Err(_) => {}
            }
        }
    }
    if let Some(saved_sticky) = frame.saved_sticky {
        crate::vm::sticky::leave_sticky_emulation(state, *saved_sticky);
    }
    if frame.pushed_call_trace {
        state.call_trace.pop();
    }
    if frame.pushed_eval_context {
        state.eval_context.pop();
    }
    if let Some(underscore_val) = frame.saved_underscore
        && let Some(sym) = state.interner.lookup(b"_")
    {
        let _ = state.scopes.set_var(
            sym,
            Value::Scalar(underscore_val),
            AssignScope::Global,
            &state.policy,
        );
    }
    if let Some(prev_lineno) = frame.saved_lineno {
        state.current_lineno = prev_lineno;
    }
    if let Some(prev_sf) = frame.saved_source_file {
        state.current_source_file = prev_sf;
    }
    if let Some((prev_xtrace, prev_local)) = frame.saved_xtrace {
        let _ = state.set_zsh_option("xtrace", prev_xtrace);
        state.xtrace_local = prev_local;
    }
    if frame.caller_temp_env_on_return {
        let _ = state.scopes.pop_frame();
    }
    if let Some(caller_redirs) = frame.caller_redirs_on_return
        && let Err(err) = caller_redirs.restore(world)
        && first_err.is_none()
    {
        first_err = Some(err);
    }
    match first_err {
        Some(err) => Err(err),
        None => Ok(trap_flow),
    }
}

pub(super) fn drain_all_frames<W: OsWorld>(
    frames: &mut Vec<CallFrame>,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) {
    while let Some(frame) = frames.pop() {
        let _ = cleanup_finished_frame(frame, state, world, host);
    }
}

fn unwind_inner_entries_before_drop(frame: &CallFrame, pc: u32, state: &mut ShellState) {
    for entry in &frame.chunk.unwind {
        if entry.contains(pc) && matches!(entry.kind, UnwindKind::LeaveSuppressErr) {
            state.noerrexit = state.noerrexit.saturating_sub(1);
            state.noerrreturn = state.noerrreturn.saturating_sub(1);
        }
    }
}

pub(super) fn set_try_block_error(state: &mut ShellState, val: i64) -> Result<(), VmError> {
    let sym = state.intern_str("TRY_BLOCK_ERROR");
    let policy = state.policy.clone();
    state
        .scopes
        .set_var(sym, Value::Integer(val), AssignScope::Default, &policy)?;
    Ok(())
}

pub(super) fn read_try_block_error(state: &ShellState) -> Option<i64> {
    let sym = state.interner.lookup(b"TRY_BLOCK_ERROR")?;
    let slot = state.scopes.get(sym, state.policy.scope_mode)?;
    slot.value.as_ref().map(Value::to_int)
}

fn find_enclosing_always(chunk: &BytecodeChunk, pc: u32) -> Option<(usize, u32, u32)> {
    for (idx, entry) in chunk.unwind.iter().enumerate() {
        if entry.contains(pc)
            && let UnwindKind::RunAlways {
                always_pc,
                after_pc,
            } = entry.kind
        {
            return Some((idx, always_pc, after_pc));
        }
    }
    None
}

fn unwind_inner_entries_before<W: OsWorld>(
    frame: &mut CallFrame,
    pc: u32,
    stop_idx: Option<usize>,
    state: &mut ShellState,
    world: &mut W,
) -> Result<(), VmError> {
    let limit = stop_idx.unwrap_or(frame.chunk.unwind.len());
    for entry in &frame.chunk.unwind[..limit] {
        if !entry.contains(pc) {
            continue;
        }
        match entry.kind {
            UnwindKind::RestoreRedir => {
                if let Some(saved) = frame.saved_redirs.pop() {
                    saved.restore(world)?;
                }
            }
            UnwindKind::PopScope => {
                if frame.lexical_scopes > 0 {
                    frame.lexical_scopes -= 1;
                    let _ = state.scopes.pop_frame();
                }
            }
            UnwindKind::PopCase => {
                let _ = frame.case_stack.pop();
            }
            UnwindKind::LeaveSuppressErr => {
                state.noerrexit = state.noerrexit.saturating_sub(1);
                state.noerrreturn = state.noerrreturn.saturating_sub(1);
            }
            UnwindKind::RunAlways { .. } => {}
        }
    }
    Ok(())
}

fn unwind_frame_to_depths<W: OsWorld>(
    frame: &mut CallFrame,
    redir_depth: usize,
    lexical_depth: usize,
    case_depth: usize,
    state: &mut ShellState,
    world: &mut W,
) -> Result<(), VmError> {
    while frame.saved_redirs.len() > redir_depth {
        if let Some(saved) = frame.saved_redirs.pop() {
            saved.restore(world)?;
        }
    }
    while frame.lexical_scopes > lexical_depth {
        frame.lexical_scopes -= 1;
        let _ = state.scopes.pop_frame();
    }
    frame.case_stack.truncate(case_depth);
    Ok(())
}
