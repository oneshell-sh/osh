//! Bash 5.x and POSIX shell lexer with command-position alias expansion,
//! redirection operators, conditional-word scanning, and here-document reading.

mod cond_case;
mod scan_quoted;

use osh_core::{AliasMode, DialectId, Fd, SmallBytes, SourceId, Span};
use osh_frontend::{Diagnostic, SourceCursor, SyntaxView};

use crate::scan::{is_meta, is_valid_ident};

/// Redirection operator token kind.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum RedirOp {
    Less,
    Greater,
    DGreater,
    LessGreater,
    Clobber,
    LessAnd,
    GreaterAnd,
    DLess,
    DLessDash,
    TLess,
    AndGreater,
    AndDGreater,
}

/// Optional file-descriptor prefix attached to a redirection token.
#[derive(Clone, Eq, PartialEq, Debug)]
pub(crate) enum RedirPrefix {
    None,
    Fd(Fd),
    Var(SmallBytes),
}

/// Lexical token produced by [`Lexer`].
#[derive(Clone, Eq, PartialEq, Debug)]
pub(crate) enum TokenKind {
    Word(SmallBytes),
    Newline,
    Semi,
    DoubleSemi,
    SemiAmp,
    DoubleSemiAmp,
    Amp,
    AndIf,
    Pipe,
    PipeAmp,
    OrIf,
    LParen,
    RParen,
    ArithCmd(SmallBytes),
    Redir { prefix: RedirPrefix, op: RedirOp },
    Eof,
}

/// Positioned lexical token.
#[derive(Clone, Eq, PartialEq, Debug)]
pub(crate) struct Token {
    pub kind: TokenKind,
    pub span: Span,
    pub quoted: bool,
}

impl Token {
    #[inline]
    pub(crate) fn unquoted_word(&self) -> Option<&[u8]> {
        if self.quoted {
            return None;
        }
        match &self.kind {
            TokenKind::Word(w) => Some(w.as_bytes()),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn is_keyword(&self, kw: &[u8]) -> bool {
        self.unquoted_word() == Some(kw)
    }
}

struct AliasFrame {
    name: SmallBytes,
    buf: Vec<u8>,
    pos: usize,
    origin: Span,
    ends_with_space: bool,
}

/// Incremental Bash/POSIX lexer reading from a [`SourceCursor`].
pub(crate) struct Lexer<'src, 'view, 'c> {
    cursor: &'c mut SourceCursor<'src>,
    view: SyntaxView<'view>,
    dialect: DialectId,
    frames: Vec<AliasFrame>,
    expand_next_alias: bool,
    /// Whether the words are the items of `name=(…)`, which may start with a subscript.
    pub(crate) in_array_items: bool,
}

impl<'src, 'view, 'c> Lexer<'src, 'view, 'c> {
    pub(crate) fn new(
        cursor: &'c mut SourceCursor<'src>,
        view: SyntaxView<'view>,
        dialect: DialectId,
    ) -> Self {
        Self {
            cursor,
            view,
            dialect,
            frames: Vec::new(),
            expand_next_alias: false,
            in_array_items: false,
        }
    }

    #[inline]
    pub(crate) fn source_id(&self) -> SourceId {
        self.cursor.source_id()
    }

    #[inline]
    pub(crate) fn view(&self) -> &SyntaxView<'view> {
        &self.view
    }

    #[inline]
    pub(crate) fn is_bash(&self) -> bool {
        self.dialect != DialectId::Posix
    }

    #[inline]
    pub(crate) fn current_span(&self) -> Span {
        let p = self.cursor.pos() as u32;
        Span::new(self.cursor.source_id(), p, p)
    }

    pub(crate) fn source_slice(&self, start: usize, end: usize) -> Option<&[u8]> {
        let bytes = self.cursor.bytes();
        (start <= end && end <= bytes.len()).then(|| &bytes[start..end])
    }

    fn pop_exhausted_frames(&mut self) {
        while let Some(top) = self.frames.last() {
            if top.pos >= top.buf.len() {
                let ended_space = top.ends_with_space;
                self.frames.pop();
                if ended_space {
                    self.expand_next_alias = true;
                }
            } else {
                break;
            }
        }
    }

    pub(crate) fn peek_byte(&mut self) -> Option<u8> {
        self.pop_exhausted_frames();
        self.peek_raw()
    }

    fn peek_raw(&self) -> Option<u8> {
        for frame in self.frames.iter().rev() {
            if frame.pos < frame.buf.len() {
                return Some(frame.buf[frame.pos]);
            }
        }
        self.cursor.peek()
    }

    fn peek_raw_n(&self, mut n: usize) -> Option<u8> {
        for frame in self.frames.iter().rev() {
            let rem = frame.buf.len().saturating_sub(frame.pos);
            if n < rem {
                return Some(frame.buf[frame.pos + n]);
            }
            n -= rem;
        }
        self.cursor.peek_n(n)
    }

    pub(crate) fn bump_byte(&mut self) -> Option<u8> {
        self.pop_exhausted_frames();
        if let Some(frame) = self.frames.last_mut()
            && frame.pos < frame.buf.len()
        {
            let b = frame.buf[frame.pos];
            frame.pos += 1;
            return Some(b);
        }
        self.cursor.bump()
    }

    fn mark_start(&self) -> (usize, Option<Span>) {
        if let Some(frame) = self.frames.last() {
            (self.cursor.pos(), Some(frame.origin))
        } else {
            (self.cursor.pos(), None)
        }
    }

    fn finish_span(&self, mark: (usize, Option<Span>)) -> Span {
        if let Some(origin) = mark.1 {
            return origin;
        }
        Span::new(
            self.cursor.source_id(),
            mark.0 as u32,
            self.cursor.pos() as u32,
        )
    }

    fn skip_horizontal_ws(&mut self) {
        loop {
            self.pop_exhausted_frames();
            match self.peek_raw() {
                Some(b' ' | b'\t' | b'\r') => {
                    let _ = self.bump_byte();
                }
                Some(b'\\') if self.peek_raw_n(1) == Some(b'\n') => {
                    let _ = self.bump_byte();
                    let _ = self.bump_byte();
                }
                _ => break,
            }
        }
    }

    fn skip_comment_if_any(&mut self) {
        if self.view.options.interactive_comments && self.peek_raw() == Some(b'#') {
            while let Some(b) = self.peek_raw() {
                if b == b'\n' {
                    break;
                }
                let _ = self.bump_byte();
            }
        }
    }

    pub(crate) fn skip_ws_and_comments(&mut self) {
        self.skip_horizontal_ws();
        self.skip_comment_if_any();
    }

    pub(crate) fn starts_with_double_lparen(&mut self) -> bool {
        self.skip_horizontal_ws();
        self.peek_raw() == Some(b'(') && self.peek_raw_n(1) == Some(b'(')
    }

    pub(crate) fn is_keyword_ahead(&mut self, kw: &[u8]) -> bool {
        self.skip_ws_and_comments();
        kw.iter()
            .enumerate()
            .all(|(i, &b)| self.peek_raw_n(i) == Some(b))
            && self.peek_raw_n(kw.len()).is_none_or(is_meta)
    }

    pub(crate) fn starts_case_arm_open_paren(&mut self) -> bool {
        self.skip_horizontal_ws();
        self.peek_raw() == Some(b'(')
    }

    fn starts_process_subst(&self) -> bool {
        self.is_bash()
            && self.view.options.process_subst
            && matches!(self.peek_raw(), Some(b'<' | b'>'))
            && self.peek_raw_n(1) == Some(b'(')
    }

    /// Reads the next shell token in command or argument position.
    pub(crate) fn next_token(&mut self, cmd_pos: bool) -> Result<Token, Diagnostic> {
        let allow_alias = cmd_pos || std::mem::take(&mut self.expand_next_alias);
        loop {
            self.skip_ws_and_comments();
            let mark = self.mark_start();
            let Some(b) = self.peek_raw() else {
                return Ok(Token {
                    kind: TokenKind::Eof,
                    span: self.finish_span(mark),
                    quoted: false,
                });
            };
            match b {
                b'\n' => {
                    let _ = self.bump_byte();
                    return Ok(Token {
                        kind: TokenKind::Newline,
                        span: self.finish_span(mark),
                        quoted: false,
                    });
                }
                b';' => {
                    let _ = self.bump_byte();
                    let kind = match self.peek_raw() {
                        Some(b';') => {
                            let _ = self.bump_byte();
                            if self.is_bash() && self.peek_raw() == Some(b'&') {
                                let _ = self.bump_byte();
                                TokenKind::DoubleSemiAmp
                            } else {
                                TokenKind::DoubleSemi
                            }
                        }
                        Some(b'&') => {
                            let _ = self.bump_byte();
                            TokenKind::SemiAmp
                        }
                        _ => TokenKind::Semi,
                    };
                    return Ok(Token {
                        kind,
                        span: self.finish_span(mark),
                        quoted: false,
                    });
                }
                b'|' => {
                    let _ = self.bump_byte();
                    let kind = match self.peek_raw() {
                        Some(b'|') => {
                            let _ = self.bump_byte();
                            TokenKind::OrIf
                        }
                        Some(b'&') if self.is_bash() => {
                            let _ = self.bump_byte();
                            TokenKind::PipeAmp
                        }
                        _ => TokenKind::Pipe,
                    };
                    return Ok(Token {
                        kind,
                        span: self.finish_span(mark),
                        quoted: false,
                    });
                }
                b'&' => {
                    let _ = self.bump_byte();
                    if self.peek_raw() == Some(b'&') {
                        let _ = self.bump_byte();
                        return Ok(Token {
                            kind: TokenKind::AndIf,
                            span: self.finish_span(mark),
                            quoted: false,
                        });
                    }
                    if self.is_bash() && self.peek_raw() == Some(b'>') {
                        let _ = self.bump_byte();
                        let op = if self.peek_raw() == Some(b'>') {
                            let _ = self.bump_byte();
                            RedirOp::AndDGreater
                        } else {
                            RedirOp::AndGreater
                        };
                        return Ok(Token {
                            kind: TokenKind::Redir {
                                prefix: RedirPrefix::None,
                                op,
                            },
                            span: self.finish_span(mark),
                            quoted: false,
                        });
                    }
                    return Ok(Token {
                        kind: TokenKind::Amp,
                        span: self.finish_span(mark),
                        quoted: false,
                    });
                }
                b'(' => {
                    if self.is_bash()
                        && cmd_pos
                        && self.peek_raw_n(1) == Some(b'(')
                        && let Some(tok) = self.try_scan_arith_cmd(mark)?
                    {
                        return Ok(tok);
                    }
                    let _ = self.bump_byte();
                    return Ok(Token {
                        kind: TokenKind::LParen,
                        span: self.finish_span(mark),
                        quoted: false,
                    });
                }
                b')' => {
                    let _ = self.bump_byte();
                    return Ok(Token {
                        kind: TokenKind::RParen,
                        span: self.finish_span(mark),
                        quoted: false,
                    });
                }
                b'<' | b'>' if !self.starts_process_subst() => {
                    let op = self.scan_redir_op(mark)?;
                    return Ok(Token {
                        kind: TokenKind::Redir {
                            prefix: RedirPrefix::None,
                            op,
                        },
                        span: self.finish_span(mark),
                        quoted: false,
                    });
                }
                _ => {
                    if let Some(tok) = self.try_scan_prefixed_redir(mark)? {
                        return Ok(tok);
                    }
                    let (word, quoted) = self.scan_word(mark)?;
                    let span = self.finish_span(mark);
                    if allow_alias
                        && !quoted
                        && self.view.options.alias_mode != AliasMode::Disabled
                        && !self.is_reserved_word(word.as_bytes())
                        && let Some(expanded) = self.lookup_alias(word.as_bytes())
                    {
                        let ends_with_space = expanded.ends_with(b" ") || expanded.ends_with(b"\t");
                        self.frames.push(AliasFrame {
                            name: word,
                            buf: expanded.to_vec(),
                            pos: 0,
                            origin: span,
                            ends_with_space,
                        });
                        continue;
                    }
                    return Ok(Token {
                        kind: TokenKind::Word(word),
                        span,
                        quoted,
                    });
                }
            }
        }
    }

    fn lookup_alias(&self, name: &[u8]) -> Option<&'view [u8]> {
        if self.frames.iter().any(|f| f.name.as_bytes() == name) {
            return None;
        }
        self.view.aliases.lookup_normal(name)
    }

    fn is_reserved_word(&self, w: &[u8]) -> bool {
        matches!(
            w,
            b"!" | b"{"
                | b"}"
                | b"case"
                | b"do"
                | b"done"
                | b"elif"
                | b"else"
                | b"esac"
                | b"fi"
                | b"for"
                | b"if"
                | b"in"
                | b"then"
                | b"until"
                | b"while"
        ) || (self.is_bash()
            && matches!(
                w,
                b"[[" | b"]]" | b"coproc" | b"function" | b"select" | b"time"
            ))
    }

    fn try_scan_prefixed_redir(
        &mut self,
        mark: (usize, Option<Span>),
    ) -> Result<Option<Token>, Diagnostic> {
        let first = self.peek_raw();
        if first.is_some_and(|b| b.is_ascii_digit()) {
            let mut i = 0usize;
            while self.peek_raw_n(i).is_some_and(|b| b.is_ascii_digit()) {
                i += 1;
            }
            if matches!(self.peek_raw_n(i), Some(b'<' | b'>'))
                && self.peek_raw_n(i + 1) != Some(b'(')
            {
                let mut digits = Vec::with_capacity(i);
                for _ in 0..i {
                    digits.push(self.bump_byte().expect("checked digit"));
                }
                let fd_num = std::str::from_utf8(&digits)
                    .ok()
                    .and_then(|s| s.parse::<i32>().ok())
                    .ok_or_else(|| {
                        Diagnostic::new(self.finish_span(mark), "invalid file descriptor")
                    })?;
                let fd = Fd::new(fd_num).map_err(|_| {
                    Diagnostic::new(self.finish_span(mark), "invalid file descriptor")
                })?;
                let op = self.scan_redir_op(mark)?;
                return Ok(Some(Token {
                    kind: TokenKind::Redir {
                        prefix: RedirPrefix::Fd(fd),
                        op,
                    },
                    span: self.finish_span(mark),
                    quoted: false,
                }));
            }
        }
        if self.is_bash() && first == Some(b'{') {
            let mut i = 1usize;
            let mut var = Vec::new();
            while let Some(c) = self.peek_raw_n(i) {
                if c == b'}' {
                    break;
                }
                if !c.is_ascii_alphanumeric() && c != b'_' {
                    return Ok(None);
                }
                var.push(c);
                i += 1;
            }
            if is_valid_ident(&var)
                && self.peek_raw_n(i) == Some(b'}')
                && matches!(self.peek_raw_n(i + 1), Some(b'<' | b'>'))
                && self.peek_raw_n(i + 2) != Some(b'(')
            {
                for _ in 0..=i {
                    let _ = self.bump_byte();
                }
                let op = self.scan_redir_op(mark)?;
                return Ok(Some(Token {
                    kind: TokenKind::Redir {
                        prefix: RedirPrefix::Var(SmallBytes::from(var)),
                        op,
                    },
                    span: self.finish_span(mark),
                    quoted: false,
                }));
            }
        }
        Ok(None)
    }

    fn scan_redir_op(&mut self, mark: (usize, Option<Span>)) -> Result<RedirOp, Diagnostic> {
        match self.bump_byte() {
            Some(b'<') => match self.peek_raw() {
                Some(b'<') => {
                    let _ = self.bump_byte();
                    match self.peek_raw() {
                        Some(b'<') => {
                            if !self.is_bash() {
                                return Err(Diagnostic::new(
                                    self.finish_span(mark),
                                    "here-string '<<<' is not supported in POSIX mode",
                                ));
                            }
                            let _ = self.bump_byte();
                            Ok(RedirOp::TLess)
                        }
                        Some(b'-') => {
                            let _ = self.bump_byte();
                            Ok(RedirOp::DLessDash)
                        }
                        _ => Ok(RedirOp::DLess),
                    }
                }
                Some(b'&') => {
                    let _ = self.bump_byte();
                    Ok(RedirOp::LessAnd)
                }
                Some(b'>') => {
                    let _ = self.bump_byte();
                    Ok(RedirOp::LessGreater)
                }
                _ => Ok(RedirOp::Less),
            },
            Some(b'>') => match self.peek_raw() {
                Some(b'>') => {
                    let _ = self.bump_byte();
                    Ok(RedirOp::DGreater)
                }
                Some(b'&') => {
                    let _ = self.bump_byte();
                    Ok(RedirOp::GreaterAnd)
                }
                Some(b'|') => {
                    let _ = self.bump_byte();
                    Ok(RedirOp::Clobber)
                }
                _ => Ok(RedirOp::Greater),
            },
            _ => Err(Diagnostic::new(
                self.finish_span(mark),
                "expected redirection operator",
            )),
        }
    }

    /// Scans Bash `(( ... ))` arithmetic command if the matching `))` exists without being
    /// a nested subshell `( (...) )`.
    fn try_scan_arith_cmd(
        &mut self,
        mark: (usize, Option<Span>),
    ) -> Result<Option<Token>, Diagnostic> {
        // Look ahead to see if `((` closes with `))` at depth 0 (not `) ... )`).
        let mut i = 2usize;
        let mut depth = 0usize;
        let mut in_sq = false;
        let mut in_dq = false;
        let mut is_arith = false;
        while let Some(c) = self.peek_raw_n(i) {
            if in_sq {
                if c == b'\'' {
                    in_sq = false;
                }
                i += 1;
                continue;
            }
            if c == b'\\' {
                i += 2;
                continue;
            }
            if in_dq {
                if c == b'"' {
                    in_dq = false;
                }
                i += 1;
                continue;
            }
            match c {
                b'\'' => in_sq = true,
                b'"' => in_dq = true,
                b'(' => depth += 1,
                b')' => {
                    if depth == 0 {
                        if self.peek_raw_n(i + 1) == Some(b')') {
                            is_arith = true;
                        }
                        break;
                    }
                    depth -= 1;
                }
                _ => {}
            }
            i += 1;
        }
        if !is_arith {
            return Ok(None);
        }
        let _ = self.bump_byte();
        let _ = self.bump_byte();
        let mut body = Vec::new();
        for _ in 2..i {
            body.push(self.bump_byte().expect("checked lookahead"));
        }
        let _ = self.bump_byte();
        let _ = self.bump_byte();
        Ok(Some(Token {
            kind: TokenKind::ArithCmd(SmallBytes::from(body)),
            span: self.finish_span(mark),
            quoted: false,
        }))
    }

    /// Scans a Bash `(( ... ))` expression body (used by `for (( init; cond; step ))`).
    pub(crate) fn scan_double_paren_body(&mut self) -> Result<(SmallBytes, Span), Diagnostic> {
        self.skip_horizontal_ws();
        let mark = self.mark_start();
        if self.peek_raw() != Some(b'(') || self.peek_raw_n(1) != Some(b'(') {
            return Err(Diagnostic::new(self.finish_span(mark), "expected '(('"));
        }
        let _ = self.bump_byte();
        let _ = self.bump_byte();
        let mut out = Vec::new();
        let mut depth = 0usize;
        while let Some(b) = self.peek_raw() {
            match b {
                b'\\' => {
                    out.push(self.bump_byte().expect("\\"));
                    if let Some(c) = self.bump_byte() {
                        out.push(c);
                    }
                }
                b'\'' => self.scan_single_quoted(&mut out, mark)?,
                b'"' => self.scan_double_quoted(&mut out, mark)?,
                b'(' => {
                    depth += 1;
                    out.push(self.bump_byte().expect("("));
                }
                b')' => {
                    if depth == 0 && self.peek_raw_n(1) == Some(b')') {
                        let _ = self.bump_byte();
                        let _ = self.bump_byte();
                        return Ok((SmallBytes::from(out), self.finish_span(mark)));
                    }
                    depth = depth.saturating_sub(1);
                    out.push(self.bump_byte().expect(")"));
                }
                _ => out.push(self.bump_byte().expect("byte")),
            }
        }
        Err(Diagnostic::unclosed(
            self.finish_span(mark),
            b')',
            "unterminated '(( ... ))'",
        ))
    }
}
