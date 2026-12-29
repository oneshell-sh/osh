//! Raw terminal byte stream decoder for printable UTF-8, Ctrl/Alt keys,
//! CSI/SS3 sequences, and bracketed paste.

use std::collections::VecDeque;

use osh_core::{Fd, Signal, SmallBytes};
use osh_sys::{OsWorld, SignalSet};

/// POSIX `SIGINT` signal number across Unix targets.
pub(crate) const SIGINT: Signal = Signal::INT;

/// POSIX `SIGWINCH` signal number across Linux/macOS targets.
pub(crate) const SIGWINCH: Signal = Signal::WINCH;

/// Returns `true` when `SIGINT` is currently pending in `world`.
pub(crate) fn has_pending_sigint<W: OsWorld>(world: &W) -> bool {
    (world
        .pending_signals_atomic()
        .load(std::sync::atomic::Ordering::Relaxed)
        & (1u64 << (SIGINT.0 as u32)))
        != 0
}

/// Consumes an interactive prompt-expansion `SIGINT` abort (`state.core.sigint_abort`).
/// Pre-existing pending `SIGINT` signals outside prompt substitution remain queued for
/// the main ZLE loop (`finish_interrupted`).
pub(crate) fn take_prompt_sigint_abort<W: OsWorld>(
    state: &mut osh_state::ShellState,
    world: &mut W,
) -> bool {
    if !state.core.sigint_abort {
        return false;
    }
    let _ = world.take_pending_signals_masked(SignalSet::from_raw(1u64 << (SIGINT.0 as u32)));
    state.core.sigint_abort = false;
    true
}

/// Signals actively consumed by ZLE (`SIGINT` and `SIGWINCH`); all other pending
/// signals remain queued for the shell VM trap dispatcher.
pub(crate) const ZLE_SIGNAL_MASK: SignalSet =
    SignalSet::from_raw((1u64 << (SIGINT.0 as u32)) | (1u64 << (SIGWINCH.0 as u32)));

/// Upper bound on a single bracketed-paste payload (1 MiB).
const MAX_PASTE_BYTES: usize = 1024 * 1024;

/// End marker for XTerm bracketed paste mode (`ESC [ 2 0 1 ~`).
const BRACKETED_PASTE_END: &[u8] = b"\x1b[201~";

/// Decoded terminal key classification.
#[derive(Clone, Default, Eq, PartialEq, Debug)]
pub enum KeyKind {
    Char(char),
    Ctrl(u8),
    Backspace,
    Escape,
    Alt(char),
    AltBackspace,
    Up,
    Down,
    Left,
    Right,
    CtrlLeft,
    CtrlRight,
    Home,
    End,
    Delete,
    Backtab,
    ShiftEnter,
    Paste(String),
    #[default]
    Sequence,
}

/// One decoded key event preserving the exact raw byte sequence for `$KEYS` and
/// keymap lookup.
#[derive(Clone, Default, Eq, PartialEq, Debug)]
pub struct KeyEvent {
    pub raw: SmallBytes,
    pub kind: KeyKind,
}

impl KeyEvent {
    #[inline]
    fn new(raw: &[u8], kind: KeyKind) -> Self {
        Self {
            raw: SmallBytes::from_slice(raw),
            kind,
        }
    }
}

/// Result of attempting to read the next key event from `Fd::STDIN`.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum ReadKeyOutcome {
    Event(KeyEvent),
    Eof,
    Interrupted,
    Resize,
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum FillStatus {
    Ready,
    Eof,
    Interrupted,
    Resized,
}

/// Incremental byte-stream decoder buffering excess bytes read from `OsWorld::read_fd`.
#[derive(Clone, Default, Debug)]
pub struct KeyDecoder {
    pending: Vec<u8>,
    pos: usize,
    pending_resize: bool,
}

impl KeyDecoder {
    /// Creates an empty key decoder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the number of unread type-ahead bytes currently buffered in memory.
    #[inline]
    #[must_use]
    pub fn pending_len(&self) -> usize {
        self.pending.len().saturating_sub(self.pos)
    }

    /// Returns `true` when the next buffered byte is a printable character or CR/LF,
    /// allowing `self-insert` redraws to coalesce without delaying control or escape widgets.
    #[inline]
    #[must_use]
    pub fn next_pending_is_plain_or_enter(&self) -> bool {
        self.pending
            .get(self.pos)
            .is_some_and(|&b| matches!(b, b'\r' | b'\n' | 0x20..=0x7e | 0x80..=0xff))
    }

    /// Clears any buffered unread input bytes.
    pub fn clear(&mut self) {
        self.pending.clear();
        self.pos = 0;
        self.pending_resize = false;
    }

    /// Prepends queued bytes from `zle -U` (`ShellState::zle_unread_keys`) ahead of any
    /// already-buffered type-ahead bytes so they are read before raw `STDIN`.
    pub fn prepend_unread(&mut self, unread: &mut VecDeque<u8>) {
        if unread.is_empty() {
            return;
        }
        let remaining = self.pending.len().saturating_sub(self.pos);
        let mut merged = Vec::with_capacity(unread.len() + remaining);
        while let Some(b) = unread.pop_front() {
            merged.push(b);
        }
        if remaining > 0 {
            merged.extend_from_slice(&self.pending[self.pos..]);
        }
        self.pending = merged;
        self.pos = 0;
    }

    /// Prepends raw replacement bytes (such as `bindkey -s` macro expansion) ahead of any
    /// already-buffered type-ahead bytes.
    pub fn prepend_bytes(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let remaining = self.pending.len().saturating_sub(self.pos);
        let mut merged = Vec::with_capacity(bytes.len() + remaining);
        merged.extend_from_slice(bytes);
        if remaining > 0 {
            merged.extend_from_slice(&self.pending[self.pos..]);
        }
        self.pending = merged;
        self.pos = 0;
    }

    /// Reads and decodes the next [`KeyEvent`] from `fd`.
    ///
    /// When `esc_standalone` is `true` (for example in `viins`), a buffered `ESC` followed
    /// by a non-CSI/non-SS3 byte is emitted as a standalone [`KeyKind::Escape`] unless
    /// `has_esc_binding` reports an explicit multi-byte binding for that sequence.
    pub fn next_event<W: OsWorld>(
        &mut self,
        world: &mut W,
        fd: Fd,
        esc_standalone: bool,
        has_esc_binding: impl Fn(&[u8]) -> bool,
    ) -> ReadKeyOutcome {
        self.next_event_with_prefix(world, fd, esc_standalone, 0, has_esc_binding, |_| false)
    }

    /// Reads and decodes the next [`KeyEvent`] from `fd`, greedily resolving multi-byte
    /// keymap prefix bindings (e.g. `^Xy`, `^X^Y`, UTF-8 `bindkey -s`) within `keytimeout_ms`.
    pub fn next_event_with_prefix<W: OsWorld>(
        &mut self,
        world: &mut W,
        fd: Fd,
        esc_standalone: bool,
        keytimeout_ms: i32,
        has_exact_binding: impl Fn(&[u8]) -> bool,
        has_longer_prefix: impl Fn(&[u8]) -> bool,
    ) -> ReadKeyOutcome {
        let pending = world.take_pending_signals_masked(ZLE_SIGNAL_MASK);
        if pending.contains(SIGINT) {
            return ReadKeyOutcome::Interrupted;
        }
        if pending.contains(SIGWINCH) {
            self.pending_resize = true;
        }
        if self.pending_resize && self.available() == 0 {
            self.pending_resize = false;
            return ReadKeyOutcome::Resize;
        }
        match self.ensure_bytes(world, fd, 1) {
            FillStatus::Ready => {}
            FillStatus::Interrupted => return ReadKeyOutcome::Interrupted,
            FillStatus::Resized => return ReadKeyOutcome::Resize,
            FillStatus::Eof => return ReadKeyOutcome::Eof,
        }
        let first = self.peek(0).expect("at least one byte buffered");
        let check_prefix = has_longer_prefix(&[first])
            && (first != 0x1b || !matches!(self.peek(1), Some(b'[' | b'O')));
        if check_prefix {
            let mut len = 1usize;
            let mut best_exact = has_exact_binding(&[first]).then_some(1usize);
            while has_longer_prefix(self.slice(0, len)) {
                if self.available() <= len {
                    let ready = world
                        .poll_readable(&[fd], keytimeout_ms)
                        .unwrap_or_default();
                    if !ready.iter().any(|r| r.readable) {
                        break;
                    }
                    if !matches!(self.read_more(world, fd), FillStatus::Ready) {
                        break;
                    }
                }
                if self.available() <= len {
                    break;
                }
                len += 1;
                if has_exact_binding(self.slice(0, len)) {
                    best_exact = Some(len);
                }
            }
            if let Some(matched_len) = best_exact
                && matched_len > 1
            {
                let raw = self.slice(0, matched_len).to_vec();
                self.consume(matched_len);
                let kind = match std::str::from_utf8(&raw) {
                    Ok(s) if s.chars().count() == 1 => {
                        KeyKind::Char(s.chars().next().unwrap_or('\0'))
                    }
                    _ => KeyKind::Sequence,
                };
                return ReadKeyOutcome::Event(KeyEvent::new(&raw, kind));
            }
        }
        match first {
            0x1b => self.decode_escape(world, fd, esc_standalone, keytimeout_ms, has_exact_binding),
            0x7f => {
                self.consume(1);
                ReadKeyOutcome::Event(KeyEvent::new(b"\x7f", KeyKind::Backspace))
            }
            0x00..=0x1f => {
                self.consume(1);
                let ctrl = control_byte_name(first);
                ReadKeyOutcome::Event(KeyEvent::new(&[first], KeyKind::Ctrl(ctrl)))
            }
            _ => self.decode_utf8_char(world, fd),
        }
    }

    /// Reads one raw byte or UTF-8 character without keymap escape decoding (`quoted-insert`).
    pub fn next_literal<W: OsWorld>(&mut self, world: &mut W, fd: Fd) -> ReadKeyOutcome {
        let pending = world.take_pending_signals_masked(ZLE_SIGNAL_MASK);
        if pending.contains(SIGINT) {
            return ReadKeyOutcome::Interrupted;
        }
        if pending.contains(SIGWINCH) {
            self.pending_resize = true;
        }
        if self.pending_resize && self.available() == 0 {
            self.pending_resize = false;
            return ReadKeyOutcome::Resize;
        }
        match self.ensure_bytes(world, fd, 1) {
            FillStatus::Ready => {}
            FillStatus::Interrupted => return ReadKeyOutcome::Interrupted,
            FillStatus::Resized => return ReadKeyOutcome::Resize,
            FillStatus::Eof => return ReadKeyOutcome::Eof,
        }
        let first = self.peek(0).expect("at least one byte buffered");
        if first < 0x80 {
            self.consume(1);
            let ch = char::from(first);
            ReadKeyOutcome::Event(KeyEvent::new(&[first], KeyKind::Char(ch)))
        } else {
            self.decode_utf8_char(world, fd)
        }
    }

    fn decode_escape<W: OsWorld>(
        &mut self,
        world: &mut W,
        fd: Fd,
        esc_standalone: bool,
        keytimeout_ms: i32,
        has_esc_binding: impl Fn(&[u8]) -> bool,
    ) -> ReadKeyOutcome {
        if self.available() < 2 && keytimeout_ms > 0 {
            let ready = world
                .poll_readable(&[fd], keytimeout_ms.min(500))
                .unwrap_or_default();
            if ready.iter().any(|r| r.readable) {
                match self.read_more(world, fd) {
                    FillStatus::Ready => {}
                    FillStatus::Interrupted => return ReadKeyOutcome::Interrupted,
                    FillStatus::Resized => self.pending_resize = true,
                    FillStatus::Eof => {}
                }
            }
        }
        if self.available() < 2 {
            self.consume(1);
            return ReadKeyOutcome::Event(KeyEvent::new(b"\x1b", KeyKind::Escape));
        }

        let second = self.peek(1).expect("at least two bytes buffered");
        if second == b'[' {
            return self.decode_csi(world, fd);
        }
        if second == b'O' {
            if esc_standalone {
                let is_ss3 = self.peek(2).is_some_and(|b| {
                    matches!(b, b'A'..=b'D' | b'H' | b'F' | b'P'..=b'S')
                        || has_esc_binding(&[0x1b, b'O', b])
                });
                if !is_ss3 {
                    self.consume(1);
                    return ReadKeyOutcome::Event(KeyEvent::new(b"\x1b", KeyKind::Escape));
                }
            }
            return self.decode_ss3(world, fd);
        }

        if esc_standalone && !has_esc_binding(&[0x1b, second]) {
            self.consume(1);
            return ReadKeyOutcome::Event(KeyEvent::new(b"\x1b", KeyKind::Escape));
        }

        if second == 0x7f || second == 0x08 {
            let raw = [0x1b, second];
            self.consume(2);
            return ReadKeyOutcome::Event(KeyEvent::new(&raw, KeyKind::AltBackspace));
        }

        if matches!(second, b'\r' | b'\n') {
            let raw = [0x1b, second];
            self.consume(2);
            return ReadKeyOutcome::Event(KeyEvent::new(&raw, KeyKind::ShiftEnter));
        }

        let char_len = utf8_char_width(second);
        if char_len > 1 && self.ensure_bytes(world, fd, 1 + char_len) == FillStatus::Ready {
            let slice = self.slice(1, 1 + char_len);
            if let Ok(text) = std::str::from_utf8(slice)
                && let Some(ch) = text.chars().next()
            {
                let raw = self.slice(0, 1 + char_len).to_vec();
                self.consume(1 + char_len);
                return ReadKeyOutcome::Event(KeyEvent::new(&raw, KeyKind::Alt(ch)));
            }
        }

        let raw = [0x1b, second];
        self.consume(2);
        let kind = if second.is_ascii_graphic() || second == b' ' {
            KeyKind::Alt(char::from(second))
        } else {
            KeyKind::Sequence
        };
        ReadKeyOutcome::Event(KeyEvent::new(&raw, kind))
    }

    fn decode_csi<W: OsWorld>(&mut self, world: &mut W, fd: Fd) -> ReadKeyOutcome {
        let mut idx = 2usize;
        loop {
            match self.ensure_bytes(world, fd, idx + 1) {
                FillStatus::Ready => {}
                FillStatus::Interrupted => return ReadKeyOutcome::Interrupted,
                FillStatus::Resized => {
                    self.pending_resize = true;
                    continue;
                }
                FillStatus::Eof => {
                    let raw = self.remaining().to_vec();
                    self.consume(raw.len());
                    return ReadKeyOutcome::Event(KeyEvent::new(&raw, KeyKind::Sequence));
                }
            }
            let b = self.peek(idx).expect("byte available");
            idx += 1;
            if (0x40..=0x7e).contains(&b) || idx >= 32 {
                break;
            }
        }
        let raw = self.slice(0, idx).to_vec();
        self.consume(idx);

        if raw.as_slice() == b"\x1b[200~" {
            return self.decode_bracketed_paste(world, fd);
        }

        let kind = classify_csi(&raw);
        ReadKeyOutcome::Event(KeyEvent::new(&raw, kind))
    }

    fn decode_ss3<W: OsWorld>(&mut self, world: &mut W, fd: Fd) -> ReadKeyOutcome {
        loop {
            match self.ensure_bytes(world, fd, 3) {
                FillStatus::Ready => break,
                FillStatus::Interrupted => return ReadKeyOutcome::Interrupted,
                FillStatus::Resized => {
                    self.pending_resize = true;
                }
                FillStatus::Eof => {
                    let raw = self.remaining().to_vec();
                    self.consume(raw.len());
                    return ReadKeyOutcome::Event(KeyEvent::new(&raw, KeyKind::Sequence));
                }
            }
        }
        let raw = self.slice(0, 3).to_vec();
        self.consume(3);
        let kind = match raw[2] {
            b'A' => KeyKind::Up,
            b'B' => KeyKind::Down,
            b'C' => KeyKind::Right,
            b'D' => KeyKind::Left,
            b'H' => KeyKind::Home,
            b'F' => KeyKind::End,
            _ => KeyKind::Sequence,
        };
        ReadKeyOutcome::Event(KeyEvent::new(&raw, kind))
    }

    fn decode_bracketed_paste<W: OsWorld>(&mut self, world: &mut W, fd: Fd) -> ReadKeyOutcome {
        let mut collected = Vec::new();
        loop {
            if let Some(end_idx) = find_subslice(self.remaining(), BRACKETED_PASTE_END) {
                let remaining_cap = MAX_PASTE_BYTES.saturating_sub(collected.len());
                let take = end_idx.min(remaining_cap);
                collected.extend_from_slice(&self.remaining()[..take]);
                self.consume(end_idx + BRACKETED_PASTE_END.len());
                break;
            }
            let avail = self.available();
            if avail > BRACKETED_PASTE_END.len() {
                let flush = avail - (BRACKETED_PASTE_END.len() - 1);
                let remaining_cap = MAX_PASTE_BYTES.saturating_sub(collected.len());
                let take = flush.min(remaining_cap);
                collected.extend_from_slice(&self.remaining()[..take]);
                self.consume(flush);
            }
            match self.read_more(world, fd) {
                FillStatus::Ready => {}
                FillStatus::Interrupted => return ReadKeyOutcome::Interrupted,
                FillStatus::Resized => {
                    self.pending_resize = true;
                }
                FillStatus::Eof => {
                    let remaining_cap = MAX_PASTE_BYTES.saturating_sub(collected.len());
                    let take = self.available().min(remaining_cap);
                    collected.extend_from_slice(&self.remaining()[..take]);
                    self.consume(self.available());
                    break;
                }
            }
        }
        let text = String::from_utf8_lossy(&collected).into_owned();
        ReadKeyOutcome::Event(KeyEvent::new(&collected, KeyKind::Paste(text)))
    }

    fn decode_utf8_char<W: OsWorld>(&mut self, world: &mut W, fd: Fd) -> ReadKeyOutcome {
        let first = self.peek(0).expect("at least one byte buffered");
        let width = utf8_char_width(first);
        if width == 1 {
            self.consume(1);
            return ReadKeyOutcome::Event(KeyEvent::new(
                &[first],
                KeyKind::Char(char::from(first)),
            ));
        }
        if self.ensure_bytes(world, fd, width) == FillStatus::Ready {
            let bytes = self.slice(0, width).to_vec();
            if let Ok(text) = std::str::from_utf8(&bytes)
                && let Some(ch) = text.chars().next()
            {
                self.consume(width);
                return ReadKeyOutcome::Event(KeyEvent::new(&bytes, KeyKind::Char(ch)));
            }
        }
        self.consume(1);
        ReadKeyOutcome::Event(KeyEvent::new(&[first], KeyKind::Char('\u{FFFD}')))
    }

    fn available(&self) -> usize {
        self.pending.len().saturating_sub(self.pos)
    }

    fn remaining(&self) -> &[u8] {
        &self.pending[self.pos..]
    }

    fn peek(&self, offset: usize) -> Option<u8> {
        self.pending.get(self.pos + offset).copied()
    }

    fn slice(&self, start: usize, end: usize) -> &[u8] {
        &self.pending[self.pos + start..self.pos + end]
    }

    fn consume(&mut self, n: usize) {
        self.pos = (self.pos + n).min(self.pending.len());
        if self.pos == self.pending.len() {
            self.pending.clear();
            self.pos = 0;
        } else if self.pos >= 64 {
            self.pending.drain(..self.pos);
            self.pos = 0;
        }
    }

    fn ensure_bytes<W: OsWorld>(&mut self, world: &mut W, fd: Fd, needed: usize) -> FillStatus {
        while self.available() < needed {
            match self.read_more(world, fd) {
                FillStatus::Ready => {}
                status => return status,
            }
        }
        FillStatus::Ready
    }

    fn read_more<W: OsWorld>(&mut self, world: &mut W, fd: Fd) -> FillStatus {
        let mut buf = [0u8; 64];
        loop {
            match world.read_fd(fd, &mut buf) {
                Ok(0) => return FillStatus::Eof,
                Ok(n) => {
                    self.pending.extend_from_slice(&buf[..n]);
                    return FillStatus::Ready;
                }
                Err(e) if e.is_interrupted() => {
                    let pending = world.take_pending_signals_masked(ZLE_SIGNAL_MASK);
                    if pending.contains(SIGINT) {
                        return FillStatus::Interrupted;
                    }
                    if pending.contains(SIGWINCH) {
                        if self.available() == 0 {
                            return FillStatus::Resized;
                        }
                        self.pending_resize = true;
                    }
                }
                Err(_) => return FillStatus::Eof,
            }
        }
    }
}

fn control_byte_name(byte: u8) -> u8 {
    match byte {
        0x00 => b'@',
        0x01..=0x1a => byte + 0x40,
        0x1b => b'[',
        0x1c => b'\\',
        0x1d => b']',
        0x1e => b'^',
        0x1f => b'_',
        other => other,
    }
}

fn utf8_char_width(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first & 0xe0 == 0xc0 {
        2
    } else if first & 0xf0 == 0xe0 {
        3
    } else if first & 0xf8 == 0xf0 {
        4
    } else {
        1
    }
}

fn decode_csi_u(params: &[u8]) -> KeyKind {
    let mut fields = params.split(|&b| b == b';');
    let Some(first) = fields.next() else {
        return KeyKind::Sequence;
    };
    let Some(key_bytes) = first.split(|&b| b == b':').next() else {
        return KeyKind::Sequence;
    };
    let Ok(key_code) = std::str::from_utf8(key_bytes)
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or(())
    else {
        return KeyKind::Sequence;
    };
    let mut mod_val = 1u32;
    let mut ev_type = 1u32;
    if let Some(second) = fields.next() {
        let mut sub = second.split(|&b| b == b':');
        if let Some(mb) = sub.next()
            && !mb.is_empty()
            && let Ok(m) = std::str::from_utf8(mb).unwrap_or("").parse::<u32>()
        {
            mod_val = m;
        }
        if let Some(eb) = sub.next()
            && !eb.is_empty()
            && let Ok(ev) = std::str::from_utf8(eb).unwrap_or("").parse::<u32>()
        {
            ev_type = ev;
        }
    }
    if fields.next().is_some() || ev_type == 3 {
        return KeyKind::Sequence;
    }
    let bits = mod_val.saturating_sub(1);
    let shift = (bits & 1) != 0;
    let alt = (bits & 2) != 0;
    let ctrl = (bits & 4) != 0;
    if (bits & !7) != 0 {
        return KeyKind::Sequence;
    }
    match key_code {
        127 | 8 if bits == 0 => KeyKind::Backspace,
        127 | 8 if alt && !shift && !ctrl => KeyKind::AltBackspace,
        13 if bits == 0 => KeyKind::Ctrl(b'M'),
        10 if bits == 0 => KeyKind::Ctrl(b'J'),
        13 | 10 if (shift || alt) && !ctrl && !(shift && alt) => KeyKind::ShiftEnter,
        _ => KeyKind::Sequence,
    }
}

fn classify_csi(raw: &[u8]) -> KeyKind {
    match raw {
        b"\x1b[A" => KeyKind::Up,
        b"\x1b[B" => KeyKind::Down,
        b"\x1b[C" => KeyKind::Right,
        b"\x1b[D" => KeyKind::Left,
        b"\x1b[H" | b"\x1b[1~" | b"\x1b[7~" => KeyKind::Home,
        b"\x1b[F" | b"\x1b[4~" | b"\x1b[8~" => KeyKind::End,
        b"\x1b[3~" => KeyKind::Delete,
        b"\x1b[Z" => KeyKind::Backtab,
        b"\x1b[13;2u" | b"\x1b[27;2;13~" => KeyKind::ShiftEnter,
        b"\x1b[1;5C" | b"\x1b[5C" => KeyKind::CtrlRight,
        b"\x1b[1;5D" | b"\x1b[5D" => KeyKind::CtrlLeft,
        _ if raw.starts_with(b"\x1b[") && raw.ends_with(b"u") => {
            decode_csi_u(&raw[2..raw.len() - 1])
        }
        _ => KeyKind::Sequence,
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
#[path = "input_tests.rs"]
mod tests;
