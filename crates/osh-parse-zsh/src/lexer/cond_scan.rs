use osh_core::{SmallBytes, Span};
use osh_frontend::Diagnostic;

use crate::word::case_paren::CaseParenTracker;

use super::Lexer;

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

pub(super) fn is_assign_prefix(out: &[u8]) -> bool {
    let base = out.strip_suffix(b"+=").or_else(|| out.strip_suffix(b"="));
    let Some(lhs) = base else { return false };
    let name = match lhs.iter().position(|&b| b == b'[') {
        Some(pos) if lhs.ends_with(b"]") => &lhs[..pos],
        Some(_) => return false,
        None => lhs,
    };
    super::is_valid_ident(name)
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
        let mut i = 0usize;
        let mut first = true;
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

    /// Peeks the next raw unconsumed byte on the lexer stream.
    #[inline]
    pub(crate) fn peek_byte(&self) -> Option<u8> {
        self.peek_raw()
    }

    /// Consumes a single raw byte from the lexer stream.
    #[inline]
    pub(crate) fn bump_byte(&mut self) -> Option<u8> {
        self.bump_raw()
    }

    /// Returns `true` if the upcoming raw bytes match unquoted keyword `kw` followed by a delimiter.
    pub(crate) fn is_keyword_ahead(&mut self, kw: &[u8]) -> bool {
        self.skip_ws_and_comments();
        for (i, &b) in kw.iter().enumerate() {
            if self.peek_raw_n(i) != Some(b) {
                return false;
            }
        }
        match self.peek_raw_n(kw.len()) {
            None => true,
            Some(next) => super::is_meta(next),
        }
    }

    /// Returns `true` if the upcoming unconsumed input starts a Zsh numeric range glob
    /// of the form `<[digits]-[digits]>` (e.g. `<->`, `<1->`, `<-12>`, `<1-10>`).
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

    /// Returns `true` if the upcoming `(` starts a `case` arm's optional leading `(`
    /// rather than a glob group like `(free|net|open)bsd*)` or `(a|b)|c)`.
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
        let mut i = start;
        let mut depth = 0usize;
        let mut in_single = false;
        let mut in_double = false;
        while let Some(b) = self.peek_raw_n(i) {
            if in_single {
                if b == b'\'' {
                    in_single = false;
                }
                i += 1;
                continue;
            }
            if b == b'\\' {
                i += 2;
                continue;
            }
            if in_double {
                if b == b'"' {
                    in_double = false;
                }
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

    /// Scans one pattern inside a `case` arm, keeping balanced Zsh glob groups `(...)`,
    /// numeric ranges `<m-n>`, and bracket classes `[...]` intact until a top-level `|` or `)`.
    ///
    /// # Errors
    ///
    /// Returns [`Diagnostic`] on unterminated quotes or nested substitutions.
    pub(crate) fn scan_case_pattern(
        &mut self,
        has_leading_paren: bool,
    ) -> Result<(SmallBytes, Span, bool), Diagnostic> {
        self.pop_exhausted_frames();
        self.skip_horizontal_ws();
        let mark = self.mark_start();
        let mut out = Vec::new();
        let mut quoted = false;
        let mut paren_depth: usize = 0;
        let mut last_non_ws_len: usize = 0;
        let mut last_non_ws_span = self.finish_span(mark);

        while let Some(b) = self.peek_raw() {
            if paren_depth == 0
                && (matches!(b, b'\r' | b'\n' | b';' | b'&' | b'|' | b')')
                    || (!has_leading_paren && matches!(b, b' ' | b'\t')))
            {
                break;
            }
            match b {
                b'\'' => {
                    quoted = true;
                    self.scan_single_quoted(&mut out, mark)?;
                    last_non_ws_len = out.len();
                    last_non_ws_span = self.finish_span(mark);
                }
                b'"' => {
                    quoted = true;
                    self.scan_double_quoted(&mut out, mark)?;
                    last_non_ws_len = out.len();
                    last_non_ws_span = self.finish_span(mark);
                }
                b'\\' => {
                    self.bump_raw();
                    if self.peek_raw() == Some(b'\n') {
                        self.bump_raw();
                        continue;
                    }
                    quoted = true;
                    out.push(b'\\');
                    if let Some(esc) = self.bump_raw() {
                        out.push(esc);
                    }
                    last_non_ws_len = out.len();
                    last_non_ws_span = self.finish_span(mark);
                }
                b'$' => {
                    self.scan_dollar(&mut out, &mut quoted, mark, false)?;
                    last_non_ws_len = out.len();
                    last_non_ws_span = self.finish_span(mark);
                }
                b'`' => {
                    self.scan_backtick(&mut out, mark)?;
                    last_non_ws_len = out.len();
                    last_non_ws_span = self.finish_span(mark);
                }
                b'[' => {
                    out.push(self.bump_raw().expect("checked"));
                    self.scan_cond_bracket_group(&mut out, mark)?;
                    last_non_ws_len = out.len();
                    last_non_ws_span = self.finish_span(mark);
                }
                b'(' => {
                    paren_depth += 1;
                    out.push(self.bump_raw().expect("checked"));
                    last_non_ws_len = out.len();
                    last_non_ws_span = self.finish_span(mark);
                }
                b')' if paren_depth > 0 => {
                    paren_depth -= 1;
                    out.push(self.bump_raw().expect("checked"));
                    last_non_ws_len = out.len();
                    last_non_ws_span = self.finish_span(mark);
                }
                b' ' | b'\t' => {
                    out.push(self.bump_raw().expect("checked"));
                }
                _ => {
                    out.push(self.bump_raw().expect("checked"));
                    last_non_ws_len = out.len();
                    last_non_ws_span = self.finish_span(mark);
                }
            }
        }
        out.truncate(last_non_ws_len);
        Ok((SmallBytes::from(out), last_non_ws_span, quoted))
    }

    pub(super) fn scan_cond_word(
        &mut self,
        allow_regex_parens: bool,
    ) -> Result<(SmallBytes, bool), Diagnostic> {
        let mut out = Vec::new();
        let mut quoted = false;
        let mark = self.mark_start();
        let mut paren_depth: usize = 0;

        while let Some(b) = self.peek_raw() {
            if paren_depth == 0 {
                if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                    break;
                }
                if !out.is_empty() && b == b';' {
                    break;
                }
                if !quoted
                    && out.as_slice() == b"]]"
                    && matches!(b, b';' | b'&' | b'|' | b'<' | b'>' | b')')
                {
                    break;
                }
                if (b == b'&' && self.peek_raw_n(1) == Some(b'&'))
                    || (b == b'|' && self.peek_raw_n(1) == Some(b'|'))
                {
                    break;
                }
                if !allow_regex_parens
                    && (b == b')' || (b == b'(' && (out.is_empty() || out.as_slice() == b"]]")))
                {
                    break;
                }
                if allow_regex_parens && b == b')' {
                    break;
                }
            }
            match b {
                b'\'' => {
                    quoted = true;
                    self.scan_single_quoted(&mut out, mark)?;
                }
                b'"' => {
                    quoted = true;
                    self.scan_double_quoted(&mut out, mark)?;
                }
                b'\\' => {
                    self.bump_raw();
                    if self.peek_raw() == Some(b'\n') {
                        self.bump_raw();
                        continue;
                    }
                    quoted = true;
                    out.push(b'\\');
                    if let Some(esc) = self.bump_raw() {
                        out.push(esc);
                    }
                }
                b'$' => self.scan_dollar(&mut out, &mut quoted, mark, false)?,
                b'`' => self.scan_backtick(&mut out, mark)?,
                b'[' => {
                    out.push(self.bump_raw().expect("checked"));
                    self.scan_cond_bracket_group(&mut out, mark)?;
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

    pub(super) fn scan_cond_bracket_group(
        &mut self,
        out: &mut Vec<u8>,
        mark: (usize, Option<Span>),
    ) -> Result<(), Diagnostic> {
        let mut first = true;
        while let Some(b) = self.peek_raw() {
            if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                break;
            }
            if b == b'\\' {
                out.push(self.bump_raw().expect("\\"));
                if let Some(esc) = self.bump_raw() {
                    out.push(esc);
                }
                first = false;
                continue;
            }
            if b == b'\'' {
                self.scan_single_quoted(out, mark)?;
                first = false;
                continue;
            }
            if b == b'"' {
                self.scan_double_quoted(out, mark)?;
                first = false;
                continue;
            }
            if b == b'$' {
                let mut dummy = false;
                self.scan_dollar(out, &mut dummy, mark, false)?;
                first = false;
                continue;
            }
            if b == b'[' && self.peek_raw_n(1) == Some(b':') {
                out.push(self.bump_raw().expect("["));
                out.push(self.bump_raw().expect(":"));
                while let Some(nb) = self.bump_raw() {
                    out.push(nb);
                    if nb == b':' && self.peek_raw() == Some(b']') {
                        out.push(self.bump_raw().expect("]"));
                        break;
                    }
                }
                first = false;
                continue;
            }
            out.push(self.bump_raw().expect("checked"));
            if b == b']' && !first {
                break;
            }
            if !(first && matches!(b, b'!' | b'^')) {
                first = false;
            }
        }
        Ok(())
    }

    pub(super) fn scan_balanced_parens_shell(
        &mut self,
        out: &mut Vec<u8>,
        mark: (usize, Option<Span>),
    ) -> Result<(), Diagnostic> {
        let mut tracker = CaseParenTracker::new();
        while let Some(b) = self.peek_raw() {
            match b {
                b'\'' => {
                    tracker.on_opaque_part();
                    self.scan_single_quoted(out, mark)?;
                }
                b'"' => {
                    tracker.on_opaque_part();
                    self.scan_double_quoted(out, mark)?;
                }
                b'\\' => {
                    tracker.on_opaque_part();
                    out.push(self.bump_raw().expect("\\"));
                    if let Some(esc) = self.bump_raw() {
                        out.push(esc);
                    }
                }
                b'$' => {
                    tracker.on_opaque_part();
                    let mut dummy = false;
                    self.scan_dollar(out, &mut dummy, mark, false)?;
                }
                b'`' => {
                    tracker.on_opaque_part();
                    self.scan_backtick(out, mark)?;
                }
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
                    self.scan_cond_bracket_group(out, mark)?;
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

    pub(super) fn scan_ansi_c_quoted(
        &mut self,
        out: &mut Vec<u8>,
        mark: (usize, Option<Span>),
    ) -> Result<(), Diagnostic> {
        out.push(self.bump_raw().expect("$"));
        out.push(self.bump_raw().expect("'"));
        while let Some(b) = self.bump_raw() {
            out.push(b);
            if b == b'\\' {
                if let Some(esc) = self.bump_raw() {
                    out.push(esc);
                }
            } else if b == b'\'' {
                return Ok(());
            }
        }
        Err(Diagnostic::new(
            self.finish_span(mark),
            "unterminated ANSI-C quoted string",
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
