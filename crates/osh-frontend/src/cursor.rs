use std::ops::Range;

use osh_core::{SmallBytes, SourceId, Span};

/// A here-document whose end was not found in the text.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct OpenHereDoc {
    /// Where the body begins.
    pub start: usize,
    pub delimiter: SmallBytes,
}

/// Zero-copy byte cursor over a shell source buffer with half-open span tracking.
#[derive(Clone, Debug)]
pub struct SourceCursor<'a> {
    source_id: SourceId,
    bytes: &'a [u8],
    pos: usize,
    scanned_line_pos: usize,
    scanned_line_num: u32,
    open_heredoc: Option<OpenHereDoc>,
}

impl<'a> SourceCursor<'a> {
    /// Creates a new cursor positioned at byte offset `0` of `bytes`.
    #[inline]
    #[must_use]
    pub const fn new(source_id: SourceId, bytes: &'a [u8]) -> Self {
        Self {
            source_id,
            bytes,
            pos: 0,
            scanned_line_pos: 0,
            scanned_line_num: 1,
            open_heredoc: None,
        }
    }

    /// Records that the here-document ended by `delimiter` goes on past the end of the buffer.
    pub fn set_open_heredoc(&mut self, start: usize, delimiter: SmallBytes) {
        self.open_heredoc = Some(OpenHereDoc { start, delimiter });
    }

    /// Returns the here-document that the buffer does not end, and forgets it.
    pub fn take_open_heredoc(&mut self) -> Option<OpenHereDoc> {
        self.open_heredoc.take()
    }

    /// Returns the 1-based line number at `target_pos` in amortized O(1) time for
    /// forward-moving parsing (avoiding quadratic newline rescans on large scripts).
    #[inline]
    pub fn line_at_pos(&mut self, target_pos: usize) -> u32 {
        let clamped = target_pos.min(self.bytes.len());
        if clamped >= self.scanned_line_pos {
            let delta = self.bytes[self.scanned_line_pos..clamped]
                .iter()
                .filter(|&&b| b == b'\n')
                .count() as u32;
            self.scanned_line_pos = clamped;
            self.scanned_line_num = self.scanned_line_num.saturating_add(delta);
        } else {
            let count = self.bytes[..clamped]
                .iter()
                .filter(|&&b| b == b'\n')
                .count() as u32;
            self.scanned_line_pos = clamped;
            self.scanned_line_num = count.saturating_add(1);
        }
        self.scanned_line_num
    }

    /// Returns the source identifier associated with this buffer.
    #[inline]
    #[must_use]
    pub const fn source_id(&self) -> SourceId {
        self.source_id
    }

    /// Returns the full underlying source byte slice.
    #[inline]
    #[must_use]
    pub const fn bytes(&self) -> &'a [u8] {
        self.bytes
    }

    /// Returns the current byte offset within the buffer.
    #[inline]
    #[must_use]
    pub const fn pos(&self) -> usize {
        self.pos
    }

    /// Returns the unread tail of the buffer starting at [`Self::pos`].
    #[inline]
    #[must_use]
    pub fn remaining(&self) -> &'a [u8] {
        &self.bytes[self.pos..]
    }

    /// Returns the byte at the current position without advancing.
    #[inline]
    #[must_use]
    pub fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    /// Returns the byte `offset` bytes ahead of the current position without advancing.
    #[inline]
    #[must_use]
    pub fn peek_n(&self, offset: usize) -> Option<u8> {
        self.pos
            .checked_add(offset)
            .and_then(|idx| self.bytes.get(idx).copied())
    }

    /// Consumes and returns the current byte, advancing the position by one.
    #[inline]
    pub fn bump(&mut self) -> Option<u8> {
        let byte = self.bytes.get(self.pos).copied()?;
        self.pos += 1;
        Some(byte)
    }

    /// Advances the cursor by `count` bytes, clamped to the end of the buffer.
    #[inline]
    pub fn advance(&mut self, count: usize) {
        self.pos = self.pos.saturating_add(count).min(self.bytes.len());
    }

    /// Moves the cursor to `pos`, clamped to the end of the buffer.
    #[inline]
    pub fn set_pos(&mut self, pos: usize) {
        self.pos = pos.min(self.bytes.len());
    }

    /// Returns the byte slice covering `range` within the full source buffer.
    ///
    /// # Panics
    ///
    /// Panics if `range` is out of bounds or inverted.
    #[inline]
    #[must_use]
    pub fn slice(&self, range: Range<usize>) -> &'a [u8] {
        &self.bytes[range]
    }

    /// Returns `true` if the remaining unread buffer starts with `prefix`.
    #[inline]
    #[must_use]
    pub fn starts_with(&self, prefix: &[u8]) -> bool {
        self.remaining().starts_with(prefix)
    }

    /// Returns `true` when all bytes in the buffer have been consumed.
    #[inline]
    #[must_use]
    pub const fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    /// Builds a half-open [`Span`] from `start` to the current cursor position.
    #[inline]
    #[must_use]
    pub fn span_from(&self, start: usize) -> Span {
        self.span(start, self.pos)
    }

    /// Builds a half-open [`Span`] covering `[start, end)`.
    #[inline]
    #[must_use]
    pub fn span(&self, start: usize, end: usize) -> Span {
        let s = u32::try_from(start).unwrap_or(u32::MAX);
        let e = u32::try_from(end).unwrap_or(u32::MAX);
        Span::new(self.source_id, s, e)
    }

    /// Reads one physical line up to (and consuming) `\n`, returning the line bytes
    /// without the trailing `\n`, or `None` if already at EOF.
    pub fn read_line(&mut self) -> Option<&'a [u8]> {
        if self.is_eof() {
            return None;
        }
        let start = self.pos;
        if let Some(rel) = self.remaining().iter().position(|&b| b == b'\n') {
            let line = &self.bytes[start..start + rel];
            self.pos = start + rel + 1;
            Some(line)
        } else {
            let line = &self.bytes[start..];
            self.pos = self.bytes.len();
            Some(line)
        }
    }
}
