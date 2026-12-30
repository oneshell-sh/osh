//! Cohesive OS capability traits composed into the unified [`OsWorld`] supertrait.

use std::sync::atomic::AtomicU64;

use osh_core::{ExitStatus, Fd, NulFreeBytes, Pgid, Pid, Signal, SmallBytes};

use super::{
    CpuTimes, DirEntry, FileMeta, ForkOutcome, KillTarget, OpenFlags, PollReady, SavedTermios,
    SigDisp, SignalSet, SpawnSpec, SysError, WaitOpts, WaitStatus,
};

/// File-descriptor allocation, duplication, I/O, metadata, and advisory locking.
pub trait FdIo {
    /// Creates an anonymous pipe with `FD_CLOEXEC` set on both ends: `(read_fd, write_fd)`.
    fn pipe_cloexec(&mut self) -> Result<(Fd, Fd), SysError>;
    /// Duplicates `fd` onto the lowest unused descriptor `>= min_fd` with `FD_CLOEXEC`.
    fn dup_high_cloexec(&mut self, fd: Fd, min_fd: Fd) -> Result<Fd, SysError>;
    /// Opens `path` with the given flags and creation mode.
    fn open_fd(&mut self, path: &NulFreeBytes, flags: OpenFlags, mode: u32)
    -> Result<Fd, SysError>;
    /// Opens directory `path` as an `O_CLOEXEC` directory descriptor positioned above stdio.
    fn open_dir_fd(&mut self, path: &NulFreeBytes) -> Result<Fd, SysError> {
        let _ = path;
        Err(SysError::new(libc::ENOSYS, "open_dir_fd"))
    }
    /// Opens `name` relative to `dirfd` with `O_CLOEXEC` (and `O_NOFOLLOW` when `flags.excl`).
    fn open_fd_at(
        &mut self,
        dirfd: Fd,
        name: &NulFreeBytes,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Fd, SysError> {
        let _ = (dirfd, name, flags, mode);
        Err(SysError::new(libc::ENOSYS, "openat"))
    }
    /// Unlinks child entry `name` relative to directory descriptor `dirfd`.
    fn unlink_at(&mut self, dirfd: Fd, name: &NulFreeBytes) -> Result<(), SysError> {
        let _ = (dirfd, name);
        Err(SysError::new(libc::ENOSYS, "unlinkat"))
    }
    /// Duplicates `from` onto `to`, atomically closing `to` first if open.
    fn dup2(&mut self, from: Fd, to: Fd) -> Result<(), SysError>;
    /// Closes `fd`.
    fn close_fd(&mut self, fd: Fd) -> Result<(), SysError>;
    /// Sets or clears the `FD_CLOEXEC` flag on `fd`.
    fn set_cloexec(&mut self, fd: Fd, cloexec: bool) -> Result<(), SysError> {
        let _ = (fd, cloexec);
        Ok(())
    }
    /// Queries whether `FD_CLOEXEC` is currently set on `fd`.
    fn get_cloexec(&self, fd: Fd) -> Result<bool, SysError> {
        let _ = fd;
        Ok(false)
    }
    /// Sets or clears the `O_NONBLOCK` flag on `fd`, returning the previous setting.
    fn set_nonblock(&mut self, fd: Fd, nonblock: bool) -> Result<bool, SysError> {
        let _ = (fd, nonblock);
        Ok(false)
    }
    /// Reads up to `buf.len()` bytes from `fd`. Returns `0` on EOF.
    fn read_fd(&mut self, fd: Fd, buf: &mut [u8]) -> Result<usize, SysError>;
    /// Maps `len` bytes of open read-only descriptor `fd` via `MAP_PRIVATE | PROT_READ`.
    fn mmap_fd_readonly(&self, _fd: Fd, _len: usize) -> Option<crate::ReadOnlyMmap> {
        None
    }
    /// Adjusts `fd`'s offset by `offset` (`SEEK_CUR`), or `Err(ESPIPE)` if non-seekable.
    fn seek_fd_rel(&mut self, _fd: Fd, _offset: i64) -> Result<u64, SysError> {
        Err(SysError::new(libc::ESPIPE, "lseek"))
    }
    /// Repositions `fd`'s file offset according to `offset` and `whence`, returning the new offset.
    fn seek_fd(&mut self, fd: Fd, offset: i64, whence: crate::SeekWhence) -> Result<u64, SysError> {
        let _ = (fd, offset, whence);
        Err(SysError::new(libc::ESPIPE, "lseek"))
    }
    /// Buffered read up to `delim` on seekable FDs (`Ok(None)` if non-seekable).
    fn read_until_byte_buffered(
        &mut self,
        _fd: Fd,
        _delim: u8,
        _raw: bool,
        _out: &mut Vec<u8>,
    ) -> Result<Option<bool>, SysError> {
        Ok(None)
    }
    /// Writes up to `buf.len()` bytes to `fd`.
    fn write_fd(&mut self, fd: Fd, buf: &[u8]) -> Result<usize, SysError>;
    /// Begins zero-syscall in-process `Fd::STDOUT` capture for a pure builtin substitution.
    ///
    /// Returns `true` if supported by this world; callers must pair every `true` return with
    /// [`Self::finish_inproc_stdout_capture`].
    fn begin_inproc_stdout_capture(&mut self) -> bool {
        false
    }
    /// Ends an active in-process `Fd::STDOUT` capture and returns the captured bytes.
    fn finish_inproc_stdout_capture(&mut self) -> Vec<u8> {
        Vec::new()
    }
    /// Retrieves metadata for an already-open descriptor (`fstat`).
    fn fstat_fd(&self, fd: Fd) -> Result<FileMeta, SysError>;
    /// Truncates an already-open writable descriptor to `len` bytes (`ftruncate`).
    fn ftruncate_fd(&mut self, fd: Fd, len: u64) -> Result<(), SysError>;
    /// Acquires an advisory BSD `flock` (`LOCK_EX`/`LOCK_SH`) on `fd`, retrying on `EINTR`.
    fn flock_fd(&mut self, _fd: Fd, _exclusive: bool) -> Result<(), SysError> {
        Ok(())
    }
    /// Acquires a POSIX `fcntl` whole-file record lock on `fd` (`Ok(false)` if non-blocking conflict).
    fn fcntl_lock_fd(
        &mut self,
        _fd: Fd,
        _exclusive: bool,
        _blocking: bool,
    ) -> Result<bool, SysError> {
        Ok(true)
    }
}

/// Process spawning, image replacement, subshell forking, waiting, multio relays,
/// and per-session dynamically loaded builtins.
pub trait ProcessOps {
    /// Returns `true` when `spawn_external*` validates paths directly in the kernel.
    #[inline]
    fn spawn_validates_program(&self) -> bool {
        false
    }
    /// Spawns an external executable according to `spec`.
    fn spawn_external(&mut self, spec: &SpawnSpec) -> Result<Pid, SysError>;
    /// Spawns an external executable using a borrowed `envp` slice (ignoring `spec.envp`).
    fn spawn_external_with_envp(
        &mut self,
        spec: &SpawnSpec,
        envp: &[NulFreeBytes],
    ) -> Result<Pid, SysError> {
        let mut owned = spec.clone();
        owned.envp = envp.to_vec();
        self.spawn_external(&owned)
    }
    /// Replaces the current process image with `spec` using `envp` (returns only on error).
    fn exec_replace_with_envp(
        &mut self,
        _spec: &SpawnSpec,
        _envp: &[NulFreeBytes],
    ) -> Result<(), SysError> {
        Err(SysError::new(libc::ENOSYS, "execve"))
    }
    /// Forks a single-threaded subshell child.
    fn fork_subshell(&mut self) -> Result<ForkOutcome, SysError>;
    /// Terminates a forked subshell immediately via `_exit` without flushing parent buffers.
    fn exit_subshell(&mut self, status: ExitStatus) -> !;
    /// Waits for `pid` according to `opts`.
    fn wait_pid(&mut self, pid: Pid, opts: WaitOpts) -> Result<WaitStatus, SysError>;
    /// Waits for any child process according to `opts`, returning `Ok(None)` when `nohang` sees none ready.
    fn wait_any(&mut self, _opts: WaitOpts) -> Result<Option<(Pid, WaitStatus)>, SysError> {
        Err(SysError::new(libc::ENOSYS, "waitpid"))
    }
    /// Spawns a single-threaded forked relay that copies `input` to every descriptor in `outputs`.
    fn spawn_multio_tee(&mut self, input: Fd, outputs: &[Fd]) -> Result<Pid, SysError>;
    /// Spawns a single-threaded forked relay that concatenates `inputs` sequentially to `output`.
    fn spawn_multio_cat(&mut self, inputs: &[Fd], output: Fd) -> Result<Pid, SysError>;
    /// Dynamically loads Bash builtin `name` from shared object `path` for this session.
    fn load_dynamic_builtin(&mut self, _path: &[u8], _name: &[u8]) -> Result<(), String> {
        Err("dynamic loadable builtins are not supported in this environment".to_owned())
    }
    /// Unloads a dynamically loaded builtin by `name`, returning `false` if not loaded.
    fn unload_dynamic_builtin(&mut self, _name: &[u8]) -> bool {
        false
    }
    /// Returns `true` if `name` is currently loaded as a dynamic Bash builtin in this session.
    fn has_loaded_builtin(&self, _name: &[u8]) -> bool {
        false
    }
    /// Returns sorted names of all currently loaded dynamic builtins in this session.
    fn loaded_builtin_names(&self) -> Vec<Vec<u8>> {
        Vec::new()
    }
    /// Flushes any in-memory stdio capture buffers before invoking an opaque foreign callback.
    fn flush_inline_output(&mut self) {}
    /// Invokes a previously loaded dynamic builtin with `args` (excluding `argv[0]`).
    fn call_loaded_builtin(&self, name: &[u8], _args: &[&[u8]]) -> Result<i32, String> {
        Err(format!("{}: not loaded", String::from_utf8_lossy(name)))
    }
}

/// Signal delivery, disposition updates, and pending-signal mask access.
pub trait SignalOps {
    /// Sends `sig` to a process or process group.
    fn send_signal(&mut self, target: KillTarget, sig: Signal) -> Result<(), SysError>;
    /// Sets the disposition for `sig` (`1..=63`).
    fn set_signal_disposition(&mut self, sig: Signal, disp: SigDisp) -> Result<(), SysError>;
    /// Atomically drains and returns all caught pending signals.
    fn take_pending_signals(&mut self) -> SignalSet;
    /// Drains only caught pending signals in `mask`, leaving all others intact.
    fn take_pending_signals_masked(&mut self, mask: SignalSet) -> SignalSet;
    /// Returns a borrowed reference to the pending-signal bitmask for JIT volatile loads.
    fn pending_signals_atomic(&self) -> &AtomicU64;
    /// Returns a stable pointer to the `u64` pending-signal bitmask for Forge JIT
    /// volatile safepoint loads (`MemFlags::VOLATILE`).
    fn pending_signals_ptr(&self) -> *const u64 {
        self.pending_signals_atomic().as_ptr().cast_const()
    }
    /// Returns `true` if `sig` is currently set to `SIG_IGN`.
    fn is_signal_ignored(&self, _sig: Signal) -> bool {
        false
    }
    /// Arms or disarms a one-shot wall-clock `SIGALRM` timer (`0` disarms).
    fn set_alarm_ms(&mut self, _ms: u64) {}
}

/// Filesystem navigation, metadata lookup, directory listing, and umask control.
pub trait FsOps {
    /// Returns the current working directory.
    fn getcwd(&self) -> Result<NulFreeBytes, SysError>;
    /// Changes the current working directory to `path`.
    fn chdir(&mut self, path: &NulFreeBytes) -> Result<(), SysError>;
    /// Atomically renames `from` to `to` within the same filesystem.
    fn rename_path(&mut self, from: &NulFreeBytes, to: &NulFreeBytes) -> Result<(), SysError> {
        let _ = (from, to);
        Err(SysError::new(libc::ENOSYS, "rename"))
    }
    /// Removes a directory entry `path` without following symlinks.
    fn unlink_path(&mut self, path: &NulFreeBytes) -> Result<(), SysError> {
        let _ = path;
        Err(SysError::new(libc::ENOSYS, "unlink"))
    }
    /// Retrieves metadata for `path`, following symbolic links.
    fn stat(&self, path: &NulFreeBytes) -> Result<FileMeta, SysError>;
    /// Retrieves metadata for `path` without following the final symbolic link.
    fn lstat(&self, path: &NulFreeBytes) -> Result<FileMeta, SysError>;
    /// Lists entries in directory `path`, omitting `.` and `..`.
    fn read_dir(&self, path: &NulFreeBytes) -> Result<Vec<DirEntry>, SysError>;
    /// Queries or updates the process file-mode creation mask.
    ///
    /// When `mask` is `Some(m)`, installs `m` and returns the previous mask.
    /// When `mask` is `None`, returns the current mask without modifying it.
    fn umask(&mut self, mask: Option<u32>) -> u32;
    /// Reads extended attribute `name` on `path`.
    fn get_xattr(
        &self,
        _path: &NulFreeBytes,
        _name: &NulFreeBytes,
        _follow_symlinks: bool,
    ) -> Result<Vec<u8>, SysError> {
        Err(SysError::new(libc::ENOSYS, "getxattr"))
    }
    /// Sets extended attribute `name` on `path` to `value`.
    fn set_xattr(
        &mut self,
        _path: &NulFreeBytes,
        _name: &NulFreeBytes,
        _value: &[u8],
        _follow_symlinks: bool,
    ) -> Result<(), SysError> {
        Err(SysError::new(libc::ENOSYS, "setxattr"))
    }
    /// Removes extended attribute `name` on `path`.
    fn remove_xattr(
        &mut self,
        _path: &NulFreeBytes,
        _name: &NulFreeBytes,
        _follow_symlinks: bool,
    ) -> Result<(), SysError> {
        Err(SysError::new(libc::ENOSYS, "removexattr"))
    }
    /// Lists all extended attribute names on `path`.
    fn list_xattr(
        &self,
        _path: &NulFreeBytes,
        _follow_symlinks: bool,
    ) -> Result<Vec<SmallBytes>, SysError> {
        Err(SysError::new(libc::ENOSYS, "listxattr"))
    }
}

/// Terminal, process-group, polling, and pseudo-terminal operations.
pub trait TtyOps {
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
    /// Sets the process group ID of `pid` to `pgid` (`setpgid`).
    fn setpgid(&mut self, _pid: Pid, _pgid: Pgid) -> Result<(), SysError> {
        Err(SysError::new(libc::ENOSYS, "setpgid"))
    }
    /// Returns the foreground process group ID associated with terminal `fd` (`tcgetpgrp`).
    fn tcgetpgrp(&self, _fd: Fd) -> Result<Pgid, SysError> {
        Err(SysError::new(libc::ENOTTY, "tcgetpgrp"))
    }
    /// Sets the foreground process group ID associated with terminal `fd` (`tcsetpgrp`).
    fn tcsetpgrp(&mut self, _fd: Fd, _pgid: Pgid) -> Result<(), SysError> {
        Err(SysError::new(libc::ENOTTY, "tcsetpgrp"))
    }
    /// Returns the terminal window dimensions `(cols, rows)` for `fd` via `TIOCGWINSZ`.
    fn term_size(&self, _fd: Fd) -> Option<(u16, u16)> {
        None
    }
    /// Switches terminal `fd` into raw input mode and returns its prior attributes.
    fn raw_mode_enter(&mut self, _fd: Fd) -> Result<SavedTermios, SysError> {
        Err(SysError::new(libc::ENOTTY, "tcgetattr"))
    }
    /// Disables echo on terminal `fd` while keeping canonical line editing and returns its prior attributes.
    fn tty_echo_disable(&mut self, _fd: Fd) -> Result<SavedTermios, SysError> {
        Err(SysError::new(libc::ENOTTY, "tcgetattr"))
    }
    /// Restores terminal `fd` to the attributes previously captured by [`Self::raw_mode_enter`].
    fn raw_mode_restore(&mut self, _fd: Fd, _saved: &SavedTermios) -> Result<(), SysError> {
        Err(SysError::new(libc::ENOTTY, "tcsetattr"))
    }
    /// Polls `fds` for readability/hangup/error up to `timeout_ms` ms (`-1` forever, `0` immediate).
    fn poll_readable(&mut self, fds: &[Fd], _timeout_ms: i32) -> Result<Vec<PollReady>, SysError> {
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
    /// Allocates a Unix pseudo-terminal pair `(master_fd, slave_fd)` with `FD_CLOEXEC`.
    fn open_pty(&mut self, _echo: bool, _nonblocking: bool) -> Result<(Fd, Fd), SysError> {
        Err(SysError::new(libc::ENOSYS, "openpty"))
    }
    /// Starts a new session in a forked child and attaches `slave_fd` as controlling TTY and stdio.
    fn setup_pty_child(&mut self, _slave_fd: Fd) -> Result<(), SysError> {
        Err(SysError::new(libc::ENOSYS, "setsid"))
    }
    /// Opens `tty_path`, forks a child process, and attaches the child as session leader on it.
    fn clone_to_tty(&mut self, _tty_path: &NulFreeBytes) -> Result<ForkOutcome, SysError> {
        Err(SysError::new(libc::ENOSYS, "clone"))
    }
}

/// Process identity, host metadata, clock, CPU accounting, and file-descriptor limits.
pub trait HostInfo {
    /// Returns the current process ID.
    fn pid(&self) -> Pid;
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
    /// Returns the groups of the process, the real group first (`getgroups`).
    fn groups(&self) -> Vec<u32> {
        vec![self.gid()]
    }
    /// Resolves a numeric group ID to its name (`getgrgid_r`).
    fn group_name(&self, _gid: u32) -> Option<SmallBytes> {
        None
    }
    /// The processor time that this process and the children it waited for have used.
    fn cpu_times(&self) -> CpuTimes {
        let (own, children) = self.cpu_times_split();
        own + children
    }
    /// Like [`Self::cpu_times`], with the children apart.
    fn cpu_times_split(&self) -> (CpuTimes, CpuTimes) {
        (CpuTimes::default(), CpuTimes::default())
    }
    /// Returns the host name (`gethostname`).
    fn hostname(&self) -> SmallBytes {
        SmallBytes::from_slice(b"localhost")
    }
    /// Returns the current wall-clock time as `(seconds, nanoseconds)` since the Unix epoch.
    fn realtime_now(&self) -> (i64, u32) {
        (0, 0)
    }
    /// Returns the current monotonic clock time as `(seconds, nanoseconds)`.
    fn monotonic_now(&self) -> (i64, u32) {
        (0, 0)
    }
    /// Returns the current soft `RLIMIT_NOFILE` descriptor limit.
    fn get_nofile_limit(&self) -> Result<u64, SysError> {
        Ok(1024)
    }
    /// Updates the soft (and optionally hard) `RLIMIT_NOFILE` descriptor limit.
    fn set_nofile_limit(&mut self, _soft: u64, _set_hard: bool) -> Result<(), SysError> {
        Ok(())
    }
}

/// Sole OS syscall, FD, process, filesystem, signal, terminal, and host-info seam for `osh`.
///
/// Production code uses [`crate::UnixWorld`]; deterministic parallel tests use
/// [`crate::MockWorld`]. Narrow callers and unit tests may bound on individual capability
/// traits ([`FdIo`], [`ProcessOps`], [`SignalOps`], [`FsOps`], [`TtyOps`], [`HostInfo`]).
pub trait OsWorld:
    FdIo + ProcessOps + SignalOps + FsOps + TtyOps + HostInfo + super::NetOps
{
}

impl<T: FdIo + ProcessOps + SignalOps + FsOps + TtyOps + HostInfo + super::NetOps> OsWorld for T {}
