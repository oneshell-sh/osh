//! Persistent per-FD seekable read buffer for accelerating line-oriented `read`.

use osh_core::Fd;

use crate::types::SysError;

const BUF_CAP: usize = 8192;

#[derive(Debug)]
struct FdReadBuf {
    fd: i32,
    buf: Box<[u8; BUF_CAP]>,
    pos: usize,
    len: usize,
}

/// Caches buffered reads on seekable file descriptors so repeated single-line `read` calls
/// avoid per-line `lseek` rewinds. Callers MUST flush entries before raw fd ops, `dup`, `poll`,
/// `fork`, or `spawn`.
#[derive(Debug, Default)]
pub(crate) struct SeekableReadBufCache {
    entries: Vec<FdReadBuf>,
}

impl SeekableReadBufCache {
    #[inline]
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// Reads up to `delim` from `fd`, caching unread bytes if `fd` is seekable.
    ///
    /// Returns:
    /// - `Ok(None)` when `fd` is not seekable (caller must use unbuffered reads).
    /// - `Ok(Some(false))` when `delim` was found and consumed.
    /// - `Ok(Some(true))` when EOF was reached before `delim`.
    pub(crate) fn read_until_byte<S, R>(
        &mut self,
        fd: Fd,
        delim: u8,
        raw: bool,
        out: &mut Vec<u8>,
        mut probe_seekable: S,
        mut refill: R,
    ) -> Result<Option<bool>, SysError>
    where
        S: FnMut(Fd) -> Result<bool, SysError>,
        R: FnMut(Fd, &mut [u8]) -> Result<usize, SysError>,
    {
        let raw_fd = fd.as_raw();
        let idx = match self.entries.iter().position(|e| e.fd == raw_fd) {
            Some(i) => i,
            None => {
                if !probe_seekable(fd)? {
                    return Ok(None);
                }
                self.entries.push(FdReadBuf {
                    fd: raw_fd,
                    buf: Box::new([0u8; BUF_CAP]),
                    pos: 0,
                    len: 0,
                });
                self.entries.len() - 1
            }
        };

        let entry = &mut self.entries[idx];
        let mut escaped = false;
        loop {
            if entry.pos == entry.len {
                let n = refill(fd, &mut entry.buf[..])?;
                if n == 0 {
                    return Ok(Some(true));
                }
                entry.pos = 0;
                entry.len = n;
            }
            let chunk = &entry.buf[entry.pos..entry.len];
            if raw {
                if let Some(rel) = chunk.iter().position(|&b| b == delim) {
                    out.extend_from_slice(&chunk[..rel]);
                    entry.pos += rel + 1;
                    return Ok(Some(false));
                }
                out.extend_from_slice(chunk);
                entry.pos = entry.len;
                continue;
            }
            let mut i = 0usize;
            while i < chunk.len() {
                if escaped {
                    let b = chunk[i];
                    escaped = false;
                    if b != b'\n' {
                        out.push(b);
                    }
                    i += 1;
                    continue;
                }
                let start = i;
                while i < chunk.len() && chunk[i] != b'\\' && chunk[i] != delim {
                    i += 1;
                }
                if i > start {
                    out.extend_from_slice(&chunk[start..i]);
                }
                if i == chunk.len() {
                    break;
                }
                if chunk[i] == delim {
                    entry.pos += i + 1;
                    return Ok(Some(false));
                }
                // chunk[i] == b'\\'
                escaped = true;
                i += 1;
            }
            entry.pos = entry.len;
        }
    }

    /// Drops the cached buffer for `fd`, rewinding any unread bytes via `seek_rel`.
    #[inline]
    pub(crate) fn flush_fd<S: FnMut(Fd, i64)>(&mut self, fd: Fd, mut seek_rel: S) {
        if self.entries.is_empty() {
            return;
        }
        let raw_fd = fd.as_raw();
        if let Some(idx) = self.entries.iter().position(|e| e.fd == raw_fd) {
            let entry = self.entries.swap_remove(idx);
            if entry.len > entry.pos {
                let rewind = -((entry.len - entry.pos) as i64);
                seek_rel(fd, rewind);
            }
        }
    }

    /// Drops all cached buffers, rewinding every descriptor with unread bytes.
    #[inline]
    pub(crate) fn flush_all<S: FnMut(Fd, i64)>(&mut self, mut seek_rel: S) {
        if self.entries.is_empty() {
            return;
        }
        for entry in self.entries.drain(..) {
            if entry.len > entry.pos
                && let Ok(fd) = Fd::new(entry.fd)
            {
                let rewind = -((entry.len - entry.pos) as i64);
                seek_rel(fd, rewind);
            }
        }
    }

    #[inline]
    pub(crate) fn unix_flush_fd(&mut self, fd: Fd) {
        self.flush_fd(fd, unix_seek_rel_quiet);
    }

    #[inline]
    pub(crate) fn unix_flush_all(&mut self) {
        self.flush_all(unix_seek_rel_quiet);
    }

    pub(crate) fn unix_read_until_byte(
        &mut self,
        fd: Fd,
        delim: u8,
        raw: bool,
        out: &mut Vec<u8>,
    ) -> Result<Option<bool>, SysError> {
        self.read_until_byte(
            fd,
            delim,
            raw,
            out,
            |f| {
                // SAFETY: `lseek(fd, 0, SEEK_CUR)` probes seekability without moving offset.
                let rc = unsafe { libc::lseek(f.as_raw(), 0, libc::SEEK_CUR) };
                if rc >= 0 {
                    Ok(true)
                } else {
                    let err = SysError::last_os_error("lseek");
                    if err.errno() == libc::ESPIPE {
                        Ok(false)
                    } else {
                        Err(err)
                    }
                }
            },
            |f, dst| loop {
                // SAFETY: `dst` is a valid writable byte slice of length `dst.len()`.
                let n = unsafe {
                    libc::read(
                        f.as_raw(),
                        dst.as_mut_ptr().cast::<libc::c_void>(),
                        dst.len(),
                    )
                };
                if n >= 0 {
                    return Ok(n as usize);
                }
                let err = SysError::last_os_error("read");
                if !err.is_interrupted() {
                    return Err(err);
                }
            },
        )
    }
}

impl Drop for SeekableReadBufCache {
    fn drop(&mut self) {
        self.unix_flush_all();
    }
}

#[inline]
fn unix_seek_rel_quiet(fd: Fd, delta: i64) {
    // SAFETY: `lseek` operates solely on the OS fd table entry.
    unsafe {
        let _ = libc::lseek(fd.as_raw(), delta, libc::SEEK_CUR);
    }
}
