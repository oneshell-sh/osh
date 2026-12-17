//! Pipeline, subshell, background job, command substitution, and process substitution engine.

use std::io::Write as _;
use std::sync::Arc;

use osh_core::{ExitStatus, Fd, NulFreeBytes, Pgid, Pid, Signal, SmallBytes};
use osh_hir::{CmdSubstMode, HirUnit, ProcSubstDir, Stmt, StmtId, format_zsh_stmt};
use osh_state::{HotOptions, JobState, ShellState};
use osh_sys::{ForkOutcome, OpenFlags, OsWorld, SigDisp, WaitOpts, WaitStatus};

use crate::error::{ControlFlow, VmError};
use crate::redir::{SavedFdFrame, is_enosys, write_all_fd};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::cmd_subst_fast::{cmd_subst_needs_alias_reparse, try_exec_cmd_subst_fast};
use crate::vm::exec::{child_reset_signals, pipe_above_stdio};
use crate::vm::pipeline_fast::try_exec_pipeline_posix_spawn;
use crate::vm::step::special::try_exec_subshell_inproc;

/// Cohesive interactive foreground job-control coordinator (`setpgid`, `tcsetpgrp` handoff,
/// `WUNTRACED` wait, guaranteed TTY reclaim, and stopped-job registration).
pub(crate) struct FgJobControl {
    tty_fd: Fd,
    shell_pgid: Pgid,
    job_pgid: Option<Pgid>,
}

impl FgJobControl {
    pub(crate) fn enter<W: OsWorld>(state: &ShellState, world: &W) -> Option<Self> {
        if !state.interactive || state.subshell_depth > 0 || !state.hot_opt(HotOptions::MONITOR) {
            return None;
        }
        let tty_fd = [Fd::STDIN, Fd::STDERR, Fd::STDOUT]
            .into_iter()
            .find(|&fd| world.isatty(fd))?;
        let shell_pgid = world.tcgetpgrp(tty_fd).unwrap_or(Pgid(world.pid().0));
        Some(Self {
            tty_fd,
            shell_pgid,
            job_pgid: None,
        })
    }

    pub(crate) fn next_spawn_pgid(&self) -> Pgid {
        self.job_pgid.unwrap_or(Pgid(0))
    }

    pub(crate) fn attach_child<W: OsWorld>(&mut self, world: &mut W, pid: Pid, give_tty: bool) {
        let is_leader = self.job_pgid.is_none();
        let pgid = *self.job_pgid.get_or_insert(Pgid(pid.0));
        let _ = world.setpgid(pid, pgid);
        if give_tty && is_leader {
            let _ = world.tcsetpgrp(self.tty_fd, pgid);
        }
    }

    pub(crate) fn reclaim_tty<W: OsWorld>(&self, world: &mut W) {
        let _ = world.tcsetpgrp(self.tty_fd, self.shell_pgid);
    }

    pub(crate) fn init_forked_child<W: OsWorld>(state: &ShellState, world: &mut W, pgid: Pgid) {
        let _ = world.setpgid(Pid(0), pgid);
        for sig in child_reset_signals(state) {
            let _ = world.set_signal_disposition(sig, SigDisp::Default);
        }
    }

    pub(crate) fn wait_single<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        pid: Pid,
        command: impl FnOnce(&ShellState) -> SmallBytes,
    ) -> ExitStatus {
        self.wait_children(state, world, &[Ok(pid)], false, command)
            .pop()
            .unwrap_or(ExitStatus::FAILURE)
    }

    /// Waits for foreground job children with `WUNTRACED`, reclaims TTY, and records stopped jobs.
    pub(crate) fn wait_children<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        entries: &[Result<Pid, ExitStatus>],
        give_tty: bool,
        command: impl FnOnce(&ShellState) -> SmallBytes,
    ) -> Vec<ExitStatus> {
        if give_tty && let Some(pgid) = self.job_pgid {
            let _ = world.tcsetpgrp(self.tty_fd, pgid);
        }
        let mut statuses = Vec::with_capacity(entries.len());
        let mut stopped = None;
        for (idx, &entry) in entries.iter().enumerate() {
            match entry {
                Err(st) => statuses.push(st),
                Ok(pid) => {
                    let (st, stop_sig) = wait_pid_blocking(world, pid, true);
                    statuses.push(st);
                    if let Some(sig) = stop_sig {
                        stopped = Some((sig, idx));
                        break;
                    }
                }
            }
        }
        self.reclaim_tty(world);
        if let Some((sig, stop_idx)) = stopped {
            let live_pids: Vec<Pid> = entries[stop_idx..].iter().filter_map(|e| e.ok()).collect();
            let pgid = self
                .job_pgid
                .or_else(|| live_pids.first().map(|p| Pgid(p.0)))
                .unwrap_or(self.shell_pgid);
            let cmd_text = command(state);
            let id = state.jobs.insert(pgid, live_pids, cmd_text.clone(), false);
            state.jobs.update_state(id, JobState::Stopped(sig));
            let msg = format!(
                "\n[{}]  + suspended  {}\n",
                id.0,
                String::from_utf8_lossy(cmd_text.as_bytes())
            );
            let _ = write_all_fd(world, Fd::STDERR, msg.as_bytes());
            statuses.resize(entries.len(), ExitStatus::from_signal(sig));
        }
        statuses
    }
}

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
        } else if let Some(sts) =
            exec_pipeline_forked(ctx, unit, stmt_id, stages, pipe_stderr, &pipes)
                .inspect_err(|_| close_all_pipes(ctx.world, &pipes))?
        {
            sts
        } else {
            exec_pipeline_in_process(ctx, unit, stages, pipe_stderr, &pipes)?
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
            VmError::Exit(st) | VmError::Control(ControlFlow::Exit(st) | ControlFlow::Return(st)),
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
                let _ = write_all_fd(ctx.world, Fd::STDERR, format!("osh: {err}\n").as_bytes());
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
    pipes: &[(Fd, Fd)],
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
                if i > 0 {
                    let _ = ctx.world.dup2(pipes[i - 1].0, Fd::STDIN);
                }
                if i + 1 < n {
                    let _ = ctx.world.dup2(pipes[i].1, Fd::STDOUT);
                    if pipe_stderr.get(i).copied().unwrap_or(false) {
                        let _ = ctx.world.dup2(pipes[i].1, Fd::STDERR);
                    }
                }
                close_all_pipes(ctx.world, pipes);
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
        let last_read = pipes[n - 2].0;
        close_all_pipes(ctx.world, &pipes[..n - 2]);
        let _ = ctx.world.close_fd(pipes[n - 2].1);
        let mut saved = SavedFdFrame::new();
        let setup = saved
            .save_fd(ctx.world, Fd::STDIN)
            .and_then(|()| ctx.world.dup2(last_read, Fd::STDIN).map_err(VmError::Sys));
        let _ = ctx.world.close_fd(last_read);
        if let Err(err) = setup {
            let _ = saved.restore(ctx.world);
            for p in child_pids {
                let _ = wait_for_exit_status(ctx.world, p);
            }
            return Err(err);
        }
        let prev = (ctx.vm.pipe_multio_in, ctx.vm.pipe_multio_out);
        (ctx.vm.pipe_multio_in, ctx.vm.pipe_multio_out) = (true, false);
        let res = ctx.exec_substatement_in_current_shell(unit, stages[n - 1]);
        (ctx.vm.pipe_multio_in, ctx.vm.pipe_multio_out) = prev;
        let _ = saved.restore(ctx.world);
        Some(res)
    } else {
        close_all_pipes(ctx.world, pipes);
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
    Ok(Some(statuses))
}

fn exec_pipeline_in_process<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stages: &[StmtId],
    pipe_stderr: &[bool],
    pipes: &[(Fd, Fd)],
) -> Result<Vec<ExitStatus>, VmError> {
    let n = stages.len();
    let mut statuses = Vec::with_capacity(n);
    for (i, &stage_id) in stages.iter().enumerate() {
        let mut saved = SavedFdFrame::new();
        for (dst, src) in [
            (Fd::STDIN, (i > 0).then(|| pipes[i - 1].0)),
            (Fd::STDOUT, (i + 1 < n).then(|| pipes[i].1)),
            (
                Fd::STDERR,
                (i + 1 < n && pipe_stderr.get(i).copied().unwrap_or(false)).then(|| pipes[i].1),
            ),
        ] {
            if let Some(fd) = src {
                saved.save_fd(ctx.world, dst)?;
                ctx.world.dup2(fd, dst)?;
            }
        }

        let is_last_parent = i + 1 == n && ctx.state.policy.lastpipe;
        let stage_res = if is_last_parent {
            ctx.exec_substatement_in_current_shell(unit, stage_id)
        } else {
            ctx.exec_substatement_isolated(unit, stage_id)
        };
        let _ = saved.restore(ctx.world);
        if i > 0 {
            let _ = ctx.world.close_fd(pipes[i - 1].0);
        }
        if i + 1 < n {
            let _ = ctx.world.close_fd(pipes[i].1);
        }
        let st_res = if is_last_parent {
            stage_res
        } else {
            unwrap_isolated_status(stage_res)
        };
        statuses.push(st_res.inspect_err(|_| close_all_pipes(ctx.world, &pipes[i..]))?);
    }
    Ok(statuses)
}

/// Executes a `Stmt::Subshell` body via pure in-process fast paths, `fork_subshell`, or logical fork.
pub(crate) fn exec_subshell<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &Arc<HirUnit>,
    body: StmtId,
) -> Result<ExitStatus, VmError> {
    if let Some(st) = try_exec_subshell_inproc(ctx, unit, body)? {
        ctx.state.last_status = st;
        return Ok(st);
    }
    let mut fg = FgJobControl::enter(ctx.state, ctx.world);
    let st = match ctx.world.fork_subshell() {
        Ok(ForkOutcome::Child) => {
            if let Some(job) = fg.as_ref() {
                FgJobControl::init_forked_child(ctx.state, ctx.world, job.next_spawn_pgid());
            }
            ctx.state.subshell_depth = ctx.state.subshell_depth.saturating_add(1);
            ctx.state.reset_subshell_exit_traps();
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
            unwrap_isolated_status(ctx.exec_substatement_isolated(unit, body))?
        }
        Err(err) => return Err(VmError::Sys(err)),
    };
    ctx.state.last_status = st;
    Ok(st)
}

/// Launches an asynchronous background job (`cmd &` / `cmd &!`).
pub(crate) fn exec_async<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stmt: StmtId,
    disown: bool,
) -> Result<ExitStatus, VmError> {
    match ctx.world.fork_subshell() {
        Ok(ForkOutcome::Child) => {
            ctx.state.subshell_depth = ctx.state.subshell_depth.saturating_add(1);
            let res = ctx.exec_substatement_in_current_shell(unit, stmt);
            finish_child_and_exit(ctx, res, false, true);
        }
        Ok(ForkOutcome::Parent { child }) => {
            ctx.state.last_bg_pid = Some(child);
            if !disown {
                ctx.state
                    .jobs
                    .insert(Pgid(child.0), vec![child], SmallBytes::from("&"), true);
            }
        }
        Err(err) if is_enosys(err) => {
            let _ = ctx.exec_substatement_isolated(unit, stmt);
        }
        Err(err) => return Err(VmError::Sys(err)),
    }
    ctx.state.last_status = ExitStatus::SUCCESS;
    Ok(ExitStatus::SUCCESS)
}

fn capture_stdout_inproc<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    rfd: Fd,
    wfd: Fd,
    run: impl FnOnce(&mut ExecCtx<'_, W, B>) -> Result<ExitStatus, VmError>,
) -> Result<(Vec<u8>, Result<ExitStatus, VmError>), VmError> {
    let mut saved = SavedFdFrame::new();
    let setup = saved
        .save_fd(ctx.world, Fd::STDOUT)
        .and_then(|()| ctx.world.dup2(wfd, Fd::STDOUT).map_err(VmError::Sys));
    let _ = ctx.world.close_fd(wfd);
    if let Err(err) = setup {
        let _ = saved.restore(ctx.world);
        let _ = ctx.world.close_fd(rfd);
        return Err(err);
    }
    let run_res = run(ctx);
    let _ = saved.restore(ctx.world);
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
        let path = format!(
            "/tmp/osh-psub-{}-{}",
            ctx.world.pid().0,
            ctx.vm.next_random()
        );
        let nfb = NulFreeBytes::new(path.as_bytes())
            .map_err(|_| VmError::Runtime("invalid temp path".to_owned()))?;
        let fd = ctx.world.open_fd(&nfb, OpenFlags::WRITE_TRUNC, 0o600)?;
        let write_res = write_all_fd(ctx.world, fd, &data);
        let _ = ctx.world.close_fd(fd);
        write_res?;
        return Ok(SmallBytes::from(path));
    }
    let (rfd, wfd) = pipe_above_stdio(ctx.world)?;
    let read_from = dir == ProcSubstDir::ReadFrom;
    match ctx.world.fork_subshell() {
        Ok(ForkOutcome::Child) => {
            ctx.state.subshell_depth = ctx.state.subshell_depth.saturating_add(1);
            (ctx.vm.pipe_multio_in, ctx.vm.pipe_multio_out) = (false, false);
            for (fd, _) in ctx.vm.proc_sub_scopes.drain(..).flatten() {
                let _ = ctx.world.close_fd(fd);
            }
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
            let (exposed, drop_fd) = if read_from { (rfd, wfd) } else { (wfd, rfd) };
            let _ = ctx.world.close_fd(drop_fd);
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
