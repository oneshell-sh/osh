//! Unix TTY, terminal mode, job-control, hostname, and wall-clock syscall helpers.

use std::mem::MaybeUninit;
use std::time::Duration;

use osh_core::{Fd, Pgid, Pid, SmallBytes};

use crate::types::{CpuTimes, SavedTermios, SavedTermiosInner, SysError};

const TTYNAME_INIT_CAP: usize = 256;
const TTYNAME_MAX_CAP: usize = 4096;
const HOSTNAME_CAP: usize = 256;
const TERMIOS_MAX_RETRIES: usize = 8;

#[inline]
pub(super) fn isatty(fd: Fd) -> bool {
    // SAFETY: `isatty` operates only on an integer file descriptor number.
    unsafe { libc::isatty(fd.as_raw()) == 1 }
}

pub(super) fn ttyname(fd: Fd) -> Option<SmallBytes> {
    let mut cap = TTYNAME_INIT_CAP;
    loop {
        let mut buf = vec![0u8; cap];
        // SAFETY: `buf` is a valid writable byte buffer of length `buf.len()`.
        let rc = unsafe {
            libc::ttyname_r(
                fd.as_raw(),
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
            )
        };
        if rc == 0 {
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            return Some(SmallBytes::from_slice(&buf[..end]));
        }
        if rc == libc::ERANGE && cap < TTYNAME_MAX_CAP {
            cap *= 2;
            continue;
        }
        return None;
    }
}

pub(super) fn hostname() -> SmallBytes {
    let mut buf = [0u8; HOSTNAME_CAP];
    // SAFETY: `buf` is a valid writable byte buffer of length `buf.len()`.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast::<libc::c_char>(), buf.len()) };
    if rc != 0 {
        return SmallBytes::empty();
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    SmallBytes::from_slice(&buf[..end])
}

pub(super) fn cpu_times(who: libc::c_int) -> CpuTimes {
    let mut usage = MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: `usage` is a valid writable `libc::rusage`.
    if unsafe { libc::getrusage(who, usage.as_mut_ptr()) } != 0 {
        return CpuTimes::default();
    }
    // SAFETY: `getrusage` returned 0, initializing `usage`.
    let usage = unsafe { usage.assume_init() };
    let duration = |time: libc::timeval| {
        let seconds = Duration::from_secs(u64::try_from(time.tv_sec).unwrap_or(0));
        seconds + Duration::from_micros(u64::try_from(time.tv_usec).unwrap_or(0))
    };
    CpuTimes {
        user: duration(usage.ru_utime),
        system: duration(usage.ru_stime),
    }
}

pub(super) fn realtime_now() -> (i64, u32) {
    let mut ts = MaybeUninit::<libc::timespec>::uninit();
    // SAFETY: `ts` is a valid writable `libc::timespec`.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, ts.as_mut_ptr()) };
    if rc != 0 {
        return (0, 0);
    }
    // SAFETY: `clock_gettime` returned 0, initializing `ts`.
    let ts = unsafe { ts.assume_init() };
    let sec = time_to_i64(ts.tv_sec);
    let nsec = ts.tv_nsec.clamp(0, 999_999_999) as u32;
    (sec, nsec)
}

pub(super) fn monotonic_now() -> (i64, u32) {
    let mut ts = MaybeUninit::<libc::timespec>::uninit();
    // SAFETY: `ts` is a valid writable `libc::timespec`.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, ts.as_mut_ptr()) };
    if rc != 0 {
        return (0, 0);
    }
    // SAFETY: `clock_gettime` returned 0, initializing `ts`.
    let ts = unsafe { ts.assume_init() };
    let sec = time_to_i64(ts.tv_sec);
    let nsec = ts.tv_nsec.clamp(0, 999_999_999) as u32;
    (sec, nsec)
}

pub(super) fn group_name(gid: u32) -> Option<SmallBytes> {
    let mut buf_len = 1024usize;
    loop {
        let mut buf = vec![0u8; buf_len];
        // SAFETY: `libc::group` is a plain C struct initialized by `getgrgid_r`.
        let mut grp = MaybeUninit::<libc::group>::zeroed();
        let mut result: *mut libc::group = std::ptr::null_mut();
        // SAFETY: `grp`, `buf`, and `result` are valid writable pointers for `getgrgid_r`.
        let rc = unsafe {
            libc::getgrgid_r(
                gid,
                grp.as_mut_ptr(),
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE && buf_len < 65_536 {
            buf_len *= 2;
            continue;
        }
        if rc != 0 || result.is_null() {
            return None;
        }
        // SAFETY: `getgrgid_r` succeeded with non-null `result`, initializing `grp`.
        let grp = unsafe { grp.assume_init() };
        if grp.gr_name.is_null() {
            return None;
        }
        // SAFETY: `grp.gr_name` is a NUL-terminated C string inside `buf`.
        let name = unsafe { std::ffi::CStr::from_ptr(grp.gr_name) };
        return Some(SmallBytes::from_slice(name.to_bytes()));
    }
}

#[inline]
pub(super) fn setpgid(pid: Pid, pgid: Pgid) -> Result<(), SysError> {
    // SAFETY: `setpgid` operates only on integer PID and PGID values.
    let rc = unsafe { libc::setpgid(pid.0, pgid.0) };
    if rc != 0 {
        return Err(SysError::last_os_error("setpgid"));
    }
    Ok(())
}

#[inline]
pub(super) fn tcgetpgrp(fd: Fd) -> Result<Pgid, SysError> {
    // SAFETY: `tcgetpgrp` operates only on an integer file descriptor number.
    let pgid = unsafe { libc::tcgetpgrp(fd.as_raw()) };
    if pgid < 0 {
        return Err(SysError::last_os_error("tcgetpgrp"));
    }
    Ok(Pgid(pgid))
}

#[inline]
pub(super) fn tcsetpgrp(fd: Fd, pgid: Pgid) -> Result<(), SysError> {
    // SAFETY: `tcsetpgrp` operates only on integer file descriptor and PGID values.
    let rc = unsafe { libc::tcsetpgrp(fd.as_raw(), pgid.0) };
    if rc != 0 {
        return Err(SysError::last_os_error("tcsetpgrp"));
    }
    Ok(())
}

pub(super) fn term_size(fd: Fd) -> Option<(u16, u16)> {
    let mut ws = MaybeUninit::<libc::winsize>::zeroed();
    // SAFETY: `ioctl(TIOCGWINSZ)` writes a `libc::winsize` into `ws`.
    let rc = unsafe { libc::ioctl(fd.as_raw(), libc::TIOCGWINSZ, ws.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: `ioctl(TIOCGWINSZ)` returned 0, initializing `ws`.
    let ws = unsafe { ws.assume_init() };
    if ws.ws_col == 0 || ws.ws_row == 0 {
        return None;
    }
    Some((ws.ws_col, ws.ws_row))
}

pub(super) fn raw_mode_enter(fd: Fd) -> Result<SavedTermios, SysError> {
    let orig = tcgetattr_retry(fd)?;
    let mut raw = orig;
    // SAFETY: `raw` is a valid initialized `libc::termios`.
    unsafe {
        libc::cfmakeraw(&raw mut raw);
    }
    // Preserve output post-processing (`OPOST`/`ONLCR`) matching Zsh `zsetterm`, so `\n` written
    // by user widgets (`print -lr`) translates cleanly to `\r\n` on PTYs.
    raw.c_oflag = orig.c_oflag;
    raw.c_cc[libc::VMIN] = 1;
    raw.c_cc[libc::VTIME] = 0;
    tcsetattr_retry(fd, &raw)?;
    Ok(SavedTermios::from_unix(orig))
}

pub(super) fn tty_echo_disable(fd: Fd) -> Result<SavedTermios, SysError> {
    let orig = tcgetattr_retry(fd)?;
    let mut tio = orig;
    // Match GNU Bash `tt_setnoecho`: suppress echo while keeping canonical line editing (`ICANON`).
    tio.c_lflag &= !(libc::ECHO | libc::ECHOK | libc::ECHONL);
    tcsetattr_retry(fd, &tio)?;
    Ok(SavedTermios::from_unix(orig))
}

pub(super) fn raw_mode_restore(fd: Fd, saved: &SavedTermios) -> Result<(), SysError> {
    let SavedTermiosInner::Unix(orig) = &saved.inner else {
        return Err(SysError::new(libc::EINVAL, "tcsetattr"));
    };
    tcsetattr_retry(fd, orig)
}

fn tcgetattr_retry(fd: Fd) -> Result<libc::termios, SysError> {
    for attempt in 0..=TERMIOS_MAX_RETRIES {
        let mut termios = MaybeUninit::<libc::termios>::uninit();
        // SAFETY: `termios` is a valid writable `libc::termios`.
        if unsafe { libc::tcgetattr(fd.as_raw(), termios.as_mut_ptr()) } == 0 {
            // SAFETY: `tcgetattr` returned 0, initializing `termios`.
            return Ok(unsafe { termios.assume_init() });
        }
        let err = SysError::last_os_error("tcgetattr");
        if !err.is_interrupted() || attempt == TERMIOS_MAX_RETRIES {
            return Err(err);
        }
    }
    Err(SysError::new(libc::EINTR, "tcgetattr"))
}

fn tcsetattr_retry(fd: Fd, termios: &libc::termios) -> Result<(), SysError> {
    for attempt in 0..=TERMIOS_MAX_RETRIES {
        // SAFETY: `termios` is a valid initialized `libc::termios` reference.
        if unsafe { libc::tcsetattr(fd.as_raw(), libc::TCSANOW, termios) } == 0 {
            return Ok(());
        }
        let err = SysError::last_os_error("tcsetattr");
        if !err.is_interrupted() || attempt == TERMIOS_MAX_RETRIES {
            return Err(err);
        }
    }
    Err(SysError::new(libc::EINTR, "tcsetattr"))
}

#[inline]
#[allow(
    clippy::unnecessary_cast,
    reason = "libc::time_t width varies across Unix targets (i32 vs i64)"
)]
pub(super) fn time_to_i64(val: libc::time_t) -> i64 {
    val as i64
}

struct OwnedRawFd(libc::c_int);

impl OwnedRawFd {
    fn into_raw(self) -> libc::c_int {
        let raw = self.0;
        std::mem::forget(self);
        raw
    }
}

impl Drop for OwnedRawFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            // SAFETY: `self.0` is an owned open descriptor not transferred elsewhere.
            let _ = unsafe { libc::close(self.0) };
        }
    }
}

pub(super) fn open_pty(echo: bool, nonblocking: bool) -> Result<(Fd, Fd), SysError> {
    let mut flags = libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC;
    if nonblocking {
        flags |= libc::O_NONBLOCK;
    }
    // SAFETY: `posix_openpt` takes only an integer flag mask.
    let master_raw = unsafe { libc::posix_openpt(flags) };
    if master_raw < 0 {
        return Err(SysError::last_os_error("posix_openpt"));
    }
    let master_guard = OwnedRawFd(master_raw);

    // SAFETY: `master_raw` is a valid open PTY master descriptor.
    if unsafe { libc::grantpt(master_raw) } != 0 {
        return Err(SysError::last_os_error("grantpt"));
    }
    // SAFETY: `master_raw` is a valid open PTY master descriptor.
    if unsafe { libc::unlockpt(master_raw) } != 0 {
        return Err(SysError::last_os_error("unlockpt"));
    }

    let slave_path = pts_slave_path(master_raw)?;
    let slave_raw = open_pts_retry(&slave_path)?;
    let slave_guard = OwnedRawFd(slave_raw);

    let master_fd = Fd::new(master_raw).map_err(|_| SysError::new(libc::EBADF, "openpty"))?;
    let slave_fd = Fd::new(slave_raw).map_err(|_| SysError::new(libc::EBADF, "openpty"))?;

    let mut tio = tcgetattr_retry(slave_fd)?;
    if echo {
        tio.c_lflag |= libc::ECHO;
    } else {
        tio.c_lflag &= !libc::ECHO;
    }
    tcsetattr_retry(slave_fd, &tio)?;

    let _ = master_guard.into_raw();
    let _ = slave_guard.into_raw();
    Ok((master_fd, slave_fd))
}

fn open_pts_retry(slave_path: &[u8]) -> Result<libc::c_int, SysError> {
    for attempt in 0..=TERMIOS_MAX_RETRIES {
        // SAFETY: `slave_path` is a NUL-terminated buffer returned by `ptsname_r`/`ptsname`.
        let raw = unsafe {
            libc::open(
                slave_path.as_ptr().cast::<libc::c_char>(),
                libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
            )
        };
        if raw >= 0 {
            return Ok(raw);
        }
        let err = SysError::last_os_error("open(pts)");
        if !err.is_interrupted() || attempt == TERMIOS_MAX_RETRIES {
            return Err(err);
        }
    }
    Err(SysError::new(libc::EINTR, "open(pts)"))
}

fn pts_slave_path(master_raw: libc::c_int) -> Result<Vec<u8>, SysError> {
    #[cfg(target_os = "linux")]
    {
        let mut buf = vec![0u8; TTYNAME_INIT_CAP];
        // SAFETY: `master_raw` is an open PTY master and `buf` is writable of length `buf.len()`.
        let rc = unsafe {
            libc::ptsname_r(
                master_raw,
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
            )
        };
        if rc != 0 {
            return Err(SysError::new(rc, "ptsname_r"));
        }
        Ok(buf)
    }
    #[cfg(not(target_os = "linux"))]
    {
        // SAFETY: `master_raw` is an open PTY master; `osh` is single-threaded.
        let ptr = unsafe { libc::ptsname(master_raw) };
        if ptr.is_null() {
            return Err(SysError::last_os_error("ptsname"));
        }
        // SAFETY: `ptsname` returned a valid NUL-terminated C string.
        let cstr = unsafe { std::ffi::CStr::from_ptr(ptr) };
        Ok(cstr.to_bytes_with_nul().to_vec())
    }
}

pub(super) fn setup_pty_child(slave_fd: Fd) -> Result<(), SysError> {
    // SAFETY: `setsid` is always safe in a newly forked child process.
    if unsafe { libc::setsid() } < 0 {
        return Err(SysError::last_os_error("setsid"));
    }
    ioctl_tiocsctty_retry(slave_fd)?;
    for target in 0..=2 {
        if slave_fd.as_raw() != target {
            dup2_retry(slave_fd.as_raw(), target)?;
        } else {
            clear_cloexec_raw(target)?;
        }
    }
    if slave_fd.as_raw() > 2 {
        // SAFETY: `slave_fd` is now duplicated onto 0..=2 and can be closed.
        let _ = unsafe { libc::close(slave_fd.as_raw()) };
    }
    Ok(())
}

fn ioctl_tiocsctty_retry(slave_fd: Fd) -> Result<(), SysError> {
    for attempt in 0..=TERMIOS_MAX_RETRIES {
        #[allow(
            clippy::unnecessary_cast,
            clippy::cast_lossless,
            reason = "TIOCSCTTY integer width varies across Unix targets"
        )]
        let req = libc::TIOCSCTTY as _;
        // SAFETY: `slave_fd` is an open PTY slave; `TIOCSCTTY` takes integer arg `0`.
        if unsafe { libc::ioctl(slave_fd.as_raw(), req, 0 as libc::c_int) } == 0 {
            return Ok(());
        }
        let err = SysError::last_os_error("ioctl(TIOCSCTTY)");
        if !err.is_interrupted() || attempt == TERMIOS_MAX_RETRIES {
            return Err(err);
        }
    }
    Err(SysError::new(libc::EINTR, "ioctl(TIOCSCTTY)"))
}

fn dup2_retry(from: libc::c_int, to: libc::c_int) -> Result<(), SysError> {
    for attempt in 0..=TERMIOS_MAX_RETRIES {
        // SAFETY: `dup2` operates only on integer file descriptor numbers.
        if unsafe { libc::dup2(from, to) } >= 0 {
            return Ok(());
        }
        let err = SysError::last_os_error("dup2");
        if !err.is_interrupted() || attempt == TERMIOS_MAX_RETRIES {
            return Err(err);
        }
    }
    Err(SysError::new(libc::EINTR, "dup2"))
}

fn clear_cloexec_raw(fd: libc::c_int) -> Result<(), SysError> {
    // SAFETY: `fcntl(F_GETFD)` / `fcntl(F_SETFD)` operate only on integer FD flags.
    let cur = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if cur < 0 {
        return Err(SysError::last_os_error("fcntl(F_GETFD)"));
    }
    let next = cur & !libc::FD_CLOEXEC;
    // SAFETY: `fd` is a valid open descriptor and `next` is a valid FD flag bitmask.
    if next != cur && unsafe { libc::fcntl(fd, libc::F_SETFD, next) } < 0 {
        return Err(SysError::last_os_error("fcntl(F_SETFD)"));
    }
    Ok(())
}

pub(super) fn clone_to_tty(
    tty_path: &osh_core::NulFreeBytes,
) -> Result<crate::ForkOutcome, SysError> {
    // Open the target TTY before forking so missing/unreadable paths fail cleanly in the parent.
    // SAFETY: `tty_path.as_c_str()` is a valid NUL-terminated C string.
    let raw_fd = unsafe { libc::open(tty_path.as_c_str().as_ptr(), libc::O_RDWR | libc::O_NOCTTY) };
    if raw_fd < 0 {
        return Err(SysError::last_os_error("open"));
    }
    // SAFETY: `osh` is single-threaded; `fork()` duplicates the calling process safely.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        let err = SysError::last_os_error("fork");
        // SAFETY: `raw_fd` was opened above and is closed on fork failure.
        unsafe {
            let _ = libc::close(raw_fd);
        }
        return Err(err);
    }
    if pid > 0 {
        // SAFETY: Parent closes its copy of `raw_fd` and leaves it to the child.
        unsafe {
            let _ = libc::close(raw_fd);
        }
        return Ok(crate::ForkOutcome::Parent { child: Pid(pid) });
    }
    // Child process: start a new session and attach `raw_fd` as controlling TTY and stdio.
    // SAFETY: Standard POSIX session setup calls on the newly opened `raw_fd`.
    unsafe {
        let _ = libc::setsid();
        let _ = libc::ioctl(raw_fd, libc::TIOCSCTTY as _, 0);
        let _ = libc::dup2(raw_fd, libc::STDIN_FILENO);
        let _ = libc::dup2(raw_fd, libc::STDOUT_FILENO);
        let _ = libc::dup2(raw_fd, libc::STDERR_FILENO);
        if raw_fd > 2 {
            let _ = libc::close(raw_fd);
        }
    }
    Ok(crate::ForkOutcome::Child)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FdIo, ForkOutcome, ProcessOps, UnixWorld, WaitOpts, WaitStatus};
    use osh_core::ExitStatus;

    #[test]
    fn open_pty_applies_echo_and_sets_cloexec() {
        let mut world = UnixWorld::new();
        for echo in [false, true] {
            let (master, slave) = open_pty(echo, false).expect("open_pty");
            let tio = tcgetattr_retry(slave).expect("tcgetattr on pty slave");
            assert_eq!((tio.c_lflag & libc::ECHO) != 0, echo);
            // SAFETY: `master` and `slave` are open descriptors returned by `open_pty`.
            unsafe {
                assert_ne!(
                    libc::fcntl(master.as_raw(), libc::F_GETFD) & libc::FD_CLOEXEC,
                    0
                );
                assert_ne!(
                    libc::fcntl(slave.as_raw(), libc::F_GETFD) & libc::FD_CLOEXEC,
                    0
                );
            }
            world.close_fd(master).expect("close master");
            world.close_fd(slave).expect("close slave");
        }
    }

    #[test]
    fn tcgetattr_and_setup_pty_child_reject_non_tty_fd() {
        let mut world = UnixWorld::new();
        let (rfd, wfd) = world.pipe_cloexec().expect("pipe_cloexec");

        let err = tcgetattr_retry(rfd).expect_err("pipe is not a tty");
        assert_eq!(err.errno(), libc::ENOTTY);

        match world.fork_subshell().expect("fork_subshell") {
            ForkOutcome::Child => {
                let code = match setup_pty_child(rfd) {
                    Err(e) if e.errno() == libc::ENOTTY => 0,
                    Err(_) => 2,
                    Ok(()) => 3,
                };
                world.exit_subshell(ExitStatus(code));
            }
            ForkOutcome::Parent { child } => {
                let status = world
                    .wait_pid(child, WaitOpts::default())
                    .expect("wait child");
                assert_eq!(status, WaitStatus::Exited(ExitStatus::SUCCESS));
            }
        }

        world.close_fd(rfd).expect("close rfd");
        world.close_fd(wfd).expect("close wfd");
    }
}
