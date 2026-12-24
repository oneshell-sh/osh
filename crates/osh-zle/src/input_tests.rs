use super::*;
use osh_core::{ExitStatus, NulFreeBytes, Pid, Signal};
use osh_sys::{
    DirEntry, FdIo, FileMeta, ForkOutcome, FsOps, HostInfo, KillTarget, MockWorld, OpenFlags,
    PollReady, ProcessOps, SavedTermios, SigDisp, SignalOps, SignalSet, SpawnSpec, SysError,
    TtyOps, WaitOpts, WaitStatus,
};

struct SplitWorld {
    inner: MockWorld,
    reads: usize,
    poll_ready: bool,
}

macro_rules! fwd {
    ($(fn $n:ident(&mut self $(, $a:ident: $t:ty)*) -> $r:ty;)*) => {
        $(fn $n(&mut self $(, $a: $t)*) -> $r { self.inner.$n($($a),*) })*
    };
    ($(fn $n:ident(&self $(, $a:ident: $t:ty)*) -> $r:ty;)*) => {
        $(fn $n(&self $(, $a: $t)*) -> $r { self.inner.$n($($a),*) })*
    };
}

impl FdIo for SplitWorld {
    fn read_fd(&mut self, _fd: Fd, buf: &mut [u8]) -> Result<usize, SysError> {
        let data: &[u8] = if self.reads == 0 { b"\x1b" } else { b"[A" };
        self.reads += 1;
        let n = data.len().min(buf.len());
        buf[..n].copy_from_slice(&data[..n]);
        Ok(n)
    }
    fwd! {
        fn pipe_cloexec(&mut self) -> Result<(Fd, Fd), SysError>;
        fn dup_high_cloexec(&mut self, fd: Fd, min_fd: Fd) -> Result<Fd, SysError>;
        fn open_fd(&mut self, p: &NulFreeBytes, f: OpenFlags, m: u32) -> Result<Fd, SysError>;
        fn dup2(&mut self, from: Fd, to: Fd) -> Result<(), SysError>;
        fn close_fd(&mut self, fd: Fd) -> Result<(), SysError>;
        fn write_fd(&mut self, fd: Fd, buf: &[u8]) -> Result<usize, SysError>;
        fn ftruncate_fd(&mut self, fd: Fd, len: u64) -> Result<(), SysError>;
    }
    fwd! { fn fstat_fd(&self, fd: Fd) -> Result<FileMeta, SysError>; }
}

impl ProcessOps for SplitWorld {
    fwd! {
        fn spawn_external(&mut self, spec: &SpawnSpec) -> Result<Pid, SysError>;
        fn fork_subshell(&mut self) -> Result<ForkOutcome, SysError>;
        fn exit_subshell(&mut self, status: ExitStatus) -> !;
        fn wait_pid(&mut self, pid: Pid, opts: WaitOpts) -> Result<WaitStatus, SysError>;
        fn spawn_multio_tee(&mut self, input: Fd, outputs: &[Fd]) -> Result<Pid, SysError>;
        fn spawn_multio_cat(&mut self, inputs: &[Fd], output: Fd) -> Result<Pid, SysError>;
    }
}

impl SignalOps for SplitWorld {
    fwd! {
        fn send_signal(&mut self, target: KillTarget, sig: Signal) -> Result<(), SysError>;
        fn set_signal_disposition(&mut self, sig: Signal, disp: SigDisp) -> Result<(), SysError>;
        fn take_pending_signals(&mut self) -> SignalSet;
        fn take_pending_signals_masked(&mut self, mask: SignalSet) -> SignalSet;
    }
    fwd! { fn pending_signals_atomic(&self) -> &std::sync::atomic::AtomicU64; }
}

impl FsOps for SplitWorld {
    fwd! { fn chdir(&mut self, path: &NulFreeBytes) -> Result<(), SysError>; fn umask(&mut self, mask: Option<u32>) -> u32; }
    fwd! {
        fn getcwd(&self) -> Result<NulFreeBytes, SysError>;
        fn stat(&self, path: &NulFreeBytes) -> Result<FileMeta, SysError>;
        fn lstat(&self, path: &NulFreeBytes) -> Result<FileMeta, SysError>;
        fn read_dir(&self, path: &NulFreeBytes) -> Result<Vec<DirEntry>, SysError>;
    }
}

impl TtyOps for SplitWorld {
    fn poll_readable(&mut self, fds: &[Fd], _timeout_ms: i32) -> Result<Vec<PollReady>, SysError> {
        Ok(fds
            .iter()
            .map(|&fd| PollReady {
                fd,
                readable: self.poll_ready,
                hangup: false,
                error: false,
            })
            .collect())
    }
    fwd! {
        fn raw_mode_enter(&mut self, fd: Fd) -> Result<SavedTermios, SysError>;
        fn raw_mode_restore(&mut self, fd: Fd, saved: &SavedTermios) -> Result<(), SysError>;
    }
    fwd! {
        fn isatty(&self, fd: Fd) -> bool;
        fn term_size(&self, fd: Fd) -> Option<(u16, u16)>;
    }
}

impl osh_sys::NetOps for SplitWorld {}

impl HostInfo for SplitWorld {
    fwd! { fn pid(&self) -> Pid; }
}

#[test]
fn alt_enter_decodes_as_shift_enter_unless_esc_is_standalone() {
    for raw in [b"\x1b\r".as_slice(), b"\x1b\n".as_slice()] {
        let mut world = MockWorld::new();
        world.set_stdin(raw);
        let mut dec = KeyDecoder::new();
        assert_eq!(
            dec.next_event(&mut world, Fd::STDIN, false, |_| false),
            ReadKeyOutcome::Event(KeyEvent::new(raw, KeyKind::ShiftEnter))
        );

        let mut world_vi = MockWorld::new();
        world_vi.set_stdin(raw);
        let mut dec_vi = KeyDecoder::new();
        assert_eq!(
            dec_vi.next_event(&mut world_vi, Fd::STDIN, true, |_| false),
            ReadKeyOutcome::Event(KeyEvent::new(b"\x1b", KeyKind::Escape))
        );
    }
}

#[test]
fn split_escape_sequence_waits_for_followup_bytes() {
    let mut split_ready = SplitWorld {
        inner: MockWorld::new(),
        reads: 0,
        poll_ready: true,
    };
    let mut dec = KeyDecoder::new();
    assert_eq!(
        dec.next_event_with_prefix(&mut split_ready, Fd::STDIN, false, 50, |_| false, |_| false),
        ReadKeyOutcome::Event(KeyEvent::new(b"\x1b[A", KeyKind::Up))
    );

    let mut split_timeout = SplitWorld {
        inner: MockWorld::new(),
        reads: 0,
        poll_ready: false,
    };
    let mut dec2 = KeyDecoder::new();
    assert_eq!(
        dec2.next_event_with_prefix(
            &mut split_timeout,
            Fd::STDIN,
            false,
            50,
            |_| false,
            |_| false
        ),
        ReadKeyOutcome::Event(KeyEvent::new(b"\x1b", KeyKind::Escape))
    );
}
