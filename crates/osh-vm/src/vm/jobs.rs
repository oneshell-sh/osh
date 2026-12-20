//! Interactive foreground job-control coordinator (`FgJobControl`) and asynchronous
//! background job / multi-stage pipeline launcher (`exec_async`).

use osh_core::{DialectId, ExitStatus, Fd, JobId, NulFreeBytes, Pgid, Pid, Signal, SmallBytes};
use osh_hir::bash_text::{CommandPart, format_bash_command};
use osh_hir::{HirUnit, Stmt, StmtId, format_zsh_stmt};
use osh_state::{JobEntry, JobState, OptId, ShellState};
use osh_sys::{
    ForkOutcome, KillTarget, OpenFlags, OsWorld, SigDisp, WaitOpts, WaitStatus, write_all_fd,
};

use super::{close_all_pipes, exec_pipeline_stage_stmt, finish_child_and_exit};
use crate::error::VmError;
use crate::redir::is_enosys;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::debug_trap::enter_child;
use crate::vm::exec::child_reset_signals;
use crate::vm::trace::{FgJobObserver, FgJobTraceEvent, emit_fg};

pub(super) enum WaitOutcome {
    Exit(ExitStatus),
    Stopped(Signal),
    Error,
}

pub(super) fn wait_pid_blocking<W: OsWorld>(
    world: &mut W,
    pid: Pid,
    untraced: bool,
) -> WaitOutcome {
    let opts = WaitOpts {
        nohang: false,
        untraced,
    };
    loop {
        match world.wait_pid(pid, opts) {
            Ok(WaitStatus::Exited(st)) => return WaitOutcome::Exit(st),
            Ok(WaitStatus::Signaled(sig)) => {
                return WaitOutcome::Exit(ExitStatus::from_signal(sig));
            }
            Ok(WaitStatus::Stopped(sig)) => return WaitOutcome::Stopped(sig),
            Ok(WaitStatus::Running) => return WaitOutcome::Exit(ExitStatus::SUCCESS),
            Err(err) if err.is_interrupted() => continue,
            Err(_) => return WaitOutcome::Error,
        }
    }
}

/// Cohesive interactive foreground job-control coordinator (`setpgid`, `tcsetpgrp` handoff,
/// `WUNTRACED` wait, guaranteed TTY reclaim, and stopped-job registration).
pub(crate) struct FgJobControl {
    tty_fd: Fd,
    shell_pgid: Pgid,
    job_pgid: Option<Pgid>,
    observer: Option<FgJobObserver>,
}

impl FgJobControl {
    pub(crate) fn enter_observed<W: OsWorld>(
        state: &ShellState,
        world: &W,
        observer: Option<&FgJobObserver>,
    ) -> Option<Self> {
        if !state.core.interactive
            || state.core.subshell_depth > 0
            || !state.core.options.get(OptId::Monitor)
        {
            return None;
        }
        let tty_fd = [Fd::STDIN, Fd::STDERR, Fd::STDOUT]
            .into_iter()
            .find(|&fd| world.isatty(fd))?;
        let shell_pgid = world.tcgetpgrp(tty_fd).unwrap_or(Pgid(world.pid().0));
        let observer = observer.cloned();
        emit_fg(&observer, FgJobTraceEvent::Enter { shell_pgid });
        Some(Self {
            tty_fd,
            shell_pgid,
            job_pgid: None,
            observer,
        })
    }

    pub(crate) fn next_spawn_pgid(&self) -> Pgid {
        self.job_pgid.unwrap_or(Pgid(0))
    }

    pub(crate) fn attach_child<W: OsWorld>(&mut self, world: &mut W, pid: Pid, give_tty: bool) {
        let is_leader = self.job_pgid.is_none();
        let pgid = *self.job_pgid.get_or_insert(Pgid(pid.0));
        let _ = world.setpgid(pid, pgid);
        let handoff = give_tty && is_leader;
        if handoff {
            let _ = world.tcsetpgrp(self.tty_fd, pgid);
        }
        emit_fg(
            &self.observer,
            FgJobTraceEvent::AttachChild {
                pgid,
                give_tty: handoff,
            },
        );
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
        let mut saw_wait_error = false;
        for (idx, &entry) in entries.iter().enumerate() {
            match entry {
                Err(st) => statuses.push(st),
                Ok(pid) => match wait_pid_blocking(world, pid, true) {
                    WaitOutcome::Exit(st) => statuses.push(st),
                    WaitOutcome::Stopped(sig) => {
                        statuses.push(ExitStatus::from_signal(sig));
                        stopped = Some((sig, idx));
                        break;
                    }
                    WaitOutcome::Error => {
                        statuses.push(ExitStatus::FAILURE);
                        saw_wait_error = true;
                    }
                },
            }
        }
        self.reclaim_tty(world);
        let tty_owner_is_shell =
            self.observer.is_some() && world.tcgetpgrp(self.tty_fd).ok() == Some(self.shell_pgid);
        if let Some((sig, stop_idx)) = stopped {
            let live_pids: Vec<Pid> = entries[stop_idx..].iter().filter_map(|e| e.ok()).collect();
            let pgid = self
                .job_pgid
                .or_else(|| live_pids.first().map(|p| Pgid(p.0)))
                .unwrap_or(self.shell_pgid);
            let cmd_text = command(state);
            let cwd = current_cwd_bytes(world);
            let id = state.session.jobs.insert_with_context(
                pgid,
                live_pids,
                cmd_text.clone(),
                false,
                cwd,
                true,
            );
            state.session.jobs.update_state(id, JobState::Stopped(sig));
            let msg = format!(
                "\n[{}]  + suspended  {}\n",
                id.0,
                String::from_utf8_lossy(cmd_text.as_bytes())
            );
            let _ = write_all_fd(world, Fd::STDERR, msg.as_bytes());
            statuses.resize(entries.len(), ExitStatus::from_signal(sig));
            emit_fg(
                &self.observer,
                FgJobTraceEvent::WaitStopped {
                    tty_owner_is_shell,
                    job_registered: state
                        .session
                        .jobs
                        .get(id)
                        .is_some_and(|j| matches!(j.state, JobState::Stopped(s) if s == sig)),
                    signal: sig,
                },
            );
        } else if saw_wait_error {
            emit_fg(
                &self.observer,
                FgJobTraceEvent::WaitError { tty_owner_is_shell },
            );
        } else {
            emit_fg(
                &self.observer,
                FgJobTraceEvent::WaitExit {
                    tty_owner_is_shell,
                    status: statuses.last().copied().unwrap_or(ExitStatus::SUCCESS),
                },
            );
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
    let monitor = ctx.state.core.options.get(OptId::Monitor);
    let cmd_text = if ctx.state.core.options.dialect == DialectId::Bash {
        SmallBytes::from(format_bash_command(
            unit,
            CommandPart::Whole(stmt),
            &ctx.state.core.interner,
        ))
    } else {
        SmallBytes::from(format_zsh_stmt(unit, stmt, &ctx.state.core.interner))
    };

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

    let redirect_stdin_devnull = !monitor
        && !ctx.state.core.private_fds.is_reserved(Fd::STDIN)
        && !ctx.state.core.stdin_from_pipeline;

    match ctx.world.fork_subshell() {
        Ok(ForkOutcome::Child) => {
            if monitor {
                FgJobControl::init_forked_child(ctx.state, ctx.world, Pgid(0));
            }
            ctx.state.core.subshell_depth = ctx.state.core.subshell_depth.saturating_add(1);
            ctx.vm.discard_inherited_temp_files(ctx.state, ctx.world);
            ctx.state.reset_subshell_exit_traps();
            if redirect_stdin_devnull {
                redirect_stdin_to_devnull(ctx.world);
            }
            enter_child(ctx.state, unit, stmt);
            if matches!(unit.stmt(stmt), Some((Stmt::Simple(_), _))) {
                ctx.vm.direct_exec_in_child = true;
            }
            let res = ctx.exec_substatement_in_current_shell(unit, stmt);
            ctx.vm.direct_exec_in_child = false;
            finish_child_and_exit(ctx, res, true, true);
        }
        Ok(ForkOutcome::Parent { child }) => {
            if monitor {
                let _ = ctx.world.setpgid(child, Pgid(child.0));
            }
            ctx.state.core.last_bg_pid = Some(child);
            if !disown {
                let cwd = current_cwd_bytes(ctx.world);
                let track_current = ctx.state.core.subshell_depth == 0;
                let id = ctx.state.session.jobs.insert_with_context(
                    Pgid(child.0),
                    vec![child],
                    cmd_text,
                    true,
                    cwd,
                    track_current,
                );
                ctx.state.session.jobs.set_job_control(id, monitor);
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
    ctx.state.core.last_status = ExitStatus::SUCCESS;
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
        pipes.push(
            ctx.vm
                .pipe_above_stdio(ctx.world)
                .inspect_err(|_| close_all_pipes(ctx.world, &pipes))?,
        );
    }

    let redirect_stdin_devnull = !monitor
        && !ctx.state.core.private_fds.is_reserved(Fd::STDIN)
        && !ctx.state.core.stdin_from_pipeline;
    let mut job_pgid: Option<Pgid> = None;
    let mut child_pids: Vec<Pid> = Vec::with_capacity(n);
    for (i, &stage_id) in stages.iter().enumerate() {
        let child_pgid = job_pgid.unwrap_or(Pgid(0));
        match ctx.world.fork_subshell() {
            Ok(ForkOutcome::Child) => {
                if monitor {
                    FgJobControl::init_forked_child(ctx.state, ctx.world, child_pgid);
                }
                ctx.state.core.subshell_depth = ctx.state.core.subshell_depth.saturating_add(1);
                ctx.vm.discard_inherited_temp_files(ctx.state, ctx.world);
                ctx.state.reset_subshell_exit_traps();
                if i > 0 {
                    let _ = ctx.world.dup2(pipes[i - 1].0, Fd::STDIN);
                } else if redirect_stdin_devnull {
                    redirect_stdin_to_devnull(ctx.world);
                }
                if i + 1 < n {
                    let _ = ctx.world.dup2(pipes[i].1, Fd::STDOUT);
                    if pipe_stderr.get(i).copied().unwrap_or(false) {
                        let _ = ctx.world.dup2(pipes[i].1, Fd::STDERR);
                    }
                }
                close_all_pipes(ctx.world, &pipes);
                (ctx.vm.pipe_multio_in, ctx.vm.pipe_multio_out) = (i > 0, i + 1 < n);
                if i > 0 {
                    ctx.state.core.stdin_from_pipeline = true;
                }
                enter_child(ctx.state, unit, stage_id);
                let res = exec_pipeline_stage_stmt(ctx, unit, stage_id);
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
                ctx.state.core.last_status = ExitStatus::SUCCESS;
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
        ctx.state.core.last_bg_pid = Some(last_pid);
    }
    if !disown && let Some(pgid) = job_pgid {
        let cwd = current_cwd_bytes(ctx.world);
        let track_current = ctx.state.core.subshell_depth == 0;
        let id = ctx.state.session.jobs.insert_with_context(
            pgid,
            child_pids.clone(),
            cmd_text,
            true,
            cwd,
            track_current,
        );
        ctx.state.session.jobs.set_job_control(id, monitor);
        if should_emit_bg_launch_notice(ctx.state, monitor) {
            emit_bg_launch_notice(ctx.world, id.0, &child_pids);
        }
    }
    ctx.state.core.last_status = ExitStatus::SUCCESS;
    Ok(ExitStatus::SUCCESS)
}

fn redirect_stdin_to_devnull<W: OsWorld>(world: &mut W) {
    let Ok(path) = NulFreeBytes::new(b"/dev/null") else {
        return;
    };
    let flags = OpenFlags {
        read: true,
        write: false,
        create: false,
        trunc: false,
        append: false,
        excl: false,
        cloexec: false,
        nonblock: false,
    };
    if let Ok(fd) = world.open_fd(&path, flags, 0)
        && fd != Fd::STDIN
    {
        let _ = world.dup2(fd, Fd::STDIN);
        let _ = world.close_fd(fd);
    }
}

fn current_cwd_bytes<W: OsWorld>(world: &W) -> SmallBytes {
    world.getcwd().map_or_else(
        |_| SmallBytes::from("."),
        |c| SmallBytes::from_slice(c.as_bytes()),
    )
}

fn should_emit_bg_launch_notice(state: &osh_state::ShellState, monitor: bool) -> bool {
    if state.core.options.dialect == DialectId::Bash {
        state.core.interactive && monitor && state.core.subshell_depth == 0
    } else {
        monitor && state.core.subshell_depth == 0
    }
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

/// Formats a job's status string matching Zsh (`running`, `suspended`, `done`, `exit N`, or signal).
#[must_use]
pub fn format_job_state_label(entry: &JobEntry) -> String {
    match entry.state {
        JobState::Running => "running".to_owned(),
        JobState::Stopped(_) => "suspended".to_owned(),
        JobState::Done(st) => {
            if let Some(sig) = entry.term_signal {
                return signal_status_label(sig).to_owned();
            }
            if st.code() == 0 {
                "done".to_owned()
            } else {
                format!("exit {}", st.code())
            }
        }
    }
}

fn signal_status_label(sig: Signal) -> &'static str {
    match sig.0 {
        1 => "hangup",
        2 => "interrupt",
        3 => "quit",
        6 => "abort",
        9 => "killed",
        11 => "segmentation fault",
        13 => "broken pipe",
        14 => "alarm",
        15 => "terminated",
        _ => "terminated",
    }
}

/// Prints Zsh interactive completion notifications for finished jobs and removes them from `jobs`.
pub fn notify_done_jobs<W: OsWorld>(state: &mut ShellState, world: &mut W) {
    if !state.core.interactive
        || state.core.subshell_depth > 0
        || state.session.jobs.is_inherited_snapshot()
    {
        return;
    }
    let long_fmt = state.get_zsh_option("longlistjobs") == Some(true);
    let done_ids: Vec<JobId> = state
        .session
        .jobs
        .iter()
        .filter(|(_, e)| matches!(e.state, JobState::Done(_)) && !e.notified)
        .map(|(&id, _)| id)
        .collect();
    if done_ids.is_empty() {
        return;
    }
    let mut out = Vec::new();
    for &id in &done_ids {
        let Some(entry) = state.session.jobs.get(id) else {
            continue;
        };
        let marker = if state.session.jobs.current() == Some(id) {
            '+'
        } else if state.session.jobs.previous() == Some(id) {
            '-'
        } else {
            ' '
        };
        let label = format_job_state_label(entry);
        let cmd = String::from_utf8_lossy(entry.command.as_bytes());
        let line = if long_fmt {
            format!("[{}]  {marker} {} {label}  {cmd}\n", id.0, entry.pgid.0)
        } else {
            format!("[{}]  {marker} {label}  {cmd}\n", id.0)
        };
        out.extend_from_slice(line.as_bytes());
    }
    for id in done_ids {
        let _ = state.session.jobs.remove(id);
    }
    if !out.is_empty() {
        let _ = write_all_fd(world, Fd::STDERR, &out);
    }
}

/// Reaps any newly completed background jobs and prints interactive completion notices.
pub fn reap_and_notify_bg_jobs<W: OsWorld>(state: &mut ShellState, world: &mut W) {
    let _ = crate::vm::traps::reap_completed_bg_jobs(state, world);
    notify_done_jobs(state, world);
}

/// Enforces Zsh `CHECK_JOBS` / `CHECK_RUNNING_JOBS` / `HUP` when an interactive shell exits.
///
/// Returns `false` when `allow_warn` is true and the first `exit` warns without exiting;
/// returns `true` when the shell should proceed with exit (after SIGHUPing live jobs if `HUP`).
pub fn check_interactive_exit_jobs<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    allow_warn: bool,
) -> bool {
    if !state.core.interactive
        || state.core.subshell_depth > 0
        || state.session.jobs.is_inherited_snapshot()
    {
        return true;
    }
    reap_and_notify_bg_jobs(state, world);

    let stopped: Vec<JobEntry> = state
        .session
        .jobs
        .iter()
        .filter(|(_, e)| matches!(e.state, JobState::Stopped(_)))
        .map(|(_, e)| e.clone())
        .collect();
    let running: Vec<JobEntry> = state
        .session
        .jobs
        .iter()
        .filter(|(_, e)| matches!(e.state, JobState::Running))
        .map(|(_, e)| e.clone())
        .collect();

    let prog = shell_prog_name(state);
    let check_jobs = state.get_zsh_option("checkjobs") != Some(false);
    let check_running = state.get_zsh_option("checkrunningjobs") != Some(false);
    if allow_warn && check_jobs && !state.session.jobs.warned_on_exit() {
        if !stopped.is_empty() {
            let msg = format!("{prog}: you have suspended jobs.\n");
            let _ = write_all_fd(world, Fd::STDERR, msg.as_bytes());
            state.session.jobs.set_exit_warning();
            return false;
        }
        if !running.is_empty() && check_running {
            let msg = format!("{prog}: you have running jobs.\n");
            let _ = write_all_fd(world, Fd::STDERR, msg.as_bytes());
            state.session.jobs.set_exit_warning();
            return false;
        }
    }

    let send_hup = state.get_zsh_option("hup") != Some(false);
    if send_hup && !running.is_empty() {
        for job in &running {
            if world
                .send_signal(KillTarget::Pgid(job.pgid), Signal(1))
                .is_err()
            {
                for &pid in &job.pids {
                    let _ = world.send_signal(KillTarget::Pid(pid), Signal(1));
                }
            }
        }
        let msg = format!("{prog}: warning: {} jobs SIGHUPed\n", running.len());
        let _ = write_all_fd(world, Fd::STDERR, msg.as_bytes());
    }
    true
}

fn shell_prog_name(state: &ShellState) -> String {
    let raw = state.core.arg0.as_bytes();
    if raw.is_empty() {
        return "osh".to_owned();
    }
    let base = raw.rsplit(|&b| b == b'/').next().unwrap_or(raw);
    let clean = base.strip_prefix(b"-").unwrap_or(base);
    if clean.is_empty() {
        "osh".to_owned()
    } else {
        String::from_utf8_lossy(clean).into_owned()
    }
}
