//! Background job status formatting, reaping, notifications, and exit checks over [`crate::JobTable`].

use osh_core::{ExitStatus, Fd, JobId, Pid, Signal, SmallBytes};
use osh_sys::{KillTarget, OsWorld, WaitOpts, WaitStatus, write_all_fd};

use crate::shell_state::ShellState;
use crate::tables::{JobEntry, JobState};

/// The argument with which Zsh calls the function that traps `signal`.
#[must_use]
pub fn signal_arg(signal: Signal) -> SmallBytes {
    SmallBytes::from(signal.0.to_string())
}

/// Reaps any exited detached process-substitution children with `WNOHANG`, recording their
/// exit statuses so `wait $!` remains observable.
pub fn reap_detached_procsubs<W: OsWorld>(state: &mut ShellState, world: &mut W) -> usize {
    if state.session.jobs.is_inherited_snapshot() || !state.session.jobs.has_detached_procsubs() {
        return 0;
    }
    let pending = state.session.jobs.take_detached_procsubs();
    let opts = WaitOpts {
        nohang: true,
        untraced: false,
    };
    let mut still_running = Vec::with_capacity(pending.len());
    let mut reaped = 0usize;
    for pid in pending {
        match world.wait_pid(pid, opts) {
            Ok(WaitStatus::Exited(st)) => {
                state.session.jobs.record_procsub_status(pid, st);
                reaped += 1;
            }
            Ok(WaitStatus::Signaled(sig)) => {
                state
                    .session
                    .jobs
                    .record_procsub_status(pid, ExitStatus::from_signal(sig));
                reaped += 1;
            }
            Ok(WaitStatus::Running | WaitStatus::Stopped(_)) => still_running.push(pid),
            Err(err) if err.is_interrupted() => still_running.push(pid),
            Err(_) => {}
        }
    }
    state.session.jobs.restore_detached_procsubs(still_running);
    reaped
}

/// Reaps any zombie children inherited across `exec zsh` / `exec osh` at interactive startup.
pub fn reap_inherited_zombies<W: OsWorld>(state: &ShellState, world: &mut W) -> usize {
    if state.core.subshell_depth != 0 {
        return 0;
    }
    let opts = WaitOpts {
        nohang: true,
        untraced: false,
    };
    let mut reaped = 0usize;
    while let Ok(WaitStatus::Exited(_) | WaitStatus::Signaled(_)) = world.wait_pid(Pid(-1), opts) {
        reaped += 1;
    }
    reaped
}

/// Reaps any finished `Running` background jobs with `WNOHANG`, returning how many jobs completed.
pub fn reap_completed_bg_jobs<W: OsWorld>(state: &mut ShellState, world: &mut W) -> usize {
    if state.session.jobs.is_inherited_snapshot() {
        return 0;
    }
    let detached = reap_detached_procsubs(state, world);
    let running: Vec<(JobId, Vec<Pid>)> = state
        .session
        .jobs
        .iter()
        .filter(|(_, entry)| matches!(entry.state, JobState::Running))
        .map(|(&id, entry)| (id, entry.pids.clone()))
        .collect();
    let opts = WaitOpts {
        nohang: true,
        untraced: false,
    };
    let mut completed = 0usize;
    for (id, pids) in running {
        let mut all_done = true;
        let mut last_st = ExitStatus::SUCCESS;
        let mut last_sig: Option<Signal> = None;
        for pid in pids {
            match world.wait_pid(pid, opts) {
                Ok(WaitStatus::Exited(st)) => {
                    last_st = st;
                    last_sig = None;
                }
                Ok(WaitStatus::Signaled(sig)) => {
                    last_st = ExitStatus::from_signal(sig);
                    last_sig = Some(sig);
                }
                Ok(WaitStatus::Running | WaitStatus::Stopped(_)) => {
                    all_done = false;
                }
                Err(_) => {}
            }
        }
        if all_done {
            state.session.jobs.update_done(id, last_st, last_sig);
            completed += 1;
        }
    }
    completed + detached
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
    let _ = reap_completed_bg_jobs(state, world);
    notify_done_jobs(state, world);
}

/// Single non-blocking child-reaping entry point draining detached process substitutions,
/// completed tracked background jobs, and (when no tracked jobs are live) inherited zombies.
pub fn reap_all_nonblocking<W: OsWorld>(state: &mut ShellState, world: &mut W) -> usize {
    let mut reaped = reap_completed_bg_jobs(state, world);
    let has_live_tracked = state
        .session
        .jobs
        .iter()
        .any(|(_, e)| matches!(e.state, JobState::Running | JobState::Stopped(_)));
    if !has_live_tracked {
        reaped += reap_inherited_zombies(state, world);
    }
    reaped
}

/// Records an exited, signaled, or stopped non-target child returned by `waitpid(-1, ...)`
/// during a blocking foreground wait, updating tracked jobs or caching untracked wait statuses.
pub fn record_reaped_child(state: &mut ShellState, pid: Pid, status: WaitStatus) {
    if state.session.jobs.is_inherited_snapshot() {
        return;
    }
    if let Some(id) = state.session.jobs.find_by_pid(pid).map(|j| j.id) {
        let is_single = state
            .session
            .jobs
            .get(id)
            .is_some_and(|j| j.pids.len() <= 1);
        match status {
            WaitStatus::Exited(st) if is_single => {
                state.session.jobs.update_done(id, st, None);
            }
            WaitStatus::Signaled(sig) if is_single => {
                state
                    .session
                    .jobs
                    .update_done(id, ExitStatus::from_signal(sig), Some(sig));
            }
            WaitStatus::Stopped(sig) => {
                state.session.jobs.update_state(id, JobState::Stopped(sig));
                state.session.jobs.promote_to_current(id);
            }
            _ => {}
        }
        return;
    }
    let pending = state.session.jobs.take_detached_procsubs();
    let kept: Vec<Pid> = pending.into_iter().filter(|&p| p != pid).collect();
    state.session.jobs.restore_detached_procsubs(kept);
    match status {
        WaitStatus::Exited(st) => state.session.jobs.record_procsub_status(pid, st),
        WaitStatus::Signaled(sig) => state
            .session
            .jobs
            .record_procsub_status(pid, ExitStatus::from_signal(sig)),
        _ => {}
    }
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
    let is_bash = state.core.options.dialect == osh_core::DialectId::Bash;
    if is_bash {
        if allow_warn && !state.session.jobs.warned_on_exit() {
            if !stopped.is_empty() {
                let _ = write_all_fd(world, Fd::STDERR, b"There are stopped jobs.\n");
                state.session.jobs.set_exit_warning();
                return false;
            }
            if !running.is_empty() && state.get_bash_shopt("checkjobs") == Some(true) {
                let _ = write_all_fd(world, Fd::STDERR, b"There are running jobs.\n");
                state.session.jobs.set_exit_warning();
                return false;
            }
        }
        let send_hup = state.get_bash_shopt("huponexit") == Some(true)
            && state.core.options.get(osh_core::OptId::Login);
        if send_hup && !running.is_empty() {
            for job in &running {
                send_hup_to_job(world, job);
            }
        }
        return true;
    }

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
            send_hup_to_job(world, job);
        }
        let msg = format!("{prog}: warning: {} jobs SIGHUPed\n", running.len());
        let _ = write_all_fd(world, Fd::STDERR, msg.as_bytes());
    }
    true
}

fn send_hup_to_job<W: OsWorld>(world: &mut W, job: &JobEntry) {
    if job.job_control
        && world
            .send_signal(KillTarget::Pgid(job.pgid), Signal(1))
            .is_ok()
    {
        return;
    }
    for &pid in &job.pids {
        let _ = world.send_signal(KillTarget::Pid(pid), Signal(1));
    }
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;

    use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, Pgid, Pid, Signal, SmallBytes};
    use osh_sys::{
        DirEntry, FdIo, FileMeta, ForkOutcome, FsOps, HostInfo, KillTarget, MockWorld, NetOps,
        OpenFlags, ProcessOps, SigDisp, SignalOps, SignalSet, SpawnSpec, SysError, TtyOps,
        WaitOpts, WaitStatus,
    };

    use super::check_interactive_exit_jobs;
    use crate::{OptId, ShellState};

    struct RecordingSignalWorld {
        inner: MockWorld,
        sent: Vec<(KillTarget, Signal)>,
        fail_pgid: bool,
    }

    impl RecordingSignalWorld {
        fn new(fail_pgid: bool) -> Self {
            Self {
                inner: MockWorld::new(),
                sent: Vec::new(),
                fail_pgid,
            }
        }
    }

    impl FdIo for RecordingSignalWorld {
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

    impl FsOps for RecordingSignalWorld {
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

    impl ProcessOps for RecordingSignalWorld {
        fn spawn_external(&mut self, spec: &SpawnSpec) -> Result<Pid, SysError> {
            self.inner.spawn_external(spec)
        }
        fn fork_subshell(&mut self) -> Result<ForkOutcome, SysError> {
            self.inner.fork_subshell()
        }
        fn exit_subshell(&mut self, status: ExitStatus) -> ! {
            self.inner.exit_subshell(status)
        }
        fn wait_pid(&mut self, _pid: Pid, _opts: WaitOpts) -> Result<WaitStatus, SysError> {
            Ok(WaitStatus::Running)
        }
        fn spawn_multio_tee(&mut self, i: Fd, o: &[Fd]) -> Result<Pid, SysError> {
            self.inner.spawn_multio_tee(i, o)
        }
        fn spawn_multio_cat(&mut self, i: &[Fd], o: Fd) -> Result<Pid, SysError> {
            self.inner.spawn_multio_cat(i, o)
        }
    }

    impl SignalOps for RecordingSignalWorld {
        fn send_signal(&mut self, target: KillTarget, sig: Signal) -> Result<(), SysError> {
            self.sent.push((target, sig));
            if self.fail_pgid && matches!(target, KillTarget::Pgid(_)) {
                return Err(SysError::new(3, "kill"));
            }
            self.inner.send_signal(target, sig)
        }
        fn set_signal_disposition(&mut self, sig: Signal, disp: SigDisp) -> Result<(), SysError> {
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

    impl TtyOps for RecordingSignalWorld {}

    impl HostInfo for RecordingSignalWorld {
        fn pid(&self) -> Pid {
            self.inner.pid()
        }
    }

    impl NetOps for RecordingSignalWorld {}

    #[test]
    fn zsh_exit_hup_signals_pids_directly_without_job_control() {
        let mut state = ShellState::new(DialectId::Zsh, true);
        let id = state.session.jobs.insert(
            Pgid(501),
            vec![Pid(501), Pid(502)],
            SmallBytes::from("sleep 10 | cat"),
            true,
        );
        state.session.jobs.set_job_control(id, false);
        let mut world = RecordingSignalWorld::new(false);

        assert!(check_interactive_exit_jobs(&mut state, &mut world, false));
        assert_eq!(
            world.sent,
            vec![
                (KillTarget::Pid(Pid(501)), Signal(1)),
                (KillTarget::Pid(Pid(502)), Signal(1)),
            ]
        );
    }

    #[test]
    fn bash_huponexit_signals_pids_without_job_control_and_pgid_with_fallback() {
        let mut state = ShellState::new(DialectId::Bash, true);
        state.core.options.set(OptId::Login, true);
        state
            .set_bash_shopt("huponexit", true)
            .expect("enable huponexit");
        let id_non_jc = state.session.jobs.insert(
            Pgid(601),
            vec![Pid(601), Pid(602)],
            SmallBytes::from("sleep 10 | cat"),
            true,
        );
        state.session.jobs.set_job_control(id_non_jc, false);
        let mut world = RecordingSignalWorld::new(false);

        assert!(check_interactive_exit_jobs(&mut state, &mut world, false));
        assert_eq!(
            world.sent,
            vec![
                (KillTarget::Pid(Pid(601)), Signal(1)),
                (KillTarget::Pid(Pid(602)), Signal(1)),
            ]
        );

        let mut state_jc = ShellState::new(DialectId::Bash, true);
        state_jc.core.options.set(OptId::Login, true);
        state_jc
            .set_bash_shopt("huponexit", true)
            .expect("enable huponexit");
        let id_jc = state_jc.session.jobs.insert(
            Pgid(701),
            vec![Pid(701), Pid(702)],
            SmallBytes::from("sleep 10 | cat"),
            true,
        );
        state_jc.session.jobs.set_job_control(id_jc, true);

        let mut ok_world = RecordingSignalWorld::new(false);
        assert!(check_interactive_exit_jobs(
            &mut state_jc,
            &mut ok_world,
            false
        ));
        assert_eq!(
            ok_world.sent,
            vec![(KillTarget::Pgid(Pgid(701)), Signal(1))]
        );

        let mut fallback_world = RecordingSignalWorld::new(true);
        assert!(check_interactive_exit_jobs(
            &mut state_jc,
            &mut fallback_world,
            false
        ));
        assert_eq!(
            fallback_world.sent,
            vec![
                (KillTarget::Pgid(Pgid(701)), Signal(1)),
                (KillTarget::Pid(Pid(701)), Signal(1)),
                (KillTarget::Pid(Pid(702)), Signal(1)),
            ]
        );
    }
}
