//! Unix/POSIX [`crate::OsWorld`] implementation backed by direct `libc` syscalls.

mod capture_buf;
#[cfg(target_os = "linux")]
mod clone_spawn;
mod dirfd;
pub mod dl;
mod environ;
mod fork_exec;
mod net;
mod passwd;
mod spawn;
mod stack;
mod tty;
mod world_traits;
mod xattr;

use std::mem::MaybeUninit;

use osh_core::{ExitStatus, Fd, NulFreeBytes, Pid, Signal};

pub use capture_buf::{AgentCaptureOutcome, MAX_INLINE_CAPTURE};
pub use environ::{os_environ_count, visit_os_environ};
pub use passwd::{user_home_for_name, username_for_uid};
pub use stack::stack_bounds;

use crate::signal::{SignalBridge, errno_ptr};
use crate::types::{
    FdIo, FileMeta, ForkOutcome, KillTarget, OpenFlags, ProcessOps, SigDisp, SignalOps, SignalSet,
    SpawnSpec, SysError, WaitOpts, WaitStatus,
};

const GETCWD_INIT_CAP: usize = 256;
const GETCWD_MAX_CAP: usize = 1 << 20;

/// Single-threaded Unix [`crate::OsWorld`] implementation.
#[derive(Debug, Default)]
pub struct UnixWorld {
    signals: SignalBridge,
    spawn_scratch: spawn::SpawnScratch,
    read_bufs: crate::read_buf::SeekableReadBufCache,
    loaded_builtins: dl::LoadedBuiltins,
    agent_capture: capture_buf::AgentCaptureState,
    cwd_epoch: u64,
}

impl UnixWorld {
    /// Creates a new `UnixWorld` with zero startup syscalls.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self {
            signals: SignalBridge::new(),
            spawn_scratch: spawn::SpawnScratch::new(),
            read_bufs: crate::read_buf::SeekableReadBufCache::new(),
            loaded_builtins: dl::LoadedBuiltins::new(),
            agent_capture: capture_buf::AgentCaptureState::new(),
            cwd_epoch: 0,
        }
    }

    /// Borrows the underlying [`SignalBridge`].
    #[inline]
    #[must_use]
    pub const fn signal_bridge(&self) -> &SignalBridge {
        &self.signals
    }

    /// Mutably borrows the underlying [`SignalBridge`] (for example, to install the self-pipe).
    #[inline]
    pub fn signal_bridge_mut(&mut self) -> &mut SignalBridge {
        &mut self.signals
    }

    /// Allocates an anonymous read/write capture descriptor guaranteed `>= 10` with `FD_CLOEXEC`.
    ///
    /// Uses `memfd_create` on Linux and falls back to an unlinked temp file in `$TMPDIR` or `/tmp`.
    pub fn create_anon_capture_fd(&mut self) -> Result<Fd, SysError> {
        #[cfg(target_os = "linux")]
        let fd = {
            // SAFETY: `c"osh_cap"` is a valid NUL-terminated static C string and `MFD_CLOEXEC`
            // is a valid `memfd_create` flag.
            let raw = unsafe { libc::memfd_create(c"osh_cap".as_ptr(), libc::MFD_CLOEXEC) };
            if raw >= 0 {
                Fd::new(raw).map_err(|_| SysError::new(libc::EBADF, "memfd_create"))?
            } else {
                let err = SysError::last_os_error("memfd_create");
                if !matches!(err.errno(), libc::ENOSYS | libc::EINVAL) {
                    return Err(err);
                }
                self.open_unlinked_capture_temp()?
            }
        };
        #[cfg(not(target_os = "linux"))]
        let fd = self.open_unlinked_capture_temp()?;
        if fd.as_raw() >= 10 {
            let _ = self.set_cloexec(fd, true);
            return Ok(fd);
        }
        let min_fd = Fd::new(10).map_err(|_| SysError::invalid("create_anon_capture_fd"))?;
        let lifted = self.dup_high_cloexec(fd, min_fd)?;
        let _ = self.close_fd(fd);
        Ok(lifted)
    }

    fn open_unlinked_capture_temp(&mut self) -> Result<Fd, SysError> {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let base = std::env::var_os("TMPDIR")
            .filter(|s| !s.is_empty())
            .map_or_else(
                || std::path::PathBuf::from("/tmp"),
                std::path::PathBuf::from,
            );
        let pid = std::process::id();
        let flags = OpenFlags {
            read: true,
            write: true,
            create: true,
            trunc: false,
            append: false,
            excl: true,
            cloexec: true,
            nonblock: false,
        };
        for _ in 0..64 {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let path = base.join(format!("osh-cap-{pid}-{nanos}-{seq}"));
            let path_s = path.to_string_lossy();
            let nfb = NulFreeBytes::new(path_s.as_bytes())
                .map_err(|_| SysError::invalid("create_anon_capture_fd"))?;
            match self.open_fd(&nfb, flags, 0o600) {
                Ok(fd) => {
                    let _ = <Self as crate::FsOps>::unlink_path(self, &nfb);
                    return Ok(fd);
                }
                Err(e) if e.errno() == libc::EEXIST => continue,
                Err(e) => return Err(e),
            }
        }
        Err(SysError::new(libc::EEXIST, "open_unlinked_capture_temp"))
    }
}

impl FdIo for UnixWorld {
    fn pipe_cloexec(&mut self) -> Result<(Fd, Fd), SysError> {
        let mut fds = [0 as libc::c_int; 2];
        #[cfg(target_os = "linux")]
        {
            // SAFETY: `fds` is a valid writable 2-element `c_int` array.
            let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
            if rc != 0 {
                return Err(SysError::last_os_error("pipe2"));
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            // SAFETY: `fds` is a valid writable 2-element `c_int` array.
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return Err(SysError::last_os_error("pipe"));
            }
            for &raw_fd in &fds {
                // SAFETY: `raw_fd` was just returned by `pipe` and is open.
                if unsafe { libc::fcntl(raw_fd, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
                    let err = SysError::last_os_error("fcntl(FD_CLOEXEC)");
                    // SAFETY: Both descriptors were opened by `pipe` above and are being closed.
                    unsafe {
                        let _ = libc::close(fds[0]);
                        let _ = libc::close(fds[1]);
                    }
                    return Err(err);
                }
            }
        }
        let r = Fd::new(fds[0]).map_err(|_| SysError::new(libc::EBADF, "pipe"))?;
        let w = Fd::new(fds[1]).map_err(|_| SysError::new(libc::EBADF, "pipe"))?;
        Ok((r, w))
    }

    fn dup_high_cloexec(&mut self, fd: Fd, min_fd: Fd) -> Result<Fd, SysError> {
        self.spill_if_inline_fd(fd);
        self.read_bufs.unix_flush_fd(fd);
        // SAFETY: `fcntl(F_DUPFD_CLOEXEC)` takes a raw FD and a minimum target FD integer.
        let new_raw = unsafe { libc::fcntl(fd.as_raw(), libc::F_DUPFD_CLOEXEC, min_fd.as_raw()) };
        if new_raw < 0 {
            return Err(SysError::last_os_error("fcntl(F_DUPFD_CLOEXEC)"));
        }
        Fd::new(new_raw).map_err(|_| SysError::new(libc::EBADF, "fcntl(F_DUPFD_CLOEXEC)"))
    }

    fn open_fd(
        &mut self,
        path: &NulFreeBytes,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Fd, SysError> {
        let raw = loop {
            // SAFETY: `path.as_c_str()` is a valid NUL-terminated C string; variadic `mode`
            // is passed as `libc::c_uint` per C default argument promotions.
            let fd = unsafe {
                libc::open(
                    path.as_c_str().as_ptr(),
                    flags.to_libc_flags(),
                    mode as libc::c_uint,
                )
            };
            if fd >= 0 {
                break fd;
            }
            let err = SysError::last_os_error("open");
            if !err.is_interrupted() {
                return Err(err);
            }
        };
        Fd::new(raw).map_err(|_| SysError::new(libc::EBADF, "open"))
    }

    fn open_dir_fd(&mut self, path: &NulFreeBytes) -> Result<Fd, SysError> {
        dirfd::open_dir_fd(path)
    }

    fn open_fd_at(
        &mut self,
        dirfd_fd: Fd,
        name: &NulFreeBytes,
        flags: OpenFlags,
        mode: u32,
    ) -> Result<Fd, SysError> {
        dirfd::open_fd_at(dirfd_fd, name, flags, mode)
    }

    fn unlink_at(&mut self, dirfd_fd: Fd, name: &NulFreeBytes) -> Result<(), SysError> {
        dirfd::unlink_at(dirfd_fd, name)
    }

    fn dup2(&mut self, from: Fd, to: Fd) -> Result<(), SysError> {
        if self.agent_capture.is_active() && (from.as_raw() <= 2 || to.as_raw() <= 2) {
            self.spill_agent_capture();
            if to.as_raw() <= 2 {
                self.agent_capture.stdio_dirty = true;
            }
        }
        self.read_bufs.unix_flush_fd(from);
        self.read_bufs.unix_flush_fd(to);
        loop {
            // SAFETY: `dup2` operates only on integer file descriptor numbers.
            let rc = unsafe { libc::dup2(from.as_raw(), to.as_raw()) };
            if rc >= 0 {
                return Ok(());
            }
            let err = SysError::last_os_error("dup2");
            if !err.is_interrupted() {
                return Err(err);
            }
        }
    }

    fn close_fd(&mut self, fd: Fd) -> Result<(), SysError> {
        if self.agent_capture.is_active() && fd.as_raw() <= 2 {
            self.spill_agent_capture();
            self.agent_capture.stdio_dirty = true;
        }
        self.read_bufs.unix_flush_fd(fd);
        // SAFETY: `close` operates only on an integer file descriptor number.
        let rc = unsafe { libc::close(fd.as_raw()) };
        if rc != 0 {
            return Err(SysError::last_os_error("close"));
        }
        Ok(())
    }

    fn set_cloexec(&mut self, fd: Fd, cloexec: bool) -> Result<(), SysError> {
        let cur = loop {
            // SAFETY: `fcntl(F_GETFD)` operates only on an integer FD number.
            let rc = unsafe { libc::fcntl(fd.as_raw(), libc::F_GETFD) };
            if rc >= 0 {
                break rc;
            }
            let err = SysError::last_os_error("fcntl(F_GETFD)");
            if !err.is_interrupted() {
                return Err(err);
            }
        };
        let next = if cloexec {
            cur | libc::FD_CLOEXEC
        } else {
            cur & !libc::FD_CLOEXEC
        };
        if next != cur {
            loop {
                // SAFETY: `fd` is a valid open descriptor and `next` is a valid FD flag bitmask.
                let rc = unsafe { libc::fcntl(fd.as_raw(), libc::F_SETFD, next) };
                if rc >= 0 {
                    break;
                }
                let err = SysError::last_os_error("fcntl(F_SETFD)");
                if !err.is_interrupted() {
                    return Err(err);
                }
            }
        }
        Ok(())
    }

    fn set_nonblock(&mut self, fd: Fd, nonblock: bool) -> Result<bool, SysError> {
        world_traits::set_nonblock_fd(fd, nonblock)
    }

    fn get_cloexec(&self, fd: Fd) -> Result<bool, SysError> {
        loop {
            // SAFETY: `fcntl(F_GETFD)` operates only on an integer FD number.
            let cur = unsafe { libc::fcntl(fd.as_raw(), libc::F_GETFD) };
            if cur >= 0 {
                return Ok((cur & libc::FD_CLOEXEC) != 0);
            }
            let err = SysError::last_os_error("fcntl(F_GETFD)");
            if !err.is_interrupted() {
                return Err(err);
            }
        }
    }

    fn mmap_fd_readonly(&self, fd: Fd, len: usize) -> Option<crate::ReadOnlyMmap> {
        crate::ReadOnlyMmap::map_raw_fd(fd.as_raw(), len).ok()
    }

    fn read_fd(&mut self, fd: Fd, buf: &mut [u8]) -> Result<usize, SysError> {
        self.spill_if_inline_fd(fd);
        self.read_bufs.unix_flush_fd(fd);
        // SAFETY: `buf` is a valid writable byte slice of length `buf.len()`.
        let n = unsafe {
            libc::read(
                fd.as_raw(),
                buf.as_mut_ptr().cast::<libc::c_void>(),
                buf.len(),
            )
        };
        if n < 0 {
            return Err(SysError::last_os_error("read"));
        }
        Ok(n as usize)
    }

    fn read_until_byte_buffered(
        &mut self,
        fd: Fd,
        delim: u8,
        raw: bool,
        out: &mut Vec<u8>,
    ) -> Result<Option<bool>, SysError> {
        self.spill_if_inline_fd(fd);
        self.read_bufs.unix_read_until_byte(fd, delim, raw, out)
    }

    fn seek_fd_rel(&mut self, fd: Fd, offset: i64) -> Result<u64, SysError> {
        self.seek_fd(fd, offset, crate::SeekWhence::Current)
    }

    fn seek_fd(&mut self, fd: Fd, offset: i64, whence: crate::SeekWhence) -> Result<u64, SysError> {
        self.spill_if_inline_fd(fd);
        self.read_bufs.unix_flush_fd(fd);
        let raw_whence = match whence {
            crate::SeekWhence::Start => libc::SEEK_SET,
            crate::SeekWhence::Current => libc::SEEK_CUR,
            crate::SeekWhence::End => libc::SEEK_END,
        };
        let raw_off = libc::off_t::try_from(offset).map_err(|_| SysError::invalid("lseek"))?;
        // SAFETY: `lseek` operates solely on the OS fd table entry without touching Rust memory.
        let pos = unsafe { libc::lseek(fd.as_raw(), raw_off, raw_whence) };
        if pos < 0 {
            return Err(SysError::last_os_error("lseek"));
        }
        Ok(pos as u64)
    }

    fn write_fd(&mut self, fd: Fd, buf: &[u8]) -> Result<usize, SysError> {
        if let Some(n) = self.agent_capture.try_write_inproc_stdout(fd, buf) {
            return Ok(n);
        }
        if let Some(n) = self.agent_capture.try_write_inline(fd, buf) {
            return Ok(n);
        }
        self.spill_if_inline_fd(fd);
        self.read_bufs.unix_flush_fd(fd);
        // SAFETY: `buf` is a valid readable byte slice of length `buf.len()`.
        let n = unsafe { libc::write(fd.as_raw(), buf.as_ptr().cast::<libc::c_void>(), buf.len()) };
        if n < 0 {
            return Err(SysError::last_os_error("write"));
        }
        Ok(n as usize)
    }

    #[inline]
    fn begin_inproc_stdout_capture(&mut self) -> bool {
        self.agent_capture.begin_inproc_stdout();
        true
    }

    #[inline]
    fn finish_inproc_stdout_capture(&mut self) -> Vec<u8> {
        self.agent_capture.finish_inproc_stdout()
    }

    fn fstat_fd(&self, fd: Fd) -> Result<FileMeta, SysError> {
        let mut st = MaybeUninit::<libc::stat>::uninit();
        loop {
            // SAFETY: `st` points to valid writable storage for `fstat`.
            if unsafe { libc::fstat(fd.as_raw(), st.as_mut_ptr()) } == 0 {
                // SAFETY: `fstat` returned 0, initializing `st`.
                return Ok(dirfd::stat_to_meta(&unsafe { st.assume_init() }));
            }
            let err = SysError::last_os_error("fstat");
            if !err.is_interrupted() {
                return Err(err);
            }
        }
    }

    fn ftruncate_fd(&mut self, fd: Fd, len: u64) -> Result<(), SysError> {
        self.spill_if_inline_fd(fd);
        self.read_bufs.unix_flush_fd(fd);
        let raw_len = libc::off_t::try_from(len).map_err(|_| SysError::invalid("ftruncate"))?;
        loop {
            // SAFETY: `ftruncate` operates only on an OS file descriptor and byte length.
            let rc = unsafe { libc::ftruncate(fd.as_raw(), raw_len) };
            if rc == 0 {
                return Ok(());
            }
            let err = SysError::last_os_error("ftruncate");
            if !err.is_interrupted() {
                return Err(err);
            }
        }
    }

    fn flock_fd(&mut self, fd: Fd, exclusive: bool) -> Result<(), SysError> {
        let op = if exclusive {
            libc::LOCK_EX
        } else {
            libc::LOCK_SH
        };
        loop {
            // SAFETY: `flock` operates only on an integer file descriptor and lock flag.
            if unsafe { libc::flock(fd.as_raw(), op) } == 0 {
                return Ok(());
            }
            let err = SysError::last_os_error("flock");
            if !err.is_interrupted() {
                return Err(err);
            }
        }
    }

    fn fcntl_lock_fd(&mut self, fd: Fd, exclusive: bool, blocking: bool) -> Result<bool, SysError> {
        let lck = libc::flock {
            l_type: if exclusive {
                libc::F_WRLCK as libc::c_short
            } else {
                libc::F_RDLCK as libc::c_short
            },
            l_whence: libc::SEEK_SET as libc::c_short,
            l_start: 0,
            l_len: 0,
            l_pid: 0,
        };
        let cmd = if blocking {
            libc::F_SETLKW
        } else {
            libc::F_SETLK
        };
        loop {
            // SAFETY: `lck` is a valid initialized `libc::flock` pointer for `fcntl`.
            if unsafe { libc::fcntl(fd.as_raw(), cmd, &lck) } == 0 {
                return Ok(true);
            }
            let err = SysError::last_os_error("fcntl(F_SETLK)");
            if err.is_interrupted() {
                continue;
            }
            if !blocking && (err.is_would_block() || err.is_permission_denied()) {
                return Ok(false);
            }
            return Err(err);
        }
    }
}

impl ProcessOps for UnixWorld {
    #[inline]
    fn spawn_validates_program(&self) -> bool {
        true
    }

    fn spawn_external(&mut self, spec: &SpawnSpec) -> Result<Pid, SysError> {
        self.spill_if_inline();
        self.read_bufs.unix_flush_all();
        spawn::spawn_external_with_envp(spec, &spec.envp, &mut self.spawn_scratch, &self.signals)
    }

    fn spawn_external_with_envp(
        &mut self,
        spec: &SpawnSpec,
        envp: &[NulFreeBytes],
    ) -> Result<Pid, SysError> {
        self.spill_if_inline();
        self.read_bufs.unix_flush_all();
        spawn::spawn_external_with_envp(spec, envp, &mut self.spawn_scratch, &self.signals)
    }

    fn exec_replace_with_envp(
        &mut self,
        spec: &SpawnSpec,
        envp: &[NulFreeBytes],
    ) -> Result<(), SysError> {
        self.spill_if_inline();
        self.read_bufs.unix_flush_all();
        fork_exec::exec_replace_with_envp(spec, envp, &mut self.spawn_scratch)
    }

    fn fork_subshell(&mut self) -> Result<ForkOutcome, SysError> {
        self.spill_if_inline();
        self.read_bufs.unix_flush_all();
        // SAFETY: `osh` maintains a strictly single-threaded process; `fork` is safe to invoke.
        let rc = unsafe { libc::fork() };
        if rc < 0 {
            Err(SysError::last_os_error("fork"))
        } else if rc == 0 {
            self.signals.uninstall_self_pipe();
            self.agent_capture.reset_in_child();
            Ok(ForkOutcome::Child)
        } else {
            Ok(ForkOutcome::Parent { child: Pid(rc) })
        }
    }

    fn exit_subshell(&mut self, status: ExitStatus) -> ! {
        self.read_bufs.unix_flush_all();
        // SAFETY: `_exit` terminates the current process immediately without running
        // parent `atexit` handlers or flushing stdio buffers.
        unsafe { libc::_exit(status.code()) }
    }

    fn wait_pid(&mut self, pid: Pid, opts: WaitOpts) -> Result<WaitStatus, SysError> {
        Ok(waitpid_raw(pid.0, opts)?.map_or(WaitStatus::Running, |(_, st)| st))
    }

    fn wait_any(&mut self, opts: WaitOpts) -> Result<Option<(Pid, WaitStatus)>, SysError> {
        waitpid_raw(-1, opts)
    }

    fn spawn_multio_tee(&mut self, input: Fd, outputs: &[Fd]) -> Result<Pid, SysError> {
        self.spill_if_inline();
        self.read_bufs.unix_flush_all();
        spawn::spawn_multio_tee(input, outputs)
    }

    fn spawn_multio_cat(&mut self, inputs: &[Fd], output: Fd) -> Result<Pid, SysError> {
        self.spill_if_inline();
        self.read_bufs.unix_flush_all();
        spawn::spawn_multio_cat(inputs, output)
    }

    fn load_dynamic_builtin(&mut self, path: &[u8], name: &[u8]) -> Result<(), String> {
        self.loaded_builtins.load(path, name)
    }

    fn unload_dynamic_builtin(&mut self, name: &[u8]) -> bool {
        self.loaded_builtins.unload(name)
    }

    fn has_loaded_builtin(&self, name: &[u8]) -> bool {
        self.loaded_builtins.contains(name)
    }

    fn loaded_builtin_names(&self) -> Vec<Vec<u8>> {
        self.loaded_builtins.names()
    }

    fn flush_inline_output(&mut self) {
        self.spill_if_inline();
    }

    fn call_loaded_builtin(&self, name: &[u8], args: &[&[u8]]) -> Result<i32, String> {
        self.loaded_builtins.call(name, args)
    }
}

impl SignalOps for UnixWorld {
    fn send_signal(&mut self, target: KillTarget, sig: Signal) -> Result<(), SysError> {
        let raw_pid = match target {
            KillTarget::Pid(p) => {
                if p.0 <= 0 {
                    return Err(SysError::invalid("kill"));
                }
                p.0
            }
            KillTarget::Pgid(pg) => {
                if pg.0 <= 0 {
                    return Err(SysError::invalid("kill"));
                }
                -pg.0
            }
            KillTarget::OwnGroup => 0,
        };
        // SAFETY: `kill` operates only on integer PID/PGID and signal numbers.
        let rc = unsafe { libc::kill(raw_pid, sig.0) };
        if rc != 0 {
            return Err(SysError::last_os_error("kill"));
        }
        Ok(())
    }

    fn set_signal_disposition(&mut self, sig: Signal, disp: SigDisp) -> Result<(), SysError> {
        self.signals.set_disposition(sig, disp)
    }

    fn take_pending_signals(&mut self) -> SignalSet {
        self.signals.take_pending()
    }

    fn take_pending_signals_masked(&mut self, mask: SignalSet) -> SignalSet {
        self.signals.take_pending_masked(mask)
    }

    fn pending_signals_atomic(&self) -> &std::sync::atomic::AtomicU64 {
        self.signals.pending_mask_atomic()
    }

    fn is_signal_ignored(&self, sig: Signal) -> bool {
        environ::is_signal_ignored(sig)
    }

    fn set_alarm_ms(&mut self, ms: u64) {
        let value = if ms == 0 {
            libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            }
        } else {
            let secs = libc::time_t::try_from(ms / 1000).unwrap_or(libc::time_t::MAX);
            let usecs = ((ms % 1000) * 1000) as libc::suseconds_t;
            libc::timeval {
                tv_sec: secs,
                tv_usec: usecs,
            }
        };
        let it = libc::itimerval {
            it_interval: libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
            it_value: value,
        };
        // SAFETY: `it` is a fully initialized `libc::itimerval` passed by const pointer;
        // `old_value` is null.
        unsafe {
            let _ = libc::setitimer(libc::ITIMER_REAL, &raw const it, std::ptr::null_mut());
        }
    }
}

#[inline]
pub(super) fn raw_errno() -> libc::c_int {
    // SAFETY: `errno_ptr` returns the current thread's valid `errno` pointer.
    unsafe { *errno_ptr() }
}

#[inline]
fn set_raw_errno(val: libc::c_int) {
    // SAFETY: `errno_ptr` returns the current thread's valid writable `errno` pointer.
    unsafe {
        *errno_ptr() = val;
    }
}

fn waitpid_raw(pid: libc::c_int, opts: WaitOpts) -> Result<Option<(Pid, WaitStatus)>, SysError> {
    let mut raw_status: libc::c_int = 0;
    let flags = (if opts.nohang { libc::WNOHANG } else { 0 })
        | (if opts.untraced { libc::WUNTRACED } else { 0 });
    // SAFETY: `raw_status` is a valid writable `c_int`.
    let rc = unsafe { libc::waitpid(pid, &raw mut raw_status, flags) };
    if rc < 0 {
        return Err(SysError::last_os_error("waitpid"));
    }
    if rc == 0 {
        return Ok(None);
    }
    let st = if libc::WIFEXITED(raw_status) {
        WaitStatus::Exited(ExitStatus(libc::WEXITSTATUS(raw_status)))
    } else if libc::WIFSIGNALED(raw_status) {
        WaitStatus::Signaled(Signal(libc::WTERMSIG(raw_status)))
    } else if libc::WIFSTOPPED(raw_status) {
        WaitStatus::Stopped(Signal(libc::WSTOPSIG(raw_status)))
    } else {
        WaitStatus::Running
    };
    Ok(Some((Pid(rc), st)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anon_capture_fd_is_high_cloexec_seekable_and_truncatable() {
        let mut world = UnixWorld::new();
        let fd = world.create_anon_capture_fd().expect("anon capture fd");
        assert!(fd.as_raw() >= 10);
        assert!(world.get_cloexec(fd).expect("cloexec"));
        assert_eq!(world.write_fd(fd, b"hello world").expect("write"), 11);
        assert_eq!(
            world.seek_fd(fd, 0, crate::SeekWhence::End).expect("end"),
            11
        );
        world.ftruncate_fd(fd, 0).expect("truncate");
        assert_eq!(
            world.seek_fd(fd, 0, crate::SeekWhence::End).expect("end"),
            0
        );
        world.close_fd(fd).expect("close");
    }

    #[test]
    fn set_alarm_ms_fires_sigalrm_and_disarms() {
        let mut world = UnixWorld::new();
        let sig = Signal(libc::SIGALRM);
        let mask = SignalSet::from_raw(1u64 << (libc::SIGALRM as u32));
        world
            .set_signal_disposition(sig, SigDisp::Catch)
            .expect("catch SIGALRM");
        let _ = world.take_pending_signals_masked(mask);
        world.set_alarm_ms(30);
        std::thread::sleep(std::time::Duration::from_millis(80));
        let fired = world.take_pending_signals_masked(mask);
        assert!((fired.as_raw() & mask.as_raw()) != 0, "expected SIGALRM");
        world.set_alarm_ms(0);
        let _ = world.take_pending_signals_masked(mask);
        world
            .set_signal_disposition(sig, SigDisp::Default)
            .expect("restore SIGALRM");
    }
}
