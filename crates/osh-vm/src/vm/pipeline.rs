//! Pipeline, subshell, background job, command substitution, and process substitution engine.

#[path = "funsub.rs"]
mod funsub;
#[path = "jobs.rs"]
mod jobs;

use funsub::{exec_function_subst, exec_funsub_reply};
pub(crate) use jobs::{FgJobControl, exec_async};

use std::sync::Arc;

use osh_core::{DialectId, ExitStatus, Fd, Pid, SmallBytes};
use osh_hir::{CmdSubstMode, HirUnit, ProcSubstDir, RedirId, Stmt, StmtId, format_zsh_stmt};
use osh_sys::{ForkOutcome, OsWorld};

use crate::error::{ControlFlow, VmError};
use crate::redir::{SavedFdFrame, apply_redirs, is_enosys};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::cmd_subst_fast::{cmd_subst_needs_alias_reparse, try_exec_cmd_subst_fast};
use crate::vm::debug_trap::enter_child;
use crate::vm::pipeline_fast::{
    pipefail_status, reap_children, run_parent_lastpipe_stage, try_exec_pipeline_fast,
};
use crate::vm::step::special::try_exec_subshell_inproc;
use crate::vm::time_report::{Stopwatch, is_zsh_job};
use crate::vm::traps::{attach_deadline_pgrp, read_all_fd_deadline, wait_pid_deadline};

/// Executes a multi-stage or timed [`Stmt::Pipeline`] with `lastpipe`, `pipestatus`,
/// `pipefail`, and `!` negation.
pub(crate) fn exec_pipeline<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stmt_id: StmtId,
) -> Result<ExitStatus, VmError> {
    let Some(Stmt::Pipeline {
        stages,
        pipe_stderr,
        negated,
        timed,
    }) = unit.stmt(stmt_id).map(|(s, _)| s)
    else {
        return Err(VmError::Runtime(format!("expected pipeline at {stmt_id}")));
    };
    let (negated, stopwatch) = (
        *negated,
        timed.map(|format| Stopwatch::start(format, ctx.world)),
    );

    let (raw_st, time_stmt) = if stages.len() <= 1 {
        let st = if let Some(&first) = stages.first() {
            let s = ctx.exec_substatement_in_current_shell(unit, first)?;
            ctx.state.core.pipestatus = vec![s];
            s
        } else {
            ctx.state.core.pipestatus.clear();
            ExitStatus::SUCCESS
        };
        (st, stages.first().copied().unwrap_or(stmt_id))
    } else {
        let mut pipes = Vec::with_capacity(stages.len() - 1);
        for _ in 1..stages.len() {
            pipes.push(
                ctx.vm
                    .pipe_above_stdio(ctx.world)
                    .inspect_err(|_| close_all_pipes(ctx.world, &pipes))?,
            );
        }
        let statuses = if let Some(sts) =
            try_exec_pipeline_fast(ctx, unit, stmt_id, stages, pipe_stderr, &pipes)?
        {
            sts
        } else {
            let mut live_pipes: Vec<(Option<Fd>, Option<Fd>)> =
                pipes.into_iter().map(|(r, w)| (Some(r), Some(w))).collect();
            if let Some(sts) =
                exec_pipeline_forked(ctx, unit, stmt_id, stages, pipe_stderr, &mut live_pipes)
                    .inspect_err(|_| close_opt_pipes(ctx.world, &mut live_pipes))?
            {
                sts
            } else {
                exec_pipeline_in_process(ctx, unit, stages, pipe_stderr, &mut live_pipes)
                    .inspect_err(|_| close_opt_pipes(ctx.world, &mut live_pipes))?
            }
        };
        ctx.state.core.pipestatus = statuses.clone();
        let raw = pipefail_status(ctx.state, &statuses);
        (raw, stmt_id)
    };

    let final_st = if negated {
        negate_status(raw_st)
    } else {
        raw_st
    };
    ctx.state.core.last_status = final_st;
    if let Some(stopwatch) = stopwatch
        && (ctx.state.core.options.dialect != DialectId::Zsh
            || stages.len() > 1
            || is_zsh_job(ctx, unit, time_stmt))
    {
        stopwatch.report(ctx, unit, time_stmt);
    }
    Ok(final_st)
}

pub(crate) fn unwrap_isolated_status(
    res: Result<ExitStatus, VmError>,
) -> Result<ExitStatus, VmError> {
    match res {
        Ok(st)
        | Err(
            VmError::Exit(st)
            | VmError::Aborted(st)
            | VmError::Control(ControlFlow::Exit(st) | ControlFlow::Return(st)),
        ) => Ok(st),
        Err(VmError::Control(_)) => Ok(ExitStatus::SUCCESS),
        Err(err) => Err(err),
    }
}

fn finish_child_and_exit<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    res: Result<ExitStatus, VmError>,
    run_exit_traps: bool,
    log_err: bool,
) -> ! {
    let mut st = match unwrap_isolated_status(res) {
        Ok(st) => st,
        Err(err) => {
            if log_err {
                let text = match &err {
                    VmError::State(se) => ctx.state.describe_error(se),
                    other => other.to_string(),
                };
                crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, None, text.as_bytes());
            }
            ExitStatus::FAILURE
        }
    };
    if run_exit_traps && ctx.state.should_run_subshell_exit_trap() {
        st = crate::vm::traps::run_subshell_exit_traps(ctx.state, ctx.world, ctx.host, st);
    }
    ctx.world.exit_subshell(st);
}

/// Executes a forked pipeline stage without double-forking when the stage is `Stmt::Subshell`.
pub(super) fn exec_pipeline_stage_stmt<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stage_id: StmtId,
) -> Result<ExitStatus, VmError> {
    if let Some((Stmt::Subshell { body, redirs }, _)) = unit.stmt(stage_id) {
        if redirs.is_empty() {
            return ctx.exec_substatement_in_current_shell(unit, *body);
        }
        return exec_with_stage_redirs(ctx, unit, *body, redirs);
    }
    ctx.exec_substatement_in_current_shell(unit, stage_id)
}

fn exec_with_stage_redirs<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    body: StmtId,
    redirs: &[RedirId],
) -> Result<ExitStatus, VmError> {
    ctx.vm
        .push_proc_sub_scope_for_redirs(ctx.state, unit, redirs);
    let redir_res = apply_redirs(ctx, unit, redirs);
    let (psubs, temps) = ctx.vm.pop_proc_sub_scope(ctx.state);
    let mut saved = match redir_res {
        Ok(s) => s,
        Err(err @ (VmError::Exit(_) | VmError::Aborted(_) | VmError::Control(_))) => {
            ctx.vm
                .cleanup_proc_subs(ctx.state, ctx.world, (psubs, temps));
            return Err(err);
        }
        Err(err) => {
            ctx.vm
                .cleanup_proc_subs(ctx.state, ctx.world, (psubs, temps));
            crate::vm::diag::write_diag_stderr(
                ctx.state,
                ctx.world,
                None,
                err.to_string().as_bytes(),
            );
            ctx.state.core.last_status = ExitStatus::FAILURE;
            return Ok(ExitStatus::FAILURE);
        }
    };
    saved.extend_proc_subs(psubs);
    let run_res = ctx.exec_substatement_in_current_shell(unit, body);
    let restore_res = saved.restore(ctx.state, ctx.world);
    ctx.vm.cleanup_temp_files(ctx.state, ctx.world, temps);
    let st = run_res?;
    restore_res?;
    Ok(st)
}

fn exec_pipeline_forked<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stmt_id: StmtId,
    stages: &[StmtId],
    pipe_stderr: &[bool],
    pipes: &mut [(Option<Fd>, Option<Fd>)],
) -> Result<Option<Vec<ExitStatus>>, VmError> {
    let n = stages.len();
    let run_last_in_parent = ctx.state.core.options.lastpipe();
    let fork_count = if run_last_in_parent { n - 1 } else { n };
    let mut fg = ctx.vm.enter_fg_job(ctx.state, ctx.world);
    let own_pgrp = fg.is_none() && ctx.state.core.deadline_ns.is_some();
    let mut child_pids: Vec<Pid> = Vec::with_capacity(fork_count);

    for i in 0..fork_count {
        match ctx.world.fork_subshell() {
            Ok(ForkOutcome::Child) => {
                ctx.vm.allow_exec_replace = true;
                if let Some(job) = fg.as_ref() {
                    job.init_forked_fg_child(ctx.state, ctx.world, !run_last_in_parent);
                } else {
                    attach_deadline_pgrp(ctx.world, Pid(0), own_pgrp);
                }
                ctx.state.core.subshell_depth = ctx.state.core.subshell_depth.saturating_add(1);
                ctx.state.reset_subshell_exit_traps();
                ctx.vm.discard_inherited_temp_files(ctx.state, ctx.world);
                (ctx.vm.tail_exit_eligible, ctx.vm.in_tail_exec) = (false, false);
                if i > 0
                    && let Some(r) = pipes[i - 1].0
                {
                    let _ = ctx.world.dup2(r, Fd::STDIN);
                }
                if i + 1 < n
                    && let Some(w) = pipes[i].1
                {
                    let _ = ctx.world.dup2(w, Fd::STDOUT);
                    if pipe_stderr.get(i).copied().unwrap_or(false) {
                        let _ = ctx.world.dup2(w, Fd::STDERR);
                    }
                }
                close_opt_pipes(ctx.world, pipes);
                (ctx.vm.pipe_multio_in, ctx.vm.pipe_multio_out) = (i > 0, i + 1 < n);
                if i > 0 {
                    ctx.state.core.stdin_from_pipeline = true;
                }
                enter_child(ctx.state, unit, stages[i]);
                if matches!(unit.stmt(stages[i]), Some((Stmt::Simple(sc), _)) if sc.redirs.is_empty())
                {
                    ctx.vm.direct_exec_in_child = true;
                }
                let res = exec_pipeline_stage_stmt(ctx, unit, stages[i]);
                ctx.vm.direct_exec_in_child = false;
                finish_child_and_exit(ctx, res, true, false);
            }
            Ok(ForkOutcome::Parent { child }) => {
                if let Some(job) = fg.as_mut() {
                    job.attach_child(ctx.world, child, !run_last_in_parent);
                } else {
                    attach_deadline_pgrp(ctx.world, child, own_pgrp);
                }
                child_pids.push(child);
            }
            Err(err) if is_enosys(err) && i == 0 => return Ok(None),
            Err(err) => {
                close_opt_pipes(ctx.world, pipes);
                if let Some(job) = fg.as_ref() {
                    job.reclaim_tty(ctx.world);
                }
                for p in child_pids {
                    let _ = wait_for_exit_status(ctx.world, p);
                }
                return Err(VmError::Sys(err));
            }
        }
    }

    let last_res = if run_last_in_parent {
        let last_read = pipes[n - 2].0.take().expect("last read pipe open");
        close_opt_pipes(ctx.world, &mut pipes[..n - 2]);
        if let Some(w) = pipes[n - 2].1.take() {
            let _ = ctx.world.close_fd(w);
        }
        Some(run_parent_lastpipe_stage(
            ctx,
            unit,
            stages[n - 1],
            last_read,
        ))
    } else {
        close_opt_pipes(ctx.world, pipes);
        None
    };

    let entries: Vec<_> = child_pids.into_iter().map(Ok).collect();
    let mut statuses = reap_children(ctx, unit, stmt_id, fg.as_mut(), entries);
    if let Some(res) = last_res {
        statuses.push(res?);
    }
    crate::vm::traps::poll_signal_traps(ctx)?;
    Ok(Some(statuses))
}

fn exec_pipeline_in_process<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stages: &[StmtId],
    pipe_stderr: &[bool],
    pipes: &mut [(Option<Fd>, Option<Fd>)],
) -> Result<Vec<ExitStatus>, VmError> {
    let n = stages.len();
    let mut statuses = Vec::with_capacity(n);
    for (i, &stage_id) in stages.iter().enumerate() {
        let mut saved = SavedFdFrame::new();
        for (dst, src) in [
            (Fd::STDIN, if i > 0 { pipes[i - 1].0 } else { None }),
            (Fd::STDOUT, if i + 1 < n { pipes[i].1 } else { None }),
            (
                Fd::STDERR,
                if i + 1 < n && pipe_stderr.get(i).copied().unwrap_or(false) {
                    pipes[i].1
                } else {
                    None
                },
            ),
        ] {
            if let Some(fd) = src
                && let Err(err) = saved
                    .save_fd(ctx.state, ctx.world, dst)
                    .and_then(|()| ctx.world.dup2(fd, dst).map_err(VmError::Sys))
            {
                let _ = saved.restore(ctx.state, ctx.world);
                return Err(err);
            }
        }

        let is_last_parent = i + 1 == n && ctx.state.core.options.lastpipe();
        let saved_pipe_stdin = ctx.state.core.stdin_from_pipeline;
        if i > 0 {
            ctx.state.core.stdin_from_pipeline = true;
        }
        let stage_res = if is_last_parent {
            ctx.exec_substatement_in_current_shell(unit, stage_id)
        } else {
            ctx.exec_substatement_isolated(unit, stage_id)
        };
        ctx.state.core.stdin_from_pipeline = saved_pipe_stdin;
        let _ = saved.restore(ctx.state, ctx.world);
        if i > 0
            && let Some(r) = pipes[i - 1].0.take()
        {
            let _ = ctx.world.close_fd(r);
        }
        if i + 1 < n
            && let Some(w) = pipes[i].1.take()
        {
            let _ = ctx.world.close_fd(w);
        }
        let st_res = if is_last_parent {
            stage_res
        } else {
            unwrap_isolated_status(stage_res)
        };
        statuses.push(st_res.inspect_err(|_| close_opt_pipes(ctx.world, &mut pipes[i..]))?);
    }
    Ok(statuses)
}

/// Executes a `Stmt::Subshell` body via pure in-process fast paths, `fork_subshell`, or logical fork.
pub(crate) fn exec_subshell<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &Arc<HirUnit>,
    body: StmtId,
) -> Result<ExitStatus, VmError> {
    let inherited_tail = ctx.vm.in_tail_exec;
    let prev_eligible = std::mem::replace(&mut ctx.vm.tail_exit_eligible, inherited_tail);
    ctx.vm.in_tail_exec = false;
    let inproc = try_exec_subshell_inproc(ctx, unit, body);
    if let Ok(Some(st)) = inproc {
        ctx.vm.tail_exit_eligible = prev_eligible;
        ctx.state.core.last_status = st;
        return Ok(st);
    }
    if let Err(err) = inproc {
        ctx.vm.tail_exit_eligible = prev_eligible;
        return Err(err);
    }
    let mut fg = ctx.vm.enter_fg_job(ctx.state, ctx.world);
    let own_pgrp = fg.is_none() && ctx.state.core.deadline_ns.is_some();
    let st = match ctx.world.fork_subshell() {
        Ok(ForkOutcome::Child) => {
            ctx.vm.allow_exec_replace = true;
            if let Some(job) = fg.as_ref() {
                job.init_forked_fg_child(ctx.state, ctx.world, true);
            } else {
                attach_deadline_pgrp(ctx.world, Pid(0), own_pgrp);
            }
            ctx.state.core.subshell_depth = ctx.state.core.subshell_depth.saturating_add(1);
            ctx.state.reset_subshell_exit_traps();
            ctx.vm.discard_inherited_temp_files(ctx.state, ctx.world);
            ctx.vm.tail_exit_eligible = inherited_tail;
            ctx.vm.in_tail_exec = false;
            ctx.vm.direct_exec_in_child = false;
            let res = ctx.exec_substatement_in_current_shell(unit, body);
            finish_child_and_exit(ctx, res, true, true);
        }
        Ok(ForkOutcome::Parent { child }) => match fg.as_mut() {
            Some(job) => {
                job.attach_child(ctx.world, child, true);
                job.wait_single(ctx.state, ctx.world, child, |st| {
                    SmallBytes::from(format_zsh_stmt(unit, body, &st.core.interner))
                })
            }
            None => {
                attach_deadline_pgrp(ctx.world, child, own_pgrp);
                wait_pid_deadline(ctx.world, ctx.state, child, own_pgrp)
            }
        },
        Err(err) if is_enosys(err) => {
            let res = unwrap_isolated_status(ctx.exec_substatement_isolated(unit, body));
            ctx.vm.tail_exit_eligible = prev_eligible;
            res?
        }
        Err(err) => {
            ctx.vm.tail_exit_eligible = prev_eligible;
            return Err(VmError::Sys(err));
        }
    };
    ctx.vm.tail_exit_eligible = prev_eligible;
    ctx.state.core.last_status = st;
    crate::vm::traps::poll_signal_traps(ctx)?;
    Ok(ctx.state.core.last_status)
}

fn capture_stdout_inproc<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    rfd: Fd,
    wfd: Fd,
    run: impl FnOnce(&mut ExecCtx<'_, W, B>) -> Result<ExitStatus, VmError>,
) -> Result<(Vec<u8>, Result<ExitStatus, VmError>), VmError> {
    let mut saved = SavedFdFrame::new();
    let setup = saved
        .save_fd(ctx.state, ctx.world, Fd::STDOUT)
        .and_then(|()| ctx.world.dup2(wfd, Fd::STDOUT).map_err(VmError::Sys));
    let _ = ctx.world.close_fd(wfd);
    if let Err(err) = setup {
        let _ = saved.restore(ctx.state, ctx.world);
        let _ = ctx.world.close_fd(rfd);
        return Err(err);
    }
    let run_res = run(ctx);
    let _ = saved.restore(ctx.state, ctx.world);
    let raw = read_all_fd(ctx.world, rfd);
    let _ = ctx.world.close_fd(rfd);
    Ok((raw, run_res))
}

fn bind_child_pipe_end<W: OsWorld>(world: &mut W, keep: Fd, drop_fd: Fd, dst: Fd) {
    let _ = world.close_fd(drop_fd);
    let ok = world.dup2(keep, dst).is_ok();
    let _ = world.close_fd(keep);
    if !ok {
        world.exit_subshell(ExitStatus::FAILURE);
    }
}

const MAX_CMDSUBST_DEPTH: usize = 128;

/// Captures command substitution `$(...)` / `` `...` `` / `${ ... }` / `${| ... }` output.
pub(crate) fn exec_cmd_subst<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    body: StmtId,
    mode: CmdSubstMode,
) -> Result<SmallBytes, VmError> {
    ctx.vm.cmd_subst_ran = true;
    if matches!(unit.stmt(body), Some((Stmt::Empty, _))) {
        ctx.state.core.last_status = ExitStatus::SUCCESS;
        return Ok(SmallBytes::empty());
    }
    let depth = ctx
        .state
        .core
        .eval_context
        .iter()
        .filter(|s| s.as_bytes() == b"cmdsubst")
        .count();
    if depth >= MAX_CMDSUBST_DEPTH {
        return Err(VmError::Runtime(
            "command substitution recursion limit exceeded".to_owned(),
        ));
    }
    ctx.state
        .core
        .eval_context
        .push(SmallBytes::from("cmdsubst"));
    let saved_tail = (ctx.vm.tail_exit_eligible, ctx.vm.in_tail_exec);
    (ctx.vm.tail_exit_eligible, ctx.vm.in_tail_exec) = (false, false);
    let res = (|| -> Result<SmallBytes, VmError> {
        if mode == CmdSubstMode::FunsubReply {
            let (reply, status) = exec_funsub_reply(ctx, unit, body)?;
            ctx.state.core.last_status = status;
            return Ok(reply);
        }
        if mode == CmdSubstMode::NoFork {
            let (rfd, wfd) = ctx.vm.pipe_above_stdio(ctx.world)?;
            let (raw, run_res) =
                capture_stdout_inproc(ctx, rfd, wfd, |c| exec_function_subst(c, unit, body))?;
            ctx.state.core.last_status = run_res?;
            return Ok(strip_trailing_newlines(raw));
        }
        let reparse_src = (ctx.state.core.options.dialect == DialectId::Zsh
            && cmd_subst_needs_alias_reparse(unit, body, ctx.state))
        .then(|| format_zsh_stmt(unit, body, &ctx.state.core.interner));
        if reparse_src.is_none()
            && let Some(out) = crate::redir::try_exec_bash_read_subst(ctx, unit, body)?
        {
            return Ok(out);
        }
        if reparse_src.is_none()
            && let Some(fast) = try_exec_cmd_subst_fast(ctx, unit, body)?
        {
            return Ok(fast);
        }
        let raw = exec_cmd_subst_raw(ctx, unit, body, reparse_src.as_deref())?;
        Ok(strip_trailing_newlines(raw))
    })();
    (ctx.vm.tail_exit_eligible, ctx.vm.in_tail_exec) = saved_tail;
    ctx.state.core.eval_context.pop();
    // The commands in a body that runs in this process have cleared it.
    ctx.vm.cmd_subst_ran = true;
    res
}

fn clear_bash_cmd_subst_errexit(state: &mut osh_state::ShellState) {
    if state.core.options.dialect == DialectId::Bash
        && !state.get_bash_shopt("inherit_errexit").unwrap_or(false)
        && !state.get_bash_option("posix").unwrap_or(false)
    {
        let _ = state.set_zsh_option("errexit", false);
    }
}

/// Captures raw stdout bytes of a subshell command (preserving trailing `\n`, used by `=(...)`).
fn exec_cmd_subst_raw<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    body: StmtId,
    reparse_src: Option<&[u8]>,
) -> Result<Vec<u8>, VmError> {
    let (rfd, wfd) = ctx.vm.pipe_above_stdio(ctx.world)?;
    let own_pgrp = ctx.state.core.deadline_ns.is_some();
    let (raw, st) = match ctx.world.fork_subshell() {
        Ok(ForkOutcome::Child) => {
            ctx.vm.allow_exec_replace = true;
            attach_deadline_pgrp(ctx.world, Pid(0), own_pgrp);
            ctx.state.core.subshell_depth = ctx.state.core.subshell_depth.saturating_add(1);
            ctx.state.reset_subshell_exit_traps();
            clear_bash_cmd_subst_errexit(ctx.state);
            ctx.vm.discard_inherited_temp_files(ctx.state, ctx.world);
            (ctx.vm.tail_exit_eligible, ctx.vm.in_tail_exec) = (false, false);
            ctx.vm.direct_exec_in_child = false;
            (ctx.vm.pipe_multio_in, ctx.vm.pipe_multio_out) = (false, false);
            bind_child_pipe_end(ctx.world, wfd, rfd, Fd::STDOUT);
            let run_res = match reparse_src {
                Some(src) => {
                    ctx.host
                        .eval_bytes(ctx.state, ctx.world, ctx.state.core.options.dialect, src)
                }
                None => ctx.exec_substatement_in_current_shell(unit, body),
            };
            finish_child_and_exit(ctx, run_res, true, true);
        }
        Ok(ForkOutcome::Parent { child }) => {
            attach_deadline_pgrp(ctx.world, child, own_pgrp);
            let _ = ctx.world.close_fd(wfd);
            let raw = read_all_fd_deadline(ctx.world, ctx.state, rfd, Some((child, own_pgrp)));
            let _ = ctx.world.close_fd(rfd);
            (
                raw,
                wait_pid_deadline(ctx.world, ctx.state, child, own_pgrp),
            )
        }
        Err(err) if is_enosys(err) => {
            let (raw, run_res) = capture_stdout_inproc(ctx, rfd, wfd, |c| match reparse_src {
                Some(src) => {
                    let mut child = c.state.fork_logical();
                    child.reset_subshell_exit_traps();
                    clear_bash_cmd_subst_errexit(&mut child);
                    let dialect = child.core.options.dialect;
                    c.host.eval_bytes(&mut child, c.world, dialect, src)
                }
                None => {
                    let had_errexit = c.state.core.options.get(osh_core::OptId::ErrExit);
                    clear_bash_cmd_subst_errexit(c.state);
                    let res = c.exec_substatement_isolated(unit, body);
                    if had_errexit && !c.state.core.options.get(osh_core::OptId::ErrExit) {
                        let _ = c.state.set_zsh_option("errexit", true);
                    }
                    res
                }
            })?;
            (raw, unwrap_isolated_status(run_res)?)
        }
        Err(err) => {
            let _ = ctx.world.close_fd(rfd);
            let _ = ctx.world.close_fd(wfd);
            return Err(VmError::Sys(err));
        }
    };
    ctx.state.core.last_status = st;
    Ok(raw)
}

/// Evaluates process substitution `<(...)`, `>(...)`, or Zsh `=(...)`.
pub(crate) fn exec_proc_subst<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    dir: ProcSubstDir,
    body: StmtId,
) -> Result<SmallBytes, VmError> {
    if dir == ProcSubstDir::TempFile {
        let data = exec_cmd_subst_raw(ctx, unit, body, None)?;
        return crate::vm::tempfile::create_proc_subst_tempfile(ctx, &data);
    }
    let (rfd, wfd) = ctx.vm.pipe_above_stdio(ctx.world)?;
    let read_from = dir == ProcSubstDir::ReadFrom;
    let (raw_exposed, child_end, dst) = if read_from {
        (rfd, wfd, Fd::STDOUT)
    } else {
        (wfd, rfd, Fd::STDIN)
    };
    // Place parent's exposed `/dev/fd/N` slot into an unreserved high FD BEFORE `fork_subshell()`
    // so allocation/reservation failure aborts cleanly with zero spawned child.
    let exposed = match crate::vm::fd_ops::lift_to_protected_slot(ctx.state, ctx.world, raw_exposed)
    {
        Ok(fd) => fd,
        Err(err) => {
            let _ = ctx.world.close_fd(child_end);
            return Err(err);
        }
    };
    match ctx.world.fork_subshell() {
        Ok(ForkOutcome::Child) => {
            ctx.vm.allow_exec_replace = true;
            ctx.state.core.subshell_depth = ctx.state.core.subshell_depth.saturating_add(1);
            ctx.vm.prepare_forked_child(
                ctx.state,
                ctx.world,
                crate::vm::fd_ops::ForkChildPolicy::PROC_SUBST,
            );
            (ctx.vm.tail_exit_eligible, ctx.vm.in_tail_exec) = (false, false);
            ctx.vm.direct_exec_in_child = false;
            (ctx.vm.pipe_multio_in, ctx.vm.pipe_multio_out) = (false, false);
            bind_child_pipe_end(ctx.world, child_end, exposed, dst);
            let level = if read_from { "outsubst" } else { "insubst" };
            ctx.state.core.eval_context.push(SmallBytes::from(level));
            let res = ctx.exec_substatement_in_current_shell(unit, body);
            finish_child_and_exit(ctx, res, false, false);
        }
        Ok(ForkOutcome::Parent { child }) => {
            let _ = ctx.world.close_fd(child_end);
            let _ = ctx.world.set_cloexec(exposed, false);
            let id = ctx.state.core.private_fds.register_proc_sub(exposed);
            ctx.vm.record_proc_sub((id, child));
            if ctx.state.core.options.dialect == DialectId::Bash {
                ctx.state.core.last_bg_pid = Some(child);
            }
            Ok(SmallBytes::from(format!("/dev/fd/{}", exposed.as_raw())))
        }
        Err(err) => {
            let _ = ctx.world.close_fd(exposed);
            let _ = ctx.world.close_fd(child_end);
            if is_enosys(err) {
                Ok(SmallBytes::from("/dev/null"))
            } else {
                Err(VmError::Sys(err))
            }
        }
    }
}

pub(crate) fn sub_unit_for_stmt(
    unit: &HirUnit,
    stmt: StmtId,
    func_line_base: Option<u32>,
) -> Arc<HirUnit> {
    let mut sub = unit.clone();
    sub.func_line_base = func_line_base;
    sub.set_root(stmt);
    Arc::new(sub)
}

pub(crate) fn wait_for_exit_status<W: OsWorld>(world: &mut W, pid: Pid) -> ExitStatus {
    match jobs::wait_pid_blocking(world, pid, false) {
        jobs::WaitOutcome::Exit(st) => st,
        jobs::WaitOutcome::Stopped(sig) => ExitStatus::from_signal(sig),
        jobs::WaitOutcome::Error => ExitStatus::FAILURE,
    }
}

fn close_all_pipes<W: OsWorld>(world: &mut W, pipes: &[(Fd, Fd)]) {
    for &(r, w) in pipes {
        let _ = (world.close_fd(r), world.close_fd(w));
    }
}

fn close_opt_pipes<W: OsWorld>(world: &mut W, pipes: &mut [(Option<Fd>, Option<Fd>)]) {
    for (r, w) in pipes {
        if let Some(fd) = r.take() {
            let _ = world.close_fd(fd);
        }
        if let Some(fd) = w.take() {
            let _ = world.close_fd(fd);
        }
    }
}

pub(super) fn read_all_fd<W: OsWorld>(world: &mut W, fd: Fd) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 16384];
    loop {
        match world.read_fd(fd, &mut buf) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(err) if err.is_interrupted() => continue,
            Err(_) => break,
        }
    }
    out
}

pub(super) fn strip_trailing_newlines(mut bytes: Vec<u8>) -> SmallBytes {
    while bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    SmallBytes::from(bytes)
}

pub(crate) const fn negate_status(status: ExitStatus) -> ExitStatus {
    if status.is_success() {
        ExitStatus::FAILURE
    } else {
        ExitStatus::SUCCESS
    }
}
