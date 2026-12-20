//! What every user of an [`OsWorld`] needs.

use osh_core::{Fd, SmallBytes};

use crate::{OsWorld, SysError};

/// Writes every byte in `buf` to `fd`, retrying on `EINTR`.
///
/// # Errors
///
/// Returns the [`SysError`] of the write that failed.
pub fn write_all_fd<W: OsWorld>(world: &mut W, fd: Fd, mut buf: &[u8]) -> Result<(), SysError> {
    while !buf.is_empty() {
        match world.write_fd(fd, buf) {
            Ok(0) => return Err(SysError::broken_pipe("write_fd")),
            Ok(n) => buf = &buf[n..],
            Err(err) if err.is_interrupted() => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Returns `raw` as an absolute path without `.` and `..`, read from the current directory.
#[must_use]
pub fn absolutize_path<W: OsWorld>(world: &W, raw: &[u8]) -> SmallBytes {
    let full = if raw.starts_with(b"/") {
        raw.to_vec()
    } else {
        let mut cwd = world
            .getcwd()
            .map(|c| c.as_bytes().to_vec())
            .unwrap_or_else(|_| b"/".to_vec());
        if !cwd.ends_with(b"/") {
            cwd.push(b'/');
        }
        cwd.extend_from_slice(raw);
        cwd
    };
    let mut comps: Vec<&[u8]> = Vec::new();
    for seg in full.split(|&b| b == b'/') {
        match seg {
            b"" | b"." => {}
            b".." => {
                comps.pop();
            }
            other => comps.push(other),
        }
    }
    let mut out = Vec::new();
    if comps.is_empty() {
        out.push(b'/');
    } else {
        for c in comps {
            out.push(b'/');
            out.extend_from_slice(c);
        }
    }
    SmallBytes::from(out)
}
