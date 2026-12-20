//! Async-signal-safe signal bridge and self-pipe wakeup channel.
//!
//! This module contains the **only** `static` items in `osh-sys` (and the entire `osh`
//! workspace): `PENDING_MASK` and `WAKE_WRITE_FD`.

use std::mem::MaybeUninit;
use std::ptr;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};

use osh_core::{Fd, Signal};

use crate::types::{SigDisp, SignalSet, SysError};

/// Process-global async-signal-safe pending signal bitmask (`1u64 << signo` for `1..=63`).
static PENDING_MASK: AtomicU64 = AtomicU64::new(0);

/// Write end of the non-blocking self-pipe (`-1` when no self-pipe is installed).
static WAKE_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

/// Returns a raw pointer to the current thread's `errno` slot.
///
/// Async-signal-safe on POSIX platforms; used solely to preserve `errno` across
/// `libc::write` inside `signal_handler`.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[inline]
pub(crate) unsafe fn errno_ptr() -> *mut libc::c_int {
    // SAFETY: `__errno_location` returns a valid pointer to thread-local `errno`.
    unsafe { libc::__errno_location() }
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "dragonfly"
))]
#[inline]
pub(crate) unsafe fn errno_ptr() -> *mut libc::c_int {
    // SAFETY: `__error` returns a valid pointer to thread-local `errno`.
    unsafe { libc::__error() }
}

#[cfg(any(target_os = "netbsd", target_os = "openbsd"))]
#[inline]
pub(crate) unsafe fn errno_ptr() -> *mut libc::c_int {
    // SAFETY: `__errno` returns a valid pointer to thread-local `errno`.
    unsafe { libc::__errno() }
}

/// Async-signal-safe POSIX signal handler.
///
/// Performs **only** a lock-free `AtomicU64::fetch_or` on `PENDING_MASK` and, when a
/// self-pipe is installed, a non-blocking 1-byte `libc::write` to `WAKE_WRITE_FD`
/// while preserving `errno`. Zero allocation, zero locks, zero panics.
extern "C" fn signal_handler(sig: libc::c_int) {
    if (1..=63).contains(&sig) {
        let bit = 1u64 << (sig as u32);
        PENDING_MASK.fetch_or(bit, Ordering::Relaxed);
    }

    let fd = WAKE_WRITE_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte: u8 = (sig & 0xff) as u8;
        // SAFETY: `errno_ptr` yields the thread's valid `errno` pointer; `libc::write`
        // is async-signal-safe per POSIX.1-2008 and receives a valid 1-byte stack pointer.
        unsafe {
            let err_slot = errno_ptr();
            let saved_errno = *err_slot;
            let _ = libc::write(fd, (&raw const byte).cast::<libc::c_void>(), 1);
            *err_slot = saved_errno;
        }
    }
}

/// Safe handle managing signal dispositions and the optional self-pipe wakeup FD.
#[derive(Debug, Default)]
pub struct SignalBridge {
    wake_read: Option<Fd>,
    wake_write: Option<Fd>,
    /// Bitmask of signals currently configured to `SigDisp::Catch` (`1u64 << signo`).
    #[cfg(target_os = "linux")]
    caught_mask: AtomicU64,
}

impl SignalBridge {
    /// Creates a new `SignalBridge` without opening any file descriptors.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self {
            wake_read: None,
            wake_write: None,
            #[cfg(target_os = "linux")]
            caught_mask: AtomicU64::new(0),
        }
    }

    /// Returns the bitmask of signals currently installed with `SigDisp::Catch`.
    #[cfg(target_os = "linux")]
    #[inline]
    #[must_use]
    pub(crate) fn caught_mask(&self) -> u64 {
        self.caught_mask.load(Ordering::Relaxed)
    }

    /// Creates a non-blocking `O_CLOEXEC` self-pipe and installs its write end into
    /// `WAKE_WRITE_FD`, returning the read end for `poll`/`select` loops.
    pub fn install_self_pipe(&mut self) -> Result<Fd, SysError> {
        let (read_fd, write_fd) = create_nonblocking_cloexec_pipe()?;
        self.uninstall_self_pipe();
        WAKE_WRITE_FD.store(write_fd.as_raw(), Ordering::Release);
        self.wake_read = Some(read_fd);
        self.wake_write = Some(write_fd);
        Ok(read_fd)
    }

    /// Returns the self-pipe read descriptor if installed.
    #[inline]
    #[must_use]
    pub const fn wake_read_fd(&self) -> Option<Fd> {
        self.wake_read
    }

    /// Drains any pending wakeup bytes from the non-blocking self-pipe read end.
    pub fn drain_wake_pipe(&self) {
        let Some(read_fd) = self.wake_read else {
            return;
        };
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: `read_fd` is an open non-blocking pipe owned by `self`; `buf` is valid.
            let n = unsafe {
                libc::read(
                    read_fd.as_raw(),
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    buf.len(),
                )
            };
            if n <= 0 {
                break;
            }
        }
    }

    /// Configures the POSIX disposition for `sig` (`1..=63`).
    pub fn set_disposition(&self, sig: Signal, disp: SigDisp) -> Result<(), SysError> {
        if !(1..=63).contains(&sig.0) {
            return Err(SysError::new(libc::EINVAL, "sigaction"));
        }

        let mut sa = MaybeUninit::<libc::sigaction>::zeroed();
        // SAFETY: A zeroed `libc::sigaction` is valid prior to initializing `sa_mask`
        // via `sigemptyset` and setting `sa_sigaction`/`sa_flags`.
        let mut sa = unsafe {
            let ptr = sa.as_mut_ptr();
            if libc::sigemptyset(&raw mut (*ptr).sa_mask) != 0 {
                return Err(SysError::last_os_error("sigemptyset"));
            }
            sa.assume_init()
        };

        sa.sa_flags = 0;
        sa.sa_sigaction = match disp {
            SigDisp::Default => libc::SIG_DFL,
            SigDisp::Ignore => libc::SIG_IGN,
            SigDisp::Catch => signal_handler as *const () as usize,
        };

        // SAFETY: `sa` is fully initialized with a valid signal disposition or
        // async-signal-safe `extern "C" fn(c_int)` handler; `sig.0` is in `1..=63`.
        let rc = unsafe { libc::sigaction(sig.0, &raw const sa, ptr::null_mut()) };
        if rc != 0 {
            return Err(SysError::last_os_error("sigaction"));
        }
        #[cfg(target_os = "linux")]
        {
            let bit = 1u64 << (sig.0 as u32);
            match disp {
                SigDisp::Catch => {
                    self.caught_mask.fetch_or(bit, Ordering::Relaxed);
                }
                SigDisp::Default | SigDisp::Ignore => {
                    self.caught_mask.fetch_and(!bit, Ordering::Relaxed);
                }
            }
        }
        Ok(())
    }

    /// Atomically drains and returns all pending signals recorded since the last call.
    #[must_use]
    pub fn take_pending(&self) -> SignalSet {
        let raw = PENDING_MASK.swap(0, Ordering::AcqRel);
        self.drain_wake_pipe();
        SignalSet::from_raw(raw)
    }

    /// Atomically drains and returns only the pending signals present in `mask`,
    /// preserving all other pending signal bits intact.
    #[must_use]
    pub fn take_pending_masked(&self, mask: SignalSet) -> SignalSet {
        let bits = mask.as_raw();
        let prev = PENDING_MASK.fetch_and(!bits, Ordering::AcqRel);
        if (prev & !bits) == 0 {
            self.drain_wake_pipe();
        }
        SignalSet::from_raw(prev & bits)
    }

    /// Returns a reference to the process-global `PENDING_MASK` atomic for Forge JIT
    /// `MemFlags::VOLATILE` safepoint loads.
    #[inline]
    #[must_use]
    pub fn pending_mask_atomic(&self) -> &'static AtomicU64 {
        &PENDING_MASK
    }

    /// Returns the stable process-global pointer to `PENDING_MASK` for Forge JIT
    /// `MemFlags::VOLATILE` safepoint loads.
    #[inline]
    #[must_use]
    pub fn pending_mask_ptr(&self) -> *const u64 {
        PENDING_MASK.as_ptr().cast_const()
    }

    pub(crate) fn uninstall_self_pipe(&mut self) {
        if let Some(write_fd) = self.wake_write.take() {
            let _ = WAKE_WRITE_FD.compare_exchange(
                write_fd.as_raw(),
                -1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            );
            // SAFETY: `write_fd` is owned exclusively by `self` and detached from `WAKE_WRITE_FD`.
            let _ = unsafe { libc::close(write_fd.as_raw()) };
        }
        if let Some(read_fd) = self.wake_read.take() {
            // SAFETY: `read_fd` is owned exclusively by `self`.
            let _ = unsafe { libc::close(read_fd.as_raw()) };
        }
    }
}

impl Drop for SignalBridge {
    fn drop(&mut self) {
        self.uninstall_self_pipe();
    }
}

#[cfg(target_os = "linux")]
fn create_nonblocking_cloexec_pipe() -> Result<(Fd, Fd), SysError> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` is a valid writable 2-element `c_int` array.
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) };
    if rc != 0 {
        return Err(SysError::last_os_error("pipe2"));
    }
    let r = Fd::new(fds[0]).map_err(|_| SysError::new(libc::EBADF, "pipe2"))?;
    let w = Fd::new(fds[1]).map_err(|_| SysError::new(libc::EBADF, "pipe2"))?;
    Ok((r, w))
}

#[cfg(not(target_os = "linux"))]
fn create_nonblocking_cloexec_pipe() -> Result<(Fd, Fd), SysError> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` is a valid writable 2-element `c_int` array.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(SysError::last_os_error("pipe"));
    }
    for &raw_fd in &fds {
        // SAFETY: `raw_fd` was just returned by `pipe` and is open.
        let ok = unsafe {
            let cloexec_ok = libc::fcntl(raw_fd, libc::F_SETFD, libc::FD_CLOEXEC) == 0;
            let flags = libc::fcntl(raw_fd, libc::F_GETFL);
            let nonblock_ok =
                flags >= 0 && libc::fcntl(raw_fd, libc::F_SETFL, flags | libc::O_NONBLOCK) == 0;
            cloexec_ok && nonblock_ok
        };
        if !ok {
            let err = SysError::last_os_error("fcntl");
            // SAFETY: Both descriptors were opened by `pipe` above and are being cleaned up.
            unsafe {
                let _ = libc::close(fds[0]);
                let _ = libc::close(fds[1]);
            }
            return Err(err);
        }
    }
    let r = Fd::new(fds[0]).map_err(|_| SysError::new(libc::EBADF, "pipe"))?;
    let w = Fd::new(fds[1]).map_err(|_| SysError::new(libc::EBADF, "pipe"))?;
    Ok((r, w))
}

#[cfg(test)]
mod name_tests {
    use osh_core::Signal;

    #[test]
    fn named_signals_have_the_numbers_of_the_c_library() {
        for (signal, number) in [
            (Signal::HUP, libc::SIGHUP),
            (Signal::INT, libc::SIGINT),
            (Signal::QUIT, libc::SIGQUIT),
            (Signal::KILL, libc::SIGKILL),
            (Signal::USR1, libc::SIGUSR1),
            (Signal::USR2, libc::SIGUSR2),
            (Signal::PIPE, libc::SIGPIPE),
            (Signal::TERM, libc::SIGTERM),
            (Signal::CHLD, libc::SIGCHLD),
            (Signal::CONT, libc::SIGCONT),
            (Signal::STOP, libc::SIGSTOP),
            (Signal::TSTP, libc::SIGTSTP),
            (Signal::TTIN, libc::SIGTTIN),
            (Signal::TTOU, libc::SIGTTOU),
            (Signal::WINCH, libc::SIGWINCH),
            (Signal::IO, libc::SIGIO),
        ] {
            assert_eq!(signal.0, number, "{:?}", signal.name());
        }
        for (name, number) in [
            ("BUS", libc::SIGBUS),
            ("SEGV", libc::SIGSEGV),
            ("URG", libc::SIGURG),
            ("XCPU", libc::SIGXCPU),
            ("SYS", libc::SIGSYS),
        ] {
            assert_eq!(
                Signal::from_name(name.as_bytes()),
                Some(Signal(number)),
                "{name}"
            );
        }
    }
}
