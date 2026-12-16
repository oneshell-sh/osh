//! Bytecode opcode dispatch step for [`crate::ShellVm`].

use std::sync::Arc;

use osh_core::{DialectId, ExitStatus};
use osh_hir::{AssignScope, FlowControl, LoopStmt, Stmt};
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::{ScopeFrame, ScopeKind, ShellState, Value, VarFlags};
use osh_sys::OsWorld;

use crate::arith::{coerce_scalar_to_arith, eval_arith};
use crate::bytecode::{BytecodeChunk, Op, compile_hir};
use crate::cond::eval_cond;
use crate::error::{ControlFlow, VmError};
use crate::expand::{expand_word_fields, expand_word_pattern, expand_word_scalar};
use crate::redir::{SavedFdFrame, apply_redirs};
use crate::traits::{BuiltinDispatcher, EvalHost};
use crate::vm::exec::{SimpleOutcome, exec_simple_cmd, poll_signal_traps};
use crate::vm::pipeline::{
    exec_async, exec_pipeline, exec_subshell, negate_status, sub_unit_for_stmt,
};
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
                match exec_simple_cmd(&mut ctx, unit, stmt_id)? {
                    SimpleOutcome::Done(st) => {
                        if state.policy.errexit && !st.is_success() {
                            return Ok(ControlFlow::Exit(st));
                        }
                        Ok(ControlFlow::Normal)
                    }
                    SimpleOutcome::PushFunctionCall {
                        func_id,
                        func_name,
                        func_dialect,
                        hir,
                        args,
                        saved_redirs,
                        has_temp_env,
                    } => {
                        let depth = frames.iter().filter(|f| f.is_function).count();
                        if depth >= state.max_call_depth as usize {
                            if has_temp_env {
                                let _ = state.scopes.pop_frame();
                            }
                            let _ = saved_redirs.restore(world);
                            return Err(VmError::MaxCallDepth);
                        }
                        let fn_chunk = self.get_or_compile_function(func_id, &hir)?;
                        state.push_function_frame(func_name, func_dialect, args);
                        if func_dialect == DialectId::Zsh
                            && let Some(optind_sym) = state.interner.lookup(b"OPTIND")
                        {
                            let _ = state.scopes.declare_local(
                                optind_sym,
                                Some(Value::Integer(1)),
                                VarFlags::INTEGER,
                            );
                        }
                        frames.push(CallFrame::new_function(
                            fn_chunk,
                            saved_redirs,
                            has_temp_env,
                        ));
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
                Ok(ControlFlow::Normal)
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
                Ok(ControlFlow::Normal)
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
                    let _ = exec_async(&mut ctx, unit, *body, false)?;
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
                let val = eval_arith(&mut ctx, unit, arith_id)?;
                state.last_status = if val.is_truthy() {
                    ExitStatus::SUCCESS
                } else {
                    ExitStatus::FAILURE
                };
                Ok(ControlFlow::Normal)
            }
            Op::ExecArithEval(arith_id) => {
                let mut ctx = ExecCtx {
                    state,
                    world,
                    builtins,
                    host,
                    vm: self,
                };
                let _ = eval_arith(&mut ctx, unit, arith_id)?;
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
                let matched = eval_cond(&mut ctx, unit, cond_id)?;
                state.last_status = if matched {
                    ExitStatus::SUCCESS
                } else {
                    ExitStatus::FAILURE
                };
                Ok(ControlFlow::Normal)
            }
            Op::DefFunc(stmt_id) => {
                self.op_def_func(unit, stmt_id, state, world, builtins, host)?;
                Ok(ControlFlow::Normal)
            }
            Op::CallAnonFunc(stmt_id) => {
                self.op_call_anon(frames, unit, stmt_id, state, world, builtins, host)?;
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
                let items_opt = match unit.stmt(stmt).map(|(s, _)| s) {
                    Some(Stmt::Loop(
                        LoopStmt::ForIn { items, .. } | LoopStmt::Select { items, .. },
                    )) => items.clone(),
                    _ => None,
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
                let frame = frames.last_mut().expect("active frame");
                frame.iter_stack.push(IterState::ForIn {
                    items: expanded,
                    idx: 0,
                });
                let new_depth = frame.iter_stack.len();
                if let Some(lp) = frame.loop_stack.last_mut() {
                    lp.continue_iter_depth = new_depth;
                }
                Ok(ControlFlow::Normal)
            }
            Op::ForInNext { var, exit_pc } => {
                let frame = frames.last_mut().expect("active frame");
                let next_val = match frame.iter_stack.last_mut() {
                    Some(IterState::ForIn { items, idx }) if *idx < items.len() => {
                        let v = items[*idx].clone();
                        *idx += 1;
                        Some(v)
                    }
                    _ => None,
                };
                match next_val {
                    Some(v) => {
                        let policy = state.policy.clone();
                        state.scopes.set_var(
                            var,
                            Value::Scalar(v),
                            AssignScope::Default,
                            &policy,
                        )?;
                    }
                    None => frame.pc = exit_pc as usize,
                }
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
                    state.last_status = ExitStatus::SUCCESS;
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
                cleanup_finished_frame(finished, state, world)?;
                Ok(ControlFlow::Normal)
            }
        }
    }

    fn op_def_func<W: OsWorld, B: BuiltinDispatcher<W>>(
        &mut self,
        unit: &Arc<osh_hir::HirUnit>,
        stmt_id: osh_hir::StmtId,
        state: &mut ShellState,
        world: &mut W,
        builtins: &mut B,
        host: &mut dyn EvalHost<W>,
    ) -> Result<(), VmError> {
        let Some((Stmt::FuncDef { names, body, attrs }, span)) = unit.stmt(stmt_id) else {
            return Ok(());
        };
        let dialect = attrs.sticky_emulation.unwrap_or(unit.dialect);
        let mut fn_unit = (**unit).clone();
        fn_unit.dialect = dialect;
        fn_unit.set_root(*body);
        let fn_hir = Arc::new(fn_unit);

        let mut expanded_names = Vec::with_capacity(names.len());
        {
            let mut ctx = ExecCtx {
                state,
                world,
                builtins,
                host,
                vm: self,
            };
            for &w in names {
                expanded_names.push(expand_word_scalar(&mut ctx, unit, w)?);
            }
        }
        let source_text: Option<Arc<str>> = attrs
            .source_text
            .as_ref()
            .map(|b| Arc::from(String::from_utf8_lossy(b.as_bytes()).into_owned()));
        for name in expanded_names {
            let sym = state.intern(name.as_bytes());
            let _ = state.functions_mut().define(
                sym,
                dialect,
                Arc::clone(&fn_hir),
                *span,
                source_text.clone(),
            );
            if state.current_source_file.is_some() || state.current_lineno > 0 {
                let source_file = state.current_source_file.clone();
                let source_line = state.current_lineno;
                let _ = state
                    .functions_mut()
                    .set_source(sym, source_file, source_line);
            }
        }
        state.last_status = ExitStatus::SUCCESS;
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "anonymous function dispatch needs frame stack and execution context"
    )]
    fn op_call_anon<W: OsWorld, B: BuiltinDispatcher<W>>(
        &mut self,
        frames: &mut Vec<CallFrame>,
        unit: &Arc<osh_hir::HirUnit>,
        stmt_id: osh_hir::StmtId,
        state: &mut ShellState,
        world: &mut W,
        builtins: &mut B,
        host: &mut dyn EvalHost<W>,
    ) -> Result<(), VmError> {
        let Some((Stmt::AnonFunc { body, args, .. }, _)) = unit.stmt(stmt_id) else {
            return Ok(());
        };
        let depth = frames.iter().filter(|f| f.is_function).count();
        if depth >= state.max_call_depth as usize {
            return Err(VmError::MaxCallDepth);
        }
        let mut expanded_args = Vec::with_capacity(args.len());
        {
            let mut ctx = ExecCtx {
                state,
                world,
                builtins,
                host,
                vm: self,
            };
            for &w in args {
                expanded_args.extend(expand_word_fields(&mut ctx, unit, w)?);
            }
        }
        let anon_unit = sub_unit_for_stmt(unit, *body);
        let anon_chunk = compile_hir(anon_unit)?;
        let anon_sym = state.intern_str("(anon)");
        state.push_function_frame(anon_sym, unit.dialect, expanded_args);
        frames.push(CallFrame::new_function(
            anon_chunk,
            SavedFdFrame::new(),
            false,
        ));
        Ok(())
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
                let code =
                    eval_opt_num(*w)?.map_or(state.last_status, |n| ExitStatus((n & 0xff) as i32));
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
