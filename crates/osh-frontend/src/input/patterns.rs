//! Reads the words of `case` clauses and `[[ ... ]]`, where operators can be ordinary characters.

use osh_core::{SmallBytes, Span};

use super::ShellInput;
use crate::context::Diagnostic;
use crate::token::{Token, TokenKind};

impl ShellInput<'_, '_, '_> {
    /// Reads the `(` that can start a `case` clause.
    ///
    /// In Zsh it can be the start of the pattern too, as in `(a|b)c)`.
    pub fn skip_case_paren(&mut self) -> bool {
        self.skip_ws_and_comments();
        if self.peek_raw() != Some(b'(') {
            return false;
        }
        let is_optional = !self.is_zsh()
            || self.matching_paren_ahead().is_none_or(|close| {
                self.peek_raw_n(close + 1)
                    .is_none_or(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b';' | b'&' | b'#'))
            });
        if is_optional {
            self.skip(1);
        }
        is_optional
    }

    /// Returns the offset of the `)` that closes the `(` here in a pattern.
    fn matching_paren_ahead(&self) -> Option<usize> {
        let (mut i, mut depth, mut quote) = (0usize, 0usize, None);
        while let Some(b) = self.peek_raw_n(i) {
            match b {
                b'\\' if quote != Some(b'\'') => i += 1,
                _ if quote.is_some() => quote = quote.filter(|&q| q != b),
                b'\'' | b'"' => quote = Some(b),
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

    /// Returns `true` if parentheses and the patterns in them are one word, as Zsh reads them.
    pub fn joins_group(&self) -> bool {
        self.is_zsh() && !self.view.options.sh_glob
    }

    /// Reads one pattern of a `case` clause, up to a `|` or `)` outside of groups.
    ///
    /// After an optional `(`, the patterns of Zsh can contain blanks.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if a quote or an expansion does not end.
    pub fn scan_case_pattern(
        &mut self,
        after_paren: bool,
    ) -> Result<(SmallBytes, Span), Diagnostic> {
        loop {
            self.skip_ws_and_comments();
            let mark = self.mark_start();
            let (mut out, mut quoted, mut depth) = (Vec::new(), false, 0usize);
            let joins_members = after_paren && self.joins_group();
            // After the optional `(` of Zsh, a `|` in a bracket expression is a member of it.
            let mut bracket_start = None;
            let mut end = (0, self.finish_span(mark));
            while let Some(b) = self.peek_raw() {
                let is_blank = matches!(b, b' ' | b'\t');
                if self.is_numeric_range_ahead() {
                    self.scan_numeric_range(&mut out);
                    end = (out.len(), self.finish_span(mark));
                    continue;
                }
                let is_file_op = matches!(b, b'<' | b'>') && !self.is_process_subst_ahead();
                let is_member = b == b'|' && joins_members && bracket_start.is_some();
                if depth == 0
                    && !is_member
                    && (matches!(b, b'\r' | b'\n' | b';' | b'&' | b'|' | b')')
                        || is_file_op
                        || (is_blank && !(after_paren && self.is_zsh())))
                {
                    break;
                }
                if b == b'(' && !self.is_zsh() {
                    if !self.is_extglob_group(&out) {
                        break;
                    }
                    self.copy(1, &mut out);
                    self.scan_pattern_parens(&mut out, mark)?;
                } else if self.scan_atom(&mut out, &mut quoted, mark)?.is_none() {
                    match b {
                        b'(' => depth += 1,
                        b')' => depth -= 1,
                        b'[' if bracket_start.is_none() => bracket_start = Some(out.len() + 1),
                        b']' if bracket_start.is_some_and(|start| out.len() > start) => {
                            bracket_start = None;
                        }
                        _ => {}
                    }
                    self.copy(1, &mut out);
                }
                if !is_blank {
                    end = (out.len(), self.finish_span(mark));
                }
            }
            out.truncate(end.0);
            let pattern = SmallBytes::from(out);
            if !quoted && let Some(text) = self.lookup_alias(pattern.as_bytes(), false) {
                self.push_alias(pattern, text.to_vec(), end.1);
                continue;
            }
            return Ok((pattern, end.1));
        }
    }

    /// Reads a token of `[[ ... ]]`. After an operator that takes a pattern, `(` belongs to a word.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if a quote or an expansion does not end.
    pub fn scan_cond_token(&mut self, in_pattern: bool) -> Result<Token, Diagnostic> {
        self.skip_ws_and_comments();
        while self.peek_raw() == Some(b'\n') {
            self.skip(1);
            self.skip_ws_and_comments();
        }
        let mark = self.mark_start();
        let is_word = self.is_process_subst_ahead() || self.is_numeric_range_ahead();
        let is_double = self.peek_raw_n(1) == self.peek_raw();
        let operator = match self.peek_raw() {
            None => Some((TokenKind::Eof, 0)),
            _ if is_word => None,
            Some(b'&') if is_double => Some((TokenKind::AndIf, 2)),
            Some(b'|') if is_double => Some((TokenKind::OrIf, 2)),
            Some(b'&') => Some((TokenKind::Amp, 1)),
            Some(b'|') if self.is_zsh() || !in_pattern => Some((TokenKind::Pipe, 1)),
            Some(b'(') if !in_pattern => Some((TokenKind::LParen, 1)),
            Some(b')') => Some((TokenKind::RParen, 1)),
            Some(b';') => Some((TokenKind::Semi, 1)),
            Some(b @ (b'<' | b'>')) => Some((TokenKind::Word(SmallBytes::from_slice(&[b])), 1)),
            _ => None,
        };
        if let Some((kind, len)) = operator {
            self.skip(len);
            return Ok(self.token(kind, mark));
        }
        let (mut out, mut quoted, mut depth) = (Vec::new(), false, 0usize);
        loop {
            self.copy_plain(&mut out);
            let Some(b) = self.peek_raw() else { break };
            // The `=(` of Zsh has to be at the start of the word.
            if self.is_process_subst_ahead() && (b != b'=' || out.is_empty()) {
                self.copy(2, &mut out);
                self.scan_shell_parens(&mut out, mark)?;
                continue;
            }
            if self.is_numeric_range_ahead() {
                self.scan_numeric_range(&mut out);
                continue;
            }
            // `]]` does not need a blank after it.
            let is_end = !quoted && out == b"]]";
            let stops = match b {
                b' ' | b'\t' | b'\r' | b'\n' | b')' | b';' | b'&' | b'<' | b'>' => true,
                b'|' => is_end || self.is_zsh() || !in_pattern || self.peek_raw_n(1) == Some(b'|'),
                b'(' => !in_pattern && (is_end || !self.is_extglob_group(&out)),
                _ => false,
            };
            if depth == 0 && stops {
                break;
            }
            if self.scan_atom(&mut out, &mut quoted, mark)?.is_some() {
                continue;
            }
            depth = depth + usize::from(b == b'(') - usize::from(b == b')');
            self.copy(1, &mut out);
        }
        let mut token = self.token(TokenKind::Word(SmallBytes::from(out)), mark);
        token.quoted = quoted;
        Ok(token)
    }

    /// Returns `true` if a `(` after `word` starts a group of a pattern.
    ///
    /// In Zsh every one does. Bash needs one of the operators of extended globs before it.
    fn is_extglob_group(&self, word: &[u8]) -> bool {
        if self.is_zsh() {
            return !word.is_empty();
        }
        self.has_extensions()
            && self.view.options.ksh_glob
            && matches!(word.last(), Some(b'?' | b'*' | b'+' | b'@' | b'!'))
    }
}
