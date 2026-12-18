mod cond_scan;
mod scan;

pub(crate) use cond_scan::{decode_utf8_char_at, is_valid_ident_with, scan_ident_end};
use osh_core::{AliasMode, Fd, SmallBytes, SourceId, Span};
use osh_frontend::{Diagnostic, SourceCursor, SyntaxView};

/// Lexical token kind produced by [`Lexer`].
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum TokenKind {
    Word(SmallBytes),
    IoNumber(Fd),
    IoVar(SmallBytes),
    Newline,
    Semi,
    DoubleSemi,
    SemiAmp,
    SemiPipe,
    DoubleSemiAmp,
    Amp,
    AmpBang,
    AmpPipe,
    AndIf,
    Pipe,
    OrIf,
    PipeAmp,
    LParen,
    RParen,
    ArithCmd(SmallBytes),
    Less,
    Greater,
    DGreater,
    Clobber,
    AppendClobber,
    LessGreat,
    LessAmp,
    GreatAmp,
    AmpGreat,
    AmpGreatClobber,
    AmpDGreat,
    AmpDGreatClobber,
    DLess,
    DLessDash,
    TLess,
    Eof,
}

/// Positioned lexical token with quoting metadata.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
    /// `true` if any quote or backslash escape appeared in a word token.
    pub quoted: bool,
    /// `true` if this token originated from an alias ending in whitespace.
    pub alias_allows_next: bool,
    /// `true` if this token was scanned from an expanded alias body.
    pub from_alias: bool,
}

impl Token {
    /// Returns the word bytes if this token is an unquoted [`TokenKind::Word`].
    #[inline]
    #[must_use]
    pub fn unquoted_word(&self) -> Option<&[u8]> {
        if self.quoted {
            return None;
        }
        match &self.kind {
            TokenKind::Word(b) => Some(b.as_bytes()),
            _ => None,
        }
    }

    /// Returns `true` if this token is an unquoted word matching `kw`.
    #[inline]
    #[must_use]
    pub fn is_keyword(&self, kw: &[u8]) -> bool {
        self.unquoted_word() == Some(kw)
    }
}

/// Active alias expansion frame stacked above the physical [`SourceCursor`].
#[derive(Clone, Debug)]
struct AliasFrame {
    name: SmallBytes,
    buf: Vec<u8>,
    pos: usize,
    origin: Span,
    ends_with_space: bool,
}

/// Byte-level Zsh lexer with alias expansion, cycle protection, and modal scanning.
#[derive(Debug)]
pub struct Lexer<'src, 'view, 'c> {
    cursor: &'c mut SourceCursor<'src>,
    view: SyntaxView<'view>,
    frames: Vec<AliasFrame>,
    last_alias_name: Option<SmallBytes>,
    pub(crate) brace_depth: usize,
}

impl<'src, 'view, 'c> Lexer<'src, 'view, 'c> {
    /// Creates a new Zsh lexer over `cursor` using `view`.
    #[must_use]
    pub fn new(cursor: &'c mut SourceCursor<'src>, view: SyntaxView<'view>) -> Self {
        Self {
            cursor,
            view,
            frames: Vec::new(),
            last_alias_name: None,
            brace_depth: 0,
        }
    }

    /// Returns the most recently expanded alias name (for Zsh `ALIAS_FUNC_DEF` diagnostics).
    #[inline]
    #[must_use]
    pub(crate) fn last_alias_name(&self) -> Option<&[u8]> {
        self.last_alias_name.as_ref().map(SmallBytes::as_bytes)
    }

    /// Returns the source identifier of the underlying cursor.
    #[inline]
    #[must_use]
    pub const fn source_id(&self) -> SourceId {
        self.cursor.source_id()
    }

    /// Returns the active [`SyntaxView`].
    #[inline]
    #[must_use]
    pub const fn view(&self) -> &SyntaxView<'view> {
        &self.view
    }

    /// Slices the underlying physical source buffer over `[start..end]` if in bounds.
    #[inline]
    #[must_use]
    pub fn source_slice(&self, start: usize, end: usize) -> Option<&'src [u8]> {
        let bytes = self.cursor.bytes();
        if start <= end && end <= bytes.len() {
            Some(&bytes[start..end])
        } else {
            None
        }
    }

    /// Reads one physical line directly from the underlying source buffer for here-doc bodies.
    /// Reads one physical line for a pending here-document body along with whether it ended in `\n`.
    pub fn read_heredoc_line_with_nl(&mut self) -> Option<(&'src [u8], bool)> {
        let before = self.cursor.pos();
        let line = self.cursor.read_line()?;
        let had_nl = self.cursor.pos() > before + line.len();
        Some((line, had_nl))
    }

    /// Returns the current byte span anchor (the alias origin when inside an expansion).
    #[must_use]
    pub fn current_span(&self) -> Span {
        if let Some(frame) = self.frames.last() {
            frame.origin
        } else {
            let p = self.cursor.pos();
            self.cursor.span(p, p)
        }
    }

    pub(super) fn pop_exhausted_frames(&mut self) {
        while let Some(frame) = self.frames.last() {
            if frame.pos >= frame.buf.len() {
                self.frames.pop();
            } else {
                break;
            }
        }
    }

    fn active_frame_idx(&self) -> Option<usize> {
        self.frames.iter().rposition(|f| f.pos < f.buf.len())
    }

    pub(super) fn peek_raw(&self) -> Option<u8> {
        if let Some(idx) = self.active_frame_idx() {
            let f = &self.frames[idx];
            f.buf.get(f.pos).copied()
        } else {
            self.cursor.peek()
        }
    }

    pub(super) fn peek_raw_n(&self, n: usize) -> Option<u8> {
        if let Some(idx) = self.active_frame_idx() {
            let f = &self.frames[idx];
            let rem = f.buf.len() - f.pos;
            if n < rem {
                return Some(f.buf[f.pos + n]);
            }
            let mut left = n - rem;
            for earlier in self.frames[..idx].iter().rev() {
                let erem = earlier.buf.len() - earlier.pos;
                if left < erem {
                    return Some(earlier.buf[earlier.pos + left]);
                }
                left -= erem;
            }
            self.cursor.peek_n(left)
        } else {
            self.cursor.peek_n(n)
        }
    }

    pub(super) fn bump_raw(&mut self) -> Option<u8> {
        if let Some(idx) = self.active_frame_idx() {
            let f = &mut self.frames[idx];
            let b = f.buf[f.pos];
            f.pos += 1;
            Some(b)
        } else {
            self.cursor.bump()
        }
    }

    pub(super) fn mark_start(&self) -> (usize, Option<Span>) {
        if let Some(idx) = self.active_frame_idx() {
            (self.frames[idx].pos, Some(self.frames[idx].origin))
        } else {
            (self.cursor.pos(), None)
        }
    }

    pub(super) fn finish_span(&self, mark: (usize, Option<Span>)) -> Span {
        if let Some(origin) = mark.1 {
            origin
        } else {
            self.cursor.span_from(mark.0)
        }
    }

    pub(super) fn skip_horizontal_ws(&mut self) {
        loop {
            match self.peek_raw() {
                Some(b' ' | b'\t' | b'\r') => {
                    self.bump_raw();
                }
                Some(b'\\') if self.peek_raw_n(1) == Some(b'\n') => {
                    self.bump_raw();
                    self.bump_raw();
                }
                _ => break,
            }
        }
    }

    pub(super) fn skip_comment_if_any(&mut self) {
        if self.view.options.interactive_comments && self.peek_raw() == Some(b'#') {
            while let Some(b) = self.peek_raw() {
                if b == b'\n' {
                    break;
                }
                self.bump_raw();
            }
        }
    }

    /// Scans the next shell token, expanding aliases when `cmd_pos` or global aliases apply.
    ///
    /// # Errors
    ///
    /// Returns [`Diagnostic`] on unterminated quotes or nested substitutions.
    pub fn next_token(&mut self, cmd_pos: bool) -> Result<Token, Diagnostic> {
        self.next_token_with_alias(cmd_pos, true)
    }

    fn next_token_with_alias(
        &mut self,
        cmd_pos: bool,
        allow_aliases: bool,
    ) -> Result<Token, Diagnostic> {
        self.pop_exhausted_frames();
        loop {
            self.skip_horizontal_ws();
            self.skip_comment_if_any();
            let from_alias = self.active_frame_idx().is_some();
            let mark = self.mark_start();
            let Some(b) = self.peek_raw() else {
                return Ok(Token {
                    kind: TokenKind::Eof,
                    span: self.finish_span(mark),
                    quoted: false,
                    alias_allows_next: false,
                    from_alias,
                });
            };
            if b == b'\n' {
                self.bump_raw();
                return Ok(Token {
                    kind: TokenKind::Newline,
                    span: self.finish_span(mark),
                    quoted: false,
                    alias_allows_next: false,
                    from_alias,
                });
            }
            if !self.view.options.ignore_braces
                && cmd_pos
                && b == b'{'
                && !self.starts_io_var_brace()
            {
                self.bump_raw();
                return Ok(Token {
                    kind: TokenKind::Word(SmallBytes::from_slice(b"{")),
                    span: self.finish_span(mark),
                    quoted: false,
                    alias_allows_next: false,
                    from_alias,
                });
            }
            if !self.view.options.ignore_braces && self.brace_depth > 0 && b == b'}' {
                self.bump_raw();
                return Ok(Token {
                    kind: TokenKind::Word(SmallBytes::from_slice(b"}")),
                    span: self.finish_span(mark),
                    quoted: false,
                    alias_allows_next: false,
                    from_alias,
                });
            }
            if self.starts_process_subst() || self.starts_numeric_range_glob() {
                let (word, quoted) = self.scan_word(false)?;
                return Ok(Token {
                    kind: TokenKind::Word(word),
                    span: self.finish_span(mark),
                    quoted,
                    alias_allows_next: false,
                    from_alias,
                });
            }
            if cmd_pos && self.is_arith_cmd_ahead() {
                let (body, span) = self.read_arith_cmd_body()?;
                return Ok(Token {
                    kind: TokenKind::ArithCmd(body),
                    span,
                    quoted: false,
                    alias_allows_next: false,
                    from_alias,
                });
            }
            if let Some(op) = self.try_scan_operator() {
                let span = self.finish_span(mark);
                if allow_aliases
                    && self.view.options.alias_mode == AliasMode::GlobalAndSuffix
                    && self.view.aliases.fingerprint() != 0
                    && let Some(op_bytes) = operator_token_bytes(&op)
                    && !self.frames.iter().any(|f| f.name.as_bytes() == op_bytes)
                    && let Some(expanded) = self.view.aliases.lookup_global(op_bytes)
                {
                    let ends_with_space = expanded.ends_with(b" ") || expanded.ends_with(b"\t");
                    let alias_sb = SmallBytes::from_slice(op_bytes);
                    self.last_alias_name = Some(alias_sb.clone());
                    self.frames.push(AliasFrame {
                        name: alias_sb,
                        buf: expanded.to_vec(),
                        pos: 0,
                        origin: span,
                        ends_with_space,
                    });
                    continue;
                }
                return Ok(Token {
                    kind: op,
                    span,
                    quoted: false,
                    alias_allows_next: false,
                    from_alias,
                });
            }
            let (word, quoted) = self.scan_word(false)?;
            let span = self.finish_span(mark);
            if !quoted {
                if let Some(fd) = self.try_io_number(&word) {
                    return Ok(Token {
                        kind: TokenKind::IoNumber(fd),
                        span,
                        quoted: false,
                        alias_allows_next: false,
                        from_alias,
                    });
                }
                if let Some(var) = self.try_io_var(&word) {
                    return Ok(Token {
                        kind: TokenKind::IoVar(var),
                        span,
                        quoted: false,
                        alias_allows_next: false,
                        from_alias,
                    });
                }
                if allow_aliases && let Some(expanded) = self.lookup_alias(word.as_bytes(), cmd_pos)
                {
                    let ends_with_space = expanded.ends_with(b" ") || expanded.ends_with(b"\t");
                    self.last_alias_name = Some(word.clone());
                    self.frames.push(AliasFrame {
                        name: word,
                        buf: expanded.to_vec(),
                        pos: 0,
                        origin: span,
                        ends_with_space,
                    });
                    continue;
                }
                if allow_aliases
                    && cmd_pos
                    && self.view.options.alias_mode == AliasMode::GlobalAndSuffix
                    && self.view.aliases.fingerprint() != 0
                    && let Some(expanded) = self.lookup_suffix_alias(word.as_bytes())
                {
                    let mut buf = Vec::with_capacity(expanded.len() + 1 + word.len());
                    buf.extend_from_slice(expanded);
                    buf.push(b' ');
                    buf.extend_from_slice(word.as_bytes());
                    self.last_alias_name = Some(word.clone());
                    self.frames.push(AliasFrame {
                        name: word,
                        buf,
                        pos: 0,
                        origin: span,
                        ends_with_space: false,
                    });
                    continue;
                }
            }
            let alias_allows_next = self.frames.iter().any(|f| {
                f.ends_with_space
                    && f.pos < f.buf.len()
                    && f.buf[f.pos..].iter().all(|&c| matches!(c, b' ' | b'\t'))
            });
            return Ok(Token {
                kind: TokenKind::Word(word),
                span,
                quoted,
                alias_allows_next,
                from_alias,
            });
        }
    }

    /// Scans the next token inside a `[[ ... ]]` conditional expression.
    ///
    /// When `allow_regex_parens` is `true` (after `=~`), balanced unquoted `(...)`
    /// groups stay part of the returned word token.
    ///
    /// # Errors
    ///
    /// Returns [`Diagnostic`] on unterminated quotes or substitutions.
    pub fn next_cond_token(&mut self, allow_regex_parens: bool) -> Result<Token, Diagnostic> {
        self.pop_exhausted_frames();
        loop {
            self.skip_horizontal_ws();
            if self.peek_raw() == Some(b'\n') {
                self.bump_raw();
                continue;
            }
            self.skip_comment_if_any();
            if self.peek_raw() == Some(b'\n') {
                self.bump_raw();
                continue;
            }
            let mark = self.mark_start();
            let Some(b) = self.peek_raw() else {
                return Ok(Token {
                    kind: TokenKind::Eof,
                    span: self.finish_span(mark),
                    quoted: false,
                    alias_allows_next: false,
                    from_alias: false,
                });
            };
            if !allow_regex_parens {
                if b == b'&' && self.peek_raw_n(1) == Some(b'&') {
                    self.bump_raw();
                    self.bump_raw();
                    return Ok(Token {
                        kind: TokenKind::AndIf,
                        span: self.finish_span(mark),
                        quoted: false,
                        alias_allows_next: false,
                        from_alias: false,
                    });
                }
                if b == b'|' && self.peek_raw_n(1) == Some(b'|') {
                    self.bump_raw();
                    self.bump_raw();
                    return Ok(Token {
                        kind: TokenKind::OrIf,
                        span: self.finish_span(mark),
                        quoted: false,
                        alias_allows_next: false,
                        from_alias: false,
                    });
                }
                if b == b'(' {
                    self.bump_raw();
                    return Ok(Token {
                        kind: TokenKind::LParen,
                        span: self.finish_span(mark),
                        quoted: false,
                        alias_allows_next: false,
                        from_alias: false,
                    });
                }
                if b == b')' {
                    self.bump_raw();
                    return Ok(Token {
                        kind: TokenKind::RParen,
                        span: self.finish_span(mark),
                        quoted: false,
                        alias_allows_next: false,
                        from_alias: false,
                    });
                }
                if b == b';' {
                    self.bump_raw();
                    return Ok(Token {
                        kind: TokenKind::Semi,
                        span: self.finish_span(mark),
                        quoted: false,
                        alias_allows_next: false,
                        from_alias: false,
                    });
                }
                if (b == b'<' || b == b'>')
                    && !self.starts_process_subst()
                    && !self.starts_numeric_range_glob()
                {
                    self.bump_raw();
                    let w = SmallBytes::from_slice(&[b]);
                    return Ok(Token {
                        kind: TokenKind::Word(w),
                        span: self.finish_span(mark),
                        quoted: false,
                        alias_allows_next: false,
                        from_alias: false,
                    });
                }
            }
            let (word, quoted) = self.scan_cond_word(allow_regex_parens)?;
            return Ok(Token {
                kind: TokenKind::Word(word),
                span: self.finish_span(mark),
                quoted,
                alias_allows_next: false,
                from_alias: false,
            });
        }
    }

    pub(super) fn starts_process_subst(&self) -> bool {
        if !self.view.options.process_subst {
            return false;
        }
        matches!(self.peek_raw(), Some(b'<' | b'>' | b'=')) && self.peek_raw_n(1) == Some(b'(')
    }

    pub(super) fn starts_io_var_brace(&self) -> bool {
        if self.peek_raw() != Some(b'{') {
            return false;
        }
        let mut i = 1usize;
        let Some(first) = self.peek_raw_n(i) else {
            return false;
        };
        if !(first.is_ascii_alphabetic() || first == b'_') {
            return false;
        }
        i += 1;
        while let Some(c) = self.peek_raw_n(i) {
            if c.is_ascii_alphanumeric() || c == b'_' {
                i += 1;
            } else if c == b'}' {
                return matches!(self.peek_raw_n(i + 1), Some(b'<' | b'>'));
            } else {
                return false;
            }
        }
        false
    }

    fn lookup_suffix_alias(&self, word: &[u8]) -> Option<&'view [u8]> {
        if word.contains(&b'/') || self.frames.iter().any(|f| f.name.as_bytes() == word) {
            return None;
        }
        let dot = word.iter().rposition(|&b| b == b'.')?;
        if dot == 0 || dot + 1 >= word.len() {
            return None;
        }
        self.view.aliases.lookup_suffix(&word[dot + 1..])
    }

    fn lookup_alias(&self, word: &[u8], cmd_pos: bool) -> Option<&'view [u8]> {
        if word.is_empty() || self.frames.iter().any(|f| f.name.as_bytes() == word) {
            return None;
        }
        if self.view.options.posix_aliases && cond_scan::is_zsh_reserved_word(word) {
            return None;
        }
        match self.view.options.alias_mode {
            AliasMode::Disabled => None,
            AliasMode::CommandPosition => {
                if cmd_pos {
                    self.view.aliases.lookup_normal(word)
                } else {
                    None
                }
            }
            AliasMode::GlobalAndSuffix => {
                if cmd_pos {
                    self.view
                        .aliases
                        .lookup_normal(word)
                        .or_else(|| self.view.aliases.lookup_global(word))
                } else {
                    self.view.aliases.lookup_global(word)
                }
            }
        }
    }

    fn try_io_number(&self, word: &SmallBytes) -> Option<Fd> {
        if !matches!(self.peek_raw(), Some(b'<' | b'>')) {
            return None;
        }
        let bytes = word.as_bytes();
        if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
            return None;
        }
        let s = std::str::from_utf8(bytes).ok()?;
        let n: i32 = s.parse().ok()?;
        Fd::new(n).ok()
    }

    fn try_io_var(&self, word: &SmallBytes) -> Option<SmallBytes> {
        if !matches!(self.peek_raw(), Some(b'<' | b'>')) {
            return None;
        }
        let bytes = word.as_bytes();
        if bytes.len() < 3 || bytes[0] != b'{' || bytes[bytes.len() - 1] != b'}' {
            return None;
        }
        let inner = &bytes[1..bytes.len() - 1];
        if is_valid_ident(inner) {
            Some(SmallBytes::from_slice(inner))
        } else {
            None
        }
    }

    fn try_scan_operator(&mut self) -> Option<TokenKind> {
        let b0 = self.peek_raw()?;
        let b1 = self.peek_raw_n(1);
        let b2 = self.peek_raw_n(2);
        let b3 = self.peek_raw_n(3);
        let (kind, consume) = match (b0, b1, b2, b3) {
            (b';', Some(b';'), Some(b'&'), _) => (TokenKind::DoubleSemiAmp, 3),
            (b';', Some(b';'), _, _) => (TokenKind::DoubleSemi, 2),
            (b';', Some(b'&'), _, _) => (TokenKind::SemiAmp, 2),
            (b';', Some(b'|'), _, _) => (TokenKind::SemiPipe, 2),
            (b';', _, _, _) => (TokenKind::Semi, 1),
            (b'&', Some(b'&'), _, _) => (TokenKind::AndIf, 2),
            (b'&', Some(b'>'), Some(b'>'), Some(b'|' | b'!')) => (TokenKind::AmpDGreatClobber, 4),
            (b'&', Some(b'>'), Some(b'>'), _) => (TokenKind::AmpDGreat, 3),
            (b'&', Some(b'>'), Some(b'|' | b'!'), _) => (TokenKind::AmpGreatClobber, 3),
            (b'&', Some(b'>'), _, _) => (TokenKind::AmpGreat, 2),
            (b'&', Some(b'!'), _, _) => (TokenKind::AmpBang, 2),
            (b'&', Some(b'|'), _, _) => (TokenKind::AmpPipe, 2),
            (b'&', _, _, _) => (TokenKind::Amp, 1),
            (b'|', Some(b'|'), _, _) => (TokenKind::OrIf, 2),
            (b'|', Some(b'&'), _, _) => (TokenKind::PipeAmp, 2),
            (b'|', _, _, _) => (TokenKind::Pipe, 1),
            (b'(', _, _, _) => (TokenKind::LParen, 1),
            (b')', _, _, _) => (TokenKind::RParen, 1),
            (b'<', Some(b'<'), Some(b'<'), _) => (TokenKind::TLess, 3),
            (b'<', Some(b'<'), Some(b'-'), _) => (TokenKind::DLessDash, 3),
            (b'<', Some(b'<'), _, _) => (TokenKind::DLess, 2),
            (b'<', Some(b'>'), _, _) => (TokenKind::LessGreat, 2),
            (b'<', Some(b'&'), _, _) => (TokenKind::LessAmp, 2),
            (b'<', _, _, _) => (TokenKind::Less, 1),
            (b'>', Some(b'>'), Some(b'&'), Some(b'|' | b'!')) => (TokenKind::AmpDGreatClobber, 4),
            (b'>', Some(b'>'), Some(b'&'), _) => (TokenKind::AmpDGreat, 3),
            (b'>', Some(b'>'), Some(b'|' | b'!'), _) => (TokenKind::AppendClobber, 3),
            (b'>', Some(b'>'), _, _) => (TokenKind::DGreater, 2),
            (b'>', Some(b'&'), Some(b'|' | b'!'), _) => (TokenKind::AmpGreatClobber, 3),
            (b'>', Some(b'|' | b'!'), _, _) => (TokenKind::Clobber, 2),
            (b'>', Some(b'&'), _, _) => (TokenKind::GreatAmp, 2),
            (b'>', _, _, _) => (TokenKind::Greater, 1),
            _ => return None,
        };
        for _ in 0..consume {
            self.bump_raw();
        }
        Some(kind)
    }
}

#[inline]
pub(crate) fn is_valid_ident(bytes: &[u8]) -> bool {
    let Some((&first, rest)) = bytes.split_first() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && rest.iter().all(|&b| b.is_ascii_alphanumeric() || b == b'_')
}

#[inline]
pub(super) fn is_meta(b: u8) -> bool {
    matches!(
        b,
        b' ' | b'\t' | b'\r' | b'\n' | b';' | b'&' | b'|' | b'(' | b')' | b'<' | b'>'
    )
}

#[inline]
pub(super) fn is_extglob_prefix(out: &[u8]) -> bool {
    matches!(out.last(), Some(b'?' | b'*' | b'+' | b'@' | b'!'))
}

fn operator_token_bytes(op: &TokenKind) -> Option<&'static [u8]> {
    match op {
        TokenKind::Semi => Some(b";"),
        TokenKind::DoubleSemi => Some(b";;"),
        TokenKind::SemiAmp => Some(b";&"),
        TokenKind::SemiPipe => Some(b";|"),
        TokenKind::DoubleSemiAmp => Some(b";;&"),
        TokenKind::Amp => Some(b"&"),
        TokenKind::AmpBang => Some(b"&!"),
        TokenKind::AmpPipe => Some(b"&|"),
        TokenKind::AndIf => Some(b"&&"),
        TokenKind::Pipe => Some(b"|"),
        TokenKind::OrIf => Some(b"||"),
        TokenKind::PipeAmp => Some(b"|&"),
        _ => None,
    }
}
