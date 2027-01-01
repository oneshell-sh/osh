//! Interactive foreground job-control coordinator (`FgJobControl`) and asynchronous
//! background job / multi-stage pipeline launcher (`exec_async`).

use osh_core::{ExitStatus, Fd, NulFreeBytes, Pgid, Pid, Signal, SmallBytes};
use osh_hir::bash_text::{CommandPart, format_bash_command};
use osh_hir::{HirUnit, Stmt, StmtId, format_zsh_stmt};
use osh_state::{JobState, OptId, ShellState};
use osh_sys::{ForkOutcome, OpenFlags, OsWorld, SigDisp, WaitOpts, WaitStatus, write_all_fd};

use super::pipeline::{close_all_pipes, exec_pipeline_stage_stmt, finish_child_and_exit};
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

fn wait_fg_pid_reaping_others<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    pid: Pid,
    untraced: bool,
) -> WaitOutcome {
    let opts = WaitOpts {
        nohang: false,
        untraced,
    };
    loop {
        match world.wait_any(opts) {
            Ok(Some((got, st))) if got == pid => {
                return match st {
                    WaitStatus::Exited(s) => WaitOutcome::Exit(s),
                    WaitStatus::Signaled(sig) => WaitOutcome::Exit(ExitStatus::from_signal(sig)),
                    WaitStatus::Stopped(sig) => WaitOutcome::Stopped(sig),
                    WaitStatus::Running => WaitOutcome::Exit(ExitStatus::SUCCESS),
                };
            }
            Ok(Some((got, st))) => osh_state::record_reaped_child(state, got, st),
            Ok(None) => return WaitOutcome::Error,
            Err(err) if err.is_interrupted() => continue,
            Err(err) if is_enosys(err) => return wait_pid_blocking(world, pid, untraced),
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

    /// Initializes a forked foreground child: joins `pgid`, acquires the controlling TTY for the
    /// job leader before resetting `SIGTTOU`/`SIGTTIN`/`SIGTSTP` (and `SIGINT`/`SIGQUIT`), then
    /// restores default dispositions for `child_reset_signals(state)`.
    ///
    /// Calling `tcsetpgrp` while `SIGTTOU` is still ignored avoids self-stop if the child wins
    /// the `fork` race against the parent's `attach_child`.
    pub(crate) fn init_forked_fg_child<W: OsWorld>(
        &self,
        state: &ShellState,
        world: &mut W,
        give_tty: bool,
    ) {
        let pgid = self.next_spawn_pgid();
        let _ = world.setpgid(Pid(0), pgid);
        if give_tty && pgid.0 == 0 && world.isatty(self.tty_fd) {
            let _ = world.tcsetpgrp(self.tty_fd, Pgid(world.pid().0));
        }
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
        let reap_others = entries.len() == 1
            && state.core.interactive
            && state.core.subshell_depth == 0
            && (!state.session.jobs.is_empty()
                || state.session.jobs.has_detached_procsubs()
                || state.core.last_bg_pid.is_some());
        for (idx, &entry) in entries.iter().enumerate() {
            match entry {
                Err(st) => statuses.push(st),
                Ok(pid) => match if reap_others {
                    wait_fg_pid_reaping_others(state, world, pid, true)
                } else {
                    wait_pid_blocking(world, pid, true)
                } {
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
    let cmd_text = if ctx.state.core.options.dialect.caps().bash_ext {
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
            ctx.vm.allow_exec_replace = true;
            if monitor {
                FgJobControl::init_forked_child(ctx.state, ctx.world, Pgid(0));
            } else {
                init_nonmonitor_async_child(ctx.state, ctx.world);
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
                ctx.vm.allow_exec_replace = true;
                if monitor {
                    FgJobControl::init_forked_child(ctx.state, ctx.world, child_pgid);
                } else {
                    init_nonmonitor_async_child(ctx.state, ctx.world);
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
                for pid in child_pids {
                    let _ = wait_pid_blocking(ctx.world, pid, false);
                }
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

fn init_nonmonitor_async_child<W: OsWorld>(state: &mut ShellState, world: &mut W) {
    state.core.async_ignore_int_quit = true;
    let _ = world.set_signal_disposition(Signal::INT, SigDisp::Ignore);
    let _ = world.set_signal_disposition(Signal::QUIT, SigDisp::Ignore);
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
    if state.core.options.dialect.caps().bash_ext {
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

#[cfg(test)]
mod tests {
    use super::*;
    use osh_core::DialectId;
    use osh_sys::{
        DirEntry, FdIo, FileMeta, FsOps, HostInfo, KillTarget, MockWorld, NetOps, ProcessOps,
        SignalOps, SignalSet, SpawnSpec, SysError, TtyOps,
    };
    use std::sync::atomic::AtomicU64;

    #[derive(Debug, Clone, Eq, PartialEq)]
    enum Call {
        SetPgid(Pid, Pgid),
        TcSetPgrp(Fd, Pgid),
        ResetSig(Signal),
    }

    struct RecordingWorld {
        inner: MockWorld,
        calls: Vec<Call>,
    }

    impl RecordingWorld {
        fn new_tty(pid: Pid, shell_pgid: Pgid) -> Self {
            let mut inner = MockWorld::new();
            inner.set_pid(pid);
            inner.set_tty(Fd::STDIN, "/dev/pts/0");
            let _ = inner.tcsetpgrp(Fd::STDIN, shell_pgid);
            Self {
                inner,
                calls: Vec::new(),
            }
        }
    }

    impl FdIo for RecordingWorld {
        fn pipe_cloexec(&mut self) -> Result<(Fd, Fd), SysError> {
            self.inner.pipe_cloexec()
        }
        fn dup_high_cloexec(&mut self, fd: Fd, min_fd: Fd) -> Result<Fd, SysError> {
            self.inner.dup_high_cloexec(fd, min_fd)
        }
        fn open_fd(&mut self, p: &NulFreeBytes, f: OpenFlags, m: u32) -> Result<Fd, SysError> {
            self.inner.open_fd(p, f, m)
        }
        fn dup2(&mut self, from: Fd, to: Fd) -> Result<(), SysError> {
            self.inner.dup2(from, to)
        }
        fn close_fd(&mut self, fd: Fd) -> Result<(), SysError> {
            self.inner.close_fd(fd)
        }
        fn read_fd(&mut self, fd: Fd, buf: &mut [u8]) -> Result<usize, SysError> {
            self.inner.read_fd(fd, buf)
        }
        fn write_fd(&mut self, fd: Fd, buf: &[u8]) -> Result<usize, SysError> {
            self.inner.write_fd(fd, buf)
        }
        fn fstat_fd(&self, fd: Fd) -> Result<FileMeta, SysError> {
            self.inner.fstat_fd(fd)
        }
        fn ftruncate_fd(&mut self, fd: Fd, len: u64) -> Result<(), SysError> {
            self.inner.ftruncate_fd(fd, len)
        }
    }

    impl FsOps for RecordingWorld {
        fn getcwd(&self) -> Result<NulFreeBytes, SysError> {
            self.inner.getcwd()
        }
        fn chdir(&mut self, path: &NulFreeBytes) -> Result<(), SysError> {
            self.inner.chdir(path)
        }
        fn stat(&self, path: &NulFreeBytes) -> Result<FileMeta, SysError> {
            self.inner.stat(path)
        }
        fn lstat(&self, path: &NulFreeBytes) -> Result<FileMeta, SysError> {
            self.inner.lstat(path)
        }
        fn read_dir(&self, path: &NulFreeBytes) -> Result<Vec<DirEntry>, SysError> {
            self.inner.read_dir(path)
        }
        fn umask(&mut self, mask: Option<u32>) -> u32 {
            self.inner.umask(mask)
        }
    }

    impl ProcessOps for RecordingWorld {
        fn spawn_external(&mut self, spec: &SpawnSpec) -> Result<Pid, SysError> {
            self.inner.spawn_external(spec)
        }
        fn fork_subshell(&mut self) -> Result<ForkOutcome, SysError> {
            self.inner.fork_subshell()
        }
        fn exit_subshell(&mut self, status: ExitStatus) -> ! {
            self.inner.exit_subshell(status)
        }
        fn wait_pid(&mut self, pid: Pid, opts: WaitOpts) -> Result<WaitStatus, SysError> {
            self.inner.wait_pid(pid, opts)
        }
        fn spawn_multio_tee(&mut self, i: Fd, o: &[Fd]) -> Result<Pid, SysError> {
            self.inner.spawn_multio_tee(i, o)
        }
        fn spawn_multio_cat(&mut self, i: &[Fd], o: Fd) -> Result<Pid, SysError> {
            self.inner.spawn_multio_cat(i, o)
        }
    }

    impl SignalOps for RecordingWorld {
        fn send_signal(&mut self, t: KillTarget, sig: Signal) -> Result<(), SysError> {
            self.inner.send_signal(t, sig)
        }
        fn set_signal_disposition(&mut self, sig: Signal, disp: SigDisp) -> Result<(), SysError> {
            if disp == SigDisp::Default {
                self.calls.push(Call::ResetSig(sig));
            }
            self.inner.set_signal_disposition(sig, disp)
        }
        fn take_pending_signals(&mut self) -> SignalSet {
            self.inner.take_pending_signals()
        }
        fn take_pending_signals_masked(&mut self, mask: SignalSet) -> SignalSet {
            self.inner.take_pending_signals_masked(mask)
        }
        fn pending_signals_atomic(&self) -> &AtomicU64 {
            self.inner.pending_signals_atomic()
        }
    }

    impl TtyOps for RecordingWorld {
        fn isatty(&self, fd: Fd) -> bool {
            self.inner.isatty(fd)
        }
        fn setpgid(&mut self, pid: Pid, pgid: Pgid) -> Result<(), SysError> {
            self.calls.push(Call::SetPgid(pid, pgid));
            self.inner.setpgid(pid, pgid)
        }
        fn tcgetpgrp(&self, fd: Fd) -> Result<Pgid, SysError> {
            self.inner.tcgetpgrp(fd)
        }
        fn tcsetpgrp(&mut self, fd: Fd, pgid: Pgid) -> Result<(), SysError> {
            self.calls.push(Call::TcSetPgrp(fd, pgid));
            self.inner.tcsetpgrp(fd, pgid)
        }
    }

    impl HostInfo for RecordingWorld {
        fn pid(&self) -> Pid {
            self.inner.pid()
        }
    }

    impl NetOps for RecordingWorld {}

    #[test]
    fn init_forked_fg_child_acquires_tty_before_signal_reset() {
        let mut state = ShellState::new(DialectId::Zsh, true);
        state.core.options.set(OptId::Monitor, true);
        let mut world = RecordingWorld::new_tty(Pid(42), Pgid(10));
        let fg = FgJobControl::enter_observed(&state, &world, None).expect("fg");

        fg.init_forked_fg_child(&state, &mut world, true);

        assert_eq!(world.calls[0], Call::SetPgid(Pid(0), Pgid(0)));
        assert_eq!(world.calls[1], Call::TcSetPgrp(Fd::STDIN, Pgid(42)));
        assert!(
            world.calls[2..]
                .iter()
                .all(|c| matches!(c, Call::ResetSig(_)))
        );
        assert!(world.calls[2..].contains(&Call::ResetSig(Signal::TTOU)));
        assert!(world.calls[2..].contains(&Call::ResetSig(Signal::TTIN)));
        assert!(world.calls[2..].contains(&Call::ResetSig(Signal::TSTP)));
    }

    #[test]
    fn init_forked_fg_child_skips_tty_when_not_granted_or_not_leader() {
        let mut state = ShellState::new(DialectId::Zsh, true);
        state.core.options.set(OptId::Monitor, true);
        let mut world = RecordingWorld::new_tty(Pid(42), Pgid(10));
        let mut fg = FgJobControl::enter_observed(&state, &world, None).expect("fg");

        fg.init_forked_fg_child(&state, &mut world, false);
        assert!(
            !world
                .calls
                .iter()
                .any(|c| matches!(c, Call::TcSetPgrp(_, _)))
        );

        world.calls.clear();
        fg.job_pgid = Some(Pgid(41));
        fg.init_forked_fg_child(&state, &mut world, true);
        assert_eq!(world.calls[0], Call::SetPgid(Pid(0), Pgid(41)));
        assert!(
            !world
                .calls
                .iter()
                .any(|c| matches!(c, Call::TcSetPgrp(_, _)))
        );
    }
}
