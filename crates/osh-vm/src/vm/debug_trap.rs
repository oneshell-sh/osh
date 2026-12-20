//! The `DEBUG` trap, and the current command that it can ask for.
//!
//! Zsh runs the trap around sublists, for which the bytecode has hooks. Bash runs it before each
//! command, which the operation itself shows.

use std::sync::Arc;

use osh_core::{DialectId, ExitStatus, SmallBytes};
use osh_hir::bash_text::CommandPart;
use osh_hir::{AssignScope, HirUnit, Stmt, StmtId, format_zsh_stmt};
use osh_state::{OptId, ShellState, TrapAction, TrapTrigger, Value};
use osh_sys::OsWorld;

use crate::bytecode::{BytecodeChunk, Op, UnwindKind};
use crate::error::{ControlFlow, VmError};
use crate::traits::{BuiltinDispatcher, EvalHost};
use crate::vm::step::special::loop_of_iterator;
use crate::vm::traps::{SIG_DEBUG, run_trap_text, signal_arg};
use crate::vm::{CallFrame, ExecCtx, IterState, ShellVm};

/// Returns what Bash calls the command at `pc` of `frame`, if a command starts there.
fn command_at(frame: &CallFrame, chunk: &BytecodeChunk, pc: usize) -> Option<CommandPart> {
    Some(match chunk.ops[pc] {
        Op::ExecSimple(stmt) | Op::ExecDecl(stmt) | Op::Flow(stmt) => CommandPart::Whole(stmt),
        Op::ExecArithCmd(expr) | Op::ForArith { expr, .. } => CommandPart::Arith(expr),
        Op::ExecCondCmd(expr) => CommandPart::Cond(expr),
        Op::CaseInit(word) => CommandPart::CaseHead(word),
        Op::ForInNext { .. } | Op::SelectNext { .. } => {
            let goes_on = match frame.iter_stack.last()? {
                IterState::ForIn { items, idx } => *idx < items.len(),
                IterState::Select {
                    items,
                    printed_menu,
                } => !items.is_empty() && !printed_menu,
                IterState::Repeat { .. } => false,
            };
            CommandPart::LoopHead(loop_of_iterator(pc + 1, chunk).filter(|_| goes_on)?)
        }
        _ => return None,
    })
}

/// Moves `frame` past the command at `pc`, which a `DEBUG` trap has turned down.
fn skip_command(frame: &mut CallFrame, chunk: &BytecodeChunk, pc: usize) {
    frame.pc = match chunk.ops[pc] {
        Op::ForInNext { .. } => {
            if let Some(IterState::ForIn { idx, .. }) = frame.iter_stack.last_mut() {
                *idx += 1;
            }
            pc
        }
        Op::ForArith {
            is_cond: true,
            exit_pc,
            ..
        }
        | Op::SelectNext { exit_pc, .. } => exit_pc as usize,
        Op::CaseInit(_) => chunk
            .unwind
            .iter()
            .find(|entry| {
                entry.start_pc as usize == pc + 1 && matches!(entry.kind, UnwindKind::PopCase)
            })
            .map_or(pc + 1, |entry| entry.end_pc as usize + 1),
        _ => pc + 1,
    };
}

/// Runs the `DEBUG` trap of Bash, if there is one. With `shopt -s extdebug`, a trap that fails
/// turns the command down.
fn run_bash_debug_trap<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<DebugTrapOutcome, VmError> {
    if state.core.trap_run.is_running(TrapTrigger::Debug) {
        return Ok(DebugTrapOutcome::Continue);
    }
    let Some(TrapAction::Run { source, dialect }) =
        state.core.traps.get(TrapTrigger::Debug).cloned()
    else {
        return Ok(DebugTrapOutcome::Continue);
    };
    let before = state.core.last_status;
    let status = match run_trap_text(state, world, host, TrapTrigger::Debug, dialect, &source) {
        Ok(status) => status,
        Err(VmError::Exit(status)) => {
            return Ok(DebugTrapOutcome::Flow(ControlFlow::Exit(status)));
        }
        Err(VmError::Control(flow)) => return Ok(DebugTrapOutcome::Flow(flow)),
        Err(err) => return Err(err),
    };
    state.core.last_status = before;
    if status.is_success() || state.get_bash_shopt("extdebug") != Some(true) {
        return Ok(DebugTrapOutcome::Continue);
    }
    if status == ExitStatus(2) && !state.core.call_trace.is_empty() {
        return Ok(DebugTrapOutcome::Flow(ControlFlow::Return(status)));
    }
    state.core.last_status = ExitStatus::SUCCESS;
    Ok(DebugTrapOutcome::Skip)
}

fn is_simple(unit: &HirUnit, stmt: StmtId) -> bool {
    matches!(
        unit.stmt(stmt),
        Some((Stmt::Simple(_) | Stmt::DeclCmd(_), _))
    )
}

/// Runs the `DEBUG` trap of Bash for the simple commands that `stmt` is about to start in child
/// processes: the stages of a pipeline, or a command in the background.
pub(super) fn announce_children<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &Arc<HirUnit>,
    stmt: StmtId,
    is_async: bool,
) -> Result<(), VmError> {
    if ctx.state.core.options.dialect == DialectId::Zsh || !tracks_commands(ctx.state) {
        return Ok(());
    }
    let stages = match unit.stmt(stmt) {
        Some((Stmt::Pipeline { stages, .. }, _)) if stages.len() > 1 => {
            let stays = !is_async && ctx.state.core.options.lastpipe();
            &stages[..stages.len() - usize::from(stays)]
        }
        _ if is_async => &[stmt],
        _ => return Ok(()),
    };
    for &stage in stages.iter().filter(|&&stage| is_simple(unit, stage)) {
        let part = CommandPart::Whole(stage);
        ctx.state.core.trap_run.set_command(unit, part);
        if let DebugTrapOutcome::Flow(flow) = run_bash_debug_trap(ctx.state, ctx.world, ctx.host)? {
            return Err(VmError::Control(flow));
        }
    }
    Ok(())
}

/// Says in a child process that [`announce_children`] has taken care of its command.
pub(super) fn enter_child(state: &mut ShellState, unit: &HirUnit, stmt: StmtId) {
    state.core.trap_run.is_announced =
        state.core.traps.get(TrapTrigger::Debug).is_some() && is_simple(unit, stmt);
}

fn tracks_commands(state: &ShellState) -> bool {
    state.core.trap_run.names_command || !state.core.traps.is_empty()
}

impl ShellVm {
    /// Does what comes before the operation at `pc`: in Bash, it makes the command the current
    /// one, and in both shells it runs the `DEBUG` trap.
    ///
    /// Returns whether the operation must not run.
    pub(super) fn before_op<W: OsWorld>(
        &mut self,
        frames: &mut Vec<CallFrame>,
        chunk: &Arc<BytecodeChunk>,
        pc: usize,
        state: &mut ShellState,
        world: &mut W,
        host: &mut dyn EvalHost<W>,
    ) -> Result<bool, VmError> {
        let outcome = if state.core.options.dialect == DialectId::Zsh {
            if !state.core.options.get(OptId::DebugBeforeCmd) || !has_debug_trap(state) {
                return Ok(false);
            }
            let Some(hook) = chunk.debug_before_at(pc as u32) else {
                return Ok(false);
            };
            let (unit, line) = (&chunk.unit, hook.lineno);
            let outcome = run_zsh_debug_trap(state, world, host, unit, hook.stmt, line, true);
            if matches!(outcome, Ok(DebugTrapOutcome::Skip)) {
                frames.last_mut().expect("active frame").pc = hook.end_pc as usize;
            }
            outcome
        } else {
            if !tracks_commands(state) {
                return Ok(false);
            }
            self.before_bash_op(frames, chunk, pc, state, world, host)
        };
        match outcome {
            Ok(DebugTrapOutcome::Continue) => Ok(false),
            Ok(DebugTrapOutcome::Skip) => Ok(true),
            Ok(DebugTrapOutcome::Flow(flow)) => {
                self.unwind_or_drain(frames, flow, None, state, world, host)?;
                Ok(true)
            }
            Err(err) => {
                self.drain_all_frames(frames, state, world, host);
                Err(err)
            }
        }
    }

    fn before_bash_op<W: OsWorld>(
        &mut self,
        frames: &mut [CallFrame],
        chunk: &Arc<BytecodeChunk>,
        pc: usize,
        state: &mut ShellState,
        world: &mut W,
        host: &mut dyn EvalHost<W>,
    ) -> Result<DebugTrapOutcome, VmError> {
        let frame = frames.last_mut().expect("active frame");
        if pc == 0 && frame.is_function && state.core.traps.get(TrapTrigger::Debug).is_some() {
            let function = state.core.call_trace.last().and_then(|call| call.callee);
            let first_line = state.core.current_lineno;
            if let Some(entry) = function.and_then(|name| state.core.functions.get(name)) {
                let body_line = chunk
                    .unit
                    .stmt(entry.root)
                    .and_then(|(_, span)| self.file_line_at_offset_cached(&chunk.unit, span.start));
                state.core.current_lineno = body_line.unwrap_or(entry.source_line);
            }
            let outcome = run_bash_debug_trap(state, world, host)?;
            state.core.current_lineno = first_line;
            match outcome {
                DebugTrapOutcome::Continue => {}
                DebugTrapOutcome::Skip => {
                    frame.pc = chunk.ops.len();
                    return Ok(outcome);
                }
                DebugTrapOutcome::Flow(_) => return Ok(outcome),
            }
        }
        let Some(part) = command_at(frame, chunk, pc) else {
            return Ok(DebugTrapOutcome::Continue);
        };
        state.core.trap_run.set_command(&chunk.unit, part);
        if std::mem::take(&mut state.core.trap_run.is_announced) {
            return Ok(DebugTrapOutcome::Continue);
        }
        let outcome = run_bash_debug_trap(state, world, host)?;
        if matches!(outcome, DebugTrapOutcome::Skip) {
            skip_command(frame, chunk, pc);
        }
        Ok(outcome)
    }

    /// Runs the `DEBUG` trap of Zsh if a sublist ends at `pc`.
    pub(super) fn handle_debug_after<W: OsWorld>(
        &mut self,
        frames: &mut Vec<CallFrame>,
        chunk: &BytecodeChunk,
        pc: u32,
        state: &mut ShellState,
        world: &mut W,
        host: &mut dyn EvalHost<W>,
    ) -> Result<(), VmError> {
        if state.core.options.dialect != DialectId::Zsh
            || !has_debug_trap(state)
            || state.core.options.get(OptId::DebugBeforeCmd)
        {
            return Ok(());
        }
        let Some(hook) = chunk.debug_after_at(pc) else {
            return Ok(());
        };
        match run_zsh_debug_trap(
            state,
            world,
            host,
            &chunk.unit,
            hook.stmt,
            hook.lineno,
            false,
        ) {
            Ok(DebugTrapOutcome::Flow(flow)) => {
                self.unwind_or_drain(frames, flow, None, state, world, host)
            }
            Ok(_) => Ok(()),
            Err(err) => {
                self.drain_all_frames(frames, state, world, host);
                Err(err)
            }
        }
    }
}

/// Outcome of executing a Zsh `DEBUG` trap before or after a sublist.
#[derive(Debug)]
enum DebugTrapOutcome {
    Continue,
    Skip,
    Flow(ControlFlow),
}

/// Fast O(1) check for whether a `DEBUG` trap (`trap '...' DEBUG` or `TRAPDEBUG`) is active.
#[inline]
pub(crate) fn has_debug_trap(state: &ShellState) -> bool {
    (!state.core.traps.is_empty() && state.core.traps.get(TrapTrigger::Debug).is_some())
        || (!state.core.active_trap_fns.is_empty()
            && state
                .core
                .interner
                .lookup(b"TRAPDEBUG")
                .is_some_and(|sym| state.core.active_trap_fns.contains(&sym)))
}

/// Runs the active Zsh `DEBUG` trap for `stmt_id` at `lineno`, setting `ZSH_DEBUG_CMD` and
/// honoring `DEBUG_BEFORE_CMD`, `setopt errexit` skip-command semantics, and forced `return`.
fn run_zsh_debug_trap<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
    unit: &HirUnit,
    stmt_id: StmtId,
    lineno: u32,
    before_cmd: bool,
) -> Result<DebugTrapOutcome, VmError> {
    let saved_trap_cmd = state.core.traps.remove(TrapTrigger::Debug);
    let trap_fn_sym = state.core.interner.lookup(b"TRAPDEBUG").filter(|sym| {
        state.core.active_trap_fns.contains(sym) && state.core.functions.contains(*sym)
    });
    if saved_trap_cmd.is_none() && trap_fn_sym.is_none() {
        return Ok(DebugTrapOutcome::Continue);
    }
    if let Some(sym) = trap_fn_sym {
        state.core.active_trap_fns.retain(|&s| s != sym);
    }

    let saved_status = state.core.last_status;
    let saved_lineno = state.core.current_lineno;
    let prev_errexit = state.core.options.get(OptId::ErrExit);
    let prev_noerr = state.core.noerrexit;
    let prev_noerrret = state.core.noerrreturn;
    state.core.current_lineno = lineno;
    state.core.noerrexit += 1;
    state.core.noerrreturn += 1;

    // Set `ZSH_DEBUG_CMD` for the duration of the DEBUG trap.
    let debug_cmd_sym = state.intern_str("ZSH_DEBUG_CMD");
    let prev_debug_cmd = state
        .core
        .scopes
        .get(debug_cmd_sym)
        .and_then(|slot| slot.value.clone());
    let cmd_text = format_zsh_stmt(unit, stmt_id, &state.core.interner);
    let policy_snap = state.core.options;
    let _ = state.core.scopes.set_var(
        debug_cmd_sym,
        Value::Scalar(SmallBytes::from(cmd_text)),
        AssignScope::Default,
        &policy_snap,
    );

    let mut skip_cmd = false;
    let eval_res = if let Some(TrapAction::Run {
        ref source,
        dialect,
    }) = saved_trap_cmd
    {
        if source.is_empty() {
            Ok(None)
        } else {
            match run_trap_text(state, world, host, TrapTrigger::Debug, dialect, source) {
                Ok(_) => {
                    if before_cmd && !prev_errexit && state.core.options.get(OptId::ErrExit) {
                        state.core.options.set(osh_core::OptId::ErrExit, false);
                        skip_cmd = true;
                    }
                    Ok(None)
                }
                Err(VmError::Control(ControlFlow::Return(r))) => Ok(Some(ControlFlow::Return(r))),
                Err(VmError::Exit(e) | VmError::Control(ControlFlow::Exit(e))) => {
                    Ok(Some(ControlFlow::Exit(e)))
                }
                Err(e) => Err(e),
            }
        }
    } else if trap_fn_sym.is_some() {
        match host.call_function(state, world, b"TRAPDEBUG", &[signal_arg(SIG_DEBUG)]) {
            Ok(fn_st) => {
                if before_cmd && !fn_st.is_success() {
                    skip_cmd = true;
                }
                Ok(None)
            }
            Err(VmError::Control(ControlFlow::Return(r))) => {
                if before_cmd && !r.is_success() {
                    skip_cmd = true;
                    Ok(None)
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

    // Restore `ZSH_DEBUG_CMD`, `noerrexit`, `LINENO`, and re-arm the DEBUG trap if unchanged.
    match prev_debug_cmd {
        Some(val) => {
            let pol = state.core.options;
            let _ = state
                .core
                .scopes
                .set_var(debug_cmd_sym, val, AssignScope::Default, &pol);
        }
        None => {
            let _ = state.core.scopes.unset_var(debug_cmd_sym);
        }
    }
    state.core.noerrexit = prev_noerr;
    state.core.noerrreturn = prev_noerrret;
    state.core.current_lineno = saved_lineno;
    if let Some(cmd) = saved_trap_cmd
        && state.core.traps.get(TrapTrigger::Debug).is_none()
    {
        state.core.traps.set(TrapTrigger::Debug, cmd);
    }
    if let Some(sym) = trap_fn_sym
        && state.core.functions.contains(sym)
        && !state.core.active_trap_fns.contains(&sym)
    {
        state.core.active_trap_fns.push(sym);
    }

    match eval_res {
        Ok(Some(flow @ (ControlFlow::Return(st) | ControlFlow::Exit(st)))) => {
            state.core.last_status = st;
            Ok(DebugTrapOutcome::Flow(flow))
        }
        Ok(Some(flow)) => {
            state.core.last_status = saved_status;
            Ok(DebugTrapOutcome::Flow(flow))
        }
        Ok(None) => {
            if skip_cmd {
                state.core.last_status = ExitStatus::FAILURE;
                Ok(DebugTrapOutcome::Skip)
            } else {
                state.core.last_status = saved_status;
                Ok(DebugTrapOutcome::Continue)
            }
        }
        Err(e) => {
            state.core.last_status = saved_status;
            Err(e)
        }
    }
}
