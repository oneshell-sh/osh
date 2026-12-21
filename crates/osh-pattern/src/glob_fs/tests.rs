use std::cell::RefCell;
use std::sync::atomic::AtomicU64;

use osh_core::{ExitStatus, Fd, NulFreeBytes, Pid, Signal, SmallBytes};
use osh_sys::{
    DirEntry, FdIo, FileMeta, ForkOutcome, FsOps, HostInfo, KillTarget, MockWorld, OpenFlags,
    PollReady, ProcessOps, SavedTermios, SigDisp, SignalOps, SignalSet, SpawnSpec, SysError,
    TtyOps, WaitOpts, WaitStatus,
};

use super::{GlobFsOpts, expand_pathname_glob};

struct CountingWorld {
    inner: MockWorld,
    stats: RefCell<Vec<Vec<u8>>>,
    lstats: RefCell<Vec<Vec<u8>>>,
    read_dirs: RefCell<Vec<Vec<u8>>>,
}

impl CountingWorld {
    fn new(inner: MockWorld) -> Self {
        Self {
            inner,
            stats: RefCell::new(Vec::new()),
            lstats: RefCell::new(Vec::new()),
            read_dirs: RefCell::new(Vec::new()),
        }
    }

    fn reset(&self) {
        self.stats.borrow_mut().clear();
        self.lstats.borrow_mut().clear();
        self.read_dirs.borrow_mut().clear();
    }

    fn stat_paths(&self) -> Vec<Vec<u8>> {
        let mut v = self.stats.borrow().clone();
        v.extend(self.lstats.borrow().iter().cloned());
        v.sort();
        v
    }
}

impl FdIo for CountingWorld {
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

impl ProcessOps for CountingWorld {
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
    fn spawn_multio_tee(&mut self, input: Fd, outputs: &[Fd]) -> Result<Pid, SysError> {
        self.inner.spawn_multio_tee(input, outputs)
    }
    fn spawn_multio_cat(&mut self, inputs: &[Fd], output: Fd) -> Result<Pid, SysError> {
        self.inner.spawn_multio_cat(inputs, output)
    }
}

impl SignalOps for CountingWorld {
    fn send_signal(&mut self, target: KillTarget, sig: Signal) -> Result<(), SysError> {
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

impl FsOps for CountingWorld {
    fn getcwd(&self) -> Result<NulFreeBytes, SysError> {
        self.inner.getcwd()
    }
    fn chdir(&mut self, path: &NulFreeBytes) -> Result<(), SysError> {
        self.inner.chdir(path)
    }
    fn stat(&self, path: &NulFreeBytes) -> Result<FileMeta, SysError> {
        self.stats.borrow_mut().push(path.as_bytes().to_vec());
        self.inner.stat(path)
    }
    fn lstat(&self, path: &NulFreeBytes) -> Result<FileMeta, SysError> {
        self.lstats.borrow_mut().push(path.as_bytes().to_vec());
        self.inner.lstat(path)
    }
    fn read_dir(&self, path: &NulFreeBytes) -> Result<Vec<DirEntry>, SysError> {
        self.read_dirs.borrow_mut().push(path.as_bytes().to_vec());
        self.inner.read_dir(path)
    }
    fn umask(&mut self, mask: Option<u32>) -> u32 {
        self.inner.umask(mask)
    }
}

impl TtyOps for CountingWorld {
    fn isatty(&self, fd: Fd) -> bool {
        self.inner.isatty(fd)
    }
    fn term_size(&self, fd: Fd) -> Option<(u16, u16)> {
        self.inner.term_size(fd)
    }
    fn raw_mode_enter(&mut self, fd: Fd) -> Result<SavedTermios, SysError> {
        self.inner.raw_mode_enter(fd)
    }
    fn raw_mode_restore(&mut self, fd: Fd, saved: &SavedTermios) -> Result<(), SysError> {
        self.inner.raw_mode_restore(fd, saved)
    }
    fn poll_readable(&mut self, fds: &[Fd], timeout_ms: i32) -> Result<Vec<PollReady>, SysError> {
        self.inner.poll_readable(fds, timeout_ms)
    }
}

impl osh_sys::NetOps for CountingWorld {}
impl HostInfo for CountingWorld {
    fn pid(&self) -> Pid {
        self.inner.pid()
    }
}

fn fixture_world() -> CountingWorld {
    let mut mock = MockWorld::new();
    mock.add_dir("/a/b/c");
    mock.add_dir("/a/b/c/sub");
    mock.add_file("/a/b/c/f1", b"1");
    mock.add_file("/a/b/c/f2", b"2");
    mock.add_symlink("/a/b/c/lnk_dir", "/a/b/c/sub");
    mock.add_symlink("/a/b/c/lnk_file", "/a/b/c/f1");
    CountingWorld::new(mock)
}

#[test]
fn glob_batches_literal_prefixes_and_stats_only_symlinks() {
    let world = fixture_world();
    let got = expand_pathname_glob(&world, b"/a/b/c/*(-.)", GlobFsOpts::default()).unwrap();
    assert_eq!(
        got,
        vec![
            SmallBytes::from("/a/b/c/f1"),
            SmallBytes::from("/a/b/c/f2"),
            SmallBytes::from("/a/b/c/lnk_file"),
        ]
    );
    assert_eq!(world.read_dirs.borrow().as_slice(), &[b"/a/b/c".to_vec()]);
    assert_eq!(
        world.stat_paths(),
        vec![b"/a/b/c/lnk_dir".to_vec(), b"/a/b/c/lnk_file".to_vec()]
    );

    // Trailing slash follows symlinks only; regular files and dirs require zero stat/lstat calls.
    world.reset();
    let got_dirs = expand_pathname_glob(&world, b"/a/b/c/*/", GlobFsOpts::default()).unwrap();
    assert_eq!(
        got_dirs,
        vec![
            SmallBytes::from("/a/b/c/lnk_dir/"),
            SmallBytes::from("/a/b/c/sub/"),
        ]
    );
    assert_eq!(
        world.stat_paths(),
        vec![b"/a/b/c/lnk_dir".to_vec(), b"/a/b/c/lnk_file".to_vec()]
    );

    // `(/)`, `(@)`, `(.)` with `mark_dirs` perform zero stat/lstat calls when `d_type` is known.
    let mark_opts = GlobFsOpts {
        mark_dirs: true,
        ..GlobFsOpts::default()
    };
    for (pat, expected) in [
        (b"/a/b/c/*(/)".as_slice(), vec!["/a/b/c/sub/"]),
        (
            b"/a/b/c/*(@)".as_slice(),
            vec!["/a/b/c/lnk_dir", "/a/b/c/lnk_file"],
        ),
        (b"/a/b/c/*(.)".as_slice(), vec!["/a/b/c/f1", "/a/b/c/f2"]),
    ] {
        world.reset();
        let got = expand_pathname_glob(&world, pat, mark_opts.clone()).unwrap();
        assert_eq!(
            got,
            expected
                .into_iter()
                .map(SmallBytes::from)
                .collect::<Vec<_>>()
        );
        assert!(
            world.stat_paths().is_empty(),
            "unexpected stats for {pat:?}: {:?}",
            world.stat_paths()
        );
    }

    // Nonexistent prefix before `..` must still fail to match (POSIX `..` semantics).
    world.reset();
    let err = expand_pathname_glob(&world, b"/nonexistent/../*", GlobFsOpts::default());
    assert!(err.is_err());
    assert!(world.read_dirs.borrow().is_empty());
}
