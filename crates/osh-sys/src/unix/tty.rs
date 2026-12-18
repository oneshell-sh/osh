//! Unix TTY, terminal mode, job-control, hostname, and wall-clock syscall helpers.

use std::mem::MaybeUninit;

use osh_core::{Fd, Pgid, Pid, SmallBytes};

use crate::types::{SavedTermios, SavedTermiosInner, SysError};

const TTYNAME_INIT_CAP: usize = 256;
const TTYNAME_MAX_CAP: usize = 4096;
const HOSTNAME_CAP: usize = 256;
const TCSETATTR_MAX_RETRIES: usize = 8;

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
    let mut orig = MaybeUninit::<libc::termios>::uninit();
    // SAFETY: `orig` is a valid writable `libc::termios`.
    if unsafe { libc::tcgetattr(fd.as_raw(), orig.as_mut_ptr()) } != 0 {
        return Err(SysError::last_os_error("tcgetattr"));
    }
    // SAFETY: `tcgetattr` returned 0, initializing `orig`.
    let orig = unsafe { orig.assume_init() };
    let mut raw = orig;
    // SAFETY: `raw` is a valid initialized `libc::termios`.
    unsafe {
        libc::cfmakeraw(&raw mut raw);
    }
    raw.c_cc[libc::VMIN] = 1;
    raw.c_cc[libc::VTIME] = 0;
    tcsetattr_retry(fd, &raw)?;
    Ok(SavedTermios::from_unix(orig))
}

pub(super) fn raw_mode_restore(fd: Fd, saved: &SavedTermios) -> Result<(), SysError> {
    let SavedTermiosInner::Unix(orig) = &saved.inner else {
        return Err(SysError::new(libc::EINVAL, "tcsetattr"));
    };
    tcsetattr_retry(fd, orig)
}

fn tcsetattr_retry(fd: Fd, termios: &libc::termios) -> Result<(), SysError> {
    for attempt in 0..=TCSETATTR_MAX_RETRIES {
        // SAFETY: `termios` is a valid initialized `libc::termios` reference.
        if unsafe { libc::tcsetattr(fd.as_raw(), libc::TCSANOW, termios) } == 0 {
            return Ok(());
        }
        let err = SysError::last_os_error("tcsetattr");
        if !err.is_interrupted() || attempt == TCSETATTR_MAX_RETRIES {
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
    // SAFETY: `slave_path` is a NUL-terminated buffer returned by `ptsname_r`/`ptsname`.
    let slave_raw = unsafe {
        libc::open(
            slave_path.as_ptr().cast::<libc::c_char>(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        )
    };
    if slave_raw < 0 {
        return Err(SysError::last_os_error("open(pts)"));
    }
    let slave_guard = OwnedRawFd(slave_raw);

    let mut tio = MaybeUninit::<libc::termios>::uninit();
    // SAFETY: `slave_raw` is an open PTY slave descriptor and `tio` is writable.
    if unsafe { libc::tcgetattr(slave_raw, tio.as_mut_ptr()) } == 0 {
        // SAFETY: `tcgetattr` succeeded, initializing `tio`.
        let mut tio = unsafe { tio.assume_init() };
        if echo {
            tio.c_lflag |= libc::ECHO;
        } else {
            tio.c_lflag &= !libc::ECHO;
        }
        let slave_fd = Fd::new(slave_raw).map_err(|_| SysError::new(libc::EBADF, "openpty"))?;
        tcsetattr_retry(slave_fd, &tio)?;
    }

    let master_fd =
        Fd::new(master_guard.into_raw()).map_err(|_| SysError::new(libc::EBADF, "openpty"))?;
    let slave_fd =
        Fd::new(slave_guard.into_raw()).map_err(|_| SysError::new(libc::EBADF, "openpty"))?;
    Ok((master_fd, slave_fd))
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
    // SAFETY: `slave_fd` is an open PTY slave; `TIOCSCTTY` takes integer arg `0`.
    let _ = unsafe { libc::ioctl(slave_fd.as_raw(), libc::TIOCSCTTY, 0 as libc::c_int) };
    for target in 0..=2 {
        if slave_fd.as_raw() != target {
            // SAFETY: `dup2` operates only on integer file descriptor numbers.
            if unsafe { libc::dup2(slave_fd.as_raw(), target) } < 0 {
                return Err(SysError::last_os_error("dup2"));
            }
        }
    }
    if slave_fd.as_raw() > 2 {
        // SAFETY: `slave_fd` is now duplicated onto 0..=2 and can be closed.
        let _ = unsafe { libc::close(slave_fd.as_raw()) };
    }
    Ok(())
}
