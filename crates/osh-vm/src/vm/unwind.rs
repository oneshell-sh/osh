//! Static PC-range unwind engine for `osh-vm` (`return`, `break`, `continue`, `exit`, `always`).

use std::cell::Cell;

use osh_core::ExitStatus;
use osh_hir::AssignScope;
use osh_state::{ShellState, Value};
use osh_sys::OsWorld;

use crate::bytecode::{BytecodeChunk, UnwindKind};
use crate::error::{ControlFlow, VmError};
use crate::traits::EvalHost;
use crate::vm::traps::{check_err_action, has_zerr_trap, run_func_exit_trap, try_run_zerr_trap};
use crate::vm::{CallFrame, PendingAlways, ShellVm};

thread_local! {
    static LAST_ERR_ABORTED: Cell<bool> = const { Cell::new(false) };
}

pub(super) fn set_last_err_aborted(val: bool) {
    LAST_ERR_ABORTED.with(|c| c.set(val));
}

pub(super) fn take_last_err_aborted() -> bool {
    LAST_ERR_ABORTED.with(|c| c.replace(false))
}

fn peek_last_err_aborted() -> bool {
    LAST_ERR_ABORTED.with(Cell::get)
}

pub(super) fn format_vm_err(state: &ShellState, err: &VmError) -> Vec<u8> {
    if matches!(err, VmError::Aborted(_)) {
        return Vec::new();
    }
    let mut out = crate::vm::diag::vm_zsh_diag_prefix(state, None);
    let text = match err {
        VmError::State(se) => state.describe_error(se),
        other => other.to_string(),
    };
    out.extend_from_slice(text.as_bytes());
    out.push(b'\n');
    out
}

impl ShellVm {
    /// Unwinds active frames using the static PC-range unwind table, running any enclosing Zsh
    /// `always` blocks and restoring redirections, lexical scopes, and function frames.
    pub(super) fn unwind_frames<W: OsWorld>(
        &mut self,
        frames: &mut Vec<CallFrame>,
        mut flow: ControlFlow,
        mut pending_err: Option<VmError>,
        state: &mut ShellState,
        world: &mut W,
        host: &mut dyn EvalHost<W>,
    ) -> Result<(), VmError> {
        let mut is_runtime_err = pending_err.as_ref().is_some_and(|e| {
            !matches!(
                e,
                VmError::Exit(_) | VmError::Aborted(_) | VmError::Control(_)
            )
        });
        let mut ran_err_zerr = false;
        if matches!(flow, ControlFlow::Break(_) | ControlFlow::Continue(_))
            && !frames.iter().any(|f| !f.loop_stack.is_empty())
            && frames.first().is_some_and(|f| f.pushed_eval_context)
        {
            if state.policy.dialect == osh_core::DialectId::Zsh {
                let kw = if matches!(flow, ControlFlow::Break(_)) {
                    "break"
                } else {
                    "continue"
                };
                crate::vm::diag::write_diag_stderr(
                    state,
                    world,
                    Some(kw),
                    b"not in while, until, select, or repeat loop",
                );
                state.last_status = ExitStatus::FAILURE;
                return Err(VmError::Exit(ExitStatus::FAILURE));
            }
            state.last_status = ExitStatus::SUCCESS;
            return Ok(());
        }
        while let Some(frame) = frames.last_mut() {
            let cur_pc = frame.pc.saturating_sub(1) as u32;

            // First check if an `always` block covers `cur_pc` inside this frame.
            if let Some((always_idx, always_pc, after_pc)) =
                find_enclosing_always(&frame.chunk, cur_pc)
            {
                if let Some(ref err) = pending_err
                    && !matches!(
                        err,
                        VmError::Exit(_) | VmError::Aborted(_) | VmError::Control(_)
                    )
                {
                    let msg = format_vm_err(state, err);
                    let _ = osh_sys::write_all_fd(world, osh_core::Fd::STDERR, &msg);
                    pending_err = Some(VmError::Aborted(ExitStatus::FAILURE));
                    set_last_err_aborted(true);
                }
                self.unwind_inner_entries_before(frame, cur_pc, Some(always_idx), state, world)?;
                let saved_status = state.last_status;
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
                    self.unwind_frame_to_depths(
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
                    self.unwind_frame_to_depths(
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
                    let _ = self.cleanup_finished_frame(finished, state, world, host)?;
                    if was_fn && state.hot_opt(osh_state::HotOptions::LOCAL_LOOPS) {
                        crate::vm::diag::write_diag_stderr(
                            state,
                            world,
                            None,
                            b"`break' active at end of function scope",
                        );
                        state.last_status = ExitStatus::SUCCESS;
                        return Ok(());
                    }
                    flow = ControlFlow::Break(levels);
                    if frames.is_empty() {
                        return Err(VmError::Control(flow));
                    }
                    continue;
                }
                ControlFlow::Continue(levels) => {
                    let finished = frames.pop().expect("active frame");
                    let was_fn = finished.is_function;
                    unwind_inner_entries_before_drop(&finished, cur_pc, state);
                    let _ = self.cleanup_finished_frame(finished, state, world, host)?;
                    if was_fn && state.hot_opt(osh_state::HotOptions::LOCAL_LOOPS) {
                        crate::vm::diag::write_diag_stderr(
                            state,
                            world,
                            None,
                            b"`continue' active at end of function scope",
                        );
                        state.last_status = ExitStatus::SUCCESS;
                        return Ok(());
                    }
                    flow = ControlFlow::Continue(levels);
                    if frames.is_empty() {
                        return Err(VmError::Control(flow));
                    }
                    continue;
                }
                ControlFlow::Return(st) => {
                    let finished = frames.pop().expect("active frame");
                    let always_override = finished.always_stack.first().map(|outermost| {
                        if let Some(ref err) = outermost.pending_err {
                            if read_try_block_error(state) != Some(0) {
                                Err(err.clone())
                            } else {
                                Ok(ExitStatus::FAILURE)
                            }
                        } else {
                            Ok(outermost.saved_status)
                        }
                    });
                    unwind_inner_entries_before_drop(&finished, cur_pc, state);
                    let was_fn = finished.is_function;
                    let mut effective_st = match always_override {
                        Some(Err(err)) => {
                            let _ = self.cleanup_finished_frame(finished, state, world, host)?;
                            state.last_status = ExitStatus::FAILURE;
                            pending_err = Some(err);
                            is_runtime_err = true;
                            flow = ControlFlow::Normal;
                            if frames.is_empty() {
                                return Err(pending_err
                                    .take()
                                    .unwrap_or(VmError::Aborted(ExitStatus::FAILURE)));
                            }
                            continue;
                        }
                        Some(Ok(saved_st)) => saved_st,
                        None => st,
                    };
                    state.last_status = effective_st;
                    if was_fn
                        && state.policy.dialect == osh_core::DialectId::Zsh
                        && !effective_st.is_success()
                        && state.noerrexit == 0
                        && !state.zerr_already_fired
                        && has_zerr_trap(state)
                    {
                        let zerr_res = try_run_zerr_trap(state, world, host, effective_st);
                        match zerr_res {
                            Err(err) => {
                                let _ = self.cleanup_finished_frame(finished, state, world, host);
                                return Err(err);
                            }
                            Ok(Some(ControlFlow::Return(r))) => {
                                effective_st = r;
                                state.last_status = effective_st;
                            }
                            Ok(Some(ControlFlow::Exit(e))) => {
                                state.last_status = e;
                                let _ =
                                    self.cleanup_finished_frame(finished, state, world, host)?;
                                flow = ControlFlow::Exit(e);
                                if frames.is_empty() {
                                    return Err(VmError::Exit(state.last_status));
                                }
                                continue;
                            }
                            Ok(_) => {}
                        }
                    }
                    let trap_flow = self.cleanup_finished_frame(finished, state, world, host)?;
                    if let Some(tf) = trap_flow {
                        flow = tf;
                        continue;
                    }
                    state.last_status = effective_st;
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
                    set_last_err_aborted(false);
                    let finished = frames.pop().expect("active frame");
                    unwind_inner_entries_before_drop(&finished, cur_pc, state);
                    state.last_status = st;
                    let _ = self.cleanup_finished_frame(finished, state, world, host)?;
                    if frames.is_empty() {
                        return Err(VmError::Exit(state.last_status));
                    }
                    continue;
                }
                ControlFlow::Normal => {
                    let has_active_redir = !frame.saved_redirs.is_empty()
                        || frame
                            .caller_redirs_on_return
                            .as_ref()
                            .is_some_and(|r| !r.is_empty());
                    let will_run_zerr = !ran_err_zerr
                        && state.noerrexit == 0
                        && !state.zerr_already_fired
                        && has_zerr_trap(state);
                    if (has_active_redir || will_run_zerr)
                        && let Some(ref err) = pending_err
                        && !matches!(
                            err,
                            VmError::Exit(_) | VmError::Aborted(_) | VmError::Control(_)
                        )
                    {
                        let msg = format_vm_err(state, err);
                        let _ = osh_sys::write_all_fd(world, osh_core::Fd::STDERR, &msg);
                        pending_err = Some(VmError::Aborted(ExitStatus::FAILURE));
                        set_last_err_aborted(true);
                    }
                    let finished = frames.pop().expect("active frame");
                    unwind_inner_entries_before_drop(&finished, cur_pc, state);
                    let _ = self.cleanup_finished_frame(finished, state, world, host)?;
                    if is_runtime_err && !ran_err_zerr {
                        ran_err_zerr = true;
                        state.last_status = ExitStatus::FAILURE;
                        if state.noerrexit == 0 && !state.zerr_already_fired {
                            let saved_abort = peek_last_err_aborted();
                            if let Some(tf) =
                                try_run_zerr_trap(state, world, host, ExitStatus::FAILURE)?
                                && matches!(tf, ControlFlow::Exit(_))
                            {
                                flow = tf;
                                pending_err = None;
                                is_runtime_err = false;
                                if frames.is_empty() {
                                    return Err(VmError::Exit(state.last_status));
                                }
                                continue;
                            }
                            set_last_err_aborted(saved_abort);
                            state.last_status = ExitStatus::FAILURE;
                        }
                    }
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
        &mut self,
        mut frame: CallFrame,
        state: &mut ShellState,
        world: &mut W,
        host: &mut dyn EvalHost<W>,
    ) -> Result<Option<ControlFlow>, VmError> {
        let mut first_err: Option<VmError> = None;
        let mut trap_flow: Option<ControlFlow> = None;
        while let Some((saved, temps)) = frame.saved_redirs.pop() {
            if let Err(err) = saved.restore(state, world)
                && first_err.is_none()
            {
                first_err = Some(err);
            }
            self.cleanup_temp_files(state, world, temps);
        }
        self.cleanup_temp_files(state, world, frame.caller_temp_files);
        while frame.lexical_scopes > 0 {
            frame.lexical_scopes -= 1;
            let _ = state.scopes.pop_frame();
        }
        if frame.is_function {
            let exit_trap = state.func_exit_trap.take();
            let return_trap = state.traps.get(osh_state::TrapTrigger::Return).cloned();
            if state.policy.dialect == osh_core::DialectId::Bash
                && let Some(action) = return_trap
            {
                if frame.pc >= frame.chunk.ops.len()
                    && let Some(line) = state
                        .call_trace
                        .last()
                        .and_then(|call| call.callee)
                        .and_then(|name| state.functions.get(name))
                        .map(|entry| entry.source_line)
                        .filter(|&line| line > 0)
                {
                    state.current_lineno = line;
                }
                match crate::vm::traps::run_return_trap(action, state, world, host) {
                    Ok(tf) => trap_flow = tf,
                    Err(err) if first_err.is_none() => first_err = Some(err),
                    Err(_) => {}
                }
            }
            if state.policy.dialect != osh_core::DialectId::Zsh {
                // The call fails on its own, after the command in the function.
                state.zerr_already_fired = false;
            }
            let _ = state.pop_function_frame();
            state.traps.restore_uninherited(frame.uninherited_traps);
            if let Some(trap) = exit_trap {
                let mut should_run = true;
                if matches!(trap, osh_state::FuncExitTrap::Fn(_))
                    && let Some(sym) = state.interner.lookup(b"TRAPEXIT")
                {
                    should_run = state.functions_mut().remove(sym).is_some();
                }
                if should_run {
                    match run_func_exit_trap(trap, state, world, host) {
                        Ok(tf) => trap_flow = tf,
                        Err(err) if first_err.is_none() => first_err = Some(err),
                        Err(_) => {}
                    }
                }
                if let Some(outer) = match state.func_exit_trap {
                    Some(osh_state::FuncExitTrap::Fn(ref outer)) => {
                        Some(std::sync::Arc::clone(outer))
                    }
                    _ => None,
                } && let Some(sym) = state.interner.lookup(b"TRAPEXIT")
                {
                    state.functions_mut().insert_entry(sym, outer);
                }
            }
        }
        if let Some(prev_getopts) = frame.saved_optind {
            restore_zsh_getopts(state, prev_getopts);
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
            && let Err(err) = caller_redirs.restore(state, world)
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
        &mut self,
        frames: &mut Vec<CallFrame>,
        state: &mut ShellState,
        world: &mut W,
        host: &mut dyn EvalHost<W>,
    ) {
        while let Some(frame) = frames.pop() {
            let _ = self.cleanup_finished_frame(frame, state, world, host);
        }
    }

    fn unwind_inner_entries_before<W: OsWorld>(
        &mut self,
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
                    if let Some((saved, temps)) = frame.saved_redirs.pop() {
                        let res = saved.restore(state, world);
                        self.cleanup_temp_files(state, world, temps);
                        res?;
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
        &mut self,
        frame: &mut CallFrame,
        redir_depth: usize,
        lexical_depth: usize,
        case_depth: usize,
        state: &mut ShellState,
        world: &mut W,
    ) -> Result<(), VmError> {
        while frame.saved_redirs.len() > redir_depth {
            if let Some((saved, temps)) = frame.saved_redirs.pop() {
                let res = saved.restore(state, world);
                self.cleanup_temp_files(state, world, temps);
                res?;
            }
        }
        while frame.lexical_scopes > lexical_depth {
            frame.lexical_scopes -= 1;
            let _ = state.scopes.pop_frame();
        }
        frame.case_stack.truncate(case_depth);
        Ok(())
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

pub(crate) fn save_zsh_getopts_for_call(
    vm: &mut crate::vm::ShellVm,
    state: &mut ShellState,
    dialect: osh_core::DialectId,
) -> Option<(Option<Value>, Option<Value>)> {
    if dialect != osh_core::DialectId::Zsh {
        return None;
    }
    let mode = state.policy.scope_mode;
    let saved_optind = vm.lookup_optind_sym(&state.interner).and_then(|sym| {
        let prev = state.scopes.get(sym, mode).and_then(|s| s.value.clone())?;
        let _ = state
            .scopes
            .set_var(sym, Value::Integer(1), AssignScope::Default, &state.policy);
        Some(prev)
    });
    let saved_off = vm.lookup_getopts_off_sym(&state.interner).and_then(|sym| {
        let prev = state.scopes.get(sym, mode).and_then(|s| s.value.clone())?;
        let _ = state.scopes.unset_var(sym, mode);
        Some(prev)
    });
    Some((saved_optind, saved_off))
}

fn restore_zsh_getopts(
    state: &mut ShellState,
    (prev_optind, prev_off): (Option<Value>, Option<Value>),
) {
    let mode = state.policy.scope_mode;
    if let Some(sym) = state.interner.lookup(b"OPTIND") {
        let _ = match prev_optind {
            Some(v) => state
                .scopes
                .set_var(sym, v, AssignScope::Default, &state.policy),
            None => state.scopes.unset_var(sym, mode).map(|_| ()),
        };
    }
    if let Some(sym) = state.interner.lookup(b"__osh_getopts_off") {
        if let Some(v) = prev_off {
            let _ = state
                .scopes
                .set_var(sym, v, AssignScope::Global, &state.policy);
            if let Some(fi) = state.scopes.frames.first_mut()
                && let Some(si) = fi.find_slot(sym)
                && let osh_state::ScopeCell::Slot(ref mut slot) = fi.slots[si]
            {
                slot.flags |= osh_state::VarFlags::HIDE;
            }
        } else {
            let _ = state.scopes.unset_var(sym, mode);
        }
    }
}

pub(super) fn is_tail_exit_op(
    op: crate::bytecode::Op,
    frames: &[CallFrame],
    state: &ShellState,
) -> bool {
    use crate::bytecode::Op;
    if !matches!(op, Op::ExecSimple(_) | Op::ExecSubshell(_))
        || frames.len() != 1
        || state.interactive
        || !state.traps.is_empty()
        || !state.active_trap_fns.is_empty()
        || state.func_exit_trap.is_some()
        || !state.hooks.zshexit.is_empty()
        || state.eval_context.len() > 1
        || state
            .eval_context
            .first()
            .is_some_and(|t| !matches!(t.as_bytes(), b"cmdarg" | b"toplevel"))
        || state
            .interner
            .lookup(b"zshexit")
            .is_some_and(|s| state.functions.contains(s))
    {
        return false;
    }
    let f = &frames[0];
    !f.is_function
        && f.always_stack.is_empty()
        && f.loop_stack.is_empty()
        && f.lexical_scopes == 0
        && f.chunk.ops[f.pc..].iter().all(|o| {
            matches!(
                o,
                Op::Nop | Op::RecordSinglePipeStatus | Op::ReturnFrame | Op::SuppressErrLeave
            )
        })
}

/// Returns `true` when `ARGV0=` is active (Zsh dialect only) and present in `envp`.
pub(crate) fn needs_zsh_argv0_strip(state: &ShellState, envp: &[osh_core::NulFreeBytes]) -> bool {
    state.policy.dialect == osh_core::DialectId::Zsh
        && state.interner.lookup(b"ARGV0").is_some()
        && envp.iter().any(|e| e.as_bytes().starts_with(b"ARGV0="))
}

/// Extracts and strips `ARGV0=` (Zsh only) and optionally decrements `SHLVL=` for spawned children.
/// Returns `(argv0_override, optional_modified_envp)` without allocating on the common path.
pub(crate) fn prepare_child_env_and_argv0(
    state: &ShellState,
    envp: &[osh_core::NulFreeBytes],
    decrement_shlvl: bool,
) -> (
    Option<osh_core::SmallBytes>,
    Option<Vec<osh_core::NulFreeBytes>>,
) {
    let has_argv0 = needs_zsh_argv0_strip(state, envp);
    if !has_argv0 && !decrement_shlvl {
        return (None, None);
    }
    let mut owned = envp.to_vec();
    let argv0 = adjust_owned_child_env(state, &mut owned, decrement_shlvl);
    (argv0, Some(owned))
}

/// Strips `ARGV0=` (Zsh only, returning its value) and optionally decrements `SHLVL=` in-place.
pub(crate) fn adjust_owned_child_env(
    state: &ShellState,
    envp: &mut Vec<osh_core::NulFreeBytes>,
    decrement_shlvl: bool,
) -> Option<osh_core::SmallBytes> {
    let strip_argv0 = state.policy.dialect == osh_core::DialectId::Zsh;
    if !strip_argv0 && !decrement_shlvl {
        return None;
    }
    let mut argv0 = None;
    let mut i = 0usize;
    while i < envp.len() {
        let b = envp[i].as_bytes();
        if strip_argv0 && let Some(val) = b.strip_prefix(b"ARGV0=") {
            argv0 = Some(osh_core::SmallBytes::from_slice(val));
            envp.remove(i);
            continue;
        }
        if decrement_shlvl
            && let Some(val) = b.strip_prefix(b"SHLVL=")
            && let Ok(s) = std::str::from_utf8(val)
            && let Ok(n) = s.trim().parse::<i64>()
            && let Ok(updated) =
                osh_core::NulFreeBytes::new(format!("SHLVL={}", n.saturating_sub(1)))
        {
            envp[i] = updated;
        }
        i += 1;
    }
    argv0
}
