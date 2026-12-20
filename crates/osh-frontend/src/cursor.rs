use std::ops::Range;

use osh_core::{SmallBytes, SourceId, Span};

/// A here-document whose end was not found in the text.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct OpenHereDoc {
    /// Where the body begins.
    pub start: usize,
    /// Optional byte offset where the heredoc was terminated (e.g. `EOF)` inside `$(...)`).
    pub end: Option<usize>,
    pub delimiter: SmallBytes,
}

/// Text to parse, and where in the source it is.
#[derive(Copy, Clone, Debug)]
pub struct SourceText<'a> {
    bytes: &'a [u8],
    origin: Origin,
}

#[derive(Copy, Clone, Debug)]
enum Origin {
    /// The text is a part of the source and begins at this offset.
    Offset(SourceId, u32),
    /// The source says it in another way, at this span.
    Rewritten(Span),
}

impl<'a> SourceText<'a> {
    /// Returns a source as a whole.
    #[must_use]
    pub const fn whole(source_id: SourceId, bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            origin: Origin::Offset(source_id, 0),
        }
    }

    const fn source_id(&self) -> SourceId {
        match self.origin {
            Origin::Offset(source_id, _) => source_id,
            Origin::Rewritten(span) => span.source,
        }
    }

    /// Returns the span of the text, unless the source says it in another way.
    #[must_use]
    pub fn span_in_source(&self) -> Option<Span> {
        match self.origin {
            Origin::Offset(..) => Some(self.span(0, self.bytes.len())),
            Origin::Rewritten(_) => None,
        }
    }

    /// Returns the span in the source of the bytes `[start, end)`.
    fn span(&self, start: usize, end: usize) -> Span {
        let offset = |index| u32::try_from(index).unwrap_or(u32::MAX);
        match self.origin {
            Origin::Offset(source_id, base) => Span::new(
                source_id,
                base.saturating_add(offset(start)),
                base.saturating_add(offset(end)),
            ),
            Origin::Rewritten(span) => span,
        }
    }

    /// Returns the bytes of `span` and the index where they begin, unless the source says them in
    /// another way.
    #[must_use]
    pub fn locate(&self, span: Span) -> Option<(usize, &'a [u8])> {
        let Origin::Offset(_, base) = self.origin else {
            return None;
        };
        let start = span.start.checked_sub(base)? as usize;
        let end = span.end.checked_sub(base)? as usize;
        Some((start, self.bytes.get(start..end)?))
    }

    /// Finds `code` in the word at `span`, from the index `from` on if it is there.
    ///
    /// Returns the index after it too.
    #[must_use]
    pub fn nested<'c>(&self, code: &'c [u8], span: Span, from: usize) -> (SourceText<'c>, usize) {
        let find = |start: usize, end: usize| {
            let text = self.bytes.get(start..end)?;
            let at = text.windows(code.len().max(1)).position(|t| t == code)?;
            Some(start + at)
        };
        let found = self.locate(span).and_then(|(start, word)| {
            let end = start + word.len();
            find(from.clamp(start, end), end).or_else(|| find(start, end))
        });
        let origin = match found {
            Some(at) => Origin::Offset(span.source, self.span(at, at).start),
            None => Origin::Rewritten(Span::new(span.source, span.start, span.start)),
        };
        let text = SourceText {
            bytes: code,
            origin,
        };
        (text, found.map_or(from, |at| at + code.len()))
    }
}

/// Zero-copy byte cursor over a shell source buffer with half-open span tracking.
#[derive(Clone, Debug)]
pub struct SourceCursor<'a> {
    text: SourceText<'a>,
    pos: usize,
    scanned_line_pos: usize,
    scanned_line_num: u32,
    open_heredoc: Option<OpenHereDoc>,
    comsub_unterminated_heredoc: Option<(usize, usize)>,
}

impl<'a> SourceCursor<'a> {
    /// Creates a new cursor positioned at byte offset `0` of `bytes`.
    #[inline]
    #[must_use]
    pub const fn new(source_id: SourceId, bytes: &'a [u8]) -> Self {
        Self::of(SourceText::whole(source_id, bytes))
    }

    /// Creates a cursor at the start of `text`.
    #[must_use]
    pub const fn of(text: SourceText<'a>) -> Self {
        Self {
            text,
            pos: 0,
            scanned_line_pos: 0,
            scanned_line_num: 1,
            open_heredoc: None,
            comsub_unterminated_heredoc: None,
        }
    }

    /// Records that the here-document ended by `delimiter` goes on past the end of the buffer.
    pub fn set_open_heredoc(&mut self, start: usize, delimiter: SmallBytes) {
        self.open_heredoc = Some(OpenHereDoc {
            start,
            end: None,
            delimiter,
        });
    }

    /// Records a here-document inside `$(...)` terminated on the same line as `)`.
    pub fn set_open_heredoc_at(&mut self, start: usize, end: usize, delimiter: SmallBytes) {
        self.open_heredoc = Some(OpenHereDoc {
            start,
            end: Some(end),
            delimiter,
        });
    }

    /// Returns the here-document that the buffer does not end, and forgets it.
    pub fn take_open_heredoc(&mut self) -> Option<OpenHereDoc> {
        self.open_heredoc.take()
    }

    /// Records unterminated here-documents seen when `)` closed `$(...)`.
    pub fn set_comsub_unterminated_heredoc(&mut self, pos: usize, count: usize) {
        self.comsub_unterminated_heredoc = Some((pos, count));
    }

    /// Returns and clears any unterminated here-document count inside `$(...)`.
    pub fn take_comsub_unterminated_heredoc(&mut self) -> Option<(usize, usize)> {
        self.comsub_unterminated_heredoc.take()
    }

    /// Returns the 1-based line number at `target_pos` in amortized O(1) time for
    /// forward-moving parsing (avoiding quadratic newline rescans on large scripts).
    #[inline]
    pub fn line_at_pos(&mut self, target_pos: usize) -> u32 {
        let clamped = target_pos.min(self.text.bytes.len());
        if clamped >= self.scanned_line_pos {
            let delta = self.text.bytes[self.scanned_line_pos..clamped]
                .iter()
                .filter(|&&b| b == b'\n')
                .count() as u32;
            self.scanned_line_pos = clamped;
            self.scanned_line_num = self.scanned_line_num.saturating_add(delta);
        } else {
            let count = self.text.bytes[..clamped]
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
        self.text.source_id()
    }

    /// Returns the buffer and its place in the source.
    #[must_use]
    pub const fn text(&self) -> SourceText<'a> {
        self.text
    }

    /// Returns the full underlying source byte slice.
    #[inline]
    #[must_use]
    pub const fn bytes(&self) -> &'a [u8] {
        self.text.bytes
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
        &self.text.bytes[self.pos..]
    }

    /// Returns the byte at the current position without advancing.
    #[inline]
    #[must_use]
    pub fn peek(&self) -> Option<u8> {
        self.text.bytes.get(self.pos).copied()
    }

    /// Returns the byte `offset` bytes ahead of the current position without advancing.
    #[inline]
    #[must_use]
    pub fn peek_n(&self, offset: usize) -> Option<u8> {
        self.pos
            .checked_add(offset)
            .and_then(|idx| self.text.bytes.get(idx).copied())
    }

    /// Consumes and returns the current byte, advancing the position by one.
    #[inline]
    pub fn bump(&mut self) -> Option<u8> {
        let byte = self.text.bytes.get(self.pos).copied()?;
        self.pos += 1;
        Some(byte)
    }

    /// Advances the cursor by `count` bytes, clamped to the end of the buffer.
    #[inline]
    pub fn advance(&mut self, count: usize) {
        self.pos = self.pos.saturating_add(count).min(self.text.bytes.len());
    }

    /// Moves the cursor to `pos`, clamped to the end of the buffer.
    #[inline]
    pub fn set_pos(&mut self, pos: usize) {
        self.pos = pos.min(self.text.bytes.len());
    }

    /// Returns the byte slice covering `range` within the full source buffer.
    ///
    /// # Panics
    ///
    /// Panics if `range` is out of bounds or inverted.
    #[inline]
    #[must_use]
    pub fn slice(&self, range: Range<usize>) -> &'a [u8] {
        &self.text.bytes[range]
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
        self.pos >= self.text.bytes.len()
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
        self.text.span(start, end)
    }

    /// Reads one physical line up to (and consuming) `\n`, returning the line bytes
    /// without the trailing `\n`, or `None` if already at EOF.
    pub fn read_line(&mut self) -> Option<&'a [u8]> {
        if self.is_eof() {
            return None;
        }
        let start = self.pos;
        if let Some(rel) = self.remaining().iter().position(|&b| b == b'\n') {
            let line = &self.text.bytes[start..start + rel];
            self.pos = start + rel + 1;
            Some(line)
        } else {
            let line = &self.text.bytes[start..];
            self.pos = self.text.bytes.len();
            Some(line)
        }
    }
}
