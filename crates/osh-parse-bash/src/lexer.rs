//! The lexer of Bash and POSIX shells.

use osh_core::{DialectId, SmallBytes};
use osh_frontend::scan::{Scanner, is_meta, is_valid_ident};
use osh_frontend::token::{Token, TokenKind};
use osh_frontend::{Diagnostic, Mark, ShellInput, SourceCursor, SyntaxView};

use crate::word::SCAN;

/// Reads tokens from a [`SourceCursor`].
pub(crate) struct Lexer<'src, 'view, 'c> {
    pub(crate) input: ShellInput<'src, 'view, 'c>,
}

impl<'src, 'view, 'c> Lexer<'src, 'view, 'c> {
    pub(crate) fn new(cursor: &'c mut SourceCursor<'src>, view: SyntaxView<'view>) -> Self {
        Self {
            input: ShellInput::new(cursor, view, SCAN),
        }
    }

    pub(crate) fn is_bash(&self) -> bool {
        self.input.view.options.dialect != DialectId::Posix
    }

    /// Reads the next token in command or argument position.
    pub(crate) fn next_token(&mut self, cmd_pos: bool) -> Result<Token, Diagnostic> {
        let mut allow_alias = cmd_pos;
        loop {
            self.input.skip_ws_and_comments();
            allow_alias |= self.input.take_ended_with_blank();
            let mark = self.input.mark_start();
            let kind = match self.input.peek_raw() {
                None => Some(TokenKind::Eof),
                Some(b'\n') => {
                    self.input.skip(1);
                    Some(TokenKind::Newline)
                }
                _ if cmd_pos
                    && self.is_bash()
                    && self.input.starts_with(b"((")
                    && self.input.is_arith_ahead(2) =>
                {
                    let mut body = Vec::new();
                    self.input.skip(2);
                    self.input.scan_arith(&mut body, mark)?;
                    Some(TokenKind::ArithCmd(SmallBytes::from(body)))
                }
                _ => self.input.scan_operator(),
            };
            if let Some(kind) = kind {
                return Ok(self.input.token(kind, mark));
            }
            let (word, quoted) = self.scan_word(cmd_pos, mark)?;
            if allow_alias
                && !quoted
                && !(self.input.view.options.posix_aliases && self.is_reserved_word(&word))
                && let Some(text) = self.input.lookup_alias(&word, true)
            {
                let origin = self.input.finish_span(mark);
                self.input
                    .push_alias(SmallBytes::from(word), text.to_vec(), origin);
                continue;
            }
            let word = TokenKind::Word(SmallBytes::from(word));
            return Ok(Token {
                quoted,
                ..self.input.token(word, mark)
            });
        }
    }

    fn is_reserved_word(&self, word: &[u8]) -> bool {
        match word {
            b"!" | b"{" | b"}" | b"case" | b"do" | b"done" | b"elif" | b"else" | b"esac"
            | b"fi" | b"for" | b"if" | b"in" | b"then" | b"until" | b"while" => true,
            b"[[" | b"]]" | b"coproc" | b"function" | b"select" | b"time" => self.is_bash(),
            _ => false,
        }
    }

    fn scan_word(&mut self, cmd_pos: bool, mark: Mark) -> Result<(Vec<u8>, bool), Diagnostic> {
        self.scan_word_from(Vec::new(), false, cmd_pos, mark)
    }

    /// Scans `(`..`)` and any following unquoted non-meta word bytes for `eval`/`let` assignments.
    pub(crate) fn scan_paren_suffix(
        &mut self,
        out: &mut Vec<u8>,
        mark: Mark,
    ) -> Result<(), Diagnostic> {
        self.input.copy(1, out);
        self.input.scan_shell_parens(out, mark)?;
        let (finished, _) = self.scan_word_from(std::mem::take(out), false, false, mark)?;
        *out = finished;
        Ok(())
    }

    fn scan_word_from(
        &mut self,
        mut out: Vec<u8>,
        mut quoted: bool,
        cmd_pos: bool,
        mark: Mark,
    ) -> Result<(Vec<u8>, bool), Diagnostic> {
        loop {
            self.input.copy_plain(&mut out);
            let Some(b) = self.input.peek_raw() else {
                break;
            };
            if is_meta(b) {
                if self.input.is_process_subst_ahead() {
                    self.input.copy(2, &mut out);
                    self.input.scan_shell_parens(&mut out, mark)?;
                    continue;
                }
                if b == b'('
                    && self.is_bash()
                    && self.input.view.options.ksh_glob
                    && matches!(out.last(), Some(b'?' | b'*' | b'+' | b'@' | b'!'))
                {
                    self.input.copy(1, &mut out);
                    self.input.scan_pattern_parens(&mut out, mark)?;
                    continue;
                }
                break;
            }
            if self.input.scan_atom(&mut out, &mut quoted, mark)?.is_some() {
                continue;
            }
            if b == b'[' && !quoted && self.starts_subscript(&out, cmd_pos) {
                self.input.scan_subscript(&mut out, mark)?;
                continue;
            }
            self.input.copy(1, &mut out);
            if self.input.peek_raw() == Some(b'(') && !quoted && ends_with_assign_op(&out) {
                break;
            }
        }
        Ok((out, quoted))
    }

    /// Returns `true` if `[` after `word` starts the subscript of an assignment, which may contain
    /// blanks.
    fn starts_subscript(&self, word: &[u8], cmd_pos: bool) -> bool {
        if self.input.in_array_items {
            self.is_bash() && word.is_empty()
        } else {
            cmd_pos && is_valid_ident(word)
        }
    }
}

/// Returns `true` for `name=`, `name+=` and `name[subscript]=`.
pub(crate) fn ends_with_assign_op(word: &[u8]) -> bool {
    word.ends_with(b"=")
        && Scanner::split_assignment(SCAN, word)
            .is_some_and(|text| text.value.is_empty() && is_valid_ident(text.name))
}
