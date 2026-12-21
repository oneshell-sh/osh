#![forbid(unsafe_code)]

//! Real-runtime observer-driven trace conformance tests verifying `osh` execution traces
//! against all 7 `docs/tla/*.tla` specifications via `everystate conform`.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use osh_core::{ExitStatus, Fd, NulFreeBytes, Pgid, Pid, Signal, SmallBytes};
use osh_state::ShellState;
use osh_sys::{
    DirEntry, FdIo, FileMeta, ForkOutcome, FsOps, HostInfo, KillTarget, MockWorld, OpenFlags,
    OsWorld, PollReady, ProcessOps, SavedTermios, SigDisp, SignalOps, SignalSet, SpawnSpec,
    SysError, TtyOps, WaitOpts, WaitStatus,
};
use osh_zle::ZleHost;

#[path = "tla_conformance/fd_lifecycle.rs"]
mod fd_lifecycle;
#[path = "tla_conformance/fg_job_control.rs"]
mod fg_job_control;
#[path = "tla_conformance/histfile_sync.rs"]
mod histfile_sync;
#[path = "tla_conformance/jit_arena.rs"]
mod jit_arena;
#[path = "tla_conformance/osr_deopt.rs"]
mod osr_deopt;
#[path = "tla_conformance/pipe_above_stdio.rs"]
mod pipe_above_stdio;
#[path = "tla_conformance/zle_fd_watch.rs"]
mod zle_fd_watch;

static TRACE_SEQ: AtomicU64 = AtomicU64::new(1);

pub(crate) fn run_everystate_conform(spec: &str, lines: &[&str]) -> Option<Output> {
    let require = std::env::var_os("OSH_REQUIRE_EVERYSTATE").is_some();
    if Command::new("everystate")
        .arg("--version")
        .output()
        .is_err()
    {
        assert!(
            !require,
            "OSH_REQUIRE_EVERYSTATE set but everystate missing"
        );
        return None;
    }
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates")
        .parent()
        .expect("root")
        .to_path_buf();
    let seq = TRACE_SEQ.fetch_add(1, Ordering::Relaxed);
    let path =
        std::env::temp_dir().join(format!("osh_tla_{spec}_{}_{seq}.jsonl", std::process::id()));
    std::fs::write(&path, lines.join("\n")).expect("write TLA trace");
    let out = Command::new("everystate")
        .args(["conform", "-trace"])
        .arg(&path)
        .arg("-config")
        .arg(root.join(format!("docs/tla/{spec}.cfg")))
        .arg(root.join(format!("docs/tla/{spec}.tla")))
        .output()
        .expect("everystate conform");
    let _ = std::fs::remove_file(&path);
    Some(out)
}

pub(crate) fn check_spec(spec: &str, valid: &[&str], bad_prefix: usize, bad_tail: &[&str]) {
    let Some(ok) = run_everystate_conform(spec, valid) else {
        return;
    };
    assert!(
        ok.status.success(),
        "{spec}: valid trace failed (rc={:?})\nstdout={}\nstderr={}\ntrace=\n{}",
        ok.status.code(),
        String::from_utf8_lossy(&ok.stdout),
        String::from_utf8_lossy(&ok.stderr),
        valid.join("\n"),
    );
    let mut bad = valid[..bad_prefix].to_vec();
    bad.extend_from_slice(bad_tail);
    let out = run_everystate_conform(spec, &bad).expect("everystate");
    assert!(
        !out.status.success(),
        "{spec}: mutated trace unexpectedly passed!\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

#[derive(Clone, Debug)]
pub(crate) enum Ev {
    RawEnter,
    RawRestoreOk,
    RawRestoreErr,
    TcSetPgrp(Pgid),
    Wait(WaitStatus),
}

pub(crate) struct TraceWorld {
    pub(crate) inner: MockWorld,
    pub(crate) evs: Vec<Ev>,
    pub(crate) open_fds: BTreeSet<i32>,
    pub(crate) fail_raw_restores: usize,
    pub(crate) fail_dup_high_at: Option<usize>,
    pub(crate) dup_high_calls: usize,
    pub(crate) sig_on_atomic: Option<Signal>,
    pub(crate) sig_on_take: Option<(usize, Signal)>,
    resumed_after_cont: bool,
    take_calls: usize,
}

impl TraceWorld {
    pub(crate) fn new(inner: MockWorld) -> Self {
        Self {
            inner,
            evs: Vec::new(),
            open_fds: BTreeSet::from([0, 1, 2]),
            fail_raw_restores: 0,
            fail_dup_high_at: None,
            dup_high_calls: 0,
            sig_on_atomic: None,
            sig_on_take: None,
            resumed_after_cont: false,
            take_calls: 0,
        }
    }
}

macro_rules! delegate_world {
    ($(fn $n:ident(&mut self $(, $a:ident: $t:ty)*) -> $r:ty;)*) => {
        $(fn $n(&mut self $(, $a: $t)*) -> $r { self.inner.$n($($a),*) })*
    };
    ($(fn $n:ident(&self $(, $a:ident: $t:ty)*) -> $r:ty;)*) => {
        $(fn $n(&self $(, $a: $t)*) -> $r { self.inner.$n($($a),*) })*
    };
}

impl FdIo for TraceWorld {
    fn open_fd(&mut self, p: &NulFreeBytes, f: OpenFlags, m: u32) -> Result<Fd, SysError> {
        let fd = self.inner.open_fd(p, f, m)?;
        self.open_fds.insert(fd.as_raw());
        Ok(fd)
    }
    fn pipe_cloexec(&mut self) -> Result<(Fd, Fd), SysError> {
        let (r, w) = self.inner.pipe_cloexec()?;
        self.open_fds.extend([r.as_raw(), w.as_raw()]);
        Ok((r, w))
    }
    fn dup_high_cloexec(&mut self, fd: Fd, min_fd: Fd) -> Result<Fd, SysError> {
        self.dup_high_calls += 1;
        if self.fail_dup_high_at == Some(self.dup_high_calls) {
            return Err(SysError::too_many_open_files("dup_high_cloexec"));
        }
        let hi = self.inner.dup_high_cloexec(fd, min_fd)?;
        self.open_fds.insert(hi.as_raw());
        Ok(hi)
    }
    fn dup2(&mut self, from: Fd, to: Fd) -> Result<(), SysError> {
        self.inner.dup2(from, to)?;
        self.open_fds.insert(to.as_raw());
        Ok(())
    }
    fn close_fd(&mut self, fd: Fd) -> Result<(), SysError> {
        self.inner.close_fd(fd)?;
        self.open_fds.remove(&fd.as_raw());
        Ok(())
    }
    delegate_world! {
        fn read_fd(&mut self, fd: Fd, buf: &mut [u8]) -> Result<usize, SysError>;
        fn write_fd(&mut self, fd: Fd, buf: &[u8]) -> Result<usize, SysError>;
        fn flock_fd(&mut self, fd: Fd, exclusive: bool) -> Result<(), SysError>;
        fn ftruncate_fd(&mut self, fd: Fd, len: u64) -> Result<(), SysError>;
    }
    delegate_world! {
        fn fstat_fd(&self, fd: Fd) -> Result<FileMeta, SysError>;
    }
}
impl ProcessOps for TraceWorld {
    fn wait_pid(&mut self, pid: Pid, opts: WaitOpts) -> Result<WaitStatus, SysError> {
        let st = if self.resumed_after_cont {
            self.resumed_after_cont = false;
            WaitStatus::Exited(ExitStatus::SUCCESS)
        } else {
            self.inner.wait_pid(pid, opts)?
        };
        self.evs.push(Ev::Wait(st));
        Ok(st)
    }
    delegate_world! {
        fn spawn_external(&mut self, spec: &SpawnSpec) -> Result<Pid, SysError>;
        fn fork_subshell(&mut self) -> Result<ForkOutcome, SysError>;
        fn exit_subshell(&mut self, status: ExitStatus) -> !;
        fn spawn_multio_tee(&mut self, input: Fd, outputs: &[Fd]) -> Result<Pid, SysError>;
        fn spawn_multio_cat(&mut self, inputs: &[Fd], output: Fd) -> Result<Pid, SysError>;
    }
}
impl SignalOps for TraceWorld {
    fn send_signal(&mut self, target: KillTarget, sig: Signal) -> Result<(), SysError> {
        if sig == Signal::CONT {
            self.resumed_after_cont = true;
        }
        self.inner.send_signal(target, sig)
    }
    fn take_pending_signals(&mut self) -> SignalSet {
        self.take_calls += 1;
        let mut set = self.inner.take_pending_signals();
        if let Some((at, sig)) = self.sig_on_take
            && self.take_calls == at
        {
            set.insert(sig);
        }
        set
    }
    fn pending_signals_atomic(&self) -> &AtomicU64 {
        let atom = self.inner.pending_signals_atomic();
        if let Some(sig) = self.sig_on_atomic
            && let Some(bit) = SignalSet::bit_for(sig)
        {
            atom.fetch_or(bit, Ordering::Release);
        }
        atom
    }
    delegate_world! {
        fn set_signal_disposition(&mut self, sig: Signal, disp: SigDisp) -> Result<(), SysError>;
        fn take_pending_signals_masked(&mut self, mask: SignalSet) -> SignalSet;
    }
}
impl FsOps for TraceWorld {
    delegate_world! {
        fn chdir(&mut self, path: &NulFreeBytes) -> Result<(), SysError>;
        fn umask(&mut self, mask: Option<u32>) -> u32;
    }
    delegate_world! {
        fn getcwd(&self) -> Result<NulFreeBytes, SysError>;
        fn stat(&self, path: &NulFreeBytes) -> Result<FileMeta, SysError>;
        fn lstat(&self, path: &NulFreeBytes) -> Result<FileMeta, SysError>;
        fn read_dir(&self, path: &NulFreeBytes) -> Result<Vec<DirEntry>, SysError>;
    }
}
impl TtyOps for TraceWorld {
    fn tcsetpgrp(&mut self, fd: Fd, pgid: Pgid) -> Result<(), SysError> {
        self.inner.tcsetpgrp(fd, pgid)?;
        self.evs.push(Ev::TcSetPgrp(pgid));
        Ok(())
    }
    fn raw_mode_enter(&mut self, fd: Fd) -> Result<SavedTermios, SysError> {
        let saved = self.inner.raw_mode_enter(fd)?;
        self.evs.push(Ev::RawEnter);
        Ok(saved)
    }
    fn raw_mode_restore(&mut self, fd: Fd, saved: &SavedTermios) -> Result<(), SysError> {
        if self.fail_raw_restores > 0 {
            self.fail_raw_restores -= 1;
            self.evs.push(Ev::RawRestoreErr);
            return Err(SysError::from_io(
                std::io::Error::from(std::io::ErrorKind::Interrupted),
                "tcsetattr",
            ));
        }
        self.inner.raw_mode_restore(fd, saved)?;
        self.evs.push(Ev::RawRestoreOk);
        Ok(())
    }
    delegate_world! {
        fn setpgid(&mut self, pid: Pid, pgid: Pgid) -> Result<(), SysError>;
        fn poll_readable(&mut self, fds: &[Fd], timeout_ms: i32) -> Result<Vec<PollReady>, SysError>;
    }
    delegate_world! {
        fn isatty(&self, fd: Fd) -> bool;
        fn term_size(&self, fd: Fd) -> Option<(u16, u16)>;
        fn tcgetpgrp(&self, fd: Fd) -> Result<Pgid, SysError>;
    }
}
impl osh_sys::NetOps for TraceWorld {}
impl HostInfo for TraceWorld {
    delegate_world! {
        fn pid(&self) -> Pid;
    }
}

pub(crate) type FdCb<W> = Box<dyn FnMut(&mut ShellState, &mut W, &[u8], Fd, bool) -> ExitStatus>;
pub(crate) struct TestZleHost<W> {
    pub(crate) on_fd: Option<FdCb<W>>,
}
impl<W: OsWorld> ZleHost<W> for TestZleHost<W> {
    fn expand_prompt(&mut self, _: &mut ShellState, _: &mut W, _: &[u8]) -> SmallBytes {
        SmallBytes::from("$ ")
    }
    fn run_hook_list(&mut self, _: &mut ShellState, _: &mut W, _: &[u8], _: &[SmallBytes]) {}
    fn invoke_widget_fn(
        &mut self,
        _: &mut ShellState,
        _: &mut W,
        _: &[u8],
        _: &[SmallBytes],
    ) -> i32 {
        0
    }
    fn invoke_fd_handler(
        &mut self,
        s: &mut ShellState,
        w: &mut W,
        h: &[u8],
        fd: Fd,
        hup: bool,
    ) -> ExitStatus {
        self.on_fd
            .as_mut()
            .map_or(ExitStatus::SUCCESS, |cb| cb(s, w, h, fd, hup))
    }
}

pub(crate) fn mock_tty(stdin: &[u8]) -> MockWorld {
    let mut world = MockWorld::new();
    world.set_tty(Fd::STDIN, "/dev/pts/0");
    world.set_tty(Fd::STDERR, "/dev/pts/0");
    world.set_term_size(Fd::STDERR, 80, 24);
    world.set_stdin(stdin);
    world
}
