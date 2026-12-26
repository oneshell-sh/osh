//! In-memory dual-stream agent capture with lazy `memfd` spill and monotonic `cwd_epoch`.

use osh_core::Fd;

use super::UnixWorld;

/// Maximum bytes buffered in memory per stream before spilling to backing descriptors.
pub const MAX_INLINE_CAPTURE: usize = 256 * 1024;

/// Maximum buffer capacity retained across turns after a turn finishes.
const RETAIN_CAP_LIMIT: usize = 256 * 1024;

const HIGH_FD_MIN: libc::c_int = 10;

/// Result returned by [`UnixWorld::finish_agent_capture`].
#[derive(Debug, Default)]
pub struct AgentCaptureOutcome {
    /// Whether buffered stdout/stderr spilled to the backing capture descriptors.
    pub spilled: bool,
    /// Whether any call mutated or closed FD 0, 1, or 2 during the turn.
    pub stdio_dirty: bool,
    /// Lazily allocated `(cap_out, cap_err)` descriptors owned by the caller to read and close.
    pub lazy_caps: Option<(Fd, Fd)>,
    /// Inline stdout bytes captured when `spilled` is `false`.
    pub out_buf: Vec<u8>,
    /// Inline stderr bytes captured when `spilled` is `false`.
    pub err_buf: Vec<u8>,
}

/// Zero-overhead per-turn capture buffer state embedded in [`UnixWorld`].
#[derive(Debug, Default)]
pub(super) struct AgentCaptureState {
    pub(super) active: bool,
    pub(super) spilled: bool,
    pub(super) stdio_dirty: bool,
    lazy_own_caps: bool,
    cap_out: Option<Fd>,
    cap_err: Option<Fd>,
    saved_out: Option<Fd>,
    saved_err: Option<Fd>,
    out_buf: Vec<u8>,
    err_buf: Vec<u8>,
    inproc_cap_stack: Vec<Vec<u8>>,
}

impl AgentCaptureState {
    #[inline]
    pub(super) const fn new() -> Self {
        Self {
            active: false,
            spilled: false,
            stdio_dirty: false,
            lazy_own_caps: false,
            cap_out: None,
            cap_err: None,
            saved_out: None,
            saved_err: None,
            out_buf: Vec::new(),
            err_buf: Vec::new(),
            inproc_cap_stack: Vec::new(),
        }
    }

    #[inline]
    pub(super) fn try_write_inproc_stdout(&mut self, fd: Fd, buf: &[u8]) -> Option<usize> {
        if fd == Fd::STDOUT
            && let Some(top) = self.inproc_cap_stack.last_mut()
        {
            top.extend_from_slice(buf);
            return Some(buf.len());
        }
        None
    }

    #[inline]
    pub(super) fn begin_inproc_stdout(&mut self) {
        self.inproc_cap_stack.push(Vec::new());
    }

    #[inline]
    pub(super) fn finish_inproc_stdout(&mut self) -> Vec<u8> {
        self.inproc_cap_stack.pop().unwrap_or_default()
    }

    #[inline]
    pub(super) const fn is_active(&self) -> bool {
        self.active
    }

    #[inline]
    pub(super) const fn is_inline(&self) -> bool {
        self.active && !self.spilled
    }

    #[inline]
    pub(super) fn try_write_inline(&mut self, fd: Fd, buf: &[u8]) -> Option<usize> {
        if !self.active || self.spilled {
            return None;
        }
        let target = if fd == Fd::STDOUT {
            &mut self.out_buf
        } else if fd == Fd::STDERR {
            &mut self.err_buf
        } else {
            return None;
        };
        if target.len().saturating_add(buf.len()) > MAX_INLINE_CAPTURE {
            return None;
        }
        target.extend_from_slice(buf);
        Some(buf.len())
    }

    pub(super) fn reset_in_child(&mut self) {
        self.active = false;
        self.spilled = false;
        self.stdio_dirty = false;
        self.lazy_own_caps = false;
        self.cap_out = None;
        self.cap_err = None;
        self.saved_out = None;
        self.saved_err = None;
        self.out_buf.clear();
        self.err_buf.clear();
        self.inproc_cap_stack.clear();
    }
}

fn raw_dup_high_cloexec(fd: Fd) -> Option<Fd> {
    // SAFETY: `fcntl(F_DUPFD_CLOEXEC)` operates only on integer file descriptor numbers.
    let new_raw = unsafe { libc::fcntl(fd.as_raw(), libc::F_DUPFD_CLOEXEC, HIGH_FD_MIN) };
    if new_raw < 0 {
        None
    } else {
        Fd::new(new_raw).ok()
    }
}

fn raw_dup2(from: Fd, to: Fd) {
    loop {
        // SAFETY: `dup2` operates only on integer file descriptor numbers.
        let rc = unsafe { libc::dup2(from.as_raw(), to.as_raw()) };
        if rc >= 0 {
            return;
        }
        if super::raw_errno() != libc::EINTR {
            return;
        }
    }
}

fn raw_close(fd: Fd) {
    // SAFETY: `close` operates only on an integer file descriptor number.
    unsafe {
        let _ = libc::close(fd.as_raw());
    }
}

fn raw_write_all(fd: Fd, mut bytes: &[u8]) {
    while !bytes.is_empty() {
        // SAFETY: `bytes` is a valid readable slice of length `bytes.len()`.
        let n = unsafe {
            libc::write(
                fd.as_raw(),
                bytes.as_ptr().cast::<libc::c_void>(),
                bytes.len(),
            )
        };
        if n > 0 {
            bytes = &bytes[n as usize..];
        } else if n < 0 && super::raw_errno() == libc::EINTR {
            continue;
        } else {
            return;
        }
    }
}

impl UnixWorld {
    /// Returns the monotonic counter incremented on every successful `chdir`.
    #[inline]
    #[must_use]
    pub const fn cwd_epoch(&self) -> u64 {
        self.cwd_epoch
    }

    #[inline]
    pub(super) fn bump_cwd_epoch(&mut self) {
        self.cwd_epoch = self.cwd_epoch.wrapping_add(1);
    }

    #[inline]
    pub(super) fn spill_if_inline(&mut self) {
        if self.agent_capture.is_inline() {
            self.spill_agent_capture();
        }
    }

    #[inline]
    pub(super) fn spill_if_inline_fd(&mut self, fd: Fd) {
        if self.agent_capture.is_inline() && fd.as_raw() <= 2 {
            self.spill_agent_capture();
        }
    }

    /// Starts in-memory stdout/stderr capture for one host turn.
    ///
    /// Pass `Some(cap_out), Some(cap_err)` when FD 1 and FD 2 are already persistently bound to
    /// those backing descriptors (`osh agent`). Pass `None, None` to allocate and swap backing
    /// descriptors lazily only if the turn spills (`osh exec`).
    pub fn begin_agent_capture(&mut self, cap_out: Option<Fd>, cap_err: Option<Fd>) {
        let lazy_own_caps = cap_out.is_none() || cap_err.is_none();
        self.agent_capture.active = true;
        self.agent_capture.spilled = false;
        self.agent_capture.stdio_dirty = false;
        self.agent_capture.lazy_own_caps = lazy_own_caps;
        self.agent_capture.cap_out = cap_out;
        self.agent_capture.cap_err = cap_err;
        self.agent_capture.saved_out = None;
        self.agent_capture.saved_err = None;
        self.agent_capture.out_buf.clear();
        self.agent_capture.err_buf.clear();
    }

    /// Flushes any inline stdout/stderr buffers to backing descriptors and marks the turn spilled.
    ///
    /// No-op when capture is inactive or already spilled.
    pub fn spill_agent_capture(&mut self) {
        if !self.agent_capture.active || self.agent_capture.spilled {
            return;
        }
        // Mark spilled before any FD operations to prevent recursive re-entry.
        self.agent_capture.spilled = true;
        if self.agent_capture.lazy_own_caps {
            let saved_out = raw_dup_high_cloexec(Fd::STDOUT);
            let saved_err = raw_dup_high_cloexec(Fd::STDERR);
            let cap_out = self.create_anon_capture_fd().ok();
            let cap_err = if cap_out.is_some() {
                self.create_anon_capture_fd().ok()
            } else {
                None
            };
            if let (Some(co), Some(ce)) = (cap_out, cap_err) {
                self.agent_capture.saved_out = saved_out;
                self.agent_capture.saved_err = saved_err;
                self.agent_capture.cap_out = Some(co);
                self.agent_capture.cap_err = Some(ce);
                raw_dup2(co, Fd::STDOUT);
                raw_dup2(ce, Fd::STDERR);
            } else {
                if let Some(fd) = cap_out {
                    raw_close(fd);
                }
                if let Some(fd) = saved_out {
                    raw_close(fd);
                }
                if let Some(fd) = saved_err {
                    raw_close(fd);
                }
                self.agent_capture.out_buf.clear();
                self.agent_capture.err_buf.clear();
                return;
            }
        }
        let out_buf = std::mem::take(&mut self.agent_capture.out_buf);
        let err_buf = std::mem::take(&mut self.agent_capture.err_buf);
        if let Some(fd) = self.agent_capture.cap_out {
            raw_write_all(fd, &out_buf);
        }
        if let Some(fd) = self.agent_capture.cap_err {
            raw_write_all(fd, &err_buf);
        }
        self.agent_capture.out_buf = out_buf;
        self.agent_capture.err_buf = err_buf;
        self.agent_capture.out_buf.clear();
        self.agent_capture.err_buf.clear();
    }

    /// Ends the current capture turn, restoring FD 1/2 if lazy backing descriptors were installed.
    pub fn finish_agent_capture(&mut self) -> AgentCaptureOutcome {
        let spilled = self.agent_capture.spilled;
        let stdio_dirty = self.agent_capture.stdio_dirty;
        let lazy_caps = if self.agent_capture.lazy_own_caps && spilled {
            if let Some(saved) = self.agent_capture.saved_out.take() {
                raw_dup2(saved, Fd::STDOUT);
                raw_close(saved);
            }
            if let Some(saved) = self.agent_capture.saved_err.take() {
                raw_dup2(saved, Fd::STDERR);
                raw_close(saved);
            }
            match (
                self.agent_capture.cap_out.take(),
                self.agent_capture.cap_err.take(),
            ) {
                (Some(co), Some(ce)) => Some((co, ce)),
                (Some(co), None) => {
                    raw_close(co);
                    None
                }
                (None, Some(ce)) => {
                    raw_close(ce);
                    None
                }
                (None, None) => None,
            }
        } else {
            self.agent_capture.saved_out = None;
            self.agent_capture.saved_err = None;
            self.agent_capture.cap_out = None;
            self.agent_capture.cap_err = None;
            None
        };
        self.agent_capture.active = false;
        self.agent_capture.spilled = false;
        self.agent_capture.stdio_dirty = false;
        self.agent_capture.lazy_own_caps = false;
        AgentCaptureOutcome {
            spilled,
            stdio_dirty,
            lazy_caps,
            out_buf: std::mem::take(&mut self.agent_capture.out_buf),
            err_buf: std::mem::take(&mut self.agent_capture.err_buf),
        }
    }

    /// Returns inline capture buffers to reuse heap capacity across turns (capped at 256 KiB).
    pub fn restore_agent_capture_bufs(&mut self, mut out_buf: Vec<u8>, mut err_buf: Vec<u8>) {
        out_buf.clear();
        err_buf.clear();
        if out_buf.capacity() > RETAIN_CAP_LIMIT {
            out_buf.shrink_to(RETAIN_CAP_LIMIT);
        }
        if err_buf.capacity() > RETAIN_CAP_LIMIT {
            err_buf.shrink_to(RETAIN_CAP_LIMIT);
        }
        self.agent_capture.out_buf = out_buf;
        self.agent_capture.err_buf = err_buf;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SeekWhence;
    use crate::types::{FdIo, FsOps};
    use osh_core::NulFreeBytes;

    fn read_all(world: &mut UnixWorld, fd: Fd) -> Vec<u8> {
        let len = world.seek_fd(fd, 0, SeekWhence::End).expect("seek end") as usize;
        world.seek_fd(fd, 0, SeekWhence::Start).expect("seek start");
        let mut buf = vec![0u8; len];
        let mut off = 0;
        while off < len {
            let n = world.read_fd(fd, &mut buf[off..]).expect("read");
            if n == 0 {
                break;
            }
            off += n;
        }
        buf.truncate(off);
        buf
    }

    #[test]
    fn inline_capture_buffers_and_reuses_capacity() {
        let mut world = UnixWorld::new();
        let co = world.create_anon_capture_fd().expect("cap out");
        let ce = world.create_anon_capture_fd().expect("cap err");
        world.begin_agent_capture(Some(co), Some(ce));
        assert_eq!(world.write_fd(Fd::STDOUT, b"hello ").expect("out"), 6);
        assert_eq!(world.write_fd(Fd::STDOUT, b"world").expect("out"), 5);
        assert_eq!(world.write_fd(Fd::STDERR, b"warn").expect("err"), 4);
        let outcome = world.finish_agent_capture();
        assert!(!outcome.spilled);
        assert!(!outcome.stdio_dirty);
        assert!(outcome.lazy_caps.is_none());
        assert_eq!(outcome.out_buf, b"hello world");
        assert_eq!(outcome.err_buf, b"warn");
        world.restore_agent_capture_bufs(outcome.out_buf, outcome.err_buf);
        assert!(world.agent_capture.out_buf.capacity() >= 11);
        world.close_fd(co).expect("close co");
        world.close_fd(ce).expect("close ce");
    }

    #[test]
    fn exceeding_inline_limit_spills_to_backing_fds() {
        let mut world = UnixWorld::new();
        let co = world.create_anon_capture_fd().expect("cap out");
        let ce = world.create_anon_capture_fd().expect("cap err");
        let saved_out = world
            .dup_high_cloexec(Fd::STDOUT, Fd::new(10).expect("fd"))
            .expect("save out");
        let saved_err = world
            .dup_high_cloexec(Fd::STDERR, Fd::new(10).expect("fd"))
            .expect("save err");
        world.dup2(co, Fd::STDOUT).expect("bind out");
        world.dup2(ce, Fd::STDERR).expect("bind err");

        world.begin_agent_capture(Some(co), Some(ce));
        assert_eq!(world.write_fd(Fd::STDOUT, b"head:").expect("head"), 5);
        let big = vec![b'x'; MAX_INLINE_CAPTURE];
        assert_eq!(
            world.write_fd(Fd::STDOUT, &big).expect("big"),
            MAX_INLINE_CAPTURE
        );
        assert_eq!(world.write_fd(Fd::STDERR, b"err!").expect("err"), 4);
        let outcome = world.finish_agent_capture();
        assert!(outcome.spilled);
        assert!(!outcome.stdio_dirty);
        assert!(outcome.out_buf.is_empty());

        world.dup2(saved_out, Fd::STDOUT).expect("restore out");
        world.dup2(saved_err, Fd::STDERR).expect("restore err");
        world.close_fd(saved_out).expect("close saved out");
        world.close_fd(saved_err).expect("close saved err");

        let got_out = read_all(&mut world, co);
        assert_eq!(got_out.len(), 5 + MAX_INLINE_CAPTURE);
        assert_eq!(&got_out[..5], b"head:");
        assert_eq!(read_all(&mut world, ce), b"err!");
        world.close_fd(co).expect("close co");
        world.close_fd(ce).expect("close ce");
    }

    #[test]
    fn dup2_and_close_spill_and_mark_stdio_dirty() {
        let mut world = UnixWorld::new();
        world.begin_agent_capture(None, None);
        assert_eq!(world.write_fd(Fd::STDOUT, b"before").expect("before"), 6);
        let devnull = world
            .open_fd(
                &NulFreeBytes::new(b"/dev/null").expect("devnull"),
                crate::types::OpenFlags::WRITE_TRUNC,
                0o666,
            )
            .expect("open devnull");
        world.dup2(devnull, Fd::STDOUT).expect("dup2 devnull -> 1");
        world.close_fd(devnull).expect("close devnull");
        let outcome = world.finish_agent_capture();
        assert!(outcome.spilled);
        assert!(outcome.stdio_dirty);
        let (co, ce) = outcome.lazy_caps.expect("lazy caps");
        assert_eq!(read_all(&mut world, co), b"before");
        assert!(read_all(&mut world, ce).is_empty());
        world.close_fd(co).expect("close co");
        world.close_fd(ce).expect("close ce");
    }

    #[test]
    fn lazy_capture_without_spill_creates_no_fds() {
        let mut world = UnixWorld::new();
        world.begin_agent_capture(None, None);
        assert_eq!(world.write_fd(Fd::STDOUT, b"fast").expect("fast"), 4);
        let outcome = world.finish_agent_capture();
        assert!(!outcome.spilled);
        assert!(outcome.lazy_caps.is_none());
        assert_eq!(outcome.out_buf, b"fast");
    }

    #[test]
    fn cwd_epoch_increments_on_successful_chdir() {
        let mut world = UnixWorld::new();
        let e0 = world.cwd_epoch();
        let cur = world.getcwd().expect("getcwd");
        world.chdir(&cur).expect("chdir self");
        assert_eq!(world.cwd_epoch(), e0.wrapping_add(1));
        let bogus = NulFreeBytes::new(b"/nonexistent_osh_cwd_epoch_check").expect("nfb");
        assert!(world.chdir(&bogus).is_err());
        assert_eq!(world.cwd_epoch(), e0.wrapping_add(1));
    }

    #[test]
    fn nested_inproc_stdout_capture_does_not_spill_agent_capture() {
        let mut world = UnixWorld::new();
        world.begin_agent_capture(None, None);
        assert_eq!(world.write_fd(Fd::STDOUT, b"outer:").expect("outer"), 6);

        assert!(world.begin_inproc_stdout_capture());
        assert_eq!(world.write_fd(Fd::STDOUT, b"inner1:").expect("in1"), 7);
        assert!(world.begin_inproc_stdout_capture());
        assert_eq!(world.write_fd(Fd::STDOUT, b"leaf").expect("leaf"), 4);
        assert_eq!(world.finish_inproc_stdout_capture(), b"leaf");
        assert_eq!(world.write_fd(Fd::STDOUT, b"tail").expect("tail"), 4);
        // Stderr still routes to outer agent capture while stdout is captured in-process.
        assert_eq!(world.write_fd(Fd::STDERR, b"warn").expect("warn"), 4);
        assert_eq!(world.finish_inproc_stdout_capture(), b"inner1:tail");

        assert_eq!(world.write_fd(Fd::STDOUT, b"after").expect("after"), 5);
        let outcome = world.finish_agent_capture();
        assert!(!outcome.spilled);
        assert!(!outcome.stdio_dirty);
        assert!(outcome.lazy_caps.is_none());
        assert_eq!(outcome.out_buf, b"outer:after");
        assert_eq!(outcome.err_buf, b"warn");
    }
}
