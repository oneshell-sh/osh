//! Byte- and character-stream helpers for the `read` builtin.

use osh_core::{Fd, SmallBytes};
use osh_state::ShellState;
use osh_sys::{CtypeLocale, MbStep, OsWorld, SavedTermios, SysError, write_all_fd};

use crate::util::get_var_scalar;

pub(crate) fn ctype_locale(state: &ShellState) -> CtypeLocale {
    if !state.core.options.get(osh_core::OptId::Multibyte) {
        return CtypeLocale::single_byte();
    }
    if state.is_utf8_locale() {
        return CtypeLocale::utf8();
    }
    let lc = [b"LC_ALL".as_slice(), b"LC_CTYPE", b"LANG"]
        .into_iter()
        .find_map(|name| get_var_scalar(state, name).filter(|v| !v.is_empty()));
    CtypeLocale::from_name(true, lc.as_ref().map(SmallBytes::as_bytes))
}

const READ_SCRATCH_MAX_CAP: usize = 65_536;

#[inline]
pub(crate) fn restore_read_scratch(state: &mut ShellState, mut buf: Vec<u8>) {
    if buf.capacity() > READ_SCRATCH_MAX_CAP {
        buf = Vec::new();
    }
    state.core.read_scratch = buf;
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

pub(crate) fn first_delim_unit(dbytes: &[u8], locale: &CtypeLocale) -> SmallBytes {
    if dbytes.is_empty() {
        return SmallBytes::from_slice(&[0]);
    }
    let len = locale.char_len(dbytes).max(1);
    SmallBytes::from_slice(&dbytes[..len])
}

fn read_byte_raw<W: OsWorld>(world: &mut W, fd: Fd) -> Result<Option<u8>, SysError> {
    let mut byte = [0u8; 1];
    loop {
        match world.read_fd(fd, &mut byte) {
            Ok(0) => return Ok(None),
            Ok(_) => return Ok(Some(byte[0])),
            Err(e) if e.is_interrupted() => continue,
            Err(e) => return Err(e),
        }
    }
}

pub(crate) fn read_one_char<W: OsWorld>(
    world: &mut W,
    fd: Fd,
    locale: &CtypeLocale,
) -> Result<(Vec<u8>, bool), SysError> {
    let mut pending = Vec::new();
    let res = read_one_char_buffered(world, fd, locale, &mut pending)?;
    if !pending.is_empty() {
        let _ = world.seek_fd_rel(fd, -(pending.len() as i64));
    }
    Ok(res)
}

fn read_one_char_buffered<W: OsWorld>(
    world: &mut W,
    fd: Fd,
    locale: &CtypeLocale,
    pending: &mut Vec<u8>,
) -> Result<(Vec<u8>, bool), SysError> {
    if pending.is_empty() {
        let Some(first) = read_byte_raw(world, fd)? else {
            return Ok((Vec::new(), true));
        };
        pending.push(first);
    }
    if locale.is_single_byte() {
        let b = pending.remove(0);
        return Ok((vec![b], false));
    }
    loop {
        match locale.step_prefix(pending) {
            MbStep::Complete(len) => {
                let ch = pending.drain(..len).collect();
                return Ok((ch, false));
            }
            MbStep::Invalid => {
                let b = pending.remove(0);
                return Ok((vec![b], false));
            }
            MbStep::Incomplete => {
                if pending.len() >= 16 {
                    let b = pending.remove(0);
                    return Ok((vec![b], false));
                }
                let Some(next) = read_byte_raw(world, fd)? else {
                    let rest = std::mem::take(pending);
                    return Ok((rest, false));
                };
                pending.push(next);
            }
        }
    }
}

pub(crate) fn read_n_chars<W: OsWorld>(
    world: &mut W,
    fd: Fd,
    count: usize,
    locale: &CtypeLocale,
    delim: Option<&[u8]>,
    raw: bool,
    mut escaped: Option<&mut Vec<bool>>,
) -> Result<(Vec<u8>, bool), SysError> {
    let mut out = Vec::with_capacity(count);
    let mut pending = Vec::new();
    let mut chars_read = 0usize;
    let mut hit_eof_ret = false;
    while chars_read < count {
        let (ch, hit_eof) = read_one_char_buffered(world, fd, locale, &mut pending)?;
        if hit_eof {
            hit_eof_ret = true;
            break;
        }
        if !raw && ch.as_slice() == b"\\" {
            let (next, next_eof) = read_one_char_buffered(world, fd, locale, &mut pending)?;
            if next_eof {
                hit_eof_ret = true;
                break;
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
            break;
        }
        if let Some(mask) = escaped.as_deref_mut() {
            mask.resize(out.len() + ch.len(), false);
        }
        out.extend_from_slice(&ch);
        chars_read += 1;
    }
    if !pending.is_empty() {
        let _ = world.seek_fd_rel(fd, -(pending.len() as i64));
    }
    Ok((out, hit_eof_ret))
}

pub(crate) fn read_until_byte_into<W: OsWorld>(
    world: &mut W,
    fd: Fd,
    delim: u8,
    raw: bool,
    locale: &CtypeLocale,
    out: &mut Vec<u8>,
    mut escaped_mask: Option<&mut Vec<bool>>,
) -> Result<bool, SysError> {
    if escaped_mask.is_none()
        && !locale.is_multibyte_non_utf8()
        && let Some(hit_eof) = world.read_until_byte_buffered(fd, delim, raw, out)?
    {
        return Ok(hit_eof);
    }
    let seekable = world.seek_fd_rel(fd, 0).is_ok();
    if locale.is_multibyte_non_utf8() {
        return read_until_byte_multibyte_into(
            world,
            fd,
            delim,
            raw,
            locale,
            seekable,
            out,
            escaped_mask,
        );
    }
    if seekable {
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

#[allow(
    clippy::too_many_arguments,
    reason = "multibyte stream reader forwards the read_until_byte_into parameters"
)]
fn read_until_byte_multibyte_into<W: OsWorld>(
    world: &mut W,
    fd: Fd,
    delim: u8,
    raw: bool,
    locale: &CtypeLocale,
    seekable: bool,
    out: &mut Vec<u8>,
    mut escaped_mask: Option<&mut Vec<bool>>,
) -> Result<bool, SysError> {
    let mut pending = [0u8; 16];
    let mut plen = 0usize;
    let mut escaped = false;

    let mut drain_pending =
        |pending: &mut [u8; 16], plen: &mut usize, force_one: bool| -> Option<usize> {
            while *plen > 0 {
                let step = if *plen >= pending.len() || force_one {
                    match locale.step_prefix(&pending[..*plen]) {
                        MbStep::Complete(n) => MbStep::Complete(n),
                        MbStep::Invalid | MbStep::Incomplete => MbStep::Invalid,
                    }
                } else {
                    locale.step_prefix(&pending[..*plen])
                };
                let clen = match step {
                    MbStep::Incomplete => return None,
                    MbStep::Complete(n) => n,
                    MbStep::Invalid => 1,
                };
                let ch = &pending[..clen];
                let hit_delim = if escaped {
                    escaped = false;
                    if ch != b"\n" {
                        out.extend_from_slice(ch);
                        if let Some(mask) = escaped_mask.as_deref_mut() {
                            mask.resize(out.len(), true);
                        }
                    }
                    false
                } else if !raw && ch == b"\\" {
                    escaped = true;
                    false
                } else if ch.len() == 1 && ch[0] == delim {
                    true
                } else {
                    out.extend_from_slice(ch);
                    if let Some(mask) = escaped_mask.as_deref_mut() {
                        mask.resize(out.len(), false);
                    }
                    false
                };
                pending.copy_within(clen..*plen, 0);
                *plen -= clen;
                if hit_delim {
                    return Some(*plen);
                }
            }
            None
        };

    if seekable {
        let mut buf = [0u8; 4096];
        loop {
            let n = match world.read_fd(fd, &mut buf) {
                Ok(0) => {
                    if let Some(rem) = drain_pending(&mut pending, &mut plen, true) {
                        if rem > 0 {
                            let _ = world.seek_fd_rel(fd, -(rem as i64));
                        }
                        return Ok(false);
                    }
                    return Ok(true);
                }
                Ok(n) => n,
                Err(e) if e.is_interrupted() => continue,
                Err(e) => return Err(e),
            };
            for (idx, &b) in buf[..n].iter().enumerate() {
                pending[plen] = b;
                plen += 1;
                if let Some(rem) = drain_pending(&mut pending, &mut plen, false) {
                    let unread = (n - (idx + 1)) + rem;
                    if unread > 0 {
                        let _ = world.seek_fd_rel(fd, -(unread as i64));
                    }
                    return Ok(false);
                }
            }
        }
    } else {
        loop {
            let Some(b) = read_byte_raw(world, fd)? else {
                return Ok(drain_pending(&mut pending, &mut plen, true).is_none());
            };
            pending[plen] = b;
            plen += 1;
            if drain_pending(&mut pending, &mut plen, false).is_some() {
                return Ok(false);
            }
        }
    }
}

pub(crate) fn read_until_delim<W: OsWorld>(
    world: &mut W,
    fd: Fd,
    delim: &[u8],
    raw: bool,
    locale: &CtypeLocale,
    mut escaped_mask: Option<&mut Vec<bool>>,
) -> Result<(Vec<u8>, bool), SysError> {
    if delim.len() == 1 {
        let mut buf = Vec::new();
        let hit_eof =
            read_until_byte_into(world, fd, delim[0], raw, locale, &mut buf, escaped_mask)?;
        return Ok((buf, hit_eof));
    }
    let mut out = Vec::new();
    let mut pending = Vec::new();
    loop {
        let (ch, hit_eof) = read_one_char_buffered(world, fd, locale, &mut pending)?;
        if hit_eof {
            return Ok((out, true));
        }
        if !raw && ch.as_slice() == b"\\" {
            let (next, next_eof) = read_one_char_buffered(world, fd, locale, &mut pending)?;
            if next_eof {
                return Ok((out, true));
            }
            if next.as_slice() == b"\n" {
                continue;
            }
            if let Some(mask) = escaped_mask.as_deref_mut() {
                mask.resize(out.len() + next.len(), true);
            }
            out.extend_from_slice(&next);
            continue;
        }
        if !delim.is_empty() && ch.as_slice() == delim {
            if !pending.is_empty() {
                let _ = world.seek_fd_rel(fd, -(pending.len() as i64));
            }
            return Ok((out, false));
        }
        if let Some(mask) = escaped_mask.as_deref_mut() {
            mask.resize(out.len() + ch.len(), false);
        }
        out.extend_from_slice(&ch);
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

struct TtyEdit<'a, W: OsWorld> {
    world: &'a mut W,
    in_fd: Fd,
    out_fd: Fd,
    saved: Option<SavedTermios>,
    buf: Vec<u8>,
    cur: usize,
    silent: bool,
    cols: usize,
    cur_cols: usize,
}

impl<W: OsWorld> Drop for TtyEdit<'_, W> {
    fn drop(&mut self) {
        if let Some(s) = self.saved.take() {
            let _ = self.world.raw_mode_restore(self.in_fd, &s);
        }
    }
}

impl<W: OsWorld> TtyEdit<'_, W> {
    fn emit(&mut self, bytes: &[u8]) {
        if !self.silent {
            let _ = write_all_fd(self.world, self.out_fd, bytes);
        }
    }
    fn move_to(&mut self, target: usize) {
        if self.silent || target == self.cur_cols {
            return;
        }
        let (d, dir) = if target < self.cur_cols {
            (self.cur_cols - target, 'D')
        } else {
            (target - self.cur_cols, 'C')
        };
        let _ = write_all_fd(self.world, self.out_fd, format!("\x1b[{d}{dir}").as_bytes());
        self.cur_cols = target;
    }
    fn redraw(&mut self) {
        if self.silent {
            return;
        }
        self.move_to(0);
        let _ = write_all_fd(self.world, self.out_fd, &self.buf);
        let new_cols = count_chars(&self.buf);
        if self.cols > new_cols {
            let _ = write_all_fd(self.world, self.out_fd, b"\x1b[K");
        }
        let tc = count_chars(&self.buf[..self.cur]);
        if new_cols > tc {
            let _ = write_all_fd(
                self.world,
                self.out_fd,
                format!("\x1b[{}D", new_cols - tc).as_bytes(),
            );
        }
        self.cols = new_cols;
        self.cur_cols = tc;
    }
    fn delete_at_cursor(&mut self) {
        if self.cur < self.buf.len() {
            let next = char_boundary(&self.buf, self.cur, true);
            self.buf.drain(self.cur..next);
            self.redraw();
        }
    }
    fn handle_esc(&mut self) -> Result<(), SysError> {
        if !self
            .world
            .poll_readable(&[self.in_fd], 50)
            .unwrap_or_default()
            .iter()
            .any(|r| r.readable)
        {
            return Ok(());
        }
        let Some(prefix) = read_byte_raw(self.world, self.in_fd)? else {
            return Ok(());
        };
        let (fb, param) = if prefix == b'[' {
            let mut p = 0u8;
            let f = loop {
                let Some(b) = read_byte_raw(self.world, self.in_fd)? else {
                    return Ok(());
                };
                if (0x40..=0x7e).contains(&b) {
                    break b;
                }
                if b.is_ascii_digit() && p == 0 {
                    p = b;
                }
            };
            (f, p)
        } else if prefix == b'O' {
            let Some(f) = read_byte_raw(self.world, self.in_fd)? else {
                return Ok(());
            };
            (f, 0)
        } else {
            return Ok(());
        };
        match (fb, param) {
            (b'D', _) => self.cur = char_boundary(&self.buf, self.cur, false),
            (b'C', _) => self.cur = char_boundary(&self.buf, self.cur, true),
            (b'H', _) | (b'~', b'1') => self.cur = 0,
            (b'F', _) | (b'~', b'4') => self.cur = self.buf.len(),
            (b'~', b'3') => {
                return {
                    self.delete_at_cursor();
                    Ok(())
                };
            }
            _ => return Ok(()),
        }
        self.move_to(count_chars(&self.buf[..self.cur]));
        Ok(())
    }
}

/// Interactive line editor for Bash `read -e [-p prompt] [-i initial] [-s]`.
/// Returns `Ok(None)` on Ctrl-C, or `Ok(Some((line, hit_eof)))`.
pub(crate) fn read_tty_line_edited<W: OsWorld>(
    world: &mut W,
    in_fd: Fd,
    prompt: &[u8],
    initial: &[u8],
    silent: bool,
    raw: bool,
    escaped_mask: &mut Vec<bool>,
) -> Result<Option<(Vec<u8>, bool)>, SysError> {
    let out_fd = if world.isatty(Fd::STDERR) {
        Fd::STDERR
    } else {
        in_fd
    };
    let saved = world.raw_mode_enter(in_fd).ok();
    let mut ed = TtyEdit {
        world,
        in_fd,
        out_fd,
        saved,
        buf: initial.to_vec(),
        cur: initial.len(),
        silent,
        cols: 0,
        cur_cols: 0,
    };
    if !prompt.is_empty() {
        let _ = write_all_fd(ed.world, ed.out_fd, prompt);
    }
    if !ed.silent && !ed.buf.is_empty() {
        let _ = write_all_fd(ed.world, ed.out_fd, &ed.buf);
        ed.cols = count_chars(&ed.buf);
        ed.cur_cols = ed.cols;
    }
    let (raw_buf, hit_eof) = loop {
        let Some(b) = read_byte_raw(ed.world, ed.in_fd)? else {
            break (std::mem::take(&mut ed.buf), ed.buf.is_empty());
        };
        match b {
            b'\r' | b'\n' => {
                let _ = write_all_fd(ed.world, ed.out_fd, b"\n");
                break (std::mem::take(&mut ed.buf), false);
            }
            0x03 => {
                ed.emit(b"^C\n");
                return Ok(None);
            }
            0x04 if ed.buf.is_empty() => {
                ed.emit(b"\n");
                break (Vec::new(), true);
            }
            0x04 => ed.delete_at_cursor(),
            0x7f | 0x08 if ed.cur > 0 => {
                let prev = char_boundary(&ed.buf, ed.cur, false);
                ed.buf.drain(prev..ed.cur);
                ed.cur = prev;
                ed.redraw();
            }
            0x01 => {
                ed.cur = 0;
                ed.move_to(0);
            }
            0x05 => {
                ed.cur = ed.buf.len();
                ed.move_to(count_chars(&ed.buf));
            }
            0x15 if ed.cur > 0 => {
                ed.buf.drain(..ed.cur);
                ed.cur = 0;
                ed.redraw();
            }
            0x0b if ed.cur < ed.buf.len() => {
                ed.buf.truncate(ed.cur);
                ed.redraw();
            }
            0x1b => ed.handle_esc()?,
            ch if ch >= 0x20 => {
                ed.buf.insert(ed.cur, ch);
                ed.cur += 1;
                if ch < 0x80 || std::str::from_utf8(&ed.buf[..ed.cur]).is_ok() {
                    ed.redraw();
                }
            }
            _ => {}
        }
    };
    if raw || hit_eof {
        return Ok(Some((raw_buf, hit_eof)));
    }
    let mut out = Vec::with_capacity(raw_buf.len());
    escaped_mask.clear();
    let mut esc = false;
    for b in raw_buf {
        if esc {
            esc = false;
            if b != b'\n' {
                out.push(b);
                escaped_mask.push(true);
            }
        } else if b == b'\\' {
            esc = true;
        } else {
            out.push(b);
            escaped_mask.push(false);
        }
    }
    Ok(Some((out, false)))
}

#[inline]
fn count_chars(bytes: &[u8]) -> usize {
    bytes.iter().filter(|&&b| (b & 0xC0) != 0x80).count()
}

fn char_boundary(bytes: &[u8], mut idx: usize, forward: bool) -> usize {
    if forward {
        if idx < bytes.len() {
            idx += 1;
            while idx < bytes.len() && (bytes[idx] & 0xC0) == 0x80 {
                idx += 1;
            }
        }
    } else {
        idx = idx.saturating_sub(1);
        while idx > 0 && (bytes[idx] & 0xC0) == 0x80 {
            idx -= 1;
        }
    }
    idx
}
