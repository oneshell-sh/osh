//! Quoted string, substitution, and balanced-delimiter scanning methods for [`Lexer`].

use osh_core::Span;
use osh_frontend::Diagnostic;

use super::Lexer;

impl Lexer<'_, '_, '_> {
    pub(super) fn scan_single_quoted(
        &mut self,
        out: &mut Vec<u8>,
        mark: (usize, Option<Span>),
    ) -> Result<(), Diagnostic> {
        out.push(self.bump_byte().expect("'"));
        while let Some(b) = self.bump_byte() {
            out.push(b);
            if b == b'\'' {
                return Ok(());
            }
        }
        Err(Diagnostic::unclosed(
            self.finish_span(mark),
            b'\'',
            "unterminated single-quoted string",
        ))
    }

    pub(super) fn scan_ansi_c_quoted(
        &mut self,
        out: &mut Vec<u8>,
        mark: (usize, Option<Span>),
    ) -> Result<(), Diagnostic> {
        out.push(self.bump_byte().expect("'"));
        while let Some(b) = self.bump_byte() {
            out.push(b);
            if b == b'\\' {
                if let Some(esc) = self.bump_byte() {
                    out.push(esc);
                }
                continue;
            }
            if b == b'\'' {
                return Ok(());
            }
        }
        Err(Diagnostic::unclosed(
            self.finish_span(mark),
            b'\'',
            "unterminated ANSI-C string",
        ))
    }

    pub(super) fn scan_double_quoted(
        &mut self,
        out: &mut Vec<u8>,
        mark: (usize, Option<Span>),
    ) -> Result<(), Diagnostic> {
        out.push(self.bump_byte().expect("\""));
        while let Some(b) = self.peek_raw() {
            match b {
                b'"' => {
                    out.push(self.bump_byte().expect("\""));
                    return Ok(());
                }
                b'\\' => {
                    let _ = self.bump_byte();
                    if self.peek_raw() == Some(b'\n') {
                        let _ = self.bump_byte();
                        continue;
                    }
                    out.push(b'\\');
                    if let Some(esc) = self.bump_byte() {
                        out.push(esc);
                    }
                }
                b'$' => {
                    let mut dummy = false;
                    self.scan_dollar(out, &mut dummy, mark, true)?;
                }
                b'`' => self.scan_backtick(out, mark)?,
                _ => out.push(self.bump_byte().expect("dq byte")),
            }
        }
        Err(Diagnostic::unclosed(
            self.finish_span(mark),
            b'"',
            "unterminated double-quoted string",
        ))
    }

    pub(super) fn scan_backtick(
        &mut self,
        out: &mut Vec<u8>,
        mark: (usize, Option<Span>),
    ) -> Result<(), Diagnostic> {
        out.push(self.bump_byte().expect("`"));
        while let Some(b) = self.bump_byte() {
            out.push(b);
            if b == b'\\' {
                if let Some(esc) = self.bump_byte() {
                    out.push(esc);
                }
                continue;
            }
            if b == b'`' {
                return Ok(());
            }
        }
        Err(Diagnostic::unclosed(
            self.finish_span(mark),
            b'`',
            "unterminated backtick substitution",
        ))
    }

    pub(super) fn scan_dollar(
        &mut self,
        out: &mut Vec<u8>,
        quoted: &mut bool,
        mark: (usize, Option<Span>),
        in_double: bool,
    ) -> Result<(), Diagnostic> {
        out.push(self.bump_byte().expect("$"));
        match self.peek_raw() {
            Some(b'\'') if !in_double => {
                *quoted = true;
                self.scan_ansi_c_quoted(out, mark)?;
            }
            Some(b'"') if !in_double && self.is_bash() => {
                *quoted = true;
                self.scan_double_quoted(out, mark)?;
            }
            Some(b'{') => {
                out.push(self.bump_byte().expect("{"));
                let is_nofork =
                    matches!(self.peek_raw(), Some(b' ' | b'\t' | b'\n' | b'\r' | b'|'));
                let mut depth = 1usize;
                while let Some(b) = self.peek_raw() {
                    match b {
                        b'\\' => {
                            out.push(self.bump_byte().expect("\\"));
                            if let Some(esc) = self.bump_byte() {
                                out.push(esc);
                            }
                        }
                        b'\'' if !in_double || is_nofork => {
                            self.scan_single_quoted(out, mark)?;
                        }
                        b'"' => self.scan_double_quoted(out, mark)?,
                        b'`' => self.scan_backtick(out, mark)?,
                        b'$' => {
                            let mut d = false;
                            self.scan_dollar(out, &mut d, mark, in_double)?;
                        }
                        b'{' if is_nofork => {
                            depth += 1;
                            out.push(self.bump_byte().expect("{"));
                        }
                        b'}' => {
                            depth -= 1;
                            out.push(self.bump_byte().expect("}"));
                            if depth == 0 {
                                return Ok(());
                            }
                        }
                        _ => out.push(self.bump_byte().expect("param byte")),
                    }
                }
                return Err(Diagnostic::unclosed(
                    self.finish_span(mark),
                    b'}',
                    "unterminated '${...}' expansion",
                ));
            }
            Some(b'(') => {
                out.push(self.bump_byte().expect("("));
                if self.peek_raw() == Some(b'(') {
                    out.push(self.bump_byte().expect("("));
                    self.scan_arith_subst_tail(out, mark)?;
                } else {
                    self.scan_balanced_parens(out, mark)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn scan_arith_subst_tail(
        &mut self,
        out: &mut Vec<u8>,
        mark: (usize, Option<Span>),
    ) -> Result<(), Diagnostic> {
        let mut depth = 0usize;
        while let Some(b) = self.peek_raw() {
            match b {
                b'\\' => {
                    out.push(self.bump_byte().expect("\\"));
                    if let Some(esc) = self.bump_byte() {
                        out.push(esc);
                    }
                }
                b'\'' => self.scan_single_quoted(out, mark)?,
                b'"' => self.scan_double_quoted(out, mark)?,
                b'`' => self.scan_backtick(out, mark)?,
                b'$' => {
                    let mut d = false;
                    self.scan_dollar(out, &mut d, mark, false)?;
                }
                b'(' => {
                    depth += 1;
                    out.push(self.bump_byte().expect("("));
                }
                b')' => {
                    out.push(self.bump_byte().expect(")"));
                    if depth == 0 && self.peek_raw() == Some(b')') {
                        out.push(self.bump_byte().expect(")"));
                        return Ok(());
                    }
                    depth = depth.saturating_sub(1);
                }
                _ => out.push(self.bump_byte().expect("arith byte")),
            }
        }
        Err(Diagnostic::unclosed(
            self.finish_span(mark),
            b')',
            "unterminated '$((...))'",
        ))
    }

    pub(super) fn scan_balanced_parens(
        &mut self,
        out: &mut Vec<u8>,
        mark: (usize, Option<Span>),
    ) -> Result<(), Diagnostic> {
        let mut depth = 1usize;
        let mut case_depth = 0usize;
        let mut in_case_arm = false;
        let mut word_buf = Vec::new();
        while let Some(b) = self.peek_raw() {
            match b {
                b'\\' => {
                    word_buf.clear();
                    out.push(self.bump_byte().expect("\\"));
                    if let Some(esc) = self.bump_byte() {
                        out.push(esc);
                    }
                }
                b'\'' => {
                    word_buf.clear();
                    self.scan_single_quoted(out, mark)?;
                }
                b'"' => {
                    word_buf.clear();
                    self.scan_double_quoted(out, mark)?;
                }
                b'`' => {
                    word_buf.clear();
                    self.scan_backtick(out, mark)?;
                }
                b'$' => {
                    word_buf.clear();
                    let mut d = false;
                    self.scan_dollar(out, &mut d, mark, false)?;
                }
                b'#' if out
                    .last()
                    .is_none_or(|&p| matches!(p, b' ' | b'\t' | b'\n' | b';' | b'(')) =>
                {
                    word_buf.clear();
                    while let Some(cb) = self.peek_raw() {
                        if cb == b'\n' {
                            break;
                        }
                        out.push(self.bump_byte().expect("comment byte"));
                    }
                }
                b';' => {
                    flush_case_kw(&mut word_buf, &mut case_depth, &mut in_case_arm);
                    out.push(self.bump_byte().expect(";"));
                    if case_depth > 0 && self.peek_raw() == Some(b';') {
                        out.push(self.bump_byte().expect(";"));
                        if self.peek_raw() == Some(b'&') {
                            out.push(self.bump_byte().expect("&"));
                        }
                        in_case_arm = true;
                    } else if case_depth > 0 && self.peek_raw() == Some(b'&') {
                        out.push(self.bump_byte().expect("&"));
                        in_case_arm = true;
                    }
                }
                b'(' => {
                    flush_case_kw(&mut word_buf, &mut case_depth, &mut in_case_arm);
                    if !in_case_arm {
                        depth += 1;
                    }
                    out.push(self.bump_byte().expect("("));
                }
                b')' => {
                    flush_case_kw(&mut word_buf, &mut case_depth, &mut in_case_arm);
                    out.push(self.bump_byte().expect(")"));
                    if in_case_arm {
                        in_case_arm = false;
                    } else {
                        depth -= 1;
                        if depth == 0 {
                            return Ok(());
                        }
                    }
                }
                c if c.is_ascii_alphanumeric() || c == b'_' => {
                    word_buf.push(c);
                    out.push(self.bump_byte().expect("word byte"));
                }
                _ => {
                    flush_case_kw(&mut word_buf, &mut case_depth, &mut in_case_arm);
                    out.push(self.bump_byte().expect("paren byte"));
                }
            }
        }
        Err(Diagnostic::unclosed(
            self.finish_span(mark),
            b')',
            "unterminated parenthesized substitution",
        ))
    }

    pub(super) fn scan_simple_parens(
        &mut self,
        out: &mut Vec<u8>,
        mark: (usize, Option<Span>),
    ) -> Result<(), Diagnostic> {
        let mut depth = 1usize;
        while let Some(b) = self.peek_raw() {
            match b {
                b'\\' => {
                    out.push(self.bump_byte().expect("\\"));
                    if let Some(esc) = self.bump_byte() {
                        out.push(esc);
                    }
                }
                b'\'' => self.scan_single_quoted(out, mark)?,
                b'"' => self.scan_double_quoted(out, mark)?,
                b'(' => {
                    depth += 1;
                    out.push(self.bump_byte().expect("("));
                }
                b')' => {
                    depth -= 1;
                    out.push(self.bump_byte().expect(")"));
                    if depth == 0 {
                        return Ok(());
                    }
                }
                _ => out.push(self.bump_byte().expect("extglob byte")),
            }
        }
        Err(Diagnostic::unclosed(
            self.finish_span(mark),
            b')',
            "unterminated extglob group",
        ))
    }

    pub(super) fn scan_balanced_brackets(
        &mut self,
        out: &mut Vec<u8>,
        mark: (usize, Option<Span>),
    ) -> Result<(), Diagnostic> {
        let mut depth = 1usize;
        while let Some(b) = self.peek_raw() {
            match b {
                b'\\' => {
                    out.push(self.bump_byte().expect("\\"));
                    if let Some(esc) = self.bump_byte() {
                        out.push(esc);
                    }
                }
                b'\'' => self.scan_single_quoted(out, mark)?,
                b'"' => self.scan_double_quoted(out, mark)?,
                b'`' => self.scan_backtick(out, mark)?,
                b'$' => self.scan_dollar(out, &mut false, mark, false)?,
                b'[' => {
                    depth += 1;
                    out.push(self.bump_byte().expect("["));
                }
                b']' => {
                    depth -= 1;
                    out.push(self.bump_byte().expect("]"));
                    if depth == 0 {
                        return Ok(());
                    }
                }
                _ => out.push(self.bump_byte().expect("bracket byte")),
            }
        }
        Err(Diagnostic::unclosed(
            self.finish_span(mark),
            b']',
            "unterminated subscript '['",
        ))
    }

    pub(super) fn scan_bracket_class(
        &mut self,
        out: &mut Vec<u8>,
        _mark: (usize, Option<Span>),
    ) -> Result<(), Diagnostic> {
        let mut first = true;
        while let Some(b) = self.peek_raw() {
            if b == b'\n' {
                return Ok(());
            }
            if b == b'\\' {
                out.push(self.bump_byte().expect("\\"));
                if let Some(esc) = self.bump_byte() {
                    out.push(esc);
                }
                first = false;
                continue;
            }
            if b == b'[' && self.peek_raw_n(1) == Some(b':') {
                out.push(self.bump_byte().expect("["));
                out.push(self.bump_byte().expect(":"));
                while let Some(nb) = self.bump_byte() {
                    out.push(nb);
                    if nb == b':' && self.peek_raw() == Some(b']') {
                        out.push(self.bump_byte().expect("]"));
                        break;
                    }
                }
                first = false;
                continue;
            }
            out.push(self.bump_byte().expect("class byte"));
            if b == b']' && !first {
                return Ok(());
            }
            if !(first && matches!(b, b'!' | b'^')) {
                first = false;
            }
        }
        Ok(())
    }
}

fn flush_case_kw(word_buf: &mut Vec<u8>, case_depth: &mut usize, in_case_arm: &mut bool) {
    match word_buf.as_slice() {
        b"case" => *case_depth += 1,
        b"in" if *case_depth > 0 => *in_case_arm = true,
        b"esac" if *case_depth > 0 => {
            *case_depth -= 1;
            *in_case_arm = false;
        }
        _ => {}
    }
    word_buf.clear();
}
