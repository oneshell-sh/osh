//! Word, conditional `[[ ... ]]`, `case` pattern, and here-document scanning for [`Lexer`].

use osh_core::{SmallBytes, Span};
use osh_frontend::Diagnostic;

use crate::scan::{is_meta, is_valid_ident};

use super::{Lexer, Token, TokenKind};

impl Lexer<'_, '_, '_> {
    pub(super) fn scan_word(
        &mut self,
        mark: (usize, Option<Span>),
    ) -> Result<(SmallBytes, bool), Diagnostic> {
        let mut out = Vec::new();
        let mut quoted = false;
        while let Some(b) = self.peek_raw() {
            if is_meta(b) {
                if self.starts_process_subst() {
                    out.push(self.bump_byte().expect("proc dir"));
                    out.push(self.bump_byte().expect("proc ("));
                    self.scan_balanced_parens(&mut out, mark)?;
                    continue;
                }
                if b == b'('
                    && self.is_bash()
                    && self.view.options.ksh_glob
                    && matches!(out.last(), Some(b'?' | b'*' | b'+' | b'@' | b'!'))
                {
                    out.push(self.bump_byte().expect("("));
                    self.scan_simple_parens(&mut out, mark)?;
                    continue;
                }
                break;
            }
            match b {
                b'\\' => {
                    let _ = self.bump_byte();
                    if self.peek_raw() == Some(b'\n') {
                        let _ = self.bump_byte();
                        continue;
                    }
                    quoted = true;
                    out.push(b'\\');
                    if let Some(esc) = self.bump_byte() {
                        out.push(esc);
                    }
                }
                b'\'' => {
                    quoted = true;
                    self.scan_single_quoted(&mut out, mark)?;
                }
                b'"' => {
                    quoted = true;
                    self.scan_double_quoted(&mut out, mark)?;
                }
                b'`' => self.scan_backtick(&mut out, mark)?,
                b'$' => self.scan_dollar(&mut out, &mut quoted, mark, false)?,
                b'[' if !quoted && self.starts_subscript(&out) => {
                    out.push(self.bump_byte().expect("["));
                    self.scan_balanced_brackets(&mut out, mark)?;
                }
                _ => {
                    out.push(self.bump_byte().expect("word byte"));
                    if self.peek_raw() == Some(b'(') && !quoted && is_assign_eq_prefix(&out) {
                        break;
                    }
                }
            }
        }
        Ok((SmallBytes::from(out), quoted))
    }

    /// Returns `true` if `[` after `word` starts a subscript, which may contain blanks.
    fn starts_subscript(&self, word: &[u8]) -> bool {
        if self.in_array_items {
            self.is_bash() && word.is_empty()
        } else {
            is_valid_ident(word)
        }
    }

    /// Scans one token inside `[[ ... ]]`.
    pub(crate) fn next_cond_token(
        &mut self,
        allow_regex_parens: bool,
    ) -> Result<Token, Diagnostic> {
        loop {
            self.skip_ws_and_comments();
            if self.peek_raw() == Some(b'\n') {
                let _ = self.bump_byte();
                continue;
            }
            break;
        }
        let mark = self.mark_start();
        let Some(b) = self.peek_raw() else {
            return Ok(Token {
                kind: TokenKind::Eof,
                span: self.finish_span(mark),
                quoted: false,
            });
        };
        if !allow_regex_parens {
            if b == b'&' && self.peek_raw_n(1) == Some(b'&') {
                let _ = self.bump_byte();
                let _ = self.bump_byte();
                return Ok(Token {
                    kind: TokenKind::AndIf,
                    span: self.finish_span(mark),
                    quoted: false,
                });
            }
            if b == b'|' && self.peek_raw_n(1) == Some(b'|') {
                let _ = self.bump_byte();
                let _ = self.bump_byte();
                return Ok(Token {
                    kind: TokenKind::OrIf,
                    span: self.finish_span(mark),
                    quoted: false,
                });
            }
            if b == b'(' {
                let _ = self.bump_byte();
                return Ok(Token {
                    kind: TokenKind::LParen,
                    span: self.finish_span(mark),
                    quoted: false,
                });
            }
            if b == b')' {
                let _ = self.bump_byte();
                return Ok(Token {
                    kind: TokenKind::RParen,
                    span: self.finish_span(mark),
                    quoted: false,
                });
            }
        }
        let (mut out, mut quoted, mut paren_depth) = (Vec::new(), false, 0usize);
        while let Some(ch) = self.peek_raw() {
            if paren_depth == 0
                && (matches!(ch, b' ' | b'\t' | b'\r' | b'\n')
                    || (!out.is_empty() && ch == b';')
                    || (ch == b'&' && self.peek_raw_n(1) == Some(b'&'))
                    || (ch == b'|' && self.peek_raw_n(1) == Some(b'|'))
                    || ch == b')'
                    || (!allow_regex_parens && ch == b'(' && out.is_empty()))
            {
                break;
            }
            match ch {
                b'\\' => {
                    let _ = self.bump_byte();
                    if self.peek_raw() == Some(b'\n') {
                        let _ = self.bump_byte();
                        continue;
                    }
                    quoted = true;
                    out.push(b'\\');
                    if let Some(esc) = self.bump_byte() {
                        out.push(esc);
                    }
                }
                b'\'' => {
                    quoted = true;
                    self.scan_single_quoted(&mut out, mark)?;
                }
                b'"' => {
                    quoted = true;
                    self.scan_double_quoted(&mut out, mark)?;
                }
                b'`' => self.scan_backtick(&mut out, mark)?,
                b'$' => self.scan_dollar(&mut out, &mut quoted, mark, false)?,
                b'[' => {
                    out.push(self.bump_byte().expect("["));
                    self.scan_bracket_class(&mut out, mark)?;
                }
                b'(' if allow_regex_parens || !out.is_empty() => {
                    paren_depth += 1;
                    out.push(self.bump_byte().expect("("));
                }
                b')' if paren_depth > 0 => {
                    paren_depth -= 1;
                    out.push(self.bump_byte().expect(")"));
                }
                _ => out.push(self.bump_byte().expect("cond byte")),
            }
        }
        Ok(Token {
            kind: TokenKind::Word(SmallBytes::from(out)),
            span: self.finish_span(mark),
            quoted,
        })
    }

    /// Scans one `case` pattern up to a top-level `|` or `)`.
    pub(crate) fn scan_case_pattern(&mut self) -> Result<(SmallBytes, Span), Diagnostic> {
        self.skip_ws_and_comments();
        let mark = self.mark_start();
        let (mut out, mut quoted, mut paren_depth) = (Vec::new(), false, 0usize);
        while let Some(b) = self.peek_raw() {
            if paren_depth == 0
                && matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b';' | b'&' | b'|' | b')')
            {
                break;
            }
            match b {
                b'\\' => {
                    let _ = self.bump_byte();
                    if self.peek_raw() == Some(b'\n') {
                        let _ = self.bump_byte();
                        continue;
                    }
                    quoted = true;
                    out.push(b'\\');
                    if let Some(esc) = self.bump_byte() {
                        out.push(esc);
                    }
                }
                b'\'' => {
                    quoted = true;
                    self.scan_single_quoted(&mut out, mark)?;
                }
                b'"' => {
                    quoted = true;
                    self.scan_double_quoted(&mut out, mark)?;
                }
                b'`' => self.scan_backtick(&mut out, mark)?,
                b'$' => self.scan_dollar(&mut out, &mut quoted, mark, false)?,
                b'[' => {
                    out.push(self.bump_byte().expect("["));
                    self.scan_bracket_class(&mut out, mark)?;
                }
                b'(' => {
                    paren_depth += 1;
                    out.push(self.bump_byte().expect("("));
                }
                b')' if paren_depth > 0 => {
                    paren_depth -= 1;
                    out.push(self.bump_byte().expect(")"));
                }
                _ => out.push(self.bump_byte().expect("case pat byte")),
            }
        }
        let _ = quoted;
        Ok((SmallBytes::from(out), self.finish_span(mark)))
    }

    /// Reads lines for a pending here-document until a line matching `delimiter`, or the end of
    /// the text, which the cursor records.
    pub(crate) fn read_heredoc_body(&mut self, delimiter: &[u8], strip_tabs: bool) -> SmallBytes {
        let start = self.cursor.pos();
        let mut body = Vec::new();
        while let Some(raw_line) = self.cursor.read_line() {
            let line = if strip_tabs {
                let mut i = 0;
                while i < raw_line.len() && raw_line[i] == b'\t' {
                    i += 1;
                }
                &raw_line[i..]
            } else {
                raw_line
            };
            if line == delimiter {
                return SmallBytes::from(body);
            }
            body.extend_from_slice(line);
            body.push(b'\n');
        }
        self.cursor
            .set_open_heredoc(start, SmallBytes::from_slice(delimiter));
        SmallBytes::from(body)
    }
}

fn is_assign_eq_prefix(out: &[u8]) -> bool {
    let Some(lhs) = out.strip_suffix(b"+=").or_else(|| out.strip_suffix(b"=")) else {
        return false;
    };
    let name = osh_core::split_subscript(lhs).map_or(lhs, |(name, _)| name);
    is_valid_ident(name)
}
