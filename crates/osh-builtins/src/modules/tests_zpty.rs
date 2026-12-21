//! Unit and fault-injection tests for `zsh/zpty` lifecycle, teardown, and FD safety.

use std::collections::VecDeque;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, Pid, Signal, SmallBytes};
use osh_hir::{AssignScope, HirUnit};
use osh_state::{ShellState, Value};
use osh_sys::{
    DirEntry, FdIo, FileMeta, ForkOutcome, FsOps, HostInfo, KillTarget, MockWorld, OpenFlags,
    PollReady, ProcessOps, SavedTermios, SigDisp, SignalOps, SignalSet, SpawnSpec, SysError,
    TtyOps, UnixWorld, WaitOpts, WaitStatus,
};
use osh_vm::{EvalHost, NoopEvalHost, VmError};

use super::{ZPTY_CHILD_SETUP_EXIT, ZPTY_SYNC_ERR, ZPTY_SYNC_OK, builtin_zpty};

fn sb(list: &[&str]) -> Vec<SmallBytes> {
    list.iter().map(|&s| SmallBytes::from(s)).collect()
}

struct FaultZptyWorld {
    inner: MockWorld,
    next_child: Pid,
    fork_err: Option<SysError>,
    sync_payload: Option<Vec<u8>>,
    last_sync_w: Option<Fd>,
    wait_script: VecDeque<Result<WaitStatus, SysError>>,
    wait_calls: Vec<Pid>,
    sent_signals: Vec<(KillTarget, Signal)>,
    closed_fds: Vec<Fd>,
}

impl FaultZptyWorld {
    fn new() -> Self {
        Self {
            inner: MockWorld::new(),
            next_child: Pid(4200),
            fork_err: None,
            sync_payload: Some(vec![ZPTY_SYNC_OK]),
            last_sync_w: None,
            wait_script: VecDeque::new(),
            wait_calls: Vec::new(),
            sent_signals: Vec::new(),
            closed_fds: Vec::new(),
        }
    }
}

impl FdIo for FaultZptyWorld {
    fn pipe_cloexec(&mut self) -> Result<(Fd, Fd), SysError> {
        let (r, w) = self.inner.pipe_cloexec()?;
        self.last_sync_w = Some(w);
        Ok((r, w))
    }
    fn dup_high_cloexec(&mut self, fd: Fd, min_fd: Fd) -> Result<Fd, SysError> {
        let high = self.inner.dup_high_cloexec(fd, min_fd)?;
        if self.last_sync_w == Some(fd) {
            self.last_sync_w = Some(high);
        }
        Ok(high)
    }
    fn open_fd(
        &mut self,
        path: &NulFreeBytes,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Fd, SysError> {
        self.inner.open_fd(path, flags, mode)
    }
    fn dup2(&mut self, from: Fd, to: Fd) -> Result<(), SysError> {
        self.inner.dup2(from, to)
    }
    fn close_fd(&mut self, fd: Fd) -> Result<(), SysError> {
        self.closed_fds.push(fd);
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

impl ProcessOps for FaultZptyWorld {
    fn spawn_external(&mut self, spec: &SpawnSpec) -> Result<Pid, SysError> {
        self.inner.spawn_external(spec)
    }
    fn fork_subshell(&mut self) -> Result<ForkOutcome, SysError> {
        if let Some(err) = self.fork_err {
            return Err(err);
        }
        if let (Some(wfd), Some(payload)) = (self.last_sync_w, self.sync_payload.as_deref()) {
            let _ = self.inner.write_fd(wfd, payload);
        }
        let child = self.next_child;
        self.next_child = Pid(child.0 + 1);
        Ok(ForkOutcome::Parent { child })
    }
    fn exit_subshell(&mut self, status: ExitStatus) -> ! {
        self.inner.exit_subshell(status)
    }
    fn wait_pid(&mut self, pid: Pid, opts: WaitOpts) -> Result<WaitStatus, SysError> {
        self.wait_calls.push(pid);
        if let Some(next) = self.wait_script.pop_front() {
            return next;
        }
        self.inner.wait_pid(pid, opts)
    }
    fn spawn_multio_tee(&mut self, input: Fd, outputs: &[Fd]) -> Result<Pid, SysError> {
        self.inner.spawn_multio_tee(input, outputs)
    }
    fn spawn_multio_cat(&mut self, inputs: &[Fd], output: Fd) -> Result<Pid, SysError> {
        self.inner.spawn_multio_cat(inputs, output)
    }
}

impl SignalOps for FaultZptyWorld {
    fn send_signal(&mut self, target: KillTarget, sig: Signal) -> Result<(), SysError> {
        self.sent_signals.push((target, sig));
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

impl FsOps for FaultZptyWorld {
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

impl TtyOps for FaultZptyWorld {
    fn raw_mode_enter(&mut self, fd: Fd) -> Result<SavedTermios, SysError> {
        self.inner.raw_mode_enter(fd)
    }
    fn raw_mode_restore(&mut self, fd: Fd, saved: &SavedTermios) -> Result<(), SysError> {
        self.inner.raw_mode_restore(fd, saved)
    }
    fn poll_readable(&mut self, fds: &[Fd], timeout_ms: i32) -> Result<Vec<PollReady>, SysError> {
        self.inner.poll_readable(fds, timeout_ms)
    }
    fn open_pty(&mut self, _echo: bool, _nonblocking: bool) -> Result<(Fd, Fd), SysError> {
        self.inner.pipe_cloexec()
    }
    fn setup_pty_child(&mut self, _slave_fd: Fd) -> Result<(), SysError> {
        Ok(())
    }
}

impl osh_sys::NetOps for FaultZptyWorld {}
impl HostInfo for FaultZptyWorld {
    fn pid(&self) -> Pid {
        self.inner.pid()
    }
}

#[test]
fn zpty_test_reaps_child_and_delete_does_not_signal_reaped_pid() {
    let mut state = ShellState::new(DialectId::Zsh, false);
    let mut world = FaultZptyWorld::new();
    let mut host = NoopEvalHost;

    let st = builtin_zpty(&sb(&["demo", "true"]), &mut state, &mut world, &mut host)
        .expect("zpty spawn");
    assert_eq!(st, ExitStatus::SUCCESS);
    let entry = state
        .session
        .zpty_table
        .get(b"demo".as_slice())
        .expect("entry");
    let master_fd = entry.master_fd.current().expect("live master_fd");
    let child_pid = entry.pid;
    assert!(!entry.reaped);
    assert_eq!(entry.exit_status, None);

    // First wait returns EINTR (4), retry observes Exited(7).
    world
        .wait_script
        .push_back(Err(SysError::interrupted("waitpid")));
    world
        .wait_script
        .push_back(Ok(WaitStatus::Exited(ExitStatus(7))));

    let st =
        builtin_zpty(&sb(&["-t", "demo"]), &mut state, &mut world, &mut host).expect("zpty -t");
    assert_eq!(st, ExitStatus::FAILURE);
    let entry = state
        .session
        .zpty_table
        .get(b"demo".as_slice())
        .expect("entry");
    assert!(entry.reaped);
    assert_eq!(entry.exit_status, Some(7));
    assert_eq!(world.wait_calls, vec![child_pid, child_pid]);

    // Second `zpty -t` must not call wait_pid again on a reaped PID.
    let st = builtin_zpty(&sb(&["-t", "demo"]), &mut state, &mut world, &mut host)
        .expect("zpty -t again");
    assert_eq!(st, ExitStatus::FAILURE);
    assert_eq!(world.wait_calls.len(), 2);

    // `zpty -d` closes master_fd and removes entry without signaling or waiting on reaped PID.
    let st =
        builtin_zpty(&sb(&["-d", "demo"]), &mut state, &mut world, &mut host).expect("zpty -d");
    assert_eq!(st, ExitStatus::SUCCESS);
    assert!(state.session.zpty_table.is_empty());
    assert!(world.sent_signals.is_empty());
    assert_eq!(world.wait_calls.len(), 2);
    assert!(world.closed_fds.contains(&master_fd));
}

#[test]
fn zpty_spawn_handshake_and_fork_failures_clean_up_fds_and_reap_child() {
    let mut state = ShellState::new(DialectId::Zsh, false);
    let mut world = FaultZptyWorld::new();
    let mut host = NoopEvalHost;

    // 1. Child setup handshake failure (ENOTTY = 25) closes master_fd and reaps child.
    let mut err_payload = vec![ZPTY_SYNC_ERR];
    err_payload.extend_from_slice(&25i32.to_le_bytes());
    world.sync_payload = Some(err_payload);
    world
        .wait_script
        .push_back(Ok(WaitStatus::Exited(ZPTY_CHILD_SETUP_EXIT)));

    let st = builtin_zpty(&sb(&["broken", "cat"]), &mut state, &mut world, &mut host)
        .expect("zpty spawn failure");
    assert_eq!(st, ExitStatus::FAILURE);
    assert!(state.session.zpty_table.is_empty());
    assert_eq!(world.wait_calls, vec![Pid(4200)]);
    assert!(world.sent_signals.is_empty());
    assert_eq!(world.inner.is_fd_cloexec(Fd::new(3).expect("fd 3")), None);
    assert_eq!(world.inner.is_fd_cloexec(Fd::new(10).expect("fd 10")), None);

    // 2. fork_subshell failure cleans up master, slave, and sync pipe FDs.
    world.fork_err = Some(SysError::would_block("fork"));
    let st = builtin_zpty(&sb(&["nofork", "cat"]), &mut state, &mut world, &mut host)
        .expect("zpty fork failure");
    assert_eq!(st, ExitStatus::FAILURE);
    assert!(state.session.zpty_table.is_empty());
    for raw in [3, 4, 5, 6, 10] {
        assert_eq!(world.inner.is_fd_cloexec(Fd::new(raw).expect("fd")), None);
    }
}

#[test]
fn readonly_shell_variables_cannot_break_zpty() {
    let mut state = ShellState::new(DialectId::Zsh, false);
    let sym = state.intern_str("__osh_zpty_table");
    let policy = state.core.options;
    state
        .core
        .scopes
        .set_var(
            sym,
            Value::Scalar(SmallBytes::from("locked")),
            AssignScope::Readonly,
            &policy,
        )
        .expect("set readonly var");
    assert!(
        state
            .core
            .scopes
            .set_var(
                sym,
                Value::Scalar(SmallBytes::from("overwrite")),
                AssignScope::Global,
                &policy,
            )
            .is_err(),
        "__osh_zpty_table should be genuinely readonly"
    );

    let mut world = FaultZptyWorld::new();
    let mut host = NoopEvalHost;
    world
        .wait_script
        .push_back(Ok(WaitStatus::Exited(ExitStatus::SUCCESS)));

    assert_eq!(
        builtin_zpty(&sb(&["ok", "true"]), &mut state, &mut world, &mut host)
            .expect("spawn under readonly"),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        builtin_zpty(&sb(&["-L"]), &mut state, &mut world, &mut host).expect("list"),
        ExitStatus::SUCCESS
    );
    assert_eq!(
        builtin_zpty(&sb(&["-d", "ok"]), &mut state, &mut world, &mut host).expect("delete"),
        ExitStatus::SUCCESS
    );
    assert!(state.session.zpty_table.is_empty());
}

struct ShChildEvalHost;

impl EvalHost<UnixWorld> for ShChildEvalHost {
    fn eval_bytes(
        &mut self,
        _state: &mut ShellState,
        world: &mut UnixWorld,
        _dialect: DialectId,
        _source: &[u8],
    ) -> Result<ExitStatus, VmError> {
        let _ = world.set_signal_disposition(Signal(1), SigDisp::Ignore);
        let _ = crate::util::write_all_fd(world, Fd::STDOUT, b"READY\n");
        let spec = SpawnSpec {
            program: NulFreeBytes::new("/bin/sh").expect("sh"),
            argv: vec![
                NulFreeBytes::new("/bin/sh").expect("sh"),
                NulFreeBytes::new("-c").expect("-c"),
                NulFreeBytes::new("trap '' HUP; sleep 60").expect("script"),
            ],
            envp: Vec::new(),
            cwd: None,
            fd_actions: Vec::new(),
            pgid: None,
            reset_signals: SignalSet::EMPTY,
            script_shell: None,
        };
        let pid = world.spawn_external(&spec)?;
        let _ = world.wait_pid(pid, WaitOpts::default());
        Ok(ExitStatus::SUCCESS)
    }

    fn source_file(
        &mut self,
        _state: &mut ShellState,
        _world: &mut UnixWorld,
        _path: &SmallBytes,
        _dialect: Option<DialectId>,
        _args: &[SmallBytes],
    ) -> Result<ExitStatus, VmError> {
        Ok(ExitStatus::SUCCESS)
    }

    fn exec_hir_unit(
        &mut self,
        _state: &mut ShellState,
        _world: &mut UnixWorld,
        _unit: &HirUnit,
    ) -> Result<ExitStatus, VmError> {
        Ok(ExitStatus::SUCCESS)
    }
}

#[cfg(unix)]
#[test]
fn zpty_delete_terminates_sighup_ignoring_child_within_one_second() {
    let mut state = ShellState::new(DialectId::Zsh, false);
    let mut world = UnixWorld::new();
    let mut host = ShChildEvalHost;

    assert_eq!(
        builtin_zpty(
            &sb(&["stuck", "sh", "-c", "trap '' HUP; echo READY; sleep 60"]),
            &mut state,
            &mut world,
            &mut host,
        )
        .expect("spawn stuck"),
        ExitStatus::SUCCESS
    );
    let child_pid = state
        .session
        .zpty_table
        .get(b"stuck".as_slice())
        .expect("entry")
        .pid;

    // Wait for child to install `SIG_IGN` on SIGHUP and print READY.
    assert_eq!(
        builtin_zpty(
            &sb(&["-r", "stuck", "ready", "*READY*"]),
            &mut state,
            &mut world,
            &mut host,
        )
        .expect("read READY"),
        ExitStatus::SUCCESS
    );

    let started = Instant::now();
    assert_eq!(
        builtin_zpty(&sb(&["-d", "stuck"]), &mut state, &mut world, &mut host)
            .expect("delete stuck"),
        ExitStatus::SUCCESS
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(150) && elapsed < Duration::from_secs(1),
        "zpty -d took {elapsed:?}, expected SIGHUP grace (~208ms) + SIGKILL escalation (< 1s)"
    );
    assert!(state.session.zpty_table.is_empty());
    let wait_err = world
        .wait_pid(
            child_pid,
            WaitOpts {
                nohang: true,
                untraced: false,
            },
        )
        .expect_err("child must already be reaped");
    assert!(wait_err.is_no_child());
}
