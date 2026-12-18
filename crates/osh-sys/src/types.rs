//! Platform-neutral OS syscall types and the [`OsWorld`] abstraction boundary.

use std::error::Error;
use std::fmt;
use std::io;

use osh_core::{ExitStatus, Fd, NulFreeBytes, Pgid, Pid, Signal, SmallBytes};

/// OS syscall error preserving the raw POSIX `errno` and operation context.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
#[must_use]
pub struct SysError {
    errno: i32,
    context: &'static str,
}

impl SysError {
    /// Constructs a `SysError` from a raw POSIX `errno` and operation label.
    #[inline]
    pub const fn new(errno: i32, context: &'static str) -> Self {
        Self { errno, context }
    }

    /// Captures the current thread's `errno` for `context`.
    #[inline]
    pub fn last_os_error(context: &'static str) -> Self {
        let errno = io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO);
        Self { errno, context }
    }

    /// Converts an [`io::Error`] into a `SysError` with an operation label.
    #[inline]
    pub fn from_io(err: io::Error, context: &'static str) -> Self {
        let errno = err.raw_os_error().unwrap_or_else(|| match err.kind() {
            io::ErrorKind::NotFound => libc::ENOENT,
            io::ErrorKind::PermissionDenied => libc::EACCES,
            io::ErrorKind::AlreadyExists => libc::EEXIST,
            io::ErrorKind::WouldBlock => libc::EAGAIN,
            io::ErrorKind::InvalidInput => libc::EINVAL,
            io::ErrorKind::Interrupted => libc::EINTR,
            io::ErrorKind::BrokenPipe => libc::EPIPE,
            _ => libc::EIO,
        });
        Self { errno, context }
    }

    /// Returns the raw POSIX `errno` value.
    #[inline]
    #[must_use]
    pub const fn errno(self) -> i32 {
        self.errno
    }

    /// Returns the static syscall or operation label.
    #[inline]
    #[must_use]
    pub const fn context(self) -> &'static str {
        self.context
    }

    /// Converts this error into an [`io::Error`] with the same `errno`.
    #[inline]
    #[must_use]
    pub fn to_io_error(self) -> io::Error {
        io::Error::from_raw_os_error(self.errno)
    }

    /// Returns `true` if `errno` is `EINTR`.
    #[inline]
    #[must_use]
    pub const fn is_interrupted(self) -> bool {
        self.errno == libc::EINTR
    }

    /// Returns `true` if `errno` is `EAGAIN` or `EWOULDBLOCK`.
    #[inline]
    #[must_use]
    pub const fn is_would_block(self) -> bool {
        self.errno == libc::EAGAIN || self.errno == libc::EWOULDBLOCK
    }

    /// Returns `true` if `errno` is `ENOENT`.
    #[inline]
    #[must_use]
    pub const fn is_not_found(self) -> bool {
        self.errno == libc::ENOENT
    }

    /// Returns `true` if `errno` is `ECHILD`.
    #[inline]
    #[must_use]
    pub const fn is_no_child(self) -> bool {
        self.errno == libc::ECHILD
    }
}

impl From<SysError> for io::Error {
    #[inline]
    fn from(err: SysError) -> Self {
        err.to_io_error()
    }
}

impl From<io::Error> for SysError {
    #[inline]
    fn from(err: io::Error) -> Self {
        Self::from_io(err, "io")
    }
}

impl fmt::Display for SysError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: {}",
            self.context,
            io::Error::from_raw_os_error(self.errno)
        )
    }
}

impl Error for SysError {}

/// Portable file open mode flags translated to POSIX `O_*` bits at the syscall boundary.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Default)]
pub struct OpenFlags {
    pub read: bool,
    pub write: bool,
    pub create: bool,
    pub trunc: bool,
    pub append: bool,
    pub excl: bool,
    pub cloexec: bool,
    pub nonblock: bool,
}

impl OpenFlags {
    /// Read-only with `O_CLOEXEC`.
    pub const READ_ONLY: Self = Self {
        read: true,
        write: false,
        create: false,
        trunc: false,
        append: false,
        excl: false,
        cloexec: true,
        nonblock: false,
    };

    /// Read-only with `O_CLOEXEC | O_NONBLOCK` (avoids blocking indefinitely on FIFOs before `fstat`).
    pub const READ_ONLY_NONBLOCK: Self = Self {
        read: true,
        write: false,
        create: false,
        trunc: false,
        append: false,
        excl: false,
        cloexec: true,
        nonblock: true,
    };

    /// Write-only, create if missing, without truncating existing bytes, with `O_CLOEXEC`.
    pub const WRITE_CREATE: Self = Self {
        read: false,
        write: true,
        create: true,
        trunc: false,
        append: false,
        excl: false,
        cloexec: true,
        nonblock: false,
    };

    /// Write-only, create if missing, truncate existing, with `O_CLOEXEC`.
    pub const WRITE_TRUNC: Self = Self {
        read: false,
        write: true,
        create: true,
        trunc: true,
        append: false,
        excl: false,
        cloexec: true,
        nonblock: false,
    };

    /// Write-only, create if missing, append, with `O_CLOEXEC`.
    pub const WRITE_APPEND: Self = Self {
        read: false,
        write: true,
        create: true,
        trunc: false,
        append: true,
        excl: false,
        cloexec: true,
        nonblock: false,
    };

    /// Translates portable flags into platform `libc::O_*` bitflags.
    #[inline]
    #[must_use]
    pub const fn to_libc_flags(self) -> libc::c_int {
        let mut flags = match (self.read, self.write) {
            (true, true) => libc::O_RDWR,
            (false, true) => libc::O_WRONLY,
            (true, false) | (false, false) => libc::O_RDONLY,
        };
        if self.create {
            flags |= libc::O_CREAT;
        }
        if self.trunc {
            flags |= libc::O_TRUNC;
        }
        if self.append {
            flags |= libc::O_APPEND;
        }
        if self.excl {
            flags |= libc::O_EXCL;
        }
        if self.cloexec {
            flags |= libc::O_CLOEXEC;
        }
        if self.nonblock {
            flags |= libc::O_NONBLOCK;
        }
        flags
    }
}

/// Ordered file-descriptor mutation executed in a spawned child prior to `exec`.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum FdAction {
    Open {
        fd: Fd,
        path: NulFreeBytes,
        flags: OpenFlags,
        mode: u32,
    },
    Dup2 {
        from: Fd,
        to: Fd,
    },
    Close(Fd),
}

/// Bitmask representing a set of POSIX signals in the range `1..=63`.
///
/// Signal `n` (`1 <= n <= 63`) occupies bit `n` (`1u64 << n`). Bit `0` is always zero.
///
/// # Examples
///
/// ```
/// use osh_core::Signal;
/// use osh_sys::SignalSet;
///
/// let mut set = SignalSet::EMPTY;
/// assert!(set.is_empty());
/// set.insert(Signal(2));
/// set.insert(Signal(15));
/// assert!(set.contains(Signal(2)));
/// assert!(!set.contains(Signal(9)));
/// assert_eq!(set.iter().collect::<Vec<_>>(), vec![Signal(2), Signal(15)]);
/// ```
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Default)]
#[repr(transparent)]
pub struct SignalSet(u64);

impl SignalSet {
    /// Empty signal set with zero bits set.
    pub const EMPTY: Self = Self(0);

    /// Constructs a `SignalSet` from a raw bitmask, clearing reserved bit `0`.
    #[inline]
    #[must_use]
    pub const fn from_raw(bits: u64) -> Self {
        Self(bits & !1u64)
    }

    /// Returns the raw `u64` bitmask.
    #[inline]
    #[must_use]
    pub const fn as_raw(self) -> u64 {
        self.0
    }

    /// Computes the bit position for `sig` if `1 <= sig <= 63`.
    #[inline]
    #[must_use]
    pub const fn bit_for(sig: Signal) -> Option<u64> {
        if sig.0 >= 1 && sig.0 <= 63 {
            Some(1u64 << (sig.0 as u32))
        } else {
            None
        }
    }

    /// Inserts `sig` into the set if `1 <= sig <= 63`. Out-of-range signals are ignored.
    #[inline]
    pub fn insert(&mut self, sig: Signal) {
        if let Some(bit) = Self::bit_for(sig) {
            self.0 |= bit;
        }
    }

    /// Removes `sig` from the set if present.
    #[inline]
    pub fn remove(&mut self, sig: Signal) {
        if let Some(bit) = Self::bit_for(sig) {
            self.0 &= !bit;
        }
    }

    /// Returns `true` if `sig` is present in the set.
    #[inline]
    #[must_use]
    pub const fn contains(self, sig: Signal) -> bool {
        match Self::bit_for(sig) {
            Some(bit) => (self.0 & bit) != 0,
            None => false,
        }
    }

    /// Returns `true` when no signals are set.
    #[inline]
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Returns the union of two signal sets.
    #[inline]
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Iterates over all signals in ascending numeric order.
    #[inline]
    #[must_use]
    pub const fn iter(self) -> SignalSetIter {
        SignalSetIter { remaining: self.0 }
    }
}

/// Ascending iterator over signals in a [`SignalSet`].
#[derive(Copy, Clone, Debug)]
pub struct SignalSetIter {
    remaining: u64,
}

impl Iterator for SignalSetIter {
    type Item = Signal;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        let bit = self.remaining.trailing_zeros();
        self.remaining &= self.remaining - 1;
        Some(Signal(bit as i32))
    }
}

impl IntoIterator for SignalSet {
    type Item = Signal;
    type IntoIter = SignalSetIter;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// Complete specification for spawning an external process without shell lookup.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct SpawnSpec {
    pub program: NulFreeBytes,
    pub argv: Vec<NulFreeBytes>,
    pub envp: Vec<NulFreeBytes>,
    pub cwd: Option<NulFreeBytes>,
    pub fd_actions: Vec<FdAction>,
    pub pgid: Option<Pgid>,
    pub reset_signals: SignalSet,
}

/// Outcome returned by [`OsWorld::fork_subshell`].
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum ForkOutcome {
    Parent { child: Pid },
    Child,
}

/// Options passed to [`OsWorld::wait_pid`].
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Default)]
pub struct WaitOpts {
    pub nohang: bool,
    pub untraced: bool,
}

/// Decoded child process status from [`OsWorld::wait_pid`].
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum WaitStatus {
    Exited(ExitStatus),
    Signaled(Signal),
    Stopped(Signal),
    Running,
}

/// Target process or process group for [`OsWorld::send_signal`].
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum KillTarget {
    Pid(Pid),
    Pgid(Pgid),
}

/// Process signal disposition configured via [`OsWorld::set_signal_disposition`].
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum SigDisp {
    Default,
    Ignore,
    Catch,
}

/// Portable file metadata returned by [`OsWorld::stat`] and [`OsWorld::lstat`].
#[derive(Copy, Clone, Eq, PartialEq, Debug, Default)]
pub struct FileMeta {
    pub size: u64,
    pub mode: u32,
    pub is_dir: bool,
    pub is_file: bool,
    pub is_symlink: bool,
    pub dev: u64,
    pub ino: u64,
    pub nlink: u64,
    pub uid: u32,
    pub gid: u32,
    pub atime_sec: i64,
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
    pub ctime_sec: i64,
}

/// Opaque saved terminal attributes returned by [`OsWorld::raw_mode_enter`]
/// and restored via [`OsWorld::raw_mode_restore`].
#[derive(Clone)]
pub struct SavedTermios {
    pub(crate) inner: SavedTermiosInner,
}

#[derive(Clone)]
pub(crate) enum SavedTermiosInner {
    #[cfg(unix)]
    Unix(libc::termios),
    Mock {
        was_raw: bool,
    },
}

impl SavedTermios {
    #[cfg(unix)]
    #[inline]
    pub(crate) fn from_unix(termios: libc::termios) -> Self {
        Self {
            inner: SavedTermiosInner::Unix(termios),
        }
    }

    #[inline]
    pub(crate) const fn from_mock(was_raw: bool) -> Self {
        Self {
            inner: SavedTermiosInner::Mock { was_raw },
        }
    }
}

impl fmt::Debug for SavedTermios {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.inner {
            #[cfg(unix)]
            SavedTermiosInner::Unix(_) => f.debug_struct("SavedTermios").finish_non_exhaustive(),
            SavedTermiosInner::Mock { was_raw } => f
                .debug_struct("SavedTermios")
                .field("was_raw", was_raw)
                .finish(),
        }
    }
}

/// Single directory entry returned by [`OsWorld::read_dir`] (excluding `.` and `..`).
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct DirEntry {
    pub name: SmallBytes,
    pub is_dir: bool,
}

/// Readiness status for a single file descriptor returned by [`OsWorld::poll_readable`].
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct PollReady {
    pub fd: Fd,
    pub readable: bool,
    pub hangup: bool,
    pub error: bool,
}

/// Sole OS syscall, FD, process, filesystem, and signal seam for `osh`.
///
/// Production code uses [`crate::UnixWorld`]; deterministic parallel tests use
/// [`crate::MockWorld`].
pub trait OsWorld {
    /// Creates an anonymous pipe with `FD_CLOEXEC` set on both ends: `(read_fd, write_fd)`.
    fn pipe_cloexec(&mut self) -> Result<(Fd, Fd), SysError>;

    /// Duplicates `fd` onto the lowest unused descriptor `>= min_fd` with `FD_CLOEXEC`.
    fn dup_high_cloexec(&mut self, fd: Fd, min_fd: Fd) -> Result<Fd, SysError>;

    /// Opens `path` with the given flags and creation mode.
    fn open_fd(&mut self, path: &NulFreeBytes, flags: OpenFlags, mode: u32)
    -> Result<Fd, SysError>;

    /// Duplicates `from` onto `to`, atomically closing `to` first if open.
    fn dup2(&mut self, from: Fd, to: Fd) -> Result<(), SysError>;

    /// Closes `fd`.
    fn close_fd(&mut self, fd: Fd) -> Result<(), SysError>;

    /// Sets or clears the `FD_CLOEXEC` flag on `fd`.
    fn set_cloexec(&mut self, fd: Fd, cloexec: bool) -> Result<(), SysError> {
        let _ = (fd, cloexec);
        Ok(())
    }

    /// Reads up to `buf.len()` bytes from `fd`. Returns `0` on EOF.
    fn read_fd(&mut self, fd: Fd, buf: &mut [u8]) -> Result<usize, SysError>;

    /// Writes up to `buf.len()` bytes to `fd`.
    fn write_fd(&mut self, fd: Fd, buf: &[u8]) -> Result<usize, SysError>;

    /// Returns `true` when `spawn_external*` validates executable paths directly in the kernel
    /// (so callers may defer `stat` to the error path for slash-qualified programs).
    #[inline]
    fn spawn_validates_program(&self) -> bool {
        false
    }

    /// Spawns an external executable according to `spec`.
    fn spawn_external(&mut self, spec: &SpawnSpec) -> Result<Pid, SysError>;

    /// Spawns an external executable using a caller-borrowed `envp` slice (ignoring `spec.envp`),
    /// avoiding per-spawn `Vec<NulFreeBytes>` cloning when the caller caches exported pairs.
    fn spawn_external_with_envp(
        &mut self,
        spec: &SpawnSpec,
        envp: &[NulFreeBytes],
    ) -> Result<Pid, SysError> {
        let mut owned = spec.clone();
        owned.envp = envp.to_vec();
        self.spawn_external(&owned)
    }

    /// Forks a single-threaded subshell child.
    fn fork_subshell(&mut self) -> Result<ForkOutcome, SysError>;

    /// Terminates a forked subshell immediately via `_exit` without flushing parent buffers.
    fn exit_subshell(&mut self, status: ExitStatus) -> !;

    /// Waits for `pid` according to `opts`.
    fn wait_pid(&mut self, pid: Pid, opts: WaitOpts) -> Result<WaitStatus, SysError>;

    /// Sends `sig` to a process or process group.
    fn send_signal(&mut self, target: KillTarget, sig: Signal) -> Result<(), SysError>;

    /// Sets the disposition for `sig` (`1..=63`).
    fn set_signal_disposition(&mut self, sig: Signal, disp: SigDisp) -> Result<(), SysError>;

    /// Atomically drains and returns all caught pending signals.
    fn take_pending_signals(&mut self) -> SignalSet;

    /// Atomically drains and returns only caught pending signals present in `mask`,
    /// leaving all other pending signal bits intact for later consumers.
    fn take_pending_signals_masked(&mut self, mask: SignalSet) -> SignalSet;

    /// Returns a borrowed reference to the `AtomicU64` pending-signal bitmask for safe Forge JIT
    /// volatile safepoint loads (`MemFlags::VOLATILE`).
    fn pending_signals_atomic(&self) -> &std::sync::atomic::AtomicU64;

    /// Returns a stable pointer to the `u64` pending-signal bitmask for Forge JIT
    /// volatile safepoint loads (`MemFlags::VOLATILE`).
    fn pending_signals_ptr(&self) -> *const u64 {
        self.pending_signals_atomic().as_ptr().cast_const()
    }

    /// Spawns a single-threaded forked relay that copies `input` to every descriptor in `outputs`.
    fn spawn_multio_tee(&mut self, input: Fd, outputs: &[Fd]) -> Result<Pid, SysError>;

    /// Spawns a single-threaded forked relay that concatenates `inputs` sequentially to `output`.
    fn spawn_multio_cat(&mut self, inputs: &[Fd], output: Fd) -> Result<Pid, SysError>;

    /// Returns the current working directory.
    fn getcwd(&self) -> Result<NulFreeBytes, SysError>;

    /// Changes the current working directory to `path`.
    fn chdir(&mut self, path: &NulFreeBytes) -> Result<(), SysError>;

    /// Retrieves metadata for an already-open descriptor (`fstat`).
    fn fstat_fd(&self, fd: Fd) -> Result<FileMeta, SysError>;

    /// Truncates an already-open writable descriptor to `len` bytes (`ftruncate`).
    fn ftruncate_fd(&mut self, fd: Fd, len: u64) -> Result<(), SysError>;

    /// Retrieves metadata for `path`, following symbolic links.
    fn stat(&self, path: &NulFreeBytes) -> Result<FileMeta, SysError>;

    /// Retrieves metadata for `path` without following the final symbolic link.
    fn lstat(&self, path: &NulFreeBytes) -> Result<FileMeta, SysError>;

    /// Lists entries in directory `path`, omitting `.` and `..`.
    fn read_dir(&self, path: &NulFreeBytes) -> Result<Vec<DirEntry>, SysError>;

    /// Returns the current process ID.
    fn pid(&self) -> Pid;

    /// Queries or updates the process file-mode creation mask.
    ///
    /// When `mask` is `Some(m)`, installs `m` and returns the previous mask.
    /// When `mask` is `None`, returns the current mask without modifying it.
    fn umask(&mut self, mask: Option<u32>) -> u32;

    /// Returns `true` if `fd` refers to a terminal device (`isatty`).
    fn isatty(&self, fd: Fd) -> bool {
        let _ = fd;
        false
    }

    /// Returns the terminal device path for `fd` if it is a TTY (`ttyname_r`).
    fn ttyname(&self, fd: Fd) -> Option<SmallBytes> {
        let _ = fd;
        None
    }

    /// Returns the parent process ID (`getppid`).
    fn ppid(&self) -> Pid {
        Pid(1)
    }

    /// Returns the real user ID (`getuid`).
    fn uid(&self) -> u32 {
        0
    }

    /// Returns the effective user ID (`geteuid`).
    fn euid(&self) -> u32 {
        0
    }

    /// Returns the real group ID (`getgid`).
    fn gid(&self) -> u32 {
        0
    }

    /// Returns the effective group ID (`getegid`).
    fn egid(&self) -> u32 {
        0
    }

    /// Returns the host name (`gethostname`).
    fn hostname(&self) -> SmallBytes {
        SmallBytes::from_slice(b"localhost")
    }

    /// Returns the current wall-clock time as `(seconds, nanoseconds)` since the Unix epoch.
    fn realtime_now(&self) -> (i64, u32) {
        (0, 0)
    }

    /// Sets the process group ID of `pid` to `pgid` (`setpgid`).
    fn setpgid(&mut self, pid: Pid, pgid: Pgid) -> Result<(), SysError> {
        let _ = (pid, pgid);
        Err(SysError::new(libc::ENOSYS, "setpgid"))
    }

    /// Returns the foreground process group ID associated with terminal `fd` (`tcgetpgrp`).
    fn tcgetpgrp(&self, fd: Fd) -> Result<Pgid, SysError> {
        let _ = fd;
        Err(SysError::new(libc::ENOTTY, "tcgetpgrp"))
    }

    /// Sets the foreground process group ID associated with terminal `fd` (`tcsetpgrp`).
    fn tcsetpgrp(&mut self, fd: Fd, pgid: Pgid) -> Result<(), SysError> {
        let _ = (fd, pgid);
        Err(SysError::new(libc::ENOTTY, "tcsetpgrp"))
    }

    /// Returns the terminal window dimensions `(cols, rows)` for `fd` via `TIOCGWINSZ`.
    fn term_size(&self, fd: Fd) -> Option<(u16, u16)> {
        let _ = fd;
        None
    }

    /// Switches terminal `fd` into raw input mode and returns its prior attributes.
    fn raw_mode_enter(&mut self, fd: Fd) -> Result<SavedTermios, SysError> {
        let _ = fd;
        Err(SysError::new(libc::ENOTTY, "tcgetattr"))
    }

    /// Restores terminal `fd` to the attributes previously captured by [`Self::raw_mode_enter`].
    fn raw_mode_restore(&mut self, fd: Fd, saved: &SavedTermios) -> Result<(), SysError> {
        let _ = (fd, saved);
        Err(SysError::new(libc::ENOTTY, "tcsetattr"))
    }

    /// Polls `fds` for read readiness, hangup, or error conditions up to `timeout_ms`
    /// milliseconds (`-1` waits indefinitely, `0` returns immediately).
    fn poll_readable(&mut self, fds: &[Fd], timeout_ms: i32) -> Result<Vec<PollReady>, SysError> {
        let _ = timeout_ms;
        Ok(fds
            .iter()
            .copied()
            .map(|fd| PollReady {
                fd,
                readable: true,
                hangup: false,
                error: false,
            })
            .collect())
    }

    /// Acquires an advisory BSD file lock (`flock`) on `fd` (`LOCK_EX` when `exclusive`,
    /// `LOCK_SH` otherwise), retrying on `EINTR`. Released automatically when `fd` is closed.
    fn flock_fd(&mut self, fd: Fd, exclusive: bool) -> Result<(), SysError> {
        let _ = (fd, exclusive);
        Ok(())
    }

    /// Allocates a Unix pseudo-terminal pair `(master_fd, slave_fd)` with `FD_CLOEXEC`.
    fn open_pty(&mut self, echo: bool, nonblocking: bool) -> Result<(Fd, Fd), SysError> {
        let _ = (echo, nonblocking);
        Err(SysError::new(libc::ENOSYS, "openpty"))
    }

    /// Starts a new session in a forked child and attaches `slave_fd` as controlling TTY and stdio.
    fn setup_pty_child(&mut self, slave_fd: Fd) -> Result<(), SysError> {
        let _ = slave_fd;
        Err(SysError::new(libc::ENOSYS, "setsid"))
    }
}
