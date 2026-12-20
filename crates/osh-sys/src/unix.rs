//! Unix/POSIX [`OsWorld`] implementation backed by direct `libc` syscalls.

#[cfg(target_os = "linux")]
mod clone_spawn;
mod dirfd;
pub mod dl;
mod environ;
mod fork_exec;
mod spawn;
mod stack;
mod tty;

use std::ffi::CStr;
use std::mem::MaybeUninit;
use std::ptr::NonNull;

use osh_core::{ExitStatus, Fd, NulFreeBytes, Pgid, Pid, Signal, SmallBytes};

pub use environ::{os_environ_count, visit_os_environ};
pub use stack::stack_bounds;

use crate::signal::{SignalBridge, errno_ptr};
use crate::types::{
    CpuTimes, DirEntry, FileMeta, ForkOutcome, KillTarget, OpenFlags, OsWorld, PollReady,
    SavedTermios, SigDisp, SignalSet, SpawnSpec, SysError, WaitOpts, WaitStatus,
};

const GETCWD_INIT_CAP: usize = 256;
const GETCWD_MAX_CAP: usize = 1 << 20;

/// Single-threaded Unix [`OsWorld`] implementation.
#[derive(Debug, Default)]
pub struct UnixWorld {
    signals: SignalBridge,
    spawn_scratch: spawn::SpawnScratch,
    read_bufs: crate::read_buf::SeekableReadBufCache,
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
}

impl OsWorld for UnixWorld {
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

    fn read_fd(&mut self, fd: Fd, buf: &mut [u8]) -> Result<usize, SysError> {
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
        self.read_bufs.unix_read_until_byte(fd, delim, raw, out)
    }

    fn seek_fd_rel(&mut self, fd: Fd, offset: i64) -> Result<u64, SysError> {
        self.read_bufs.unix_flush_fd(fd);
        // SAFETY: `lseek` operates solely on the OS fd table entry without touching Rust memory.
        let pos = unsafe { libc::lseek(fd.as_raw(), offset, libc::SEEK_CUR) };
        if pos < 0 {
            return Err(SysError::last_os_error("lseek"));
        }
        Ok(pos as u64)
    }

    fn write_fd(&mut self, fd: Fd, buf: &[u8]) -> Result<usize, SysError> {
        self.read_bufs.unix_flush_fd(fd);
        // SAFETY: `buf` is a valid readable byte slice of length `buf.len()`.
        let n = unsafe { libc::write(fd.as_raw(), buf.as_ptr().cast::<libc::c_void>(), buf.len()) };
        if n < 0 {
            return Err(SysError::last_os_error("write"));
        }
        Ok(n as usize)
    }

    #[inline]
    fn spawn_validates_program(&self) -> bool {
        true
    }

    fn spawn_external(&mut self, spec: &SpawnSpec) -> Result<Pid, SysError> {
        self.read_bufs.unix_flush_all();
        spawn::spawn_external_with_envp(spec, &spec.envp, &mut self.spawn_scratch, &self.signals)
    }

    fn spawn_external_with_envp(
        &mut self,
        spec: &SpawnSpec,
        envp: &[NulFreeBytes],
    ) -> Result<Pid, SysError> {
        self.read_bufs.unix_flush_all();
        spawn::spawn_external_with_envp(spec, envp, &mut self.spawn_scratch, &self.signals)
    }

    fn exec_replace_with_envp(
        &mut self,
        spec: &SpawnSpec,
        envp: &[NulFreeBytes],
    ) -> Result<(), SysError> {
        self.read_bufs.unix_flush_all();
        spawn::exec_replace_with_envp(spec, envp, &mut self.spawn_scratch)
    }

    fn fork_subshell(&mut self) -> Result<ForkOutcome, SysError> {
        self.read_bufs.unix_flush_all();
        // SAFETY: `osh` maintains a strictly single-threaded process; `fork` is safe to invoke.
        let rc = unsafe { libc::fork() };
        if rc < 0 {
            Err(SysError::last_os_error("fork"))
        } else if rc == 0 {
            self.signals.uninstall_self_pipe();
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
        let mut raw_status: libc::c_int = 0;
        let mut flags: libc::c_int = 0;
        if opts.nohang {
            flags |= libc::WNOHANG;
        }
        if opts.untraced {
            flags |= libc::WUNTRACED;
        }
        // SAFETY: `raw_status` is a valid writable `c_int`.
        let rc = unsafe { libc::waitpid(pid.0, &raw mut raw_status, flags) };
        if rc < 0 {
            return Err(SysError::last_os_error("waitpid"));
        }
        if rc == 0 {
            return Ok(WaitStatus::Running);
        }
        if libc::WIFEXITED(raw_status) {
            Ok(WaitStatus::Exited(ExitStatus(libc::WEXITSTATUS(
                raw_status,
            ))))
        } else if libc::WIFSIGNALED(raw_status) {
            Ok(WaitStatus::Signaled(Signal(libc::WTERMSIG(raw_status))))
        } else if libc::WIFSTOPPED(raw_status) {
            Ok(WaitStatus::Stopped(Signal(libc::WSTOPSIG(raw_status))))
        } else {
            Ok(WaitStatus::Running)
        }
    }

    fn send_signal(&mut self, target: KillTarget, sig: Signal) -> Result<(), SysError> {
        let raw_pid = match target {
            KillTarget::Pid(p) => {
                if p.0 <= 0 {
                    return Err(SysError::new(libc::EINVAL, "kill"));
                }
                p.0
            }
            KillTarget::Pgid(pg) => {
                if pg.0 <= 0 {
                    return Err(SysError::new(libc::EINVAL, "kill"));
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

    fn spawn_multio_tee(&mut self, input: Fd, outputs: &[Fd]) -> Result<Pid, SysError> {
        self.read_bufs.unix_flush_all();
        spawn::spawn_multio_tee(input, outputs)
    }

    fn spawn_multio_cat(&mut self, inputs: &[Fd], output: Fd) -> Result<Pid, SysError> {
        self.read_bufs.unix_flush_all();
        spawn::spawn_multio_cat(inputs, output)
    }

    fn getcwd(&self) -> Result<NulFreeBytes, SysError> {
        let mut cap = GETCWD_INIT_CAP;
        loop {
            let mut buf = vec![0u8; cap];
            // SAFETY: `buf` has capacity `cap` writable bytes for `getcwd`.
            let ptr = unsafe { libc::getcwd(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) };
            if !ptr.is_null() {
                // SAFETY: On non-null return, `getcwd` wrote a NUL-terminated C string into `buf`.
                let cstr = unsafe { CStr::from_ptr(ptr) };
                return NulFreeBytes::new(cstr.to_bytes())
                    .map_err(|_| SysError::new(libc::EINVAL, "getcwd"));
            }
            let err = SysError::last_os_error("getcwd");
            if err.errno() == libc::ERANGE && cap < GETCWD_MAX_CAP {
                cap *= 2;
                continue;
            }
            return Err(err);
        }
    }

    fn chdir(&mut self, path: &NulFreeBytes) -> Result<(), SysError> {
        // SAFETY: `path.as_c_str()` is a valid NUL-terminated C string.
        let rc = unsafe { libc::chdir(path.as_c_str().as_ptr()) };
        if rc != 0 {
            return Err(SysError::last_os_error("chdir"));
        }
        Ok(())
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
        self.read_bufs.unix_flush_fd(fd);
        let raw_len =
            libc::off_t::try_from(len).map_err(|_| SysError::new(libc::EINVAL, "ftruncate"))?;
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

    fn stat(&self, path: &NulFreeBytes) -> Result<FileMeta, SysError> {
        dirfd::stat_impl(path, true)
    }

    fn lstat(&self, path: &NulFreeBytes) -> Result<FileMeta, SysError> {
        dirfd::stat_impl(path, false)
    }

    fn read_dir(&self, path: &NulFreeBytes) -> Result<Vec<DirEntry>, SysError> {
        // SAFETY: `path.as_c_str()` is a valid NUL-terminated C string.
        let raw_dir = unsafe { libc::opendir(path.as_c_str().as_ptr()) };
        let Some(dir_ptr) = NonNull::new(raw_dir) else {
            return Err(SysError::last_os_error("opendir"));
        };
        let _guard = dirfd::DirGuard(dir_ptr);

        let mut entries = Vec::new();
        loop {
            set_raw_errno(0);
            // SAFETY: `dir_ptr` is an open `DIR*` guarded by `_guard`.
            let ent = unsafe { libc::readdir(dir_ptr.as_ptr()) };
            if ent.is_null() {
                let err = raw_errno();
                if err != 0 {
                    return Err(SysError::new(err, "readdir"));
                }
                break;
            }
            // SAFETY: `ent` is non-null and points to a valid `libc::dirent` with NUL-terminated `d_name`.
            let (name_bytes, d_type) = unsafe {
                let name = CStr::from_ptr((*ent).d_name.as_ptr()).to_bytes();
                (name, (*ent).d_type)
            };
            if name_bytes == b"." || name_bytes == b".." {
                continue;
            }
            let (kind, is_dir) = match d_type {
                libc::DT_DIR => (crate::DirEntryKind::Dir, true),
                libc::DT_REG => (crate::DirEntryKind::File, false),
                libc::DT_LNK => (crate::DirEntryKind::Symlink, false),
                libc::DT_FIFO | libc::DT_CHR | libc::DT_BLK | libc::DT_SOCK => {
                    (crate::DirEntryKind::Other, false)
                }
                _ => dirfd::stat_unknown_entry(path, name_bytes),
            };
            entries.push(DirEntry {
                name: SmallBytes::from_slice(name_bytes),
                is_dir,
                kind,
            });
        }
        Ok(entries)
    }

    fn pid(&self) -> Pid {
        // SAFETY: `getpid` is always safe and infallible on POSIX.
        Pid(unsafe { libc::getpid() })
    }

    fn umask(&mut self, mask: Option<u32>) -> u32 {
        match mask {
            Some(new_mask) => {
                // SAFETY: `umask` is always safe and returns the previous mask.
                unsafe { libc::umask(new_mask as libc::mode_t) as u32 }
            }
            None => {
                // SAFETY: `osh` is single-threaded, so querying via two `umask` calls is race-free.
                unsafe {
                    let old = libc::umask(0);
                    libc::umask(old);
                    old as u32
                }
            }
        }
    }

    fn isatty(&self, fd: Fd) -> bool {
        tty::isatty(fd)
    }

    fn ttyname(&self, fd: Fd) -> Option<SmallBytes> {
        tty::ttyname(fd)
    }

    fn ppid(&self) -> Pid {
        // SAFETY: `getppid` is always safe and infallible on POSIX.
        Pid(unsafe { libc::getppid() })
    }
    fn uid(&self) -> u32 {
        // SAFETY: `getuid` is always safe and infallible on POSIX.
        unsafe { libc::getuid() }
    }
    fn euid(&self) -> u32 {
        // SAFETY: `geteuid` is always safe and infallible on POSIX.
        unsafe { libc::geteuid() }
    }
    fn gid(&self) -> u32 {
        // SAFETY: `getgid` is always safe and infallible on POSIX.
        unsafe { libc::getgid() }
    }
    fn egid(&self) -> u32 {
        // SAFETY: `getegid` is always safe and infallible on POSIX.
        unsafe { libc::getegid() }
    }

    fn groups(&self) -> Vec<u32> {
        let own = self.gid();
        let mut list = vec![own];
        // SAFETY: With a size of 0, `getgroups` only returns how many groups there are.
        let count = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
        let mut others = vec![0; usize::try_from(count).unwrap_or(0)];
        // SAFETY: `others` has room for `count` groups.
        let count = unsafe { libc::getgroups(count.max(0), others.as_mut_ptr()) };
        others.truncate(usize::try_from(count).unwrap_or(0));
        list.extend(others.into_iter().filter(|&group| group != own));
        list
    }

    fn cpu_times_split(&self) -> (CpuTimes, CpuTimes) {
        (
            tty::cpu_times(libc::RUSAGE_SELF),
            tty::cpu_times(libc::RUSAGE_CHILDREN),
        )
    }

    fn hostname(&self) -> SmallBytes {
        tty::hostname()
    }
    fn realtime_now(&self) -> (i64, u32) {
        tty::realtime_now()
    }
    fn setpgid(&mut self, pid: Pid, pgid: Pgid) -> Result<(), SysError> {
        tty::setpgid(pid, pgid)
    }
    fn tcgetpgrp(&self, fd: Fd) -> Result<Pgid, SysError> {
        tty::tcgetpgrp(fd)
    }
    fn tcsetpgrp(&mut self, fd: Fd, pgid: Pgid) -> Result<(), SysError> {
        tty::tcsetpgrp(fd, pgid)
    }
    fn term_size(&self, fd: Fd) -> Option<(u16, u16)> {
        tty::term_size(fd)
    }
    fn raw_mode_enter(&mut self, fd: Fd) -> Result<SavedTermios, SysError> {
        tty::raw_mode_enter(fd)
    }
    fn raw_mode_restore(&mut self, fd: Fd, saved: &SavedTermios) -> Result<(), SysError> {
        tty::raw_mode_restore(fd, saved)
    }

    fn poll_readable(&mut self, fds: &[Fd], timeout_ms: i32) -> Result<Vec<PollReady>, SysError> {
        if fds.is_empty() {
            return Ok(Vec::new());
        }
        for &fd in fds {
            self.read_bufs.unix_flush_fd(fd);
        }
        let mut pollfds: Vec<libc::pollfd> = fds
            .iter()
            .map(|&fd| libc::pollfd {
                fd: fd.as_raw(),
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        // SAFETY: `pollfds` is a valid contiguous writable array of `pollfds.len()` `libc::pollfd` items.
        let rc = unsafe {
            libc::poll(
                pollfds.as_mut_ptr(),
                pollfds.len() as libc::nfds_t,
                timeout_ms as libc::c_int,
            )
        };
        if rc < 0 {
            return Err(SysError::last_os_error("poll"));
        }
        if rc == 0 {
            return Ok(Vec::new());
        }
        let mut ready = Vec::with_capacity(rc as usize);
        for (pfd, &fd) in pollfds.iter().zip(fds.iter()) {
            let rev = pfd.revents;
            if rev == 0 {
                continue;
            }
            let readable = (rev & libc::POLLIN) != 0;
            let hangup = (rev & libc::POLLHUP) != 0;
            let error = (rev & (libc::POLLERR | libc::POLLNVAL)) != 0;
            if readable || hangup || error {
                ready.push(PollReady {
                    fd,
                    readable,
                    hangup,
                    error,
                });
            }
        }
        Ok(ready)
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
            if !blocking && (err.errno() == libc::EAGAIN || err.errno() == libc::EACCES) {
                return Ok(false);
            }
            return Err(err);
        }
    }

    fn open_pty(&mut self, echo: bool, nonblocking: bool) -> Result<(Fd, Fd), SysError> {
        tty::open_pty(echo, nonblocking)
    }

    fn setup_pty_child(&mut self, slave_fd: Fd) -> Result<(), SysError> {
        tty::setup_pty_child(slave_fd)
    }
    fn get_nofile_limit(&self) -> Result<u64, SysError> {
        environ::get_nofile_limit()
    }
    fn set_nofile_limit(&mut self, s: u64, h: bool) -> Result<(), SysError> {
        environ::set_nofile_limit(s, h)
    }
    fn is_signal_ignored(&self, sig: Signal) -> bool {
        environ::is_signal_ignored(sig)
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
