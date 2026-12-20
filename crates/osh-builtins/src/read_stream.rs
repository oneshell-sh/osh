//! Byte- and character-stream helpers for the `read` builtin.

use osh_core::{Fd, SmallBytes};
use osh_state::ShellState;
use osh_sys::{OsWorld, SysError};

const READ_SCRATCH_MAX_CAP: usize = 65_536;

#[inline]
pub(crate) fn restore_read_scratch(state: &mut ShellState, mut buf: Vec<u8>) {
    if buf.capacity() > READ_SCRATCH_MAX_CAP {
        buf = Vec::new();
    }
    state.read_scratch = buf;
}

pub(crate) fn is_timeout_arg(raw: &[u8]) -> bool {
    if raw.is_empty() {
        return false;
    }
    let Ok(s) = std::str::from_utf8(raw) else {
        return false;
    };
    s.parse::<f64>().is_ok()
}

pub(crate) fn parse_bash_timeout_ms(raw: &[u8]) -> Option<i32> {
    let s = std::str::from_utf8(raw).ok()?.trim();
    if s.is_empty() {
        return None;
    }
    let secs: f64 = s.parse().ok()?;
    if !secs.is_finite() || secs < 0.0 {
        return None;
    }
    if secs == 0.0 {
        return Some(0);
    }
    let ms = (secs * 1000.0).ceil();
    Some(if ms >= f64::from(i32::MAX) {
        i32::MAX
    } else {
        ms as i32
    })
}

pub(crate) fn parse_timeout_ms(raw: &[u8]) -> i32 {
    let Ok(s) = std::str::from_utf8(raw) else {
        return 0;
    };
    let Ok(secs) = s.trim().parse::<f64>() else {
        return 0;
    };
    if !secs.is_finite() || secs <= 0.0 {
        return 0;
    }
    let ms = (secs * 1000.0).ceil();
    if ms >= f64::from(i32::MAX) {
        i32::MAX
    } else {
        ms as i32
    }
}

pub(crate) fn first_delim_unit(dbytes: &[u8], utf8: bool) -> SmallBytes {
    if dbytes.is_empty() {
        return SmallBytes::from_slice(&[0]);
    }
    if utf8
        && let Ok(s) = std::str::from_utf8(dbytes)
        && let Some(ch) = s.chars().next()
    {
        return SmallBytes::from_slice(&dbytes[..ch.len_utf8()]);
    }
    SmallBytes::from_slice(&dbytes[..1])
}

fn utf8_seq_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if (first & 0xe0) == 0xc0 {
        2
    } else if (first & 0xf0) == 0xe0 {
        3
    } else if (first & 0xf8) == 0xf0 {
        4
    } else {
        1
    }
}

pub(crate) fn read_one_char<W: OsWorld>(
    world: &mut W,
    fd: Fd,
    utf8: bool,
) -> Result<(Vec<u8>, bool), SysError> {
    let mut byte = [0u8; 1];
    let first = loop {
        match world.read_fd(fd, &mut byte) {
            Ok(0) => return Ok((Vec::new(), true)),
            Ok(_) => break byte[0],
            Err(e) if e.is_interrupted() => continue,
            Err(e) => return Err(e),
        }
    };
    let mut out = vec![first];
    if utf8 {
        let want = utf8_seq_len(first);
        for _ in 1..want {
            loop {
                match world.read_fd(fd, &mut byte) {
                    Ok(0) => return Ok((out, false)),
                    Ok(_) => {
                        out.push(byte[0]);
                        break;
                    }
                    Err(e) if e.is_interrupted() => continue,
                    Err(e) => return Err(e),
                }
            }
        }
    }
    Ok((out, false))
}

pub(crate) fn read_n_chars<W: OsWorld>(
    world: &mut W,
    fd: Fd,
    count: usize,
    utf8: bool,
    delim: Option<&[u8]>,
    raw: bool,
    mut escaped: Option<&mut Vec<bool>>,
) -> Result<(Vec<u8>, bool), SysError> {
    let mut out = Vec::with_capacity(count);
    let mut chars_read = 0usize;
    while chars_read < count {
        let (ch, hit_eof) = read_one_char(world, fd, utf8)?;
        if hit_eof {
            return Ok((out, true));
        }
        if !raw && ch.as_slice() == b"\\" {
            let (next, next_eof) = read_one_char(world, fd, utf8)?;
            if next_eof {
                return Ok((out, true));
            }
            if next.as_slice() == b"\n" {
                continue;
            }
            if let Some(mask) = escaped.as_deref_mut() {
                mask.resize(out.len() + next.len(), true);
            }
            out.extend_from_slice(&next);
            chars_read += 1;
            continue;
        }
        if let Some(d) = delim
            && !d.is_empty()
            && ch.as_slice() == d
        {
            return Ok((out, false));
        }
        if let Some(mask) = escaped.as_deref_mut() {
            mask.resize(out.len() + ch.len(), false);
        }
        out.extend_from_slice(&ch);
        chars_read += 1;
    }
    Ok((out, false))
}

pub(crate) fn read_until_byte_into<W: OsWorld>(
    world: &mut W,
    fd: Fd,
    delim: u8,
    raw: bool,
    out: &mut Vec<u8>,
    mut escaped_mask: Option<&mut Vec<bool>>,
) -> Result<bool, SysError> {
    if escaped_mask.is_none()
        && let Some(hit_eof) = world.read_until_byte_buffered(fd, delim, raw, out)?
    {
        return Ok(hit_eof);
    }
    if world.seek_fd_rel(fd, 0).is_ok() {
        return read_until_delim_seekable_into(world, fd, delim, raw, out, escaped_mask);
    }
    let mut byte = [0u8; 1];
    let mut escaped = false;
    loop {
        match world.read_fd(fd, &mut byte) {
            Ok(0) => return Ok(true),
            Ok(_) => {
                let b = byte[0];
                if escaped {
                    escaped = false;
                    if b != b'\n' {
                        out.push(b);
                        if let Some(mask) = escaped_mask.as_deref_mut() {
                            mask.push(true);
                        }
                    }
                    continue;
                }
                if !raw && b == b'\\' {
                    escaped = true;
                    continue;
                }
                if b == delim {
                    return Ok(false);
                }
                out.push(b);
                if let Some(mask) = escaped_mask.as_deref_mut() {
                    mask.push(false);
                }
            }
            Err(e) if e.is_interrupted() => continue,
            Err(e) => return Err(e),
        }
    }
}

pub(crate) fn read_until_delim<W: OsWorld>(
    world: &mut W,
    fd: Fd,
    delim: &[u8],
    raw: bool,
    mut escaped_mask: Option<&mut Vec<bool>>,
) -> Result<(Vec<u8>, bool), SysError> {
    if delim.len() == 1 {
        let mut buf = Vec::new();
        let hit_eof = read_until_byte_into(world, fd, delim[0], raw, &mut buf, escaped_mask)?;
        return Ok((buf, hit_eof));
    }
    let mut out = Vec::new();
    let mut byte = [0u8; 1];
    let mut escaped = false;
    loop {
        match world.read_fd(fd, &mut byte) {
            Ok(0) => return Ok((out, true)),
            Ok(_) => {
                let b = byte[0];
                if escaped {
                    escaped = false;
                    if b != b'\n' {
                        out.push(b);
                        if let Some(mask) = escaped_mask.as_deref_mut() {
                            mask.push(true);
                        }
                    }
                    continue;
                }
                if !raw && b == b'\\' {
                    escaped = true;
                    continue;
                }
                out.push(b);
                if let Some(mask) = escaped_mask.as_deref_mut() {
                    mask.push(false);
                }
                if !delim.is_empty() && out.ends_with(delim) {
                    out.truncate(out.len() - delim.len());
                    if let Some(mask) = escaped_mask.as_deref_mut() {
                        mask.truncate(out.len());
                    }
                    return Ok((out, false));
                }
            }
            Err(e) if e.is_interrupted() => continue,
            Err(e) => return Err(e),
        }
    }
}

fn read_until_delim_seekable_into<W: OsWorld>(
    world: &mut W,
    fd: Fd,
    delim: u8,
    raw: bool,
    out: &mut Vec<u8>,
    mut escaped_mask: Option<&mut Vec<bool>>,
) -> Result<bool, SysError> {
    let mut buf = [0u8; 4096];
    let mut escaped = false;
    loop {
        let n = match world.read_fd(fd, &mut buf) {
            Ok(0) => return Ok(true),
            Ok(n) => n,
            Err(e) if e.is_interrupted() => continue,
            Err(e) => return Err(e),
        };
        let chunk = &buf[..n];
        if raw {
            if let Some(pos) = chunk.iter().position(|&b| b == delim) {
                out.extend_from_slice(&chunk[..pos]);
                let unread = n - (pos + 1);
                if unread > 0 {
                    let _ = world.seek_fd_rel(fd, -(unread as i64));
                }
                return Ok(false);
            }
            out.extend_from_slice(chunk);
            continue;
        }
        for (idx, &b) in chunk.iter().enumerate() {
            if escaped {
                escaped = false;
                if b != b'\n' {
                    out.push(b);
                    if let Some(mask) = escaped_mask.as_deref_mut() {
                        mask.push(true);
                    }
                }
                continue;
            }
            if b == b'\\' {
                escaped = true;
                continue;
            }
            if b == delim {
                let unread = n - (idx + 1);
                if unread > 0 {
                    let _ = world.seek_fd_rel(fd, -(unread as i64));
                }
                return Ok(false);
            }
            out.push(b);
            if let Some(mask) = escaped_mask.as_deref_mut() {
                mask.push(false);
            }
        }
    }
}
