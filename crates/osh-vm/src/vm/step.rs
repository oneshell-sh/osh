//! Bytecode opcode dispatch step for [`crate::ShellVm`].

mod anon;
mod decl;
pub(crate) mod exec_builtin;
pub(crate) mod keyword;
mod nullcmd;
pub(crate) mod special;

use std::sync::Arc;

use osh_core::ExitStatus;
use osh_hir::{HirUnit, LoopStmt, Stmt, StmtId};
use osh_pattern::PatternOpts;
use osh_state::ShellState;
use osh_sys::OsWorld;

use crate::arith::coerce_scalar_to_arith;
use crate::bytecode::{BytecodeChunk, Op};
use crate::cond::eval_cond_status;
use crate::error::{ControlFlow, VmError};
use crate::expand::{expand_word_fields, expand_word_pattern, expand_word_scalar};
use crate::traits::{BuiltinDispatcher, EvalHost};
use crate::vm::debug_trap::announce_children;
use crate::vm::diag::write_diag_stderr;
use crate::vm::exec::{SimpleOutcome, exec_simple_cmd, poll_signal_traps};
use crate::vm::pipeline::{exec_async, exec_pipeline, exec_subshell, negate_status};
use crate::vm::step::anon::exec_call_anon;
use crate::vm::step::exec_builtin::try_exec_special_simple_cmd;
use crate::vm::step::special::{
    exec_def_func, run_arith_cmd, run_for_clause, step_for_in_next, step_select_next,
};
use crate::vm::traps::check_err_action;
use crate::vm::unwind::{read_try_block_error, set_try_block_error};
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
        let saved_cmdstack = crate::vm::xtrace::maybe_enter_cmdstack(state, &chunk.unit, op);
        let unit = &chunk.unit;
        let res = (|| -> Result<ControlFlow, VmError> {
            match op {
                Op::Nop => Ok(ControlFlow::Normal),
                Op::SetStatus(st) => {
                    state.core.last_status = st;
                    Ok(ControlFlow::Normal)
                }
                Op::PushRedirs { idx, fail_target } => {
                    state.core.zerr_already_fired = false;
                    let redirs = &chunk.redir_lists[idx as usize];
                    self.push_proc_sub_scope_for_redirs(state, unit, redirs);
                    let res = {
                        let mut ctx = ExecCtx::new(state, world, builtins, host, self);
                        crate::redir::apply_redirs_unrestored(&mut ctx, unit, redirs)
                    };
                    let (psubs, temps) = self.pop_proc_sub_scope(state);
                    let mut saved = match res {
                        Ok(s) => s,
                        Err(boxed) => {
                            let (err, partial) = *boxed;
                            let ferr = crate::vm::diag::finish_redir_err(
                                self, state, world, unit, redirs, err, partial,
                            );
                            self.cleanup_proc_subs(state, world, (psubs, temps));
                            ferr?;
                            state.core.last_status = ExitStatus::FAILURE;
                            frames.last_mut().expect("active frame").pc = fail_target as usize;
                            return check_err_action(self, state, world, host);
                        }
                    };
                    saved.extend_proc_subs(psubs);
                    let frame = frames.last_mut().expect("active frame");
                    frame.saved_redirs.push((saved, temps));
                    Ok(ControlFlow::Normal)
                }
                Op::PopRedirs => {
                    let frame = frames.last_mut().expect("active frame");
                    if let Some((saved, temps)) = frame.saved_redirs.pop() {
                        let res = saved.restore(state, world);
                        self.cleanup_temp_files(state, world, temps);
                        res?;
                    }
                    Ok(ControlFlow::Normal)
                }
                Op::ExecSimple(stmt_id) => {
                    state.core.zerr_already_fired = false;
                    let mut ctx = ExecCtx::new(state, world, builtins, host, self);
                    if let Some(_st) = try_exec_special_simple_cmd(&mut ctx, unit, stmt_id)? {
                        record_simple_pipestatus(state, unit, stmt_id);
                        return check_err_action(self, state, world, host);
                    }
                    let outcome = match exec_simple_cmd(&mut ctx, unit, stmt_id) {
                        Ok(o) => o,
                        Err(VmError::Control(flow)) => {
                            if let Some(handled) =
                                nullcmd::maybe_handle_orphan_loop_flow(frames, state, world, flow)
                            {
                                return Ok(handled);
                            }
                            return Err(VmError::Control(flow));
                        }
                        Err(err) => return Err(err),
                    };
                    match outcome {
                        SimpleOutcome::Done(_st) => {
                            record_simple_pipestatus(state, unit, stmt_id);
                            check_err_action(self, state, world, host)
                        }
                        SimpleOutcome::PushFunctionCall {
                            entry,
                            args,
                            saved_redirs,
                            temp_files,
                            has_temp_env,
                        } => {
                            let (func_name, func_dialect) = (entry.name, entry.dialect);
                            let depth = current_function_depth(state);
                            let limit = effective_funcnest(self, state);
                            if depth >= limit {
                                if has_temp_env {
                                    let _ = state.core.scopes.pop_frame();
                                }
                                let _ = saved_redirs.restore(state, world);
                                self.cleanup_temp_files(state, world, temp_files);
                                let name_s = state
                                    .core
                                    .interner
                                    .try_resolve(func_name)
                                    .map_or("osh".into(), |b| String::from_utf8_lossy(b));
                                crate::vm::diag::write_funcnest_exceeded(
                                    state, world, &name_s, limit,
                                );
                                state.core.last_status = ExitStatus::FAILURE;
                                if state.core.options.dialect == osh_core::DialectId::Bash
                                    || func_dialect == osh_core::DialectId::Bash
                                {
                                    return Err(VmError::Aborted(ExitStatus::FAILURE));
                                }
                                return Ok(ControlFlow::Normal);
                            }
                            let compiled = match self.get_or_compile_function(
                                &entry,
                                Arc::make_mut(&mut state.core.interner),
                            ) {
                                Ok(c) => c,
                                Err(err) => {
                                    if has_temp_env {
                                        let _ = state.core.scopes.pop_frame();
                                    }
                                    let _ = saved_redirs.restore(state, world);
                                    self.cleanup_temp_files(state, world, temp_files);
                                    return Err(err);
                                }
                            };
                            let fn_chunk =
                                crate::vm::xtrace::adjust_braceless_fn_chunk(compiled, entry.root);
                            if is_empty_stmt(&fn_chunk.unit, entry.root) {
                                state.core.last_status = ExitStatus::SUCCESS;
                            }
                            let prev_xt = (
                                state.core.options.get(osh_core::OptId::Xtrace),
                                state.core.xtrace_local,
                            );
                            let saved_xtrace = if (entry.traced || prev_xt.1)
                                && func_dialect == osh_core::DialectId::Zsh
                            {
                                let _ = state.set_zsh_option("xtrace", entry.traced);
                                state.core.xtrace_local = entry.traced && entry.trace_local;
                                Some(prev_xt)
                            } else {
                                None
                            };
                            (self.pipe_multio_in, self.pipe_multio_out) = (false, false);
                            let fn_last_arg = args.last().cloned().or_else(|| {
                                ((func_name.0 as usize) < state.core.interner.len())
                                    .then(|| state.core.interner.resolve_small(func_name).clone())
                            });
                            crate::vm::sticky::push_call_site(state, Some(func_name));
                            state
                                .core
                                .eval_context
                                .push(osh_core::SmallBytes::from("shfunc"));
                            state.push_function_frame(func_name, func_dialect, args);
                            let saved_sticky = crate::vm::sticky::apply_func_emulation(
                                state,
                                func_dialect,
                                entry.sticky_emulation.as_deref(),
                            );
                            let saved_optind = crate::vm::unwind::save_zsh_getopts_for_call(
                                self,
                                state,
                                func_dialect,
                            );
                            let saved_source_file = entry
                                .source_file
                                .clone()
                                .map(|sf| state.core.current_source_file.replace(sf));
                            let mut cf =
                                CallFrame::new_function(fn_chunk, *saved_redirs, has_temp_env);
                            cf.caller_temp_files = temp_files;
                            (cf.saved_xtrace, cf.saved_lineno, cf.saved_source_file) = (
                                saved_xtrace,
                                Some(state.core.current_lineno),
                                saved_source_file,
                            );
                            (cf.saved_underscore, cf.saved_sticky, cf.saved_optind) =
                                (fn_last_arg, saved_sticky, saved_optind);
                            if state.core.options.dialect == osh_core::DialectId::Bash
                                && !state.core.traps.is_empty()
                            {
                                cf.uninherited_traps = state.take_uninherited_traps(entry.traced);
                            }
                            (cf.pushed_eval_context, cf.pushed_call_trace) = (true, true);
                            if let Some(ref mut zp) = state.session.zprof {
                                let name = state.core.interner.resolve_small(func_name).clone();
                                zp.enter(name, osh_state::monotonic_to_ns(world.monotonic_now()));
                                cf.zprof_active = true;
                            }
                            frames.push(cf);
                            Ok(ControlFlow::Normal)
                        }
                    }
                }
                Op::ExecDecl(stmt_id) => {
                    state.core.zerr_already_fired = false;
                    let mut ctx = ExecCtx::new(state, world, builtins, host, self);
                    decl::exec_decl_cmd(&mut ctx, unit, stmt_id)?;
                    state.record_single_pipestatus();
                    check_err_action(self, state, world, host)
                }
                Op::ExecPipeline(stmt_id) => {
                    state.core.zerr_already_fired = false;
                    let mut ctx = ExecCtx::new(state, world, builtins, host, self);
                    announce_children(&mut ctx, unit, stmt_id, false)?;
                    let _ = exec_pipeline(&mut ctx, unit, stmt_id)?;
                    check_err_action(self, state, world, host)
                }
                Op::RecordSinglePipeStatus => {
                    state.record_single_pipestatus();
                    Ok(ControlFlow::Normal)
                }
                Op::ExecSubshell(body) => {
                    state.core.zerr_already_fired = false;
                    let mut ctx = ExecCtx::new(state, world, builtins, host, self);
                    let _ = exec_subshell(&mut ctx, unit, body)?;
                    state.record_single_pipestatus();
                    check_err_action(self, state, world, host)
                }
                Op::ExecAsync { stmt, disown } => {
                    let mut ctx = ExecCtx::new(state, world, builtins, host, self);
                    announce_children(&mut ctx, unit, stmt, true)?;
                    let _ = exec_async(&mut ctx, unit, stmt, disown)?;
                    Ok(ControlFlow::Normal)
                }
                Op::ExecCoproc(stmt_id) => {
                    let mut ctx = ExecCtx::new(state, world, builtins, host, self);
                    crate::vm::coproc::exec_coproc(&mut ctx, unit, stmt_id)?;
                    Ok(ControlFlow::Normal)
                }
                Op::ExecArithCmd(arith_id) => {
                    state.core.zerr_already_fired = false;
                    let mut ctx = ExecCtx::new(state, world, builtins, host, self);
                    run_arith_cmd(&mut ctx, unit, arith_id)?;
                    if state.core.options.dialect == osh_core::DialectId::Bash {
                        state.record_single_pipestatus();
                    }
                    check_err_action(self, state, world, host)
                }
                Op::ForArith {
                    expr,
                    is_cond,
                    exit_pc,
                } => {
                    let mut ctx = ExecCtx::new(state, world, builtins, host, self);
                    let frame = frames.last_mut().expect("active frame");
                    run_for_clause(&mut ctx, unit, expr, is_cond, exit_pc, frame)?;
                    Ok(ControlFlow::Normal)
                }
                Op::ExecCondCmd(cond_id) => {
                    state.core.zerr_already_fired = false;
                    let mut ctx = ExecCtx::new(state, world, builtins, host, self);
                    state.core.last_status = eval_cond_status(&mut ctx, unit, cond_id)?;
                    if state.core.options.dialect == osh_core::DialectId::Bash {
                        state.record_single_pipestatus();
                    }
                    check_err_action(self, state, world, host)
                }
                Op::DefFunc(stmt_id) => {
                    exec_def_func(self, unit, stmt_id, state, world, builtins, host)?;
                    Ok(ControlFlow::Normal)
                }
                Op::CallAnonFunc(stmt_id) => {
                    (self.pipe_multio_in, self.pipe_multio_out) = (false, false);
                    let (caller_lineno, pre_len) = (state.core.current_lineno, frames.len());
                    exec_call_anon(self, frames, unit, stmt_id, state, world, builtins, host)?;
                    crate::vm::xtrace::patch_anon_frame_lines(
                        self,
                        frames,
                        pre_len,
                        unit,
                        stmt_id,
                        caller_lineno,
                    )?;
                    Ok(ControlFlow::Normal)
                }
                Op::Jump(target) => {
                    frames.last_mut().expect("active frame").pc = target as usize;
                    Ok(ControlFlow::Normal)
                }
                Op::JumpIfZero(target) => {
                    if state.core.last_status.is_success() {
                        frames.last_mut().expect("active frame").pc = target as usize;
                    }
                    Ok(ControlFlow::Normal)
                }
                Op::JumpIfNonZero(target) => {
                    if !state.core.last_status.is_success() {
                        frames.last_mut().expect("active frame").pc = target as usize;
                    }
                    Ok(ControlFlow::Normal)
                }
                Op::NegateStatus => {
                    state.core.last_status = negate_status(state.core.last_status);
                    Ok(ControlFlow::Normal)
                }
                Op::SuppressErrEnter => {
                    state.core.noerrexit = state.core.noerrexit.saturating_add(1);
                    state.core.noerrreturn = state.core.noerrreturn.saturating_add(1);
                    Ok(ControlFlow::Normal)
                }
                Op::SuppressErrLeave => {
                    state.core.noerrexit = state.core.noerrexit.saturating_sub(1);
                    state.core.noerrreturn = state.core.noerrreturn.saturating_sub(1);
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
                        last_body_status: nullcmd::initial_loop_body_status(chunk, break_pc, state),
                        osr_ineligible: false,
                    };
                    frame.loop_stack.push(active);
                    Ok(ControlFlow::Normal)
                }
                Op::LoopMarkBody => {
                    nullcmd::mark_loop_body(chunk, frames.last_mut().expect("active frame"), state);
                    Ok(ControlFlow::Normal)
                }
                Op::LoopBackedge { loop_id, target_pc } => {
                    self.exec_loop_backedge(
                        frames, chunk, loop_id, target_pc, state, world, builtins, host,
                    )?;
                    Ok(ControlFlow::Normal)
                }
                Op::LoopExit => {
                    nullcmd::leave_loop(frames.last_mut().expect("active frame"), state);
                    Ok(ControlFlow::Normal)
                }
                Op::ForInInit { stmt, .. } => {
                    special::validate_bash_loop_ident(state, world, unit, stmt)?;
                    let (items_opt, empty_body, is_select) = match unit.stmt(stmt).map(|(s, _)| s) {
                        Some(Stmt::Loop(LoopStmt::ForIn { items, body, .. })) => (
                            items.clone(),
                            matches!(unit.stmt(*body).map(|(s, _)| s), Some(Stmt::Empty)),
                            false,
                        ),
                        Some(Stmt::Loop(LoopStmt::Select { items, body, .. })) => (
                            items.clone(),
                            matches!(unit.stmt(*body).map(|(s, _)| s), Some(Stmt::Empty)),
                            true,
                        ),
                        _ => (None, false, false),
                    };
                    let expanded = match items_opt {
                        None => state.core.scopes.positional_params().to_vec(),
                        Some(words) => {
                            let mut out = Vec::with_capacity(words.len());
                            let mut ctx = ExecCtx::new(state, world, builtins, host, self);
                            for w in words {
                                out.extend(expand_word_fields(&mut ctx, unit, w)?);
                            }
                            out
                        }
                    };
                    if empty_body {
                        state.core.last_status = ExitStatus::SUCCESS;
                    }
                    let frame = frames.last_mut().expect("active frame");
                    let iter = if is_select {
                        IterState::Select {
                            items: expanded,
                            printed_menu: false,
                        }
                    } else {
                        IterState::ForIn {
                            items: expanded,
                            idx: 0,
                        }
                    };
                    frame.iter_stack.push(iter);
                    let new_depth = frame.iter_stack.len();
                    if let Some(lp) = frame.loop_stack.last_mut() {
                        lp.continue_iter_depth = new_depth;
                    }
                    Ok(ControlFlow::Normal)
                }
                Op::ForInNext { var, exit_pc } => {
                    let frame = frames.last_mut().expect("active frame");
                    step_for_in_next(frame, chunk, unit, state, world, host, var, exit_pc)?;
                    Ok(ControlFlow::Normal)
                }
                Op::SelectNext { var, exit_pc } => {
                    let frame = frames.last_mut().expect("active frame");
                    step_select_next(frame, chunk, state, world, host, var, exit_pc)?;
                    Ok(ControlFlow::Normal)
                }
                Op::RepeatInit { count_word } => {
                    let count_val = {
                        let mut ctx = ExecCtx::new(state, world, builtins, host, self);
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
                    if let Some(IterState::Repeat { remaining }) = frame.iter_stack.last_mut()
                        && *remaining > 0
                    {
                        *remaining -= 1;
                    } else {
                        frame.pc = exit_pc as usize;
                    }
                    Ok(ControlFlow::Normal)
                }
                Op::CaseInit(scrutinee_word) => {
                    let mut ctx = ExecCtx::new(state, world, builtins, host, self);
                    crate::vm::xtrace::trace_case_head(&mut ctx, unit, scrutinee_word);
                    let scrutinee = expand_word_scalar(&mut ctx, unit, scrutinee_word)?;
                    let frame = frames.last_mut().expect("active frame");
                    frame.case_stack.push(ActiveCase {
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
                        state.core.last_status = ExitStatus::SUCCESS;
                    }
                    Ok(ControlFlow::Normal)
                }
                Op::EnterAlwaysNormal {
                    always_pc,
                    after_pc,
                } => {
                    let saved_status = state.core.last_status;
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
                        state.core.last_status = ExitStatus::FAILURE;
                        frame.pc = pending.after_pc as usize;
                        return Ok(ControlFlow::Normal);
                    }
                    match pending.flow {
                        ControlFlow::Normal => {
                            state.core.last_status = pending.saved_status;
                            frame.pc = pending.after_pc as usize;
                            Ok(ControlFlow::Normal)
                        }
                        other => Ok(other),
                    }
                }
                Op::Flow(stmt_id) => {
                    let mut ctx = ExecCtx::new(state, world, builtins, host, self);
                    nullcmd::exec_flow_stmt(&mut ctx, frames, unit, stmt_id)
                }
                Op::Safepoint => {
                    let mut ctx = ExecCtx::new(state, world, builtins, host, self);
                    poll_signal_traps(&mut ctx)?;
                    Ok(ControlFlow::Normal)
                }
                Op::ReturnFrame => {
                    let finished = frames.pop().expect("active frame");
                    let was_fn = finished.is_function;
                    let trap_flow = self.cleanup_finished_frame(finished, state, world, host)?;
                    if let Some(tf) = trap_flow {
                        return Ok(tf);
                    }
                    if was_fn && !frames.is_empty() {
                        return check_err_action(self, state, world, host);
                    }
                    Ok(ControlFlow::Normal)
                }
            }
        })();
        if let Some(prev) = saved_cmdstack {
            state.core.prompt_cmdstack = prev;
        }
        res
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
        let nocase = state.core.options.glob_nocase()
            || (state.core.options.dialect == osh_core::DialectId::Bash
                && state.core.options.bash_nocasematch());
        let opts = PatternOpts::of(&state.syntax_view(), nocase);
        let mut matched = false;
        {
            let mut ctx = ExecCtx::new(state, world, builtins, host, self);
            let mut tried = Vec::new();
            for pat_word in patterns {
                let pat_bytes = expand_word_pattern(&mut ctx, unit, pat_word)?;
                if crate::vm::xtrace::is_xtrace_active(ctx.state) {
                    tried.push(pat_bytes.clone());
                }
                let pat = crate::expand::locale::compile_shell_pattern(
                    ctx.state,
                    pat_bytes.as_bytes(),
                    opts,
                );
                if pat.is_match(scrutinee.as_bytes()) {
                    matched = true;
                    break;
                }
            }
            crate::vm::xtrace::trace_case_arm(&mut ctx, scrutinee.as_bytes(), &tried);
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
}

pub(super) fn current_function_depth(state: &ShellState) -> usize {
    state
        .core
        .scopes
        .frames
        .iter()
        .filter(|f| matches!(f.kind, osh_state::ScopeKind::Function { .. }))
        .count()
}

pub(super) fn effective_funcnest(vm: &mut ShellVm, state: &ShellState) -> usize {
    let min_nest = i64::from(state.core.options.dialect == osh_core::DialectId::Bash);
    vm.lookup_funcnest_sym(&state.core.interner)
        .and_then(|s| state.core.scopes.get(s))
        .and_then(|slot| slot.value.as_ref())
        .and_then(|v| {
            std::str::from_utf8(v.to_scalar_bytes(b' ').as_bytes())
                .ok()
                .and_then(|s| s.trim().parse::<i64>().ok())
        })
        .filter(|&n| n >= min_nest)
        .map_or(state.core.max_call_depth as usize, |n| n as usize)
}

fn is_empty_stmt(unit: &osh_hir::HirUnit, id: osh_hir::StmtId) -> bool {
    match unit.stmt(id).map(|(s, _)| s) {
        Some(Stmt::Empty) => true,
        Some(Stmt::Block { body, redirs, .. }) if redirs.is_empty() => is_empty_stmt(unit, *body),
        _ => false,
    }
}

impl ShellVm {
    pub(super) fn unwind_or_drain<W: OsWorld>(
        &mut self,
        frames: &mut Vec<CallFrame>,
        flow: ControlFlow,
        err: Option<VmError>,
        state: &mut ShellState,
        world: &mut W,
        host: &mut dyn EvalHost<W>,
    ) -> Result<(), VmError> {
        let fn_err_ctx = err
            .as_ref()
            .filter(|e| {
                !matches!(
                    e,
                    VmError::Exit(_) | VmError::Aborted(_) | VmError::Control(_)
                )
            })
            .and_then(|_| crate::vm::diag::active_zsh_fn_err_ctx(state));
        if let Err(e) = self.unwind_frames(frames, flow, err, state, world, host) {
            self.drain_all_frames(frames, state, world, host);
            if let Some((mut prefix, in_eval)) = fn_err_ctx
                && !matches!(
                    e,
                    VmError::Exit(_) | VmError::Aborted(_) | VmError::Control(_)
                )
            {
                let text = match &e {
                    VmError::State(se) => state.describe_error(se),
                    other => other.to_string(),
                };
                prefix.extend_from_slice(text.as_bytes());
                prefix.push(b'\n');
                let _ = osh_sys::write_all_fd(world, osh_core::Fd::STDERR, &prefix);
                state.core.last_status = ExitStatus::FAILURE;
                return if in_eval || state.core.interactive {
                    Ok(())
                } else {
                    Err(VmError::Aborted(ExitStatus::FAILURE))
                };
            }
            return Err(e);
        }
        Ok(())
    }
}

pub fn report_no_exec_bad_subst<W: OsWorld>(
    unit: &osh_hir::HirUnit,
    state: &mut ShellState,
    world: &mut W,
) {
    for (word, _) in &unit.words {
        for part in &word.parts {
            if let osh_hir::WordPart::Param(p) = part
                && let osh_hir::ParamOp::BadSubst(ref msg) = p.op
            {
                write_diag_stderr(state, world, None, msg.as_bytes());
                state.core.last_status = ExitStatus::FAILURE;
                return;
            }
        }
    }
}

/// Records the status of a simple command in `$pipestatus`. Zsh leaves out plain assignments.
fn record_simple_pipestatus(state: &mut ShellState, unit: &HirUnit, stmt_id: StmtId) {
    let only_assigns = matches!(unit.stmt(stmt_id), Some((Stmt::Simple(cmd), _)) if cmd.args.is_empty() && cmd.redirs.is_empty());
    if !only_assigns || state.core.options.dialect == osh_core::DialectId::Bash {
        state.record_single_pipestatus();
    }
}
