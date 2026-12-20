//! The text that a lexer reads: the source and the aliases expanded in it.

mod constructs;
mod operators;
mod patterns;

use osh_core::{SmallBytes, Span};

use crate::context::SyntaxView;
use crate::cursor::{SourceCursor, SourceText};
use crate::scan::{MultibyteEncoding, Scanner, is_meta, is_plain};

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
    /// Whether the text is code that is parsed later, when escaped newlines are dropped from it.
    in_code: bool,
    mb: Option<MultibyteEncoding>,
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
            in_code: false,
            mb: None,
            frames: Vec::new(),
            ended_with_blank: false,
        }
    }

    /// Returns the text that the cursor reads.
    #[must_use]
    pub const fn source(&self) -> SourceText<'src> {
        self.cursor.text()
    }

    /// Returns an empty span at the current position, or the word that the current alias replaced.
    #[must_use]
    pub fn current_span(&self) -> Span {
        self.finish_span(self.mark_start())
    }

    fn active_frame(&self) -> Option<&AliasFrame> {
        self.frames.iter().rfind(|frame| !frame.rest().is_empty())
    }

    /// Returns `true` if reading `offset` bytes ahead crosses out of an active alias frame.
    #[must_use]
    pub fn crosses_alias_end(&self, offset: usize) -> bool {
        self.active_frame()
            .is_some_and(|frame| offset >= frame.rest().len())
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

    #[cfg(test)]
    pub(crate) const fn set_multibyte(&mut self, mb: MultibyteEncoding) {
        self.mb = Some(mb);
    }

    /// Returns the byte length of the character at the current raw position (`0` at EOF).
    #[inline]
    pub(crate) fn mb_char_len(&mut self) -> usize {
        let Some(lead) = self.peek_raw() else {
            return 0;
        };
        if lead < 0x80 {
            return 1;
        }
        let mb = *self.mb.get_or_insert_with(MultibyteEncoding::from_env);
        if mb == MultibyteEncoding::None {
            return 1;
        }
        let mut buf = [lead, 0, 0, 0];
        let mut avail = 1usize;
        while avail < 4 {
            let Some(b) = self.peek_raw_n(avail) else {
                break;
            };
            buf[avail] = b;
            avail += 1;
        }
        mb.char_len(&buf[..avail], 0)
    }

    /// If the current raw byte starts a multibyte character (`len > 1`), copies it to `out` and
    /// returns its lead byte.
    #[inline]
    pub(crate) fn copy_multibyte(&mut self, out: &mut Vec<u8>) -> Option<u8> {
        let len = self.mb_char_len();
        if len > 1 {
            let lead = self.peek_raw()?;
            self.copy(len, out);
            Some(lead)
        } else {
            None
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
        let mb = *self.mb.get_or_insert_with(MultibyteEncoding::from_env);
        let rest = self.cursor.remaining();
        let len = if mb == MultibyteEncoding::None {
            rest.iter().take_while(|&&b| is_plain(b)).count()
        } else {
            let mut i = 0;
            while i < rest.len() {
                if rest[i] >= 0x80 {
                    i += mb.char_len(rest, i);
                } else if is_plain(rest[i]) {
                    i += 1;
                } else {
                    break;
                }
            }
            i
        };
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
                b'`' if quote != Some(b'\'') => {
                    let Some(next) = self.skip_backtick_ahead(i + 1) else {
                        return false;
                    };
                    i = next;
                    continue;
                }
                b'$' if quote != Some(b'\'') => {
                    if let Some(next) = self.skip_dollar_ahead(i, quote.is_none()) {
                        i = next;
                        continue;
                    }
                    if matches!(self.peek_raw_n(i + 1), Some(b'(' | b'{')) {
                        return false;
                    }
                }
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

    fn skip_backtick_ahead(&self, mut i: usize) -> Option<usize> {
        while let Some(b) = self.peek_raw_n(i) {
            i += 1;
            if b == b'`' {
                return Some(i);
            }
            if b == b'\\' {
                self.peek_raw_n(i)?;
                i += 1;
            }
        }
        None
    }

    fn skip_dollar_ahead(&self, dollar: usize, allow_ansi_c: bool) -> Option<usize> {
        match self.peek_raw_n(dollar + 1)? {
            b'\'' if allow_ansi_c => {
                let mut i = dollar + 2;
                while let Some(b) = self.peek_raw_n(i) {
                    i += 1;
                    if b == b'\'' {
                        return Some(i);
                    }
                    if b == b'\\' {
                        self.peek_raw_n(i)?;
                        i += 1;
                    }
                }
                None
            }
            b'{' => self.skip_brace_ahead(dollar + 1),
            b'(' => self.skip_paren_shell_ahead(dollar + 1),
            _ => None,
        }
    }

    fn skip_brace_ahead(&self, open: usize) -> Option<usize> {
        let is_cmd = matches!(
            self.peek_raw_n(open + 1),
            Some(b' ' | b'\t' | b'\n' | b'\r' | b'|')
        );
        let (mut i, mut depth, mut quote) = (open + 1, 1usize, None);
        while let Some(b) = self.peek_raw_n(i) {
            match b {
                b'\\' if quote != Some(b'\'') => i += 1,
                b'\'' | b'"' if quote.is_none() => quote = Some(b),
                _ if quote == Some(b) => quote = None,
                b'`' if quote != Some(b'\'') => {
                    i = self.skip_backtick_ahead(i + 1)?;
                    continue;
                }
                b'$' if quote != Some(b'\'') => {
                    if let Some(next) = self.skip_dollar_ahead(i, quote.is_none()) {
                        i = next;
                        continue;
                    }
                }
                _ if quote.is_some() => {}
                b'{' if is_cmd || self.is_zsh() => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(i + 1);
                    }
                }
                _ => {}
            }
            i += 1;
        }
        None
    }

    fn skip_paren_shell_ahead(&self, open: usize) -> Option<usize> {
        let mut tracker = crate::scan::CaseParenTracker::new();
        let mut i = open + 1;
        let mut quote: Option<u8> = None;
        while let Some(b) = self.peek_raw_n(i) {
            if let Some(q) = quote {
                if b == b'\\' && q != b'\'' {
                    i += 2;
                    continue;
                }
                if b == q {
                    quote = None;
                }
                i += 1;
                continue;
            }
            match b {
                b'\\' => {
                    tracker.on_opaque_part();
                    i += 2;
                    continue;
                }
                b'\'' | b'"' => {
                    tracker.on_opaque_part();
                    quote = Some(b);
                }
                b'`' => {
                    tracker.on_opaque_part();
                    i = self.skip_backtick_ahead(i + 1)?;
                    continue;
                }
                b'$' => {
                    if let Some(next) = self.skip_dollar_ahead(i, true) {
                        tracker.on_opaque_part();
                        i = next;
                        continue;
                    }
                    tracker.on_opaque_part();
                }
                b'#' if self.view.options.interactive_comments && tracker.is_between_words() => {
                    while self.peek_raw_n(i).is_some_and(|c| c != b'\n') {
                        i += 1;
                    }
                    continue;
                }
                b'<' if self.peek_raw_n(i + 1) == Some(b'<') => {
                    tracker.on_whitespace();
                    i += tracker.heredocs.operator_len(|n| self.peek_raw_n(i + n));
                    continue;
                }
                b' ' | b'\t' | b'\r' => tracker.on_whitespace(),
                b'\n' => {
                    tracker.on_newline();
                    i += 1;
                    i += tracker
                        .heredocs
                        .bodies_len(self.is_zsh(), |n| self.peek_raw_n(i + n));
                    continue;
                }
                b';' => {
                    if tracker.on_semi(self.peek_raw_n(i + 1)) {
                        i += usize::from(
                            self.peek_raw_n(i + 1) == Some(b';')
                                && self.peek_raw_n(i + 2) == Some(b'&'),
                        ) + 1;
                    }
                }
                b'&' | b'|' => tracker.on_amp_or_pipe(),
                b'(' => tracker.on_lparen(),
                b')' => {
                    if tracker.on_rparen(self.peek_raw_n(i + 1)) {
                        return Some(i + 1);
                    }
                }
                other => tracker.on_word_byte(other),
            }
            i += 1;
        }
        None
    }

    /// Returns `false` only when `(...)` closes and non-meta bytes immediately follow `)`
    /// (e.g. `a=(4*3)/2`, which is a scalar assignment rather than an array literal).
    #[must_use]
    pub fn is_complete_array_literal_ahead(&self) -> bool {
        let (mut i, mut depth, mut quote, mut at_ws) = (1usize, 1usize, None, true);
        while let Some(b) = self.peek_raw_n(i) {
            if let Some(q) = quote {
                if b == b'\\' && q != b'\'' {
                    i += 2;
                    continue;
                }
                if b == q {
                    quote = None;
                }
                i += 1;
                continue;
            }
            match b {
                b'\\' => {
                    at_ws = false;
                    i += 2;
                    continue;
                }
                b'\'' | b'"' => {
                    at_ws = false;
                    quote = Some(b);
                }
                b'`' => {
                    at_ws = false;
                    let Some(next) = self.skip_backtick_ahead(i + 1) else {
                        return true;
                    };
                    i = next;
                    continue;
                }
                b'$' => {
                    at_ws = false;
                    if let Some(next) = self.skip_dollar_ahead(i, true) {
                        i = next;
                        continue;
                    }
                }
                b'#' if self.view.options.interactive_comments && at_ws => {
                    while self.peek_raw_n(i).is_some_and(|c| c != b'\n') {
                        i += 1;
                    }
                    at_ws = true;
                    continue;
                }
                b'(' => {
                    at_ws = true;
                    depth += 1;
                }
                b')' => {
                    at_ws = false;
                    depth -= 1;
                    if depth == 0 {
                        return self.peek_raw_n(i + 1).is_none_or(is_meta);
                    }
                }
                b' ' | b'\t' | b'\r' | b'\n' | b';' | b'&' | b'|' => at_ws = true,
                _ => at_ws = false,
            }
            i += 1;
        }
        true
    }

    /// Returns the offset of the first byte at or after `offset` that starts no `\` and newline.
    fn after_escaped_newlines(&self, mut offset: usize) -> usize {
        while self.peek_raw_n(offset) == Some(b'\\') && self.peek_raw_n(offset + 1) == Some(b'\n') {
            offset += 2;
        }
        offset
    }
}
