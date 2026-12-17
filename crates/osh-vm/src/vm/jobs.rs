//! Interactive foreground job-control coordinator (`FgJobControl`) and asynchronous
//! background job / multi-stage pipeline launcher (`exec_async`).

use osh_core::{ExitStatus, Fd, Pgid, Pid, Signal, SmallBytes};
use osh_hir::{HirUnit, Stmt, StmtId, format_zsh_stmt};
use osh_state::{HotOptions, JobState, ShellState};
use osh_sys::{ForkOutcome, OsWorld, SigDisp};

use super::{close_all_pipes, finish_child_and_exit, wait_pid_blocking};
use crate::error::VmError;
use crate::redir::{is_enosys, write_all_fd};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::exec::{child_reset_signals, pipe_above_stdio};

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
        let mut stopped: Option<(Signal, usize)> = None;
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

/// Launches an asynchronous background job (`cmd &` / `cmd &!`).
///
/// Multi-stage pipelines fork each stage directly under the parent shell (closing all pipe ends
/// in the parent immediately so early reader exit delivers `SIGPIPE` to writers), share one
/// background process group under `MONITOR`, and emit `[<job_id>] <pid1> <pid2>...\n` when
/// `MONITOR` is enabled.
pub(crate) fn exec_async<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stmt: StmtId,
    disown: bool,
) -> Result<ExitStatus, VmError> {
    let monitor = ctx.state.hot_opt(HotOptions::MONITOR);
    let cmd_text = SmallBytes::from(format_zsh_stmt(unit, stmt, &ctx.state.interner));

    if let Some((
        Stmt::Pipeline {
            stages,
            pipe_stderr,
            ..
        },
        _,
    )) = unit.stmt(stmt)
        && stages.len() >= 2
    {
        return exec_async_pipeline(ctx, unit, stages, pipe_stderr, disown, monitor, cmd_text);
    }

    match ctx.world.fork_subshell() {
        Ok(ForkOutcome::Child) => {
            if monitor {
                FgJobControl::init_forked_child(ctx.state, ctx.world, Pgid(0));
            }
            ctx.state.subshell_depth = ctx.state.subshell_depth.saturating_add(1);
            ctx.state.reset_subshell_exit_traps();
            let res = ctx.exec_substatement_in_current_shell(unit, stmt);
            finish_child_and_exit(ctx, res, true, true);
        }
        Ok(ForkOutcome::Parent { child }) => {
            if monitor {
                let _ = ctx.world.setpgid(child, Pgid(child.0));
            }
            ctx.state.last_bg_pid = Some(child);
            if !disown {
                let id = ctx
                    .state
                    .jobs
                    .insert(Pgid(child.0), vec![child], cmd_text, true);
                if should_emit_bg_launch_notice(ctx.state, monitor) {
                    emit_bg_launch_notice(ctx.world, id.0, &[child]);
                }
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

fn exec_async_pipeline<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stages: &[StmtId],
    pipe_stderr: &[bool],
    disown: bool,
    monitor: bool,
    cmd_text: SmallBytes,
) -> Result<ExitStatus, VmError> {
    let n = stages.len();
    let mut pipes = Vec::with_capacity(n - 1);
    for _ in 1..n {
        pipes
            .push(pipe_above_stdio(ctx.world).inspect_err(|_| close_all_pipes(ctx.world, &pipes))?);
    }

    let mut job_pgid: Option<Pgid> = None;
    let mut child_pids: Vec<Pid> = Vec::with_capacity(n);
    for (i, &stage_id) in stages.iter().enumerate() {
        let child_pgid = job_pgid.unwrap_or(Pgid(0));
        match ctx.world.fork_subshell() {
            Ok(ForkOutcome::Child) => {
                if monitor {
                    FgJobControl::init_forked_child(ctx.state, ctx.world, child_pgid);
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
                close_all_pipes(ctx.world, &pipes);
                (ctx.vm.pipe_multio_in, ctx.vm.pipe_multio_out) = (i > 0, i + 1 < n);
                let res = ctx.exec_substatement_in_current_shell(unit, stage_id);
                finish_child_and_exit(ctx, res, true, false);
            }
            Ok(ForkOutcome::Parent { child }) => {
                let pgid = *job_pgid.get_or_insert(Pgid(child.0));
                if monitor {
                    let _ = ctx.world.setpgid(child, pgid);
                }
                child_pids.push(child);
            }
            Err(err) if is_enosys(err) && i == 0 => {
                close_all_pipes(ctx.world, &pipes);
                for &sid in stages {
                    let _ = ctx.exec_substatement_isolated(unit, sid);
                }
                ctx.state.last_status = ExitStatus::SUCCESS;
                return Ok(ExitStatus::SUCCESS);
            }
            Err(err) => {
                close_all_pipes(ctx.world, &pipes);
                return Err(VmError::Sys(err));
            }
        }
    }

    close_all_pipes(ctx.world, &pipes);
    if let Some(&last_pid) = child_pids.last() {
        ctx.state.last_bg_pid = Some(last_pid);
    }
    if !disown && let Some(pgid) = job_pgid {
        let id = ctx
            .state
            .jobs
            .insert(pgid, child_pids.clone(), cmd_text, true);
        if should_emit_bg_launch_notice(ctx.state, monitor) {
            emit_bg_launch_notice(ctx.world, id.0, &child_pids);
        }
    }
    ctx.state.last_status = ExitStatus::SUCCESS;
    Ok(ExitStatus::SUCCESS)
}

fn should_emit_bg_launch_notice(state: &osh_state::ShellState, monitor: bool) -> bool {
    monitor
        && state.subshell_depth == 0
        && state.current_source_file.is_none()
        && !state
            .scopes
            .frames
            .iter()
            .any(|f| matches!(f.kind, osh_state::ScopeKind::Function { .. }))
}

fn emit_bg_launch_notice<W: OsWorld>(world: &mut W, job_id: u32, pids: &[Pid]) {
    let mut line = format!("[{job_id}]");
    for pid in pids {
        line.push(' ');
        line.push_str(&pid.0.to_string());
    }
    line.push('\n');
    let _ = write_all_fd(world, Fd::STDOUT, line.as_bytes());
}
