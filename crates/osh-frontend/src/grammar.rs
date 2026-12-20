//! The grammar of commands that all dialects share.
//!
//! [`Grammar`] holds it as default methods. A dialect's parser implements the required ones, adds
//! the commands that only it has, and overrides nothing that another dialect parses alike.

mod assign;
mod clause;
mod redir;

pub use assign::AssignGrammar;
pub use clause::ClauseGrammar;
pub use redir::RedirGrammar;

use osh_core::Span;
use osh_hir::{HereDocBody, HirUnit, ListOp, RedirKind, Stmt, StmtId, TimeFormat, WordId};
use smallvec::{SmallVec, smallvec};

use crate::context::{Diagnostic, DiagnosticKind, HereDocQueue};
use crate::input::ShellInput;
use crate::token::{Token, TokenKind};
use crate::word::{WordCtx, WordSyntax, parse_heredoc_word, parse_word_expr, unexpected};

/// A token that was read ahead, and whether it was read in the command position.
pub type Lookahead = Option<(Token, bool)>;

/// Checks that `token` is the same when it is read for a command name and for an argument.
fn debug_assert_position(token: &Token, read_in_cmd_pos: bool, cmd_pos: bool) {
    debug_assert!(
        cmd_pos == read_in_cmd_pos
            || !matches!(token.kind, TokenKind::Word(_) | TokenKind::ArithCmd(_))
            || token.is_keyword(b"}"),
        "a token that was read for another position: {token:?}"
    );
}

/// A parser for commands.
pub trait Grammar<'src: 'c, 'view, 'c>: Sized {
    type Syntax: WordSyntax;

    fn input(&mut self) -> &mut ShellInput<'src, 'view, 'c>;
    fn unit(&mut self) -> &mut HirUnit;
    fn heredocs(&mut self) -> &mut HereDocQueue;
    fn lookahead(&mut self) -> &mut Lookahead;

    /// Returns the input and the context that receives what is parsed from it.
    fn input_and_ctx(
        &mut self,
    ) -> (
        &mut ShellInput<'src, 'view, 'c>,
        WordCtx<'view, '_, Self::Syntax>,
    );

    fn word_ctx(&mut self) -> WordCtx<'view, '_, Self::Syntax>;

    /// Reads the next token from the input.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if a quote or an expansion in the token does not end.
    fn lex(&mut self, cmd_pos: bool) -> Result<Token, Diagnostic>;

    /// Parses a simple or compound command.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if there is none.
    fn parse_command(&mut self) -> Result<StmtId, Diagnostic>;

    /// Parses commands with `|` between them, and the `!` and `time` before them.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if a command is missing or malformed.
    fn parse_pipeline(&mut self) -> Result<StmtId, Diagnostic>;

    /// Returns the next token without taking it.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if a quote or an expansion in the token does not end.
    fn peek(&mut self, cmd_pos: bool) -> Result<&Token, Diagnostic> {
        if !self.has_peeked() {
            let token = self.lex(cmd_pos)?;
            self.put_back(token, cmd_pos);
        }
        let Some((token, read_in_cmd_pos)) = self.lookahead() else {
            unreachable!("a token has been read")
        };
        debug_assert_position(token, *read_in_cmd_pos, cmd_pos);
        Ok(token)
    }

    /// Takes the next token.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if a quote or an expansion in the token does not end.
    fn next_tok(&mut self, cmd_pos: bool) -> Result<Token, Diagnostic> {
        let Some((token, read_in_cmd_pos)) = self.lookahead().take() else {
            return self.lex(cmd_pos);
        };
        debug_assert_position(&token, read_in_cmd_pos, cmd_pos);
        Ok(token)
    }

    /// Returns a token, to read it again.
    fn put_back(&mut self, token: Token, cmd_pos: bool) {
        *self.lookahead() = Some((token, cmd_pos));
    }

    fn has_peeked(&mut self) -> bool {
        self.lookahead().is_some()
    }

    /// Takes the next token if it has been read already and `pred` accepts it.
    fn take_peeked_if(&mut self, pred: impl FnOnce(&Token) -> bool) -> Option<Token> {
        self.lookahead()
            .take_if(|(token, _)| pred(token))
            .map(|(token, _)| token)
    }

    /// Returns the offset in the source of what has yet to be parsed.
    fn current_source_pos(&mut self) -> u32 {
        match self.lookahead() {
            Some((token, _)) => token.span.start,
            None => self.input().current_span().start,
        }
    }

    /// Skips blanks, comments and newlines without reading the token after them, which the caller
    /// may want to read in a mode of its own.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if an expansion in a here-document is malformed.
    fn skip_newlines(&mut self) -> Result<(), Diagnostic> {
        if self
            .take_peeked_if(|token| token.kind == TokenKind::Newline)
            .is_some()
        {
            self.drain_heredocs()?;
        } else if self.has_peeked() {
            return Ok(());
        }
        loop {
            self.input().skip_ws_and_comments();
            if self.input().peek_raw() != Some(b'\n') {
                return Ok(());
            }
            self.input().skip(1);
            self.drain_heredocs()?;
        }
    }

    /// Skips what can separate commands besides the first `;` or newline: in Zsh, also `;`.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if an expansion in a here-document is malformed.
    fn skip_separators(&mut self) -> Result<(), Diagnostic> {
        loop {
            self.skip_newlines()?;
            if self.peek(true)?.kind == TokenKind::Newline {
                self.next_tok(true)?;
                self.drain_heredocs()?;
                continue;
            }
            if !Self::Syntax::ZSH || self.peek(true)?.kind != TokenKind::Semi {
                return Ok(());
            }
            self.next_tok(true)?;
        }
    }

    /// Skips at most one `;`, then newlines.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if an expansion in a here-document is malformed.
    fn skip_list_sep(&mut self) -> Result<(), Diagnostic> {
        if !self.has_peeked() {
            self.input().skip_ws_and_comments();
            let is_semi = self.input().peek_raw() == Some(b';')
                && !matches!(self.input().peek_raw_n(1), Some(b';' | b'&' | b'|'));
            if is_semi {
                self.input().skip(1);
            }
        }
        self.take_peeked_if(|token| token.kind == TokenKind::Semi);
        self.skip_newlines()
    }

    /// Reads the bodies of the here-documents of the line that just ended.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if an expansion in a body is malformed.
    fn drain_heredocs(&mut self) -> Result<(), Diagnostic> {
        while let Some(heredoc) = self.heredocs().pop_front() {
            let (text, span) = self.input().read_heredoc(&heredoc);
            let body = if heredoc.quoted {
                HereDocBody::Literal(text)
            } else {
                let ctx = &mut self.word_ctx();
                let word = parse_heredoc_word(text.as_bytes(), span, ctx)?;
                HereDocBody::Expanded(ctx.add_word(word, text.as_bytes(), span))
            };
            let redirs = &mut self.unit().redirs;
            if let Some((redir, _)) = redirs.get_mut(heredoc.redir_id.index()) {
                redir.kind = RedirKind::HereDoc {
                    strip_tabs: heredoc.strip_tabs,
                    delimiter: heredoc.delimiter,
                    body,
                };
            }
        }
        Ok(())
    }

    /// Parses the text of a word into the unit.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if an expansion in it is malformed.
    fn alloc_word(&mut self, raw: &[u8], span: Span) -> Result<WordId, Diagnostic> {
        let ctx = &mut self.word_ctx();
        let word = parse_word_expr(raw, span, ctx)?;
        Ok(ctx.add_word(word, raw, span))
    }

    /// Takes the next token if it is a word, and parses it into the unit.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if an expansion in it is malformed.
    fn next_word(&mut self) -> Result<Option<WordId>, Diagnostic> {
        if !matches!(self.peek(false)?.kind, TokenKind::Word(_)) {
            return Ok(None);
        }
        let token = self.next_tok(false)?;
        match &token.kind {
            TokenKind::Word(raw) => self.alloc_word(raw.as_bytes(), token.span).map(Some),
            _ => Ok(None),
        }
    }

    /// Takes the reserved word `keyword`, which can be on a later line.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if something else is next.
    fn expect_keyword(&mut self, keyword: &'static str) -> Result<Token, Diagnostic> {
        self.skip_newlines()?;
        while self.peek(true)?.kind == TokenKind::Newline {
            self.next_tok(true)?;
            self.drain_heredocs()?;
            self.skip_newlines()?;
        }
        let token = self.next_tok(true)?;
        if token.is_keyword(keyword.as_bytes()) {
            return Ok(token);
        }
        let message = format!("expected keyword '{keyword}'");
        if token.kind == TokenKind::Eof {
            return Err(Diagnostic::at_end(token.span, message));
        }
        Err(unexpected::<Self::Syntax>(&token, message))
    }

    /// Parses the commands of a line, and of the lines after it that they need.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if a command is malformed.
    fn parse_top_unit(&mut self) -> Result<Option<StmtId>, Diagnostic> {
        loop {
            self.skip_newlines()?;
            match self.peek(true)?.kind {
                TokenKind::Eof => return Ok(None),
                TokenKind::Newline => {
                    self.next_tok(true)?;
                    self.drain_heredocs()?;
                }
                _ => break,
            }
        }
        let (mut list, mut is_async) = self.parse_list_item()?;
        loop {
            let next = self.peek(true)?;
            let mut span = next.span;
            let is_semi = next.kind == TokenKind::Semi && (!is_async || Self::Syntax::ZSH);
            let is_end = matches!(next.kind, TokenKind::Newline | TokenKind::Eof);
            if is_semi {
                self.next_tok(true)?;
            } else if !is_async && !is_end {
                return Err(unexpected::<Self::Syntax>(
                    next,
                    "unexpected token at command end",
                ));
            }
            if matches!(self.peek(true)?.kind, TokenKind::Newline | TokenKind::Eof) {
                let tok = self.next_tok(true)?;
                if tok.kind == TokenKind::Newline
                    && !Self::Syntax::ZSH
                    && self.input().is_in_alias()
                {
                    self.drain_heredocs()?;
                    self.skip_newlines()?;
                    if self.peek(true)?.kind != TokenKind::Eof {
                        span = self.peek(true)?.span;
                        let item;
                        (item, is_async) = self.parse_list_item()?;
                        list = self.alloc_list(list, ListOp::Seq, item, span);
                        continue;
                    }
                }
                break;
            }
            if !is_semi {
                span = self.peek(true)?.span;
            }
            let item;
            (item, is_async) = self.parse_list_item()?;
            list = self.alloc_list(list, ListOp::Seq, item, span);
        }
        self.drain_heredocs()?;
        Ok(Some(list))
    }

    /// Parses commands up to a token that `stop` accepts, or the end. There may be none.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if a command is malformed.
    fn parse_commands(&mut self, stop: impl Fn(&Token) -> bool) -> Result<StmtId, Diagnostic> {
        let is_end = |token: &Token| stop(token) || token.kind == TokenKind::Eof;
        self.skip_separators()?;
        if is_end(self.peek(true)?) {
            let span = self.input().current_span();
            return Ok(self.unit().alloc_stmt(Stmt::Empty, span));
        }
        let (mut list, mut is_async) = self.parse_list_item()?;
        loop {
            let mut span = None;
            if !is_async {
                if !matches!(self.peek(true)?.kind, TokenKind::Semi | TokenKind::Newline) {
                    return Ok(list);
                }
                let separator = self.next_tok(true)?;
                if separator.kind == TokenKind::Newline {
                    self.drain_heredocs()?;
                }
                span = Some(separator.span);
            }
            self.skip_separators()?;
            let next = self.peek(true)?;
            if is_end(next) {
                return Ok(list);
            }
            let span = span.unwrap_or(next.span);
            let item;
            (item, is_async) = self.parse_list_item()?;
            list = self.alloc_list(list, ListOp::Seq, item, span);
        }
    }

    /// Parses the commands of a compound command. Only Zsh lets it be empty.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if a command is missing or malformed.
    fn parse_compound_list(&mut self, stop: impl Fn(&Token) -> bool) -> Result<StmtId, Diagnostic> {
        if !Self::Syntax::ZSH {
            self.skip_separators()?;
            let next = self.peek(true)?;
            if next.kind == TokenKind::Eof {
                return Err(Diagnostic::at_end(next.span, "expected command"));
            }
            if stop(next) {
                return Err(Diagnostic::new(next.span, "expected command"));
            }
        }
        self.parse_commands(stop)
    }

    /// Parses the commands of `do ... done` or another pair of reserved words after the first one.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if a command is malformed or `end` is missing.
    fn parse_list_until(&mut self, end: &'static str) -> Result<StmtId, Diagnostic> {
        let list = self.parse_compound_list(|token| token.is_keyword(end.as_bytes()))?;
        self.expect_keyword(end)?;
        Ok(list)
    }

    /// Parses pipelines with `&&` and `||` between them, and the `&` after them, if any.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if a command is malformed.
    fn parse_list_item(&mut self) -> Result<(StmtId, bool), Diagnostic> {
        let item = self.parse_and_or()?;
        let op = match self.peek(true)?.kind {
            TokenKind::Amp => ListOp::Async,
            TokenKind::AmpBang | TokenKind::AmpPipe => ListOp::Disown,
            _ => return Ok((item, false)),
        };
        let span = self.next_tok(true)?.span;
        let empty = self.unit().alloc_stmt(Stmt::Empty, span);
        Ok((self.alloc_list(item, op, empty, span), true))
    }

    /// Parses pipelines with `&&` and `||` between them.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if a command is malformed.
    fn parse_and_or(&mut self) -> Result<StmtId, Diagnostic> {
        let first = self.parse_pipeline()?;
        self.finish_and_or(first)
    }

    /// Parses the `&&` and `||` after the pipeline `first`, and what follows them.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if a command is malformed.
    fn finish_and_or(&mut self, first: StmtId) -> Result<StmtId, Diagnostic> {
        let mut list = first;
        loop {
            let op = match self.peek(true)?.kind {
                TokenKind::AndIf => ListOp::And,
                TokenKind::OrIf => ListOp::Or,
                _ => return Ok(list),
            };
            let token = self.next_tok(true)?;
            self.skip_separators()?;
            let next = self.parse_pipeline().map_err(|mut diag| {
                if diag.kind == DiagnosticKind::Invalid
                    && self.peek(true).is_ok_and(|t| t.kind == TokenKind::Eof)
                {
                    diag.kind = DiagnosticKind::AtEnd;
                }
                diag
            })?;
            let span_of = |unit: &HirUnit, id| unit.stmt(id).map_or(token.span, |(_, span)| *span);
            let (start, end) = (span_of(self.unit(), list), span_of(self.unit(), next));
            let span = Span::new(start.source, start.start, end.end);
            list = self.alloc_list(list, op, next, span);
        }
    }

    /// Parses the `|` after the command `first`, and what follows them.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if a command is malformed.
    fn finish_pipeline(
        &mut self,
        first: StmtId,
        span: Span,
        negated: bool,
        timed: Option<TimeFormat>,
    ) -> Result<StmtId, Diagnostic> {
        let mut stages: SmallVec<[StmtId; 4]> = smallvec![first];
        let mut pipe_stderr: SmallVec<[bool; 4]> = SmallVec::new();
        while matches!(self.peek(true)?.kind, TokenKind::Pipe | TokenKind::PipeAmp) {
            pipe_stderr.push(self.next_tok(true)?.kind == TokenKind::PipeAmp);
            self.skip_separators()?;
            stages.push(self.parse_command()?);
        }
        if stages.len() == 1 && !negated && timed.is_none() {
            return Ok(first);
        }
        let pipeline = Stmt::Pipeline {
            stages,
            pipe_stderr,
            negated,
            timed,
        };
        Ok(self.unit().alloc_stmt(pipeline, span))
    }

    fn alloc_list(&mut self, first: StmtId, op: ListOp, second: StmtId, span: Span) -> StmtId {
        self.unit()
            .alloc_stmt(Stmt::List { first, op, second }, span)
    }
}
