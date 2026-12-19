//! The text that a lexer reads: the source and the aliases expanded in it.

mod constructs;
mod operators;
mod patterns;

use osh_core::{SmallBytes, SourceId, Span};

use crate::context::SyntaxView;
use crate::cursor::SourceCursor;
use crate::scan::{Scanner, is_meta, is_plain};

/// The text of an alias, which is read before the source after it.
#[derive(Clone, Debug)]
struct AliasFrame {
    name: SmallBytes,
    text: Vec<u8>,
    pos: usize,
    origin: Span,
    ends_with_blank: bool,
}

impl AliasFrame {
    fn rest(&self) -> &[u8] {
        &self.text[self.pos..]
    }
}

/// Where a token starts.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct Mark {
    pos: usize,
    /// The word that an alias replaced, if the token starts in an alias.
    alias: Option<Span>,
}

/// Reads bytes from the source and from aliases, and the constructs that all dialects share.
#[derive(Debug)]
pub struct ShellInput<'src, 'view, 'c> {
    pub cursor: &'c mut SourceCursor<'src>,
    pub view: SyntaxView<'view>,
    /// Whether the words are the items of `name=(...)`, which can start with a subscript.
    pub in_array_items: bool,
    syntax: Scanner,
    frames: Vec<AliasFrame>,
    ended_with_blank: bool,
}

impl<'src, 'view, 'c> ShellInput<'src, 'view, 'c> {
    /// Creates an input that reads the constructs of the dialect that `syntax` scans.
    #[must_use]
    pub const fn new(
        cursor: &'c mut SourceCursor<'src>,
        view: SyntaxView<'view>,
        syntax: Scanner,
    ) -> Self {
        Self {
            cursor,
            view,
            in_array_items: false,
            syntax,
            frames: Vec::new(),
            ended_with_blank: false,
        }
    }

    /// Returns the source that the cursor reads.
    #[must_use]
    pub const fn source_id(&self) -> SourceId {
        self.cursor.source_id()
    }

    /// Returns the source text in `[start, end)`, if it is there.
    #[must_use]
    pub fn source_slice(&self, start: usize, end: usize) -> Option<&'src [u8]> {
        self.cursor.bytes().get(start..end)
    }

    /// Returns an empty span at the current position, or the word that the current alias replaced.
    #[must_use]
    pub fn current_span(&self) -> Span {
        self.finish_span(self.mark_start())
    }

    fn active_frame(&self) -> Option<&AliasFrame> {
        self.frames.iter().rfind(|frame| !frame.rest().is_empty())
    }

    /// Returns `true` if the next byte comes from an alias.
    #[must_use]
    pub fn is_in_alias(&self) -> bool {
        self.active_frame().is_some()
    }

    /// Returns `true` if the text of the alias `name` is being read, so it must not expand again.
    #[must_use]
    pub fn is_expanding(&self, name: &[u8]) -> bool {
        self.frames.iter().any(|f| f.name.as_bytes() == name)
    }

    /// Returns `true` if only the blank that ends an alias is left of it.
    ///
    /// The word after it can be an alias as well.
    #[must_use]
    pub fn is_at_alias_final_blank(&self) -> bool {
        self.frames.iter().any(|frame| {
            let rest = frame.rest();
            frame.ends_with_blank
                && !rest.is_empty()
                && rest.iter().all(|b| matches!(b, b' ' | b'\t'))
        })
    }

    /// Returns `true` once after an alias that ended with a blank.
    pub const fn take_ended_with_blank(&mut self) -> bool {
        std::mem::replace(&mut self.ended_with_blank, false)
    }

    /// Reads `text` next, in place of the alias `name` at `origin`.
    pub fn push_alias(&mut self, name: SmallBytes, text: Vec<u8>, origin: Span) {
        self.frames.push(AliasFrame {
            name,
            ends_with_blank: matches!(text.last(), Some(b' ' | b'\t')),
            text,
            pos: 0,
            origin,
        });
    }

    /// Forgets the aliases that were read to their ends.
    pub fn pop_exhausted_frames(&mut self) {
        while let Some(frame) = self.frames.pop_if(|frame| frame.rest().is_empty()) {
            self.ended_with_blank |= frame.ends_with_blank;
        }
    }

    /// Returns the next byte.
    #[inline]
    #[must_use]
    pub fn peek_raw(&self) -> Option<u8> {
        self.peek_raw_n(0)
    }

    /// Returns the byte `n` after the next one.
    #[must_use]
    pub fn peek_raw_n(&self, mut n: usize) -> Option<u8> {
        for frame in self.frames.iter().rev() {
            let rest = frame.rest();
            if let Some(&b) = rest.get(n) {
                return Some(b);
            }
            n -= rest.len();
        }
        self.cursor.peek_n(n)
    }

    /// Returns `true` if `text` is next.
    #[must_use]
    pub fn starts_with(&self, text: &[u8]) -> bool {
        text.iter()
            .enumerate()
            .all(|(i, &b)| self.peek_raw_n(i) == Some(b))
    }

    /// Reads one byte.
    pub fn bump_raw(&mut self) -> Option<u8> {
        for frame in self.frames.iter_mut().rev() {
            if let Some(&b) = frame.text.get(frame.pos) {
                frame.pos += 1;
                return Some(b);
            }
        }
        self.cursor.bump()
    }

    /// Reads up to `count` bytes into `out`.
    pub fn copy(&mut self, count: usize, out: &mut Vec<u8>) {
        for _ in 0..count {
            out.extend(self.bump_raw());
        }
    }

    /// Reads a run of characters that have no meaning in any dialect, unless they come from an
    /// alias.
    ///
    /// This only saves time: they may as well be read one by one.
    #[inline]
    pub fn copy_plain(&mut self, out: &mut Vec<u8>) {
        if self.is_in_alias() {
            return;
        }
        let rest = self.cursor.remaining();
        let len = rest.iter().take_while(|&&b| is_plain(b)).count();
        out.extend_from_slice(&rest[..len]);
        self.cursor.advance(len);
    }

    /// Reads up to `count` bytes and drops them.
    pub fn skip(&mut self, count: usize) {
        for _ in 0..count {
            self.bump_raw();
        }
    }

    /// Remembers where a token starts.
    #[must_use]
    pub fn mark_start(&self) -> Mark {
        Mark {
            pos: self.cursor.pos(),
            alias: self.active_frame().map(|frame| frame.origin),
        }
    }

    /// Returns the span from `mark` to the current position, or the word that an alias replaced.
    #[must_use]
    pub fn finish_span(&self, mark: Mark) -> Span {
        mark.alias
            .unwrap_or_else(|| self.cursor.span_from(mark.pos))
    }

    /// Skips blanks and escaped newlines.
    pub fn skip_horizontal_ws(&mut self) {
        loop {
            self.pop_exhausted_frames();
            match self.peek_raw() {
                Some(b' ' | b'\t' | b'\r') => self.skip(1),
                Some(b'\\') if self.peek_raw_n(1) == Some(b'\n') => self.skip(2),
                _ => break,
            }
        }
    }

    /// Skips a comment that starts here.
    pub fn skip_comment_if_any(&mut self) {
        if self.view.options.interactive_comments && self.peek_raw() == Some(b'#') {
            while self.peek_raw().is_some_and(|b| b != b'\n') {
                self.bump_raw();
            }
        }
    }

    /// Skips blanks, then a comment.
    pub fn skip_ws_and_comments(&mut self) {
        self.skip_horizontal_ws();
        self.skip_comment_if_any();
    }

    /// Returns `true` if `keyword` is the next word.
    pub fn is_keyword_ahead(&mut self, keyword: &[u8]) -> bool {
        self.skip_ws_and_comments();
        self.starts_with(keyword) && self.peek_raw_n(keyword.len()).is_none_or(is_meta)
    }

    /// Returns `true` if `text` follows the blanks here.
    pub fn is_text_ahead(&mut self, text: &[u8]) -> bool {
        self.skip_horizontal_ws();
        self.starts_with(text)
    }

    /// Skips the `(` that follows the blanks here, if one does.
    pub fn take_paren(&mut self) -> bool {
        let is_next = self.is_text_ahead(b"(");
        if is_next {
            self.skip(1);
        }
        is_next
    }

    /// Returns `true` if the `((` here starts arithmetic and not two subshells.
    ///
    /// `before` is the number of bytes up to the end of the `((`.
    #[must_use]
    pub fn is_arith_ahead(&self, before: usize) -> bool {
        let (mut i, mut depth, mut quote) = (before, 0usize, None);
        while let Some(b) = self.peek_raw_n(i) {
            match b {
                b'\\' if quote != Some(b'\'') => i += 1,
                b'\'' | b'"' if quote.is_none() => quote = Some(b),
                _ if quote == Some(b) => quote = None,
                _ if quote.is_some() => {}
                b'(' => depth += 1,
                b')' if depth > 0 => depth -= 1,
                b')' => return self.peek_raw_n(self.after_escaped_newlines(i + 1)) == Some(b')'),
                _ => {}
            }
            i += 1;
        }
        false
    }

    /// Returns the offset of the first byte at or after `offset` that starts no `\` and newline.
    fn after_escaped_newlines(&self, mut offset: usize) -> usize {
        while self.peek_raw_n(offset) == Some(b'\\') && self.peek_raw_n(offset + 1) == Some(b'\n') {
            offset += 2;
        }
        offset
    }
}
