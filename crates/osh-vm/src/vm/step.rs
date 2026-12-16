//! Bytecode opcode dispatch step for [`crate::ShellVm`].

mod nullcmd;
mod special;

use std::sync::Arc;

use osh_core::{DialectId, ExitStatus};
use osh_hir::{FlowControl, LoopStmt, Stmt};
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::{ScopeFrame, ScopeKind, ShellState, Value, VarFlags};
use osh_sys::OsWorld;

use crate::arith::coerce_scalar_to_arith;
use crate::bytecode::{BytecodeChunk, Op};
use crate::cond::eval_cond_status;
use crate::error::{ControlFlow, VmError};
use crate::expand::{expand_word_fields, expand_word_pattern, expand_word_scalar};
use crate::redir::apply_redirs;
use crate::traits::{BuiltinDispatcher, EvalHost};
use crate::vm::exec::{SimpleOutcome, exec_simple_cmd, poll_signal_traps};
use crate::vm::pipeline::{exec_async, exec_pipeline, exec_subshell, negate_status};
use crate::vm::step::special::{
    exec_call_anon, exec_def_func, run_arith_op, step_for_in_next, step_select_next,
    try_exec_special_simple_cmd,
};
use crate::vm::traps::check_err_action;
use crate::vm::unwind::{cleanup_finished_frame, read_try_block_error, set_try_block_error};
use crate::vm::{ActiveCase, ActiveLoop, CallFrame, ExecCtx, IterState, PendingAlways, ShellVm};

impl ShellVm {
    #[expect(
        clippy::too_many_arguments,
        reason = "VM dispatch keeps disjoint borrows explicit without per-op heap allocations"
    )]
    pub(super) fn execute_op<W: OsWorld, B: BuiltinDispatcher<W>>(
        &mut self,
        frames: &mut Vec<CallFrame>,
        chunk: &Arc<BytecodeChunk>,
        op: Op,
        state: &mut ShellState,
        world: &mut W,
        builtins: &mut B,
        host: &mut dyn EvalHost<W>,
    ) -> Result<ControlFlow, VmError> {
        let unit = &chunk.unit;
        match op {
            Op::Nop => Ok(ControlFlow::Normal),
            Op::SetStatus(st) => {
                state.last_status = st;
                Ok(ControlFlow::Normal)
            }
            Op::PushRedirs(idx) => {
                let redirs = &chunk.redir_lists[idx as usize];
                self.push_proc_sub_scope();
                let res = {
                    let mut ctx = ExecCtx {
                        state,
                        world,
                        builtins,
                        host,
                        vm: self,
                    };
                    apply_redirs(&mut ctx, unit, redirs)
                };
                let psubs = self.pop_proc_sub_scope();
                let mut saved = match res {
                    Ok(s) => s,
                    Err(err) => {
                        Self::cleanup_proc_subs(world, psubs);
                        return Err(err);
                    }
                };
                saved.extend_proc_subs(psubs);
                frames
                    .last_mut()
                    .expect("active frame")
                    .saved_redirs
                    .push(saved);
                Ok(ControlFlow::Normal)
            }
            Op::PopRedirs => {
                if let Some(saved) = frames.last_mut().expect("active frame").saved_redirs.pop() {
                    saved.restore(world)?;
                }
                Ok(ControlFlow::Normal)
            }
            Op::PushLexicalScope => {
                state
                    .scopes
                    .push_frame(ScopeFrame::new(ScopeKind::LexicalBlock));
                frames.last_mut().expect("active frame").lexical_scopes += 1;
                Ok(ControlFlow::Normal)
            }
            Op::PopLexicalScope => {
                let frame = frames.last_mut().expect("active frame");
                if frame.lexical_scopes > 0 {
                    frame.lexical_scopes -= 1;
                    let _ = state.scopes.pop_frame();
                }
                Ok(ControlFlow::Normal)
            }
            Op::ExecSimple(stmt_id) => {
                let mut ctx = ExecCtx {
                    state,
                    world,
                    builtins,
                    host,
                    vm: self,
                };
                if let Some(_st) = try_exec_special_simple_cmd(&mut ctx, unit, stmt_id)? {
                    return check_err_action(state, world, host);
                }
                match exec_simple_cmd(&mut ctx, unit, stmt_id)? {
                    SimpleOutcome::Done(_st) => check_err_action(state, world, host),
                    SimpleOutcome::PushFunctionCall {
                        func_id,
                        func_name,
                        func_dialect,
                        func_traced,
                        func_trace_local,
                        sticky_emulation,
                        hir,
                        args,
                        saved_redirs,
                        has_temp_env,
                    } => {
                        let depth = frames.iter().filter(|f| f.is_function).count();
                        let max_depth = effective_funcnest(state);
                        if depth >= max_depth {
                            if has_temp_env {
                                let _ = state.scopes.pop_frame();
                            }
                            let _ = saved_redirs.restore(world);
                            let name_s = state
                                .interner
                                .try_resolve(func_name)
                                .map(|b| String::from_utf8_lossy(b).into_owned())
                                .unwrap_or_else(|| "osh".to_owned());
                            let msg = format!(
                                "{name_s}: maximum nested function level reached; increase FUNCNEST?\n"
                            );
                            let _ = crate::redir::write_all_fd(
                                world,
                                osh_core::Fd::STDERR,
                                msg.as_bytes(),
                            );
                            state.last_status = ExitStatus::FAILURE;
                            return Ok(ControlFlow::Normal);
                        }
                        let fn_chunk = self.get_or_compile_function(func_id, &hir)?;
                        if is_empty_stmt(&hir, hir.root) {
                            state.last_status = ExitStatus::SUCCESS;
                        }
                        let prev_xtrace = state.hot_opt(osh_state::HotOptions::XTRACE);
                        let prev_local = state.xtrace_local;
                        let saved_xtrace = if func_traced {
                            let _ = state.set_zsh_option("xtrace", true);
                            state.xtrace_local = func_trace_local;
                            Some((prev_xtrace, prev_local))
                        } else if prev_local {
                            let _ = state.set_zsh_option("xtrace", false);
                            state.xtrace_local = false;
                            Some((prev_xtrace, prev_local))
                        } else {
                            None
                        };
                        self.pipe_multio_in = false;
                        self.pipe_multio_out = false;
                        let caller_label = crate::vm::sticky::current_caller_label(state);
                        let call_line = state.current_lineno;
                        let fn_last_arg = args.last().cloned().or_else(|| {
                            ((func_name.0 as usize) < state.interner.len())
                                .then(|| state.interner.resolve_small(func_name).clone())
                        });
                        state.call_trace.push((caller_label, call_line));
                        state
                            .eval_context
                            .push(osh_core::SmallBytes::from("shfunc"));
                        state.push_function_frame(func_name, func_dialect, args);
                        let saved_sticky = crate::vm::sticky::apply_func_emulation(
                            state,
                            func_dialect,
                            sticky_emulation.as_deref(),
                        );
                        if func_dialect == DialectId::Zsh
                            && let Some(optind_sym) = state.interner.lookup(b"OPTIND")
                        {
                            let _ = state.scopes.declare_local(
                                optind_sym,
                                Some(Value::Integer(1)),
                                VarFlags::INTEGER,
                            );
                        }
                        let prev_lineno = state.current_lineno;
                        let saved_source_file = state
                            .functions
                            .get(func_name)
                            .and_then(|e| e.source_file.clone())
                            .map(|sf| state.current_source_file.replace(sf));
                        let mut call_frame =
                            CallFrame::new_function(fn_chunk, saved_redirs, has_temp_env);
                        call_frame.saved_xtrace = saved_xtrace;
                        call_frame.saved_lineno = Some(prev_lineno);
                        call_frame.saved_source_file = saved_source_file;
                        call_frame.saved_underscore = fn_last_arg;
                        call_frame.saved_sticky = saved_sticky;
                        call_frame.pushed_eval_context = true;
                        call_frame.pushed_call_trace = true;
                        frames.push(call_frame);
                        Ok(ControlFlow::Normal)
                    }
                }
            }
            Op::ExecPipeline(stmt_id) => {
                let mut ctx = ExecCtx {
                    state,
                    world,
                    builtins,
                    host,
                    vm: self,
                };
                let _ = exec_pipeline(&mut ctx, unit, stmt_id)?;
                check_err_action(state, world, host)
            }
            Op::RecordSinglePipeStatus => {
                state.pipestatus = vec![state.last_status];
                Ok(ControlFlow::Normal)
            }
            Op::ExecSubshell(body) => {
                let mut ctx = ExecCtx {
                    state,
                    world,
                    builtins,
                    host,
                    vm: self,
                };
                let _ = exec_subshell(&mut ctx, unit, body)?;
                check_err_action(state, world, host)
            }
            Op::ExecAsync { stmt, disown } => {
                let mut ctx = ExecCtx {
                    state,
                    world,
                    builtins,
                    host,
                    vm: self,
                };
                let _ = exec_async(&mut ctx, unit, stmt, disown)?;
                Ok(ControlFlow::Normal)
            }
            Op::ExecCoproc(stmt_id) => {
                if let Some((Stmt::Coproc { body, .. }, _)) = unit.stmt(stmt_id) {
                    let mut ctx = ExecCtx {
                        state,
                        world,
                        builtins,
                        host,
                        vm: self,
                    };
                    let _ = crate::vm::coproc::exec_coproc(&mut ctx, unit, *body)?;
                }
                Ok(ControlFlow::Normal)
            }
            Op::ExecArithCmd(arith_id) => {
                let mut ctx = ExecCtx {
                    state,
                    world,
                    builtins,
                    host,
                    vm: self,
                };
                run_arith_op(&mut ctx, unit, arith_id, true)?;
                check_err_action(state, world, host)
            }
            Op::ExecArithEval(arith_id) => {
                let mut ctx = ExecCtx {
                    state,
                    world,
                    builtins,
                    host,
                    vm: self,
                };
                run_arith_op(&mut ctx, unit, arith_id, false)?;
                Ok(ControlFlow::Normal)
            }
            Op::ExecCondCmd(cond_id) => {
                let mut ctx = ExecCtx {
                    state,
                    world,
                    builtins,
                    host,
                    vm: self,
                };
                crate::vm::xtrace::emit_xtrace_cond(&mut ctx, unit, cond_id);
                state.last_status = eval_cond_status(&mut ctx, unit, cond_id)?;
                check_err_action(state, world, host)
            }
            Op::DefFunc(stmt_id) => {
                exec_def_func(self, unit, stmt_id, state, world, builtins, host)?;
                Ok(ControlFlow::Normal)
            }
            Op::CallAnonFunc(stmt_id) => {
                self.pipe_multio_in = false;
                self.pipe_multio_out = false;
                exec_call_anon(self, frames, unit, stmt_id, state, world, builtins, host)?;
                Ok(ControlFlow::Normal)
            }
            Op::Jump(target) => {
                frames.last_mut().expect("active frame").pc = target as usize;
                Ok(ControlFlow::Normal)
            }
            Op::JumpIfZero(target) => {
                if state.last_status.is_success() {
                    frames.last_mut().expect("active frame").pc = target as usize;
                }
                Ok(ControlFlow::Normal)
            }
            Op::JumpIfNonZero(target) => {
                if !state.last_status.is_success() {
                    frames.last_mut().expect("active frame").pc = target as usize;
                }
                Ok(ControlFlow::Normal)
            }
            Op::NegateStatus => {
                state.last_status = negate_status(state.last_status);
                Ok(ControlFlow::Normal)
            }
            Op::SuppressErrEnter => {
                state.noerrexit = state.noerrexit.saturating_add(1);
                state.noerrreturn = state.noerrreturn.saturating_add(1);
                Ok(ControlFlow::Normal)
            }
            Op::SuppressErrLeave => {
                state.noerrexit = state.noerrexit.saturating_sub(1);
                state.noerrreturn = state.noerrreturn.saturating_sub(1);
                Ok(ControlFlow::Normal)
            }
            Op::LoopEnter {
                break_pc,
                continue_pc,
                ..
            } => {
                let frame = frames.last_mut().expect("active frame");
                let iter_depth = frame.iter_stack.len();
                let active = ActiveLoop {
                    break_pc,
                    continue_pc,
                    iter_depth,
                    continue_iter_depth: iter_depth,
                    redir_depth: frame.saved_redirs.len(),
                    lexical_depth: frame.lexical_scopes,
                    case_depth: frame.case_stack.len(),
                    ran_body: false,
                    last_body_status: ExitStatus::SUCCESS,
                };
                frame.loop_stack.push(active);
                Ok(ControlFlow::Normal)
            }
            Op::LoopMarkBody => {
                if let Some(lp) = frames
                    .last_mut()
                    .expect("active frame")
                    .loop_stack
                    .last_mut()
                {
                    lp.ran_body = true;
                }
                Ok(ControlFlow::Normal)
            }
            Op::LoopBackedge { loop_id, target_pc } => {
                self.exec_loop_backedge(
                    frames, chunk, loop_id, target_pc, state, world, builtins, host,
                )?;
                Ok(ControlFlow::Normal)
            }
            Op::LoopExit => {
                let frame = frames.last_mut().expect("active frame");
                if let Some(lp) = frame.loop_stack.pop() {
                    frame.iter_stack.truncate(lp.iter_depth);
                    state.last_status = if lp.ran_body {
                        lp.last_body_status
                    } else {
                        ExitStatus::SUCCESS
                    };
                }
                Ok(ControlFlow::Normal)
            }
            Op::ForInInit { stmt, .. } => {
                let (items_opt, empty_body) = match unit.stmt(stmt).map(|(s, _)| s) {
                    Some(Stmt::Loop(
                        LoopStmt::ForIn { items, body, .. } | LoopStmt::Select { items, body, .. },
                    )) => (
                        items.clone(),
                        matches!(unit.stmt(*body).map(|(s, _)| s), Some(Stmt::Empty)),
                    ),
                    _ => (None, false),
                };
                let expanded = match items_opt {
                    None => state.scopes.positional_params().to_vec(),
                    Some(words) => {
                        let mut out = Vec::with_capacity(words.len());
                        let mut ctx = ExecCtx {
                            state,
                            world,
                            builtins,
                            host,
                            vm: self,
                        };
                        for w in words {
                            out.extend(expand_word_fields(&mut ctx, unit, w)?);
                        }
                        out
                    }
                };
                if empty_body {
                    state.last_status = ExitStatus::SUCCESS;
                }
                let is_select = matches!(
                    unit.stmt(stmt).map(|(s, _)| s),
                    Some(Stmt::Loop(LoopStmt::Select { .. }))
                );
                let frame = frames.last_mut().expect("active frame");
                if is_select {
                    frame.iter_stack.push(IterState::Select {
                        items: expanded,
                        printed_menu: false,
                    });
                } else {
                    frame.iter_stack.push(IterState::ForIn {
                        items: expanded,
                        idx: 0,
                    });
                }
                let new_depth = frame.iter_stack.len();
                if let Some(lp) = frame.loop_stack.last_mut() {
                    lp.continue_iter_depth = new_depth;
                }
                Ok(ControlFlow::Normal)
            }
            Op::ForInNext { var, exit_pc } => {
                let frame = frames.last_mut().expect("active frame");
                step_for_in_next(frame, chunk, unit, state, var, exit_pc)?;
                Ok(ControlFlow::Normal)
            }
            Op::SelectNext { var, exit_pc } => {
                let frame = frames.last_mut().expect("active frame");
                step_select_next(frame, state, world, var, exit_pc)?;
                Ok(ControlFlow::Normal)
            }
            Op::RepeatInit { count_word } => {
                let count_val = {
                    let mut ctx = ExecCtx {
                        state,
                        world,
                        builtins,
                        host,
                        vm: self,
                    };
                    let raw = expand_word_scalar(&mut ctx, unit, count_word)?;
                    coerce_scalar_to_arith(&mut ctx, raw.as_bytes(), 0)?.to_int()
                };
                let remaining = if count_val > 0 { count_val as u64 } else { 0 };
                let frame = frames.last_mut().expect("active frame");
                frame.iter_stack.push(IterState::Repeat { remaining });
                let new_depth = frame.iter_stack.len();
                if let Some(lp) = frame.loop_stack.last_mut() {
                    lp.continue_iter_depth = new_depth;
                }
                Ok(ControlFlow::Normal)
            }
            Op::RepeatNext { exit_pc } => {
                let frame = frames.last_mut().expect("active frame");
                let take = match frame.iter_stack.last_mut() {
                    Some(IterState::Repeat { remaining }) if *remaining > 0 => {
                        *remaining -= 1;
                        true
                    }
                    _ => false,
                };
                if !take {
                    frame.pc = exit_pc as usize;
                }
                Ok(ControlFlow::Normal)
            }
            Op::CaseInit(scrutinee_word) => {
                let scrutinee = {
                    let mut ctx = ExecCtx {
                        state,
                        world,
                        builtins,
                        host,
                        vm: self,
                    };
                    expand_word_scalar(&mut ctx, unit, scrutinee_word)?
                };
                frames
                    .last_mut()
                    .expect("active frame")
                    .case_stack
                    .push(ActiveCase {
                        scrutinee,
                        matched: false,
                    });
                Ok(ControlFlow::Normal)
            }
            Op::CaseTestArm {
                stmt,
                arm_idx,
                next_test_pc,
            } => {
                self.op_case_test(
                    frames,
                    unit,
                    stmt,
                    arm_idx,
                    next_test_pc,
                    state,
                    world,
                    builtins,
                    host,
                )?;
                Ok(ControlFlow::Normal)
            }
            Op::CaseEnd => {
                if let Some(done) = frames.last_mut().expect("active frame").case_stack.pop()
                    && !done.matched
                {
                    state.last_status = ExitStatus::SUCCESS;
                }
                Ok(ControlFlow::Normal)
            }
            Op::EnterAlwaysNormal {
                always_pc,
                after_pc,
            } => {
                let saved_status = state.last_status;
                set_try_block_error(state, 0)?;
                let frame = frames.last_mut().expect("active frame");
                frame.always_stack.push(PendingAlways {
                    flow: ControlFlow::Normal,
                    pending_err: None,
                    saved_status,
                    after_pc,
                });
                frame.pc = always_pc as usize;
                Ok(ControlFlow::Normal)
            }
            Op::TryAlwaysEnd => {
                let frame = frames.last_mut().expect("active frame");
                let Some(pending) = frame.always_stack.pop() else {
                    return Ok(ControlFlow::Normal);
                };
                if let Some(err) = pending.pending_err {
                    if read_try_block_error(state) != Some(0) {
                        return Err(err);
                    }
                    state.last_status = ExitStatus::FAILURE;
                    frame.pc = pending.after_pc as usize;
                    return Ok(ControlFlow::Normal);
                }
                match pending.flow {
                    ControlFlow::Normal => {
                        state.last_status = pending.saved_status;
                        frame.pc = pending.after_pc as usize;
                        Ok(ControlFlow::Normal)
                    }
                    other => Ok(other),
                }
            }
            Op::Flow(stmt_id) => self.op_flow(unit, stmt_id, state, world, builtins, host),
            Op::Safepoint => {
                let mut ctx = ExecCtx {
                    state,
                    world,
                    builtins,
                    host,
                    vm: self,
                };
                poll_signal_traps(&mut ctx)?;
                Ok(ControlFlow::Normal)
            }
            Op::ReturnFrame => {
                let finished = frames.pop().expect("active frame");
                let was_fn = finished.is_function;
                let trap_flow = cleanup_finished_frame(finished, state, world, host)?;
                if let Some(tf) = trap_flow {
                    return Ok(tf);
                }
                if was_fn && !frames.is_empty() {
                    return check_err_action(state, world, host);
                }
                Ok(ControlFlow::Normal)
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "case arm pattern match requires frame stack and expansion context"
    )]
    fn op_case_test<W: OsWorld, B: BuiltinDispatcher<W>>(
        &mut self,
        frames: &mut [CallFrame],
        unit: &Arc<osh_hir::HirUnit>,
        stmt: osh_hir::StmtId,
        arm_idx: u32,
        next_test_pc: u32,
        state: &mut ShellState,
        world: &mut W,
        builtins: &mut B,
        host: &mut dyn EvalHost<W>,
    ) -> Result<(), VmError> {
        let patterns = match unit.stmt(stmt).map(|(s, _)| s) {
            Some(Stmt::Case { arms, .. }) => arms
                .get(arm_idx as usize)
                .map(|a| a.patterns.clone())
                .unwrap_or_default(),
            _ => Default::default(),
        };
        let scrutinee = frames
            .last()
            .and_then(|f| f.case_stack.last())
            .map(|c| c.scrutinee.clone())
            .unwrap_or_default();
        let opts = PatternOpts {
            extended_glob: state.syntax.extended_glob,
            ksh_glob: state.syntax.ksh_glob,
            nocase: state.policy.glob_nocase,
        };
        let mut matched = false;
        {
            let mut ctx = ExecCtx {
                state,
                world,
                builtins,
                host,
                vm: self,
            };
            for pat_word in patterns {
                let pat_bytes = expand_word_pattern(&mut ctx, unit, pat_word)?;
                let pat = compile_pattern_bytes(pat_bytes.as_bytes(), opts);
                if pat.is_match(scrutinee.as_bytes()) {
                    matched = true;
                    break;
                }
            }
        }
        let frame = frames.last_mut().expect("active frame");
        if matched {
            if let Some(top) = frame.case_stack.last_mut() {
                top.matched = true;
            }
        } else {
            frame.pc = next_test_pc as usize;
        }
        Ok(())
    }

    fn op_flow<W: OsWorld, B: BuiltinDispatcher<W>>(
        &mut self,
        unit: &Arc<osh_hir::HirUnit>,
        stmt_id: osh_hir::StmtId,
        state: &mut ShellState,
        world: &mut W,
        builtins: &mut B,
        host: &mut dyn EvalHost<W>,
    ) -> Result<ControlFlow, VmError> {
        let Some((Stmt::Flow(fc), _)) = unit.stmt(stmt_id) else {
            return Ok(ControlFlow::Normal);
        };
        let mut eval_opt_num = |w: Option<osh_hir::WordId>| -> Result<Option<i64>, VmError> {
            match w {
                Some(wid) => {
                    let mut ctx = ExecCtx {
                        state,
                        world,
                        builtins,
                        host,
                        vm: self,
                    };
                    let raw = expand_word_scalar(&mut ctx, unit, wid)?;
                    Ok(Some(
                        coerce_scalar_to_arith(&mut ctx, raw.as_bytes(), 0)?.to_int(),
                    ))
                }
                None => Ok(None),
            }
        };
        match fc {
            FlowControl::Return(w) => {
                let code = eval_opt_num(*w)?.map_or(state.last_status, |n| ExitStatus(n as i32));
                state.last_status = code;
                Ok(ControlFlow::Return(code))
            }
            FlowControl::Exit(w) => {
                let code =
                    eval_opt_num(*w)?.map_or(state.last_status, |n| ExitStatus((n & 0xff) as i32));
                state.last_status = code;
                Ok(ControlFlow::Exit(code))
            }
            FlowControl::Break(w) => {
                let levels = eval_opt_num(*w)?.unwrap_or(1).max(1) as u32;
                Ok(ControlFlow::Break(levels))
            }
            FlowControl::Continue(w) => {
                let levels = eval_opt_num(*w)?.unwrap_or(1).max(1) as u32;
                Ok(ControlFlow::Continue(levels))
            }
        }
    }
}

fn effective_funcnest(state: &ShellState) -> usize {
    if let Some(sym) = state.interner.lookup(b"FUNCNEST")
        && let Some(slot) = state.scopes.get(sym, state.policy.scope_mode)
        && let Some(ref val) = slot.value
    {
        let s = val.to_scalar_bytes(b' ');
        if let Ok(n) = std::str::from_utf8(s.as_bytes())
            .unwrap_or("")
            .trim()
            .parse::<i64>()
            && n >= 0
        {
            return n as usize;
        }
    }
    state.max_call_depth as usize
}

fn is_empty_stmt(unit: &osh_hir::HirUnit, id: osh_hir::StmtId) -> bool {
    match unit.stmt(id).map(|(s, _)| s) {
        Some(Stmt::Empty) => true,
        Some(Stmt::Block { body, redirs, .. }) if redirs.is_empty() => is_empty_stmt(unit, *body),
        _ => false,
    }
}
