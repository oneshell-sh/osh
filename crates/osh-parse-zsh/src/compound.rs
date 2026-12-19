//! The compound commands of Zsh.

mod function;

use osh_core::{Span, Symbol};
use osh_frontend::Diagnostic;
use osh_frontend::grammar::{ClauseGrammar, Grammar, RedirGrammar};
use osh_frontend::scan::is_valid_ident;
use osh_frontend::token::{Token, TokenKind};
use osh_hir::{BlockScopeKind, ListOp, LoopStmt, RedirId, Stmt, StmtId, WordId};
use smallvec::{SmallVec, smallvec};

use crate::parser::{ZshParser, error_near};

impl ZshParser<'_, '_, '_, '_> {
    pub(crate) fn parse_brace_or_try_always(&mut self) -> Result<StmtId, Diagnostic> {
        let start = self.peek(true)?.span;
        let body = self.parse_braces()?;
        let redirs = self.parse_trailing_redirs()?;
        let group = Stmt::Block {
            body,
            scope: BlockScopeKind::Shared,
            redirs,
        };
        let group = self.unit.alloc_stmt(group, start);
        let has_always = match self.lookahead() {
            Some((token, _)) => token.is_keyword(b"always"),
            None => self.input().is_keyword_ahead(b"always"),
        };
        if !has_always {
            return Ok(group);
        }
        self.next_tok(true)?;
        self.skip_newlines()?;
        let start_always = self.peek(true)?.span;
        let always_body = self.parse_braces()?;
        let redirs = self.parse_trailing_redirs()?;
        let always_body = self.redirect_stmt(always_body, redirs, start_always);
        let command = Stmt::TryAlways {
            try_body: group,
            always_body,
        };
        Ok(self.unit.alloc_stmt(command, start))
    }

    /// Parses `{ commands }`.
    fn parse_braces(&mut self) -> Result<StmtId, Diagnostic> {
        let open = self.next_tok(true)?;
        if open.is_keyword(b"{}") {
            return Ok(self.unit.alloc_stmt(Stmt::Empty, open.span));
        }
        if !open.is_keyword(b"{") {
            return Err(Diagnostic::new(open.span, "expected '{'"));
        }
        self.lexer.brace_depth += 1;
        let body = self.parse_commands(|token| token.is_keyword(b"}"));
        self.lexer.brace_depth -= 1;
        let body = body?;
        let close = self.next_tok(true)?;
        if !close.is_keyword(b"}") {
            return Err(Diagnostic::new(
                close.span,
                "expected '}' closing brace group",
            ));
        }
        Ok(body)
    }

    pub(crate) fn parse_if(&mut self) -> Result<StmtId, Diagnostic> {
        let start = self.next_tok(true)?.span;
        if self.peek(true)?.kind == TokenKind::Eof {
            return Err(Diagnostic::new(start, "parse error near `if'"));
        }
        let mut branches: SmallVec<[(StmtId, StmtId); 2]> = SmallVec::new();
        let mut first = None;
        if self.lexer.input.view.options.short_loops && self.is_short_cond_start()? {
            let cond = self.parse_command()?;
            let next = self.peek(true)?;
            if next.is_keyword(b"{") || next.is_keyword(b"{}") {
                return self.finish_if_with_braces(cond, start);
            }
            if !is_cond_list_continuation(&next.kind) && !next.is_keyword(b"then") {
                let body = self.parse_and_or()?;
                return self.finish_if(smallvec![(cond, body)], None, start);
            }
            first = Some(cond);
        }
        // A condition can end where a command around it does, and then it has no commands.
        let (in_braces, in_if, in_loop) = (
            self.lexer.brace_depth > 0,
            self.if_depth > 0,
            self.loop_depth > 0,
        );
        let closes_outer = |token: &Token| match token.unquoted_word() {
            Some(b"}") => in_braces,
            Some(b"fi") => in_if,
            Some(b"done") => in_loop,
            _ => false,
        };
        let stop = |token: &Token| token.is_keyword(b"then") || closes_outer(token);
        let cond = match first {
            Some(first) => self.finish_cond_list(first, stop)?,
            None => self.parse_commands(stop)?,
        };
        if closes_outer(self.peek(true)?) {
            let empty = self.unit.alloc_stmt(Stmt::Empty, start);
            return self.finish_if(smallvec![(cond, empty)], None, start);
        }
        self.expect_keyword("then")?;
        branches.push((cond, self.parse_if_body()?));
        while self.peek(true)?.is_keyword(b"elif") {
            self.next_tok(true)?;
            let cond = self.parse_list_until("then")?;
            branches.push((cond, self.parse_if_body()?));
        }
        let mut else_body = None;
        if self.peek(true)?.is_keyword(b"else") {
            self.next_tok(true)?;
            else_body = Some(self.parse_if_body()?);
        }
        self.expect_keyword("fi")?;
        self.finish_if(branches, else_body, start)
    }

    fn parse_if_body(&mut self) -> Result<StmtId, Diagnostic> {
        self.if_depth += 1;
        let body = self.parse_commands(|token| {
            matches!(token.unquoted_word(), Some(b"elif" | b"else" | b"fi"))
        });
        self.if_depth -= 1;
        body
    }

    /// Parses `{ ... } elif condition { ... } else { ... }` after the first condition.
    fn finish_if_with_braces(
        &mut self,
        cond: StmtId,
        start: osh_core::Span,
    ) -> Result<StmtId, Diagnostic> {
        let body = self.parse_brace_or_try_always()?;
        let mut branches: SmallVec<[(StmtId, StmtId); 2]> = smallvec![(cond, body)];
        while self.peek(true)?.is_keyword(b"elif") {
            self.next_tok(true)?;
            let cond = self.parse_command()?;
            branches.push((cond, self.parse_brace_or_try_always()?));
        }
        let mut else_body = None;
        if self.peek(true)?.is_keyword(b"else") {
            self.next_tok(true)?;
            else_body = Some(self.parse_brace_or_try_always()?);
        }
        self.finish_if(branches, else_body, start)
    }

    fn finish_if(
        &mut self,
        branches: SmallVec<[(StmtId, StmtId); 2]>,
        else_body: Option<StmtId>,
        start: osh_core::Span,
    ) -> Result<StmtId, Diagnostic> {
        let redirs = self.parse_trailing_redirs()?;
        let command = Stmt::If {
            branches,
            else_body,
            redirs,
        };
        Ok(self.unit.alloc_stmt(command, start))
    }

    pub(crate) fn parse_while_until(&mut self, is_until: bool) -> Result<StmtId, Diagnostic> {
        let start = self.next_tok(true)?.span;
        let options = self.lexer.input.view.options;
        let (cond, body) = if options.csh_junkie_loops {
            let cond = if self.is_short_cond_start()? {
                let first = self.parse_command()?;
                let first = self.finish_pipeline(first, start, false, None)?;
                self.finish_and_or(first)?
            } else {
                self.parse_and_or()?
            };
            self.skip_list_sep()?;
            (cond, self.parse_loop_body(false)?)
        } else if options.short_loops && self.is_short_cond_start()? {
            let first = self.parse_command()?;
            let next = self.peek(true)?;
            if is_cond_list_continuation(&next.kind) || next.is_keyword(b"do") {
                let cond = self.finish_cond_list(first, |token| token.is_keyword(b"do"))?;
                (cond, self.parse_do_group()?)
            } else {
                (first, self.parse_and_or()?)
            }
        } else {
            let cond = self.parse_commands(|token| token.is_keyword(b"do"))?;
            (cond, self.parse_do_group()?)
        };
        let redirs = self.parse_trailing_redirs()?;
        let command = if is_until {
            LoopStmt::Until { cond, body, redirs }
        } else {
            LoopStmt::While { cond, body, redirs }
        };
        Ok(self.unit.alloc_stmt(Stmt::Loop(command), start))
    }

    pub(crate) fn parse_for_or_select(&mut self, is_select: bool) -> Result<StmtId, Diagnostic> {
        let start = self.next_tok(true)?.span;
        if !is_select && self.input().is_text_ahead(b"((") {
            let [init, cond, step] = self.parse_c_for_header()?;
            self.skip_list_sep()?;
            let body = self.parse_loop_body(false)?;
            let redirs = self.parse_trailing_redirs()?;
            let command = LoopStmt::CFor {
                init,
                cond,
                step,
                body,
                redirs,
            };
            return Ok(self.unit.alloc_stmt(Stmt::Loop(command), start));
        }
        let vars = self.parse_loop_vars(is_select)?;
        let items = if !is_select && self.input().take_paren() {
            Some(self.parse_paren_items()?)
        } else {
            self.skip_newlines()?;
            let has_items = self.input().is_keyword_ahead(b"in");
            has_items.then(|| self.parse_in_items()).transpose()?
        };
        self.skip_list_sep()?;
        let body = self.parse_loop_body(false)?;
        let redirs = self.parse_trailing_redirs()?;
        if is_select {
            let command = LoopStmt::Select {
                var: vars[0],
                items,
                body,
                redirs,
            };
            return Ok(self.unit.alloc_stmt(Stmt::Loop(command), start));
        }
        Ok(self.alloc_for_in(&vars, items, body, redirs, start))
    }

    fn alloc_for_in(
        &mut self,
        vars: &[Symbol],
        items: Option<SmallVec<[WordId; 4]>>,
        body: StmtId,
        redirs: SmallVec<[RedirId; 2]>,
        start: Span,
    ) -> StmtId {
        let command = LoopStmt::ForIn {
            var: vars[0],
            items,
            body,
            redirs,
        };
        let id = self.unit.alloc_stmt(Stmt::Loop(command), start);
        if vars.len() > 1 {
            let extra_vars = vars[1..].iter().copied().collect();
            self.unit.for_extra_vars.push((id, extra_vars));
        }
        id
    }

    /// Parses the names of the variables of a loop, of which there is at least one.
    fn parse_loop_vars(&mut self, is_select: bool) -> Result<Vec<Symbol>, Diagnostic> {
        let mut vars = vec![self.parse_loop_var()?];
        while !is_select
            && !self.input().is_keyword_ahead(b"in")
            && !self.input().is_keyword_ahead(b"do")
            && self
                .input()
                .peek_raw()
                .is_some_and(|b| b == b'_' || b.is_ascii_alphanumeric())
        {
            vars.push(self.parse_loop_var()?);
        }
        Ok(vars)
    }

    fn parse_loop_var(&mut self) -> Result<Symbol, Diagnostic> {
        let token = self.next_tok(false)?;
        match &token.kind {
            TokenKind::Word(name) if is_valid_loop_var(name.as_bytes()) => {
                Ok(self.interner.intern(name.as_bytes()))
            }
            _ => Err(Diagnostic::new(token.span, "expected loop variable name")),
        }
    }

    /// Parses the words after `in`, which is next.
    fn parse_in_items(&mut self) -> Result<SmallVec<[WordId; 4]>, Diagnostic> {
        self.next_tok(false)?;
        let mut items = SmallVec::new();
        while matches!(self.peek(false)?.kind, TokenKind::Word(_)) {
            items.extend(self.next_word()?);
        }
        Ok(items)
    }

    /// Parses the words of `(words)` after the `(`.
    fn parse_paren_items(&mut self) -> Result<SmallVec<[WordId; 4]>, Diagnostic> {
        let mut items = SmallVec::new();
        loop {
            self.skip_newlines()?;
            if let Some(word) = self.next_word()? {
                items.push(word);
                continue;
            }
            let end = self.next_tok(false)?;
            if end.kind == TokenKind::RParen {
                return Ok(items);
            }
            let message = "expected word or ')' in the list of a loop";
            return Err(Diagnostic::new(end.span, message));
        }
    }

    pub(crate) fn parse_foreach(&mut self) -> Result<StmtId, Diagnostic> {
        let start = self.next_tok(true)?.span;
        let vars = self.parse_loop_vars(false)?;
        if !self.input().take_paren() {
            let message = "expected '(' in 'foreach' list";
            return Err(Diagnostic::new(self.peek(false)?.span, message));
        }
        let items = Some(self.parse_paren_items()?);
        self.skip_list_sep()?;
        let body = if self.peek(true)?.is_keyword(b"do") {
            self.parse_do_group()?
        } else {
            self.parse_until_end()?
        };
        let redirs = self.parse_trailing_redirs()?;
        Ok(self.alloc_for_in(&vars, items, body, redirs, start))
    }

    pub(crate) fn parse_repeat(&mut self) -> Result<StmtId, Diagnostic> {
        let start = self.next_tok(true)?.span;
        let Some(count) = self.next_word()? else {
            let message = "expected count expression after 'repeat'";
            return Err(Diagnostic::new(self.peek(false)?.span, message));
        };
        self.skip_list_sep()?;
        let body = self.parse_loop_body(true)?;
        let redirs = self.parse_trailing_redirs()?;
        let command = LoopStmt::Repeat {
            count,
            body,
            redirs,
        };
        Ok(self.unit.alloc_stmt(Stmt::Loop(command), start))
    }

    /// Parses the body of a loop in any of the forms that the options allow.
    fn parse_loop_body(&mut self, is_repeat: bool) -> Result<StmtId, Diagnostic> {
        let options = self.lexer.input.view.options;
        let token = self.peek(true)?;
        let in_braces = token.is_keyword(b"{") || token.is_keyword(b"{}");
        if token.is_keyword(b"do") {
            self.parse_do_group()
        } else if options.csh_junkie_loops {
            self.parse_until_end()
        } else if is_repeat && in_braces {
            self.parse_brace_or_try_always()
        } else if options.short_loops || (is_repeat && options.short_repeat) {
            self.parse_and_or()
        } else if token.kind == TokenKind::Eof {
            let message = "expected 'do' starting loop body";
            Err(Diagnostic::new(token.span, message))
        } else {
            Err(error_near(token))
        }
    }

    /// Parses `do ... done`.
    fn parse_do_group(&mut self) -> Result<StmtId, Diagnostic> {
        self.expect_keyword("do")?;
        self.loop_depth += 1;
        let body = self.parse_list_until("done");
        self.loop_depth -= 1;
        body
    }

    /// Parses the body of a loop in the style of csh, which only has an `end`.
    fn parse_until_end(&mut self) -> Result<StmtId, Diagnostic> {
        self.loop_depth += 1;
        let body = self.parse_list_until("end");
        self.loop_depth -= 1;
        body
    }

    fn is_short_cond_start(&mut self) -> Result<bool, Diagnostic> {
        let token = self.peek(true)?;
        Ok(
            matches!(token.kind, TokenKind::ArithCmd(_) | TokenKind::LParen)
                || matches!(token.unquoted_word(), Some(b"[[" | b"{" | b"{}")),
        )
    }

    /// Parses the rest of a condition after its first command, up to what `stop` accepts.
    fn finish_cond_list(
        &mut self,
        first: StmtId,
        stop: impl Fn(&Token) -> bool,
    ) -> Result<StmtId, Diagnostic> {
        let span = match self.unit.stmt(first) {
            Some((_, span)) => *span,
            None => self.lexer.input.current_span(),
        };
        let first = self.finish_pipeline(first, span, false, None)?;
        let mut list = self.finish_and_or(first)?;
        while matches!(self.peek(true)?.kind, TokenKind::Semi | TokenKind::Newline) {
            let separator = self.next_tok(true)?;
            if separator.kind == TokenKind::Newline {
                self.drain_heredocs()?;
            }
            self.skip_newlines()?;
            if stop(self.peek(true)?) {
                break;
            }
            let next = self.parse_and_or()?;
            list = self.alloc_list(list, ListOp::Seq, next, separator.span);
        }
        Ok(list)
    }
}

fn is_valid_loop_var(name: &[u8]) -> bool {
    is_valid_ident(name) || (!name.is_empty() && name.iter().all(u8::is_ascii_digit))
}

const fn is_cond_list_continuation(kind: &TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Semi
            | TokenKind::Newline
            | TokenKind::Eof
            | TokenKind::AndIf
            | TokenKind::OrIf
            | TokenKind::Pipe
            | TokenKind::PipeAmp
            | TokenKind::Amp
            | TokenKind::AmpBang
            | TokenKind::AmpPipe
    )
}
