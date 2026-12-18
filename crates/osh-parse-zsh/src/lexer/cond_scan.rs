use osh_core::{SmallBytes, Span};
use osh_frontend::Diagnostic;

use crate::word::case_paren::CaseParenTracker;

use super::{Lexer, TokenKind};

pub(crate) fn operator_token_bytes(op: &TokenKind) -> Option<&'static [u8]> {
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

pub(super) fn is_zsh_reserved_word(word: &[u8]) -> bool {
    matches!(
        word,
        b"!" | b"[["
            | b"{"
            | b"}"
            | b"always"
            | b"case"
            | b"coproc"
            | b"declare"
            | b"do"
            | b"done"
            | b"elif"
            | b"else"
            | b"end"
            | b"esac"
            | b"export"
            | b"fi"
            | b"float"
            | b"for"
            | b"foreach"
            | b"function"
            | b"if"
            | b"integer"
            | b"local"
            | b"nocorrect"
            | b"private"
            | b"readonly"
            | b"repeat"
            | b"select"
            | b"then"
            | b"time"
            | b"typeset"
            | b"until"
            | b"while"
    )
}

pub(crate) fn decode_utf8_char_at(bytes: &[u8], pos: usize) -> Option<(char, usize)> {
    let rest = bytes.get(pos..)?;
    let ch = match std::str::from_utf8(rest) {
        Ok(s) => s.chars().next()?,
        Err(e) if e.valid_up_to() > 0 => std::str::from_utf8(&rest[..e.valid_up_to()])
            .ok()?
            .chars()
            .next()?,
        Err(_) => return None,
    };
    Some((ch, ch.len_utf8()))
}

pub(crate) fn scan_ident_end(bytes: &[u8], start: usize, posix_identifiers: bool) -> usize {
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        if b < 0x80 {
            let ok = if i == start {
                b.is_ascii_alphabetic() || b == b'_'
            } else {
                b.is_ascii_alphanumeric() || b == b'_'
            };
            if ok {
                i += 1;
                continue;
            }
            break;
        }
        if posix_identifiers {
            break;
        }
        if let Some((ch, len)) = decode_utf8_char_at(bytes, i)
            && ch.is_alphanumeric()
        {
            i += len;
            continue;
        }
        break;
    }
    i
}

pub(crate) fn is_valid_ident_with(bytes: &[u8], posix_identifiers: bool) -> bool {
    !bytes.is_empty() && scan_ident_end(bytes, 0, posix_identifiers) == bytes.len()
}

pub(super) fn is_assign_prefix(out: &[u8], posix_identifiers: bool) -> bool {
    let Some(lhs) = out.strip_suffix(b"+=").or_else(|| out.strip_suffix(b"=")) else {
        return false;
    };
    let name = match lhs.iter().position(|&b| b == b'[') {
        Some(pos) if lhs.ends_with(b"]") => &lhs[..pos],
        Some(_) => return false,
        None => lhs,
    };
    is_valid_ident_with(name, posix_identifiers)
}

impl<'src, 'view, 'c> Lexer<'src, 'view, 'c> {
    /// Skips horizontal whitespace and comments without pulling a token.
    pub(crate) fn skip_ws_and_comments(&mut self) {
        self.pop_exhausted_frames();
        self.skip_horizontal_ws();
        self.skip_comment_if_any();
    }

    /// Returns `true` if a closing `]` appears before whitespace or command separator.
    pub(super) fn has_bracket_close_before_ws(&self) -> bool {
        let (mut i, mut first) = (0usize, true);
        while let Some(b) = self.peek_raw_n(i) {
            if matches!(b, b' ' | b'\t' | b'\n' | b';' | b'&' | b'|') {
                return false;
            }
            if b == b'\\' {
                i += 2;
                first = false;
                continue;
            }
            if b == b']' && !first {
                return true;
            }
            if !(first && matches!(b, b'!' | b'^')) {
                first = false;
            }
            i += 1;
        }
        false
    }

    #[inline]
    pub(crate) fn peek_byte(&self) -> Option<u8> {
        self.peek_raw()
    }

    pub(crate) fn peek_byte_n(&self, n: usize) -> Option<u8> {
        self.peek_raw_n(n)
    }

    /// Non-lexing lookahead checking whether the next non-blank characters start a redirection.
    pub(crate) fn starts_redir_ahead(&mut self) -> bool {
        self.pop_exhausted_frames();
        self.skip_horizontal_ws();
        match self.peek_raw() {
            Some(b'<' | b'>') => !self.starts_process_subst(),
            Some(b'&') => self.peek_raw_n(1) == Some(b'>'),
            Some(b) if b.is_ascii_digit() => {
                let mut i = 1usize;
                while self.peek_raw_n(i).is_some_and(|c| c.is_ascii_digit()) {
                    i += 1;
                }
                matches!(self.peek_raw_n(i), Some(b'<' | b'>'))
            }
            Some(b'{') => self.starts_io_var_brace(),
            _ => false,
        }
    }

    /// Non-lexing lookahead checking whether the next non-blank character is `(`.
    pub(crate) fn starts_lparen_ahead(&mut self) -> bool {
        self.pop_exhausted_frames();
        self.skip_horizontal_ws();
        self.peek_raw() == Some(b'(')
    }

    /// Non-lexing lookahead checking whether the next non-blank characters start `((`.
    pub(crate) fn starts_with_double_lparen(&mut self) -> bool {
        self.pop_exhausted_frames();
        self.skip_horizontal_ws();
        self.peek_raw() == Some(b'(') && self.peek_raw_n(1) == Some(b'(')
    }

    /// Pushes a global alias frame if `word` matches an active global alias.
    pub(crate) fn try_expand_global_alias(&mut self, word: &SmallBytes, span: Span) -> bool {
        if let Some(expanded) = self.lookup_alias(word.as_bytes(), false) {
            let ends_with_space = expanded.ends_with(b" ") || expanded.ends_with(b"\t");
            self.frames.push(super::AliasFrame {
                name: word.clone(),
                buf: expanded.to_vec(),
                pos: 0,
                origin: span,
                ends_with_space,
            });
            true
        } else {
            false
        }
    }

    #[inline]
    pub(crate) fn bump_byte(&mut self) -> Option<u8> {
        self.bump_raw()
    }

    /// Returns `true` if the upcoming raw bytes match unquoted keyword `kw` followed by a delimiter.
    pub(crate) fn is_keyword_ahead(&mut self, kw: &[u8]) -> bool {
        self.skip_ws_and_comments();
        kw.iter()
            .enumerate()
            .all(|(i, &b)| self.peek_raw_n(i) == Some(b))
            && self.peek_raw_n(kw.len()).is_none_or(super::is_meta)
    }

    /// Returns `true` if the upcoming unconsumed input starts a Zsh numeric range glob `<[digits]-[digits]>`.
    pub(super) fn starts_numeric_range_glob(&self) -> bool {
        if self.view.options.sh_glob || self.peek_raw() != Some(b'<') {
            return false;
        }
        let mut i = 1usize;
        while self.peek_raw_n(i).is_some_and(|b| b.is_ascii_digit()) {
            i += 1;
        }
        if self.peek_raw_n(i) != Some(b'-') {
            return false;
        }
        i += 1;
        while self.peek_raw_n(i).is_some_and(|b| b.is_ascii_digit()) {
            i += 1;
        }
        self.peek_raw_n(i) == Some(b'>')
    }

    /// Returns `true` if the upcoming `(` starts a `case` arm's optional leading `(`.
    pub(crate) fn starts_case_arm_open_paren(&mut self) -> bool {
        self.pop_exhausted_frames();
        self.skip_horizontal_ws();
        if self.peek_raw() != Some(b'(') {
            return false;
        }
        let Some(close) = self.find_matching_case_paren_offset(0) else {
            return true;
        };
        matches!(
            self.peek_raw_n(close + 1),
            None | Some(b' ' | b'\t' | b'\r' | b'\n' | b';' | b'&' | b'#')
        )
    }

    fn find_matching_case_paren_offset(&self, start: usize) -> Option<usize> {
        let (mut i, mut depth, mut in_single, mut in_double) = (start, 0usize, false, false);
        while let Some(b) = self.peek_raw_n(i) {
            if in_single {
                in_single = b != b'\'';
                i += 1;
                continue;
            }
            if b == b'\\' {
                i += 2;
                continue;
            }
            if in_double {
                in_double = b != b'"';
                i += 1;
                continue;
            }
            match b {
                b'\'' => in_single = true,
                b'"' => in_double = true,
                b'[' => {
                    i += 1;
                    let mut first = true;
                    while let Some(cb) = self.peek_raw_n(i) {
                        if cb == b'\\' {
                            i += 2;
                            first = false;
                            continue;
                        }
                        if cb == b'[' && self.peek_raw_n(i + 1) == Some(b':') {
                            i += 2;
                            while let Some(nb) = self.peek_raw_n(i) {
                                i += 1;
                                if nb == b':' && self.peek_raw_n(i) == Some(b']') {
                                    i += 1;
                                    break;
                                }
                            }
                            first = false;
                            continue;
                        }
                        i += 1;
                        if cb == b']' && !first {
                            break;
                        }
                        if !(first && matches!(cb, b'!' | b'^')) {
                            first = false;
                        }
                    }
                    continue;
                }
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(i);
                    }
                }
                _ => {}
            }
            i += 1;
        }
        None
    }

    /// Scans one pattern inside a `case` arm until a top-level `|` or `)`.
    pub(crate) fn scan_case_pattern(
        &mut self,
        has_leading_paren: bool,
    ) -> Result<(SmallBytes, Span, bool), Diagnostic> {
        loop {
            self.pop_exhausted_frames();
            self.skip_horizontal_ws();
            let mark = self.mark_start();
            let (mut out, mut quoted, mut paren_depth, mut last_non_ws_len) =
                (Vec::new(), false, 0usize, 0usize);
            let mut last_non_ws_span = self.finish_span(mark);

            while let Some(b) = self.peek_raw() {
                if paren_depth == 0
                    && (matches!(b, b'\r' | b'\n' | b';' | b'&' | b'|' | b')')
                        || (!has_leading_paren && matches!(b, b' ' | b'\t')))
                {
                    break;
                }
                let non_ws = if let Some(emitted) =
                    self.try_scan_shell_atom(&mut out, &mut quoted, mark, false, true, true)?
                {
                    emitted
                } else {
                    match b {
                        b'[' => {
                            out.push(self.bump_raw().expect("checked"));
                            self.scan_bracket_group_inner(&mut out, mark, true)?;
                            true
                        }
                        b'(' => {
                            paren_depth += 1;
                            out.push(self.bump_raw().expect("checked"));
                            true
                        }
                        b')' if paren_depth > 0 => {
                            paren_depth -= 1;
                            out.push(self.bump_raw().expect("checked"));
                            true
                        }
                        b' ' | b'\t' => {
                            out.push(self.bump_raw().expect("checked"));
                            false
                        }
                        _ => {
                            out.push(self.bump_raw().expect("checked"));
                            true
                        }
                    }
                };
                if non_ws {
                    last_non_ws_len = out.len();
                    last_non_ws_span = self.finish_span(mark);
                }
            }
            out.truncate(last_non_ws_len);
            let pat = SmallBytes::from(out);
            if !quoted && !pat.is_empty() && self.try_expand_global_alias(&pat, last_non_ws_span) {
                continue;
            }
            return Ok((pat, last_non_ws_span, quoted));
        }
    }

    pub(super) fn scan_cond_word(
        &mut self,
        allow_regex_parens: bool,
    ) -> Result<(SmallBytes, bool), Diagnostic> {
        let (mut out, mut quoted, mut paren_depth) = (Vec::new(), false, 0usize);
        let mark = self.mark_start();

        while let Some(b) = self.peek_raw() {
            if paren_depth == 0
                && (matches!(b, b' ' | b'\t' | b'\r' | b'\n')
                    || (!out.is_empty() && b == b';')
                    || (!quoted
                        && out.as_slice() == b"]]"
                        && matches!(b, b';' | b'&' | b'|' | b'<' | b'>' | b')'))
                    || (b == b'&' && self.peek_raw_n(1) == Some(b'&'))
                    || (b == b'|' && self.peek_raw_n(1) == Some(b'|'))
                    || b == b')'
                    || (!allow_regex_parens
                        && b == b'('
                        && (out.is_empty() || out.as_slice() == b"]]")))
            {
                break;
            }
            if self
                .try_scan_shell_atom(&mut out, &mut quoted, mark, false, true, true)?
                .is_some()
            {
                continue;
            }
            match b {
                b'[' => {
                    out.push(self.bump_raw().expect("checked"));
                    self.scan_bracket_group_inner(&mut out, mark, true)?;
                }
                b'(' if allow_regex_parens || (!out.is_empty() && out.as_slice() != b"]]") => {
                    paren_depth += 1;
                    out.push(self.bump_raw().expect("checked"));
                }
                b')' if paren_depth > 0 => {
                    paren_depth -= 1;
                    out.push(self.bump_raw().expect("checked"));
                }
                _ => out.push(self.bump_raw().expect("checked")),
            }
        }
        Ok((SmallBytes::from(out), quoted))
    }

    pub(super) fn scan_balanced_parens_shell(
        &mut self,
        out: &mut Vec<u8>,
        mark: (usize, Option<Span>),
    ) -> Result<(), Diagnostic> {
        let mut tracker = CaseParenTracker::new();
        let mut dummy = false;
        while let Some(b) = self.peek_raw() {
            if b == b'\\' {
                tracker.on_opaque_part();
                out.push(self.bump_raw().expect("\\"));
                if let Some(esc) = self.bump_raw() {
                    out.push(esc);
                }
                continue;
            }
            if matches!(b, b'\'' | b'"' | b'$' | b'`')
                && self
                    .try_scan_shell_atom(out, &mut dummy, mark, false, true, true)?
                    .is_some()
            {
                tracker.on_opaque_part();
                continue;
            }
            match b {
                b'#' if self.view.options.interactive_comments
                    && out
                        .last()
                        .is_none_or(|&p| matches!(p, b' ' | b'\t' | b'\n' | b';' | b'(')) =>
                {
                    tracker.on_comment();
                    while let Some(cb) = self.peek_raw() {
                        if cb == b'\n' {
                            break;
                        }
                        out.push(self.bump_raw().expect("checked"));
                    }
                }
                b'[' if tracker.in_case_pattern() => {
                    tracker.on_opaque_part();
                    out.push(self.bump_raw().expect("["));
                    self.scan_bracket_group_inner(out, mark, true)?;
                }
                b' ' | b'\t' | b'\r' => {
                    tracker.on_whitespace();
                    out.push(self.bump_raw().expect("ws"));
                }
                b'\n' => {
                    tracker.on_newline();
                    out.push(self.bump_raw().expect("nl"));
                }
                b';' => {
                    out.push(self.bump_raw().expect(";"));
                    if tracker.on_semi(self.peek_raw()) {
                        let second = self.bump_raw().expect("second");
                        out.push(second);
                        if second == b';' && self.peek_raw() == Some(b'&') {
                            out.push(self.bump_raw().expect("&"));
                        }
                    }
                }
                b'&' | b'|' => {
                    tracker.on_amp_or_pipe();
                    out.push(self.bump_raw().expect("op"));
                }
                b'(' => {
                    tracker.on_lparen();
                    out.push(self.bump_raw().expect("("));
                }
                b')' => {
                    out.push(self.bump_raw().expect(")"));
                    if tracker.on_rparen(self.peek_raw()) {
                        return Ok(());
                    }
                }
                other => {
                    tracker.on_word_byte(other);
                    out.push(self.bump_raw().expect("checked"));
                }
            }
        }
        Err(Diagnostic::new(
            self.finish_span(mark),
            "unterminated parenthesized substitution",
        ))
    }

    pub(super) fn scan_single_quoted(
        &mut self,
        out: &mut Vec<u8>,
        mark: (usize, Option<Span>),
    ) -> Result<(), Diagnostic> {
        out.push(self.bump_raw().expect("opening quote"));
        while let Some(b) = self.bump_raw() {
            if self.view.options.csh_junkie_quotes {
                if b == b'\\' && self.peek_raw() == Some(b'\n') {
                    self.bump_raw();
                    out.push(b'\n');
                    continue;
                }
                if b == b'\n' {
                    return Err(Diagnostic::new(self.finish_span(mark), "unmatched '"));
                }
            }
            out.push(b);
            if b == b'\'' {
                if self.view.options.rc_quotes && self.peek_raw() == Some(b'\'') {
                    out.push(self.bump_raw().expect("rc quote"));
                    continue;
                }
                return Ok(());
            }
        }
        Err(Diagnostic::new(
            self.finish_span(mark),
            "unterminated single-quoted string",
        ))
    }

    pub(super) fn scan_double_quoted(
        &mut self,
        out: &mut Vec<u8>,
        mark: (usize, Option<Span>),
    ) -> Result<(), Diagnostic> {
        out.push(self.bump_raw().expect("opening dquote"));
        while let Some(b) = self.peek_raw() {
            match b {
                b'"' => {
                    out.push(self.bump_raw().expect("closing dquote"));
                    return Ok(());
                }
                b'\n' if self.view.options.csh_junkie_quotes => {
                    return Err(Diagnostic::new(self.finish_span(mark), "unmatched \""));
                }
                b'\\' => {
                    self.bump_raw();
                    if self.peek_raw() == Some(b'\n') {
                        self.bump_raw();
                        if self.view.options.csh_junkie_quotes {
                            out.push(b'\n');
                        }
                        continue;
                    }
                    out.push(b'\\');
                    if let Some(esc) = self.bump_raw() {
                        out.push(esc);
                    }
                }
                b'$' => {
                    let mut dummy = false;
                    self.scan_dollar(out, &mut dummy, mark, true)?;
                }
                b'`' => self.scan_backtick(out, mark)?,
                _ => out.push(self.bump_raw().expect("checked")),
            }
        }
        Err(Diagnostic::new(
            self.finish_span(mark),
            "unterminated double-quoted string",
        ))
    }
}
