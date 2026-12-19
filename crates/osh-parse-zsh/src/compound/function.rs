//! Subshells, functions and coprocesses.

use osh_core::Span;
use osh_frontend::Diagnostic;
use osh_frontend::grammar::{ClauseGrammar, Grammar, RedirGrammar};
use osh_frontend::token::TokenKind;
use osh_hir::{RedirId, Stmt, StmtId, WordId};
use smallvec::SmallVec;

use crate::parser::ZshParser;

impl ZshParser<'_, '_, '_, '_> {
    pub(crate) fn parse_subshell_or_anon_func(&mut self) -> Result<StmtId, Diagnostic> {
        let open = self.next_tok(true)?.span;
        if self.peek(true)?.kind != TokenKind::RParen {
            return self.finish_subshell(open);
        }
        let close = self.next_tok(true)?.span;
        let next = self.peek(true)?;
        // `()` starts a function unless what follows cannot be its body.
        let is_subshell = next.is_keyword(b"}")
            || matches!(next.kind, TokenKind::RParen | TokenKind::Redir { .. })
            || next.kind.control_operator().is_some()
            || (next.kind == TokenKind::Eof && open.end < close.start);
        if !is_subshell {
            return self.finish_anon_func(false, open);
        }
        let body = self.unit.alloc_stmt(Stmt::Empty, open);
        let redirs = self.parse_trailing_redirs()?;
        Ok(self.unit.alloc_stmt(Stmt::Subshell { body, redirs }, open))
    }

    /// Parses the body of an anonymous function, and the arguments that it is called with.
    fn finish_anon_func(&mut self, traced: bool, start: Span) -> Result<StmtId, Diagnostic> {
        self.skip_newlines()?;
        let body = self.parse_command()?;
        let mut args: SmallVec<[WordId; 4]> = SmallVec::new();
        let mut redirs: SmallVec<[RedirId; 2]> = SmallVec::new();
        loop {
            if let Some(redir) = self.parse_redir(false)? {
                redirs.push(redir);
            } else if self.lexer.brace_depth > 0 && self.peek(false)?.is_keyword(b"}") {
                break;
            } else if let Some(arg) = self.next_word()? {
                args.push(arg);
            } else {
                break;
            }
        }
        let call = Stmt::AnonFunc {
            body,
            args,
            redirs,
            traced,
        };
        Ok(self.unit.alloc_stmt(call, start))
    }

    pub(crate) fn parse_function_kw(&mut self) -> Result<StmtId, Diagnostic> {
        let start = self.next_tok(true)?.span;
        let mut traced = false;
        while let TokenKind::Word(arg) = &self.peek(false)?.kind {
            let options = match arg.as_bytes() {
                b"--" => &b""[..],
                [b'-', options @ ..] if !options.is_empty() => options,
                _ => break,
            };
            if !options.iter().all(|b| b"TkzuUMs".contains(b)) {
                break;
            }
            traced |= options.contains(&b'T');
            let is_last = options.is_empty();
            self.next_tok(false)?;
            if is_last {
                break;
            }
        }
        let mut names: SmallVec<[WordId; 1]> = SmallVec::new();
        loop {
            let token = self.peek(false)?;
            if token.kind == TokenKind::LParen {
                self.next_tok(false)?;
                self.expect_func_paren()?;
                break;
            }
            if !matches!(token.kind, TokenKind::Word(_))
                || matches!(token.unquoted_word(), Some(b"{" | b"{}"))
            {
                // The body, which starts in the command position.
                let token = self.next_tok(false)?;
                let is_body = token.unquoted_word().is_some();
                self.put_back(token, true);
                if names.is_empty() && !is_body {
                    let message = "expected function name after 'function'";
                    return Err(Diagnostic::new(start, message));
                }
                break;
            }
            names.extend(self.next_word()?);
        }
        if names.is_empty() {
            return self.finish_anon_func(traced, start);
        }
        self.finish_func_def(names, traced, start)
    }

    pub(crate) fn parse_coproc(&mut self) -> Result<StmtId, Diagnostic> {
        let start = self.next_tok(true)?.span;
        let body = self.parse_command()?;
        let command = Stmt::Coproc { name: None, body };
        Ok(self.unit.alloc_stmt(command, start))
    }
}
