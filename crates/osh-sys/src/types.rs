//! Platform-neutral OS syscall types and capability traits composed into [`OsWorld`].

mod error;
mod net;
mod signal_set;
mod world;

use std::fmt;
use std::ops::{Add, Sub};
use std::time::Duration;

use osh_core::{ExitStatus, Fd, NulFreeBytes, Pgid, Pid, Signal, SmallBytes};

pub use error::{SysError, SysErrorKind, errno_from_name};
pub use net::{NetOps, TcpEndpointInfo};
pub use signal_set::{SignalSet, SignalSetIter};
pub use world::{FdIo, FsOps, HostInfo, OsWorld, ProcessOps, SignalOps, TtyOps};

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
    pub(crate) const fn to_libc_flags(self) -> libc::c_int {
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
    /// Optional `(executable_path, child_argv0)` override for `ENOEXEC` script fallback.
    pub script_shell: Option<(NulFreeBytes, NulFreeBytes)>,
}

/// Outcome returned by [`ProcessOps::fork_subshell`].
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum ForkOutcome {
    Parent { child: Pid },
    Child,
}

/// Options passed to [`ProcessOps::wait_pid`].
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Default)]
pub struct WaitOpts {
    pub nohang: bool,
    pub untraced: bool,
}

/// Decoded child process status from [`ProcessOps::wait_pid`].
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum WaitStatus {
    Exited(ExitStatus),
    Signaled(Signal),
    Stopped(Signal),
    Running,
}

/// Target process or process group for [`SignalOps::send_signal`].
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum KillTarget {
    Pid(Pid),
    Pgid(Pgid),
    /// The process group of the shell.
    OwnGroup,
}

/// Process signal disposition configured via [`SignalOps::set_signal_disposition`].
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum SigDisp {
    Default,
    Ignore,
    Catch,
}

/// Portable file metadata returned by [`FsOps::stat`] and [`FsOps::lstat`].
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
    pub atime_nsec: i64,
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
    pub ctime_sec: i64,
}

/// Opaque saved terminal attributes returned by [`TtyOps::raw_mode_enter`]
/// and restored via [`TtyOps::raw_mode_restore`].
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

/// Single directory entry returned by [`FsOps::read_dir`] (excluding `.` and `..`).
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct DirEntry {
    pub name: SmallBytes,
    pub is_dir: bool,
    pub kind: crate::DirEntryKind,
}

/// Readiness status for a single file descriptor returned by [`TtyOps::poll_readable`].
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct PollReady {
    pub fd: Fd,
    pub readable: bool,
    pub hangup: bool,
    pub error: bool,
}

/// Processor time spent in user code and in the kernel.
#[derive(Copy, Clone, Eq, PartialEq, Debug, Default)]
pub struct CpuTimes {
    pub user: Duration,
    pub system: Duration,
}

impl Add for CpuTimes {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self {
            user: self.user + other.user,
            system: self.system + other.system,
        }
    }
}

impl Sub for CpuTimes {
    type Output = Self;

    /// The time from `earlier` to `self`.
    fn sub(self, earlier: Self) -> Self {
        Self {
            user: self.user.saturating_sub(earlier.user),
            system: self.system.saturating_sub(earlier.system),
        }
    }
}
