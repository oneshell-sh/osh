//! Pipeline, subshell, background job, command substitution, and process substitution engine.

#[path = "jobs.rs"]
mod jobs;

pub(crate) use jobs::{FgJobControl, exec_async};

use std::io::Write as _;
use std::sync::Arc;

use osh_core::{ExitStatus, Fd, Pid, Signal, SmallBytes};
use osh_hir::{CmdSubstMode, HirUnit, ProcSubstDir, Stmt, StmtId, format_zsh_stmt};
use osh_sys::{ForkOutcome, OsWorld, WaitOpts, WaitStatus};

use crate::error::{ControlFlow, VmError};
use crate::redir::{SavedFdFrame, is_enosys, write_all_fd};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::cmd_subst_fast::{cmd_subst_needs_alias_reparse, try_exec_cmd_subst_fast};
use crate::vm::exec::pipe_above_stdio;
use crate::vm::pipeline_fast::try_exec_pipeline_posix_spawn;
use crate::vm::step::special::try_exec_subshell_inproc;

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
    let (negated, start_time) = (*negated, timed.then(std::time::Instant::now));

    let (raw_st, time_stmt) = if stages.len() <= 1 {
        let st = if let Some(&first) = stages.first() {
            let s = ctx.exec_substatement_in_current_shell(unit, first)?;
            ctx.state.pipestatus = vec![s];
            s
        } else {
            ctx.state.pipestatus.clear();
            ExitStatus::SUCCESS
        };
        (st, stages.first().copied().unwrap_or(stmt_id))
    } else {
        let mut pipes = Vec::with_capacity(stages.len() - 1);
        for _ in 1..stages.len() {
            pipes.push(
                pipe_above_stdio(ctx.world).inspect_err(|_| close_all_pipes(ctx.world, &pipes))?,
            );
        }
        let statuses = if let Some(sts) =
            try_exec_pipeline_posix_spawn(ctx, unit, stmt_id, stages, pipe_stderr, &pipes)?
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
        ctx.state.pipestatus = statuses.clone();
        let raw = if ctx.state.policy.pipefail {
            statuses.iter().rev().find(|st| !st.is_success())
        } else {
            statuses.last()
        }
        .copied()
        .unwrap_or(ExitStatus::SUCCESS);
        (raw, stmt_id)
    };

    let final_st = if negated {
        negate_status(raw_st)
    } else {
        raw_st
    };
    ctx.state.last_status = final_st;
    if let Some(t0) = start_time {
        emit_timefmt_report(ctx, unit, time_stmt, t0.elapsed());
    }
    Ok(final_st)
}

fn emit_timefmt_report<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stmt_id: StmtId,
    elapsed: std::time::Duration,
) {
    const DEFAULT_TIMEFMT: &[u8] = b"%J  %U user %S system %P cpu %*E total";
    let fmt_val = ctx
        .state
        .interner
        .lookup(b"TIMEFMT")
        .and_then(|s| ctx.state.scopes.get(s, ctx.state.policy.scope_mode))
        .and_then(|slot| slot.value.as_ref())
        .map(|v| v.to_scalar_bytes(b' '));
    let fmt = fmt_val
        .as_ref()
        .map_or(DEFAULT_TIMEFMT, SmallBytes::as_bytes);
    let mut out = Vec::with_capacity(fmt.len() + 32);
    let mut i = 0usize;
    while i < fmt.len() {
        if fmt[i] != b'%' || i + 1 >= fmt.len() {
            out.push(fmt[i]);
            i += 1;
            continue;
        }
        i += 1;
        let mod_ch = if matches!(fmt[i], b'm' | b'u' | b'*')
            && matches!(fmt.get(i + 1), Some(b'E' | b'U' | b'S'))
        {
            i += 1;
            Some(fmt[i - 1])
        } else {
            None
        };
        let spec = fmt[i];
        i += 1;
        let _ = match (mod_ch, spec) {
            (None, b'%') => out.write_all(b"%"),
            (None, b'E') => write!(out, "{:.2}s", elapsed.as_secs_f64()),
            (Some(b'm'), b'E') => write!(out, "{}ms", elapsed.as_millis()),
            (Some(b'u'), b'E') => write!(out, "{}us", elapsed.as_micros()),
            (Some(b'*'), b'E') => write!(out, "{:.3}", elapsed.as_secs_f64()),
            (Some(b'm'), b'U' | b'S') => out.write_all(b"0ms"),
            (Some(b'u'), b'U' | b'S') => out.write_all(b"0us"),
            (Some(b'*'), b'U' | b'S') => out.write_all(b"0.000"),
            (None, b'U' | b'S') => out.write_all(b"0.00s"),
            (None, b'P') => out.write_all(b"0%"),
            (None, b'J') => out.write_all(&format_zsh_stmt(unit, stmt_id, &ctx.state.interner)),
            (Some(ch), other) => out.write_all(&[b'%', ch, other]),
            (None, other) => out.write_all(&[b'%', other]),
        };
    }
    out.push(b'\n');
    let _ = write_all_fd(ctx.world, Fd::STDERR, &out);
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
                    VmError::State(se) => se.format_with_interner(&ctx.state.interner),
                    other => other.to_string(),
                };
                crate::vm::xtrace::write_diag_stderr(ctx.state, ctx.world, None, text.as_bytes());
            }
            ExitStatus::FAILURE
        }
    };
    if run_exit_traps {
        st = crate::vm::traps::run_subshell_exit_traps(ctx.state, ctx.world, ctx.host, st);
    }
    ctx.world.exit_subshell(st);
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
    let run_last_in_parent = ctx.state.policy.lastpipe;
    let fork_count = if run_last_in_parent { n - 1 } else { n };
    let mut fg = FgJobControl::enter(ctx.state, ctx.world);
    let mut child_pids: Vec<Pid> = Vec::with_capacity(fork_count);

    for i in 0..fork_count {
        let child_pgid = fg.as_ref().map(FgJobControl::next_spawn_pgid);
        match ctx.world.fork_subshell() {
            Ok(ForkOutcome::Child) => {
                if let Some(pg) = child_pgid {
                    FgJobControl::init_forked_child(ctx.state, ctx.world, pg);
                }
                ctx.state.subshell_depth = ctx.state.subshell_depth.saturating_add(1);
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
                let res = ctx.exec_substatement_in_current_shell(unit, stages[i]);
                finish_child_and_exit(ctx, res, true, false);
            }
            Ok(ForkOutcome::Parent { child }) => {
                if let Some(job) = fg.as_mut() {
                    job.attach_child(ctx.world, child, !run_last_in_parent);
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
        let mut saved = SavedFdFrame::new();
        let setup = saved
            .save_fd(ctx.state, ctx.world, Fd::STDIN)
            .and_then(|()| ctx.world.dup2(last_read, Fd::STDIN).map_err(VmError::Sys));
        let _ = ctx.world.close_fd(last_read);
        if let Err(err) = setup {
            let _ = saved.restore(ctx.state, ctx.world);
            for p in child_pids {
                let _ = wait_for_exit_status(ctx.world, p);
            }
            return Err(err);
        }
        let prev = (ctx.vm.pipe_multio_in, ctx.vm.pipe_multio_out);
        (ctx.vm.pipe_multio_in, ctx.vm.pipe_multio_out) = (true, false);
        let res = ctx.exec_substatement_in_current_shell(unit, stages[n - 1]);
        (ctx.vm.pipe_multio_in, ctx.vm.pipe_multio_out) = prev;
        let _ = saved.restore(ctx.state, ctx.world);
        Some(res)
    } else {
        close_opt_pipes(ctx.world, pipes);
        None
    };

    let mut statuses = match fg.as_mut() {
        Some(job) => {
            let entries: Vec<_> = child_pids.into_iter().map(Ok).collect();
            job.wait_children(ctx.state, ctx.world, &entries, run_last_in_parent, |st| {
                SmallBytes::from(format_zsh_stmt(unit, stmt_id, &st.interner))
            })
        }
        None => child_pids
            .into_iter()
            .map(|p| wait_for_exit_status(ctx.world, p))
            .collect(),
    };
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

        let is_last_parent = i + 1 == n && ctx.state.policy.lastpipe;
        let stage_res = if is_last_parent {
            ctx.exec_substatement_in_current_shell(unit, stage_id)
        } else {
            ctx.exec_substatement_isolated(unit, stage_id)
        };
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
        ctx.state.last_status = st;
        return Ok(st);
    }
    if let Err(err) = inproc {
        ctx.vm.tail_exit_eligible = prev_eligible;
        return Err(err);
    }
    let mut fg = FgJobControl::enter(ctx.state, ctx.world);
    let st = match ctx.world.fork_subshell() {
        Ok(ForkOutcome::Child) => {
            if let Some(job) = fg.as_ref() {
                FgJobControl::init_forked_child(ctx.state, ctx.world, job.next_spawn_pgid());
            }
            ctx.state.subshell_depth = ctx.state.subshell_depth.saturating_add(1);
            ctx.state.reset_subshell_exit_traps();
            ctx.vm.discard_inherited_temp_files(ctx.state, ctx.world);
            ctx.vm.tail_exit_eligible = inherited_tail;
            ctx.vm.in_tail_exec = false;
            let res = ctx.exec_substatement_in_current_shell(unit, body);
            finish_child_and_exit(ctx, res, true, true);
        }
        Ok(ForkOutcome::Parent { child }) => match fg.as_mut() {
            Some(job) => {
                job.attach_child(ctx.world, child, true);
                job.wait_single(ctx.state, ctx.world, child, |st| {
                    SmallBytes::from(format_zsh_stmt(unit, body, &st.interner))
                })
            }
            None => wait_for_exit_status(ctx.world, child),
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
    ctx.state.last_status = st;
    crate::vm::traps::poll_signal_traps(ctx)?;
    Ok(ctx.state.last_status)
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

/// Captures command substitution `$(...)` / `` `...` `` / `${| ... }` output, stripping trailing `\n`.
pub(crate) fn exec_cmd_subst<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    body: StmtId,
    mode: CmdSubstMode,
) -> Result<SmallBytes, VmError> {
    ctx.vm.cmd_subst_ran = true;
    if matches!(unit.stmt(body), Some((Stmt::Empty, _))) {
        ctx.state.last_status = ExitStatus::SUCCESS;
        return Ok(SmallBytes::empty());
    }
    ctx.state.eval_context.push(SmallBytes::from("cmdsubst"));
    let saved_tail = (ctx.vm.tail_exit_eligible, ctx.vm.in_tail_exec);
    (ctx.vm.tail_exit_eligible, ctx.vm.in_tail_exec) = (false, false);
    let res = (|| -> Result<SmallBytes, VmError> {
        if mode == CmdSubstMode::NoFork {
            let (rfd, wfd) = pipe_above_stdio(ctx.world)?;
            let (raw, run_res) = capture_stdout_inproc(ctx, rfd, wfd, |c| {
                c.exec_substatement_in_current_shell(unit, body)
            })?;
            ctx.state.last_status = run_res?;
            return Ok(strip_trailing_newlines(raw));
        }
        let reparse_src = cmd_subst_needs_alias_reparse(unit, body, ctx.state).then(|| {
            osh_hir::zsh_text::format_zsh_stmt_structural(unit, body, &ctx.state.interner)
        });
        if reparse_src.is_none()
            && let Some(fast) = try_exec_cmd_subst_fast(ctx, unit, body)?
        {
            return Ok(fast);
        }
        let raw = exec_cmd_subst_raw(ctx, unit, body, reparse_src.as_deref())?;
        Ok(strip_trailing_newlines(raw))
    })();
    (ctx.vm.tail_exit_eligible, ctx.vm.in_tail_exec) = saved_tail;
    ctx.state.eval_context.pop();
    res
}

/// Captures raw stdout bytes of a subshell command (preserving trailing `\n`, used by `=(...)`).
fn exec_cmd_subst_raw<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    body: StmtId,
    reparse_src: Option<&[u8]>,
) -> Result<Vec<u8>, VmError> {
    let (rfd, wfd) = pipe_above_stdio(ctx.world)?;
    let (raw, st) = match ctx.world.fork_subshell() {
        Ok(ForkOutcome::Child) => {
            ctx.state.subshell_depth = ctx.state.subshell_depth.saturating_add(1);
            ctx.state.reset_subshell_exit_traps();
            ctx.vm.discard_inherited_temp_files(ctx.state, ctx.world);
            (ctx.vm.tail_exit_eligible, ctx.vm.in_tail_exec) = (false, false);
            (ctx.vm.pipe_multio_in, ctx.vm.pipe_multio_out) = (false, false);
            bind_child_pipe_end(ctx.world, wfd, rfd, Fd::STDOUT);
            let run_res = match reparse_src {
                Some(src) => {
                    ctx.host
                        .eval_bytes(ctx.state, ctx.world, ctx.state.policy.dialect, src)
                }
                None => ctx.exec_substatement_in_current_shell(unit, body),
            };
            finish_child_and_exit(ctx, run_res, true, true);
        }
        Ok(ForkOutcome::Parent { child }) => {
            let _ = ctx.world.close_fd(wfd);
            let raw = read_all_fd(ctx.world, rfd);
            let _ = ctx.world.close_fd(rfd);
            (raw, wait_for_exit_status(ctx.world, child))
        }
        Err(err) if is_enosys(err) => {
            let (raw, run_res) = capture_stdout_inproc(ctx, rfd, wfd, |c| match reparse_src {
                Some(src) => {
                    let mut child = c.state.fork_logical();
                    child.reset_subshell_exit_traps();
                    let dialect = child.policy.dialect;
                    c.host.eval_bytes(&mut child, c.world, dialect, src)
                }
                None => c.exec_substatement_isolated(unit, body),
            })?;
            (raw, unwrap_isolated_status(run_res)?)
        }
        Err(err) => {
            let _ = ctx.world.close_fd(rfd);
            let _ = ctx.world.close_fd(wfd);
            return Err(VmError::Sys(err));
        }
    };
    ctx.state.last_status = st;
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
    let (rfd, wfd) = pipe_above_stdio(ctx.world)?;
    let read_from = dir == ProcSubstDir::ReadFrom;
    match ctx.world.fork_subshell() {
        Ok(ForkOutcome::Child) => {
            ctx.state.subshell_depth = ctx.state.subshell_depth.saturating_add(1);
            ctx.vm.prepare_forked_child(
                ctx.state,
                ctx.world,
                crate::vm::fd_ops::ForkChildPolicy::HELPER,
            );
            (ctx.vm.tail_exit_eligible, ctx.vm.in_tail_exec) = (false, false);
            (ctx.vm.pipe_multio_in, ctx.vm.pipe_multio_out) = (false, false);
            let (keep, drop_fd, dst) = if read_from {
                (wfd, rfd, Fd::STDOUT)
            } else {
                (rfd, wfd, Fd::STDIN)
            };
            bind_child_pipe_end(ctx.world, keep, drop_fd, dst);
            let res = ctx.exec_substatement_in_current_shell(unit, body);
            finish_child_and_exit(ctx, res, false, false);
        }
        Ok(ForkOutcome::Parent { child }) => {
            let (raw_exposed, drop_fd) = if read_from { (rfd, wfd) } else { (wfd, rfd) };
            let _ = ctx.world.close_fd(drop_fd);
            let min_hi = Fd::new(crate::vm::fd_ops::PRIVATE_FD_MIN).expect("valid min fd");
            let exposed = if raw_exposed.as_raw() >= crate::vm::fd_ops::PRIVATE_FD_MIN
                && !ctx.state.private_fds.is_reserved(raw_exposed)
            {
                raw_exposed
            } else if let Ok(hi) = crate::vm::fd_ops::dup_protected_slot(
                ctx.state,
                ctx.world,
                raw_exposed,
                min_hi,
                None,
            ) {
                let _ = ctx.world.close_fd(raw_exposed);
                hi
            } else {
                raw_exposed
            };
            let _ = ctx.world.set_cloexec(exposed, false);
            ctx.vm.record_proc_sub(exposed, child);
            Ok(SmallBytes::from(format!("/dev/fd/{}", exposed.as_raw())))
        }
        Err(err) => {
            let _ = ctx.world.close_fd(rfd);
            let _ = ctx.world.close_fd(wfd);
            if is_enosys(err) {
                Ok(SmallBytes::from("/dev/null"))
            } else {
                Err(VmError::Sys(err))
            }
        }
    }
}

pub(crate) fn sub_unit_for_stmt(unit: &HirUnit, stmt: StmtId) -> Arc<HirUnit> {
    let mut sub = unit.clone();
    sub.set_root(stmt);
    Arc::new(sub)
}

fn wait_pid_blocking<W: OsWorld>(
    world: &mut W,
    pid: Pid,
    untraced: bool,
) -> (ExitStatus, Option<Signal>) {
    let opts = WaitOpts {
        nohang: false,
        untraced,
    };
    loop {
        match world.wait_pid(pid, opts) {
            Ok(WaitStatus::Exited(st)) => return (st, None),
            Ok(WaitStatus::Signaled(sig)) => return (ExitStatus::from_signal(sig), None),
            Ok(WaitStatus::Stopped(sig)) => return (ExitStatus::from_signal(sig), Some(sig)),
            Ok(WaitStatus::Running) => return (ExitStatus::SUCCESS, None),
            Err(err) if err.is_interrupted() => continue,
            Err(_) => return (ExitStatus::FAILURE, None),
        }
    }
}

pub(crate) fn wait_for_exit_status<W: OsWorld>(world: &mut W, pid: Pid) -> ExitStatus {
    wait_pid_blocking(world, pid, false).0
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

impl crate::vm::ShellVm {
    pub(crate) fn push_proc_sub_scope(&mut self) {
        self.proc_sub_scopes.push(Vec::new());
        self.temp_file_scopes.push(Vec::new());
    }

    pub(crate) fn record_proc_sub(&mut self, fd: Fd, pid: Pid) {
        match self.proc_sub_scopes.last_mut() {
            Some(top) => top.push((fd, pid)),
            None => self.proc_sub_scopes.push(vec![(fd, pid)]),
        }
    }

    pub(crate) fn record_temp_file(&mut self, entry: crate::vm::tempfile::OwnedTempFile) {
        match self.temp_file_scopes.last_mut() {
            Some(top) => top.push(entry),
            None => self.temp_file_scopes.push(vec![entry]),
        }
    }

    pub(crate) fn pop_proc_sub_scope(
        &mut self,
    ) -> (Vec<(Fd, Pid)>, Vec<crate::vm::tempfile::OwnedTempFile>) {
        (
            self.proc_sub_scopes.pop().unwrap_or_default(),
            self.temp_file_scopes.pop().unwrap_or_default(),
        )
    }

    pub(crate) fn cleanup_proc_subs<W: OsWorld>(
        &mut self,
        state: &mut osh_state::ShellState,
        world: &mut W,
        (items, temps): (Vec<(Fd, Pid)>, Vec<crate::vm::tempfile::OwnedTempFile>),
    ) {
        for &(fd, _) in &items {
            let _ = world.close_fd(fd);
        }
        for (_, pid) in items {
            let _ = wait_for_exit_status(world, pid);
        }
        self.cleanup_temp_files(state, world, temps);
    }
}
