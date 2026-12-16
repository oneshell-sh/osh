mod assign;

use osh_core::{Interner, SmallBytes, SourceId, Span};
use osh_frontend::{Diagnostic, HereDocQueue, SourceCursor, SyntaxView};
use osh_hir::{
    AssignScope, Assignment, BlockScopeKind, FuncDefAttrs, HereDocBody, HirUnit, ListOp, RedirKind,
    SimpleCmd, Stmt, StmtId, WordId,
};
use smallvec::SmallVec;

use crate::lexer::{Lexer, Token, TokenKind};
use crate::word::{WordCtx, parse_heredoc_word, parse_word_expr};
use assign::{
    decl_builtin_base_scope, is_decl_flag_arg, is_standalone_bang_end, update_decl_scope,
};

/// Incremental recursive-descent Zsh parser lowering directly into [`HirUnit`].
pub(crate) struct ZshParser<'src, 'view, 'b, 'c> {
    pub(crate) lexer: Lexer<'src, 'view, 'c>,
    pub(crate) interner: &'b mut Interner,
    pub(crate) unit: &'b mut HirUnit,
    pub(crate) heredocs: HereDocQueue,
    pub(crate) brace_depth: usize,
    pub(crate) if_depth: usize,
    pub(crate) loop_depth: usize,
    peeked: Option<Token>,
}

impl<'src, 'view, 'b, 'c> ZshParser<'src, 'view, 'b, 'c> {
    pub(crate) fn new(
        cursor: &'c mut SourceCursor<'src>,
        view: SyntaxView<'view>,
        interner: &'b mut Interner,
        unit: &'b mut HirUnit,
    ) -> Self {
        Self {
            lexer: Lexer::new(cursor, view),
            interner,
            unit,
            heredocs: HereDocQueue::new(),
            brace_depth: 0,
            if_depth: 0,
            loop_depth: 0,
            peeked: None,
        }
    }

    pub(crate) fn word_ctx(&mut self) -> WordCtx<'_, '_> {
        let source_id = self.lexer.source_id();
        let view = self.lexer.view();
        WordCtx {
            source_id,
            view,
            interner: self.interner,
            unit: self.unit,
        }
    }

    pub(crate) fn alloc_word(&mut self, raw: &[u8], span: Span) -> Result<WordId, Diagnostic> {
        let word = {
            let mut ctx = self.word_ctx();
            parse_word_expr(raw, span, &mut ctx)?
        };
        Ok(self.unit.alloc_word(word, span))
    }

    pub(crate) fn current_source_pos(&self) -> usize {
        self.peeked.as_ref().map_or_else(
            || self.lexer.current_span().start as usize,
            |t| t.span.start as usize,
        )
    }

    pub(crate) fn peek(&mut self, cmd_pos: bool) -> Result<&Token, Diagnostic> {
        if self.peeked.is_none() {
            self.peeked = Some(self.lexer.next_token(cmd_pos)?);
        }
        Ok(self.peeked.as_ref().expect("just filled"))
    }

    pub(crate) fn next_tok(&mut self, cmd_pos: bool) -> Result<Token, Diagnostic> {
        if let Some(tok) = self.peeked.take() {
            return Ok(tok);
        }
        self.lexer.next_token(cmd_pos)
    }

    pub(crate) fn has_peeked(&self) -> bool {
        self.peeked.is_some()
    }

    pub(crate) fn skip_newlines(&mut self) -> Result<(), Diagnostic> {
        while self.peek(true)?.kind == TokenKind::Newline {
            let _nl = self.next_tok(true)?;
            self.drain_heredocs()?;
        }
        Ok(())
    }

    pub(crate) fn skip_newlines_raw(&mut self) -> Result<(), Diagnostic> {
        if let Some(tok) = &self.peeked {
            if tok.kind == TokenKind::Newline {
                let _ = self.peeked.take();
                self.drain_heredocs()?;
            } else {
                return Ok(());
            }
        }
        loop {
            self.lexer.skip_ws_and_comments();
            if self.lexer.peek_byte() == Some(b'\n') {
                let _ = self.lexer.bump_byte();
                self.drain_heredocs()?;
            } else {
                break;
            }
        }
        Ok(())
    }

    pub(crate) fn expect_keyword(&mut self, kw: &[u8]) -> Result<Token, Diagnostic> {
        self.skip_newlines()?;
        let tok = self.next_tok(true)?;
        if tok.is_keyword(kw) {
            Ok(tok)
        } else {
            Err(Diagnostic::new(
                tok.span,
                format!("expected keyword '{}'", String::from_utf8_lossy(kw)),
            ))
        }
    }

    pub(crate) fn drain_heredocs(&mut self) -> Result<(), Diagnostic> {
        while let Some(pending) = self.heredocs.pop_front() {
            let mut body_buf = Vec::new();
            while let Some((line, had_nl)) = self.lexer.read_heredoc_line_with_nl() {
                let effective = if pending.strip_tabs {
                    strip_leading_tabs(line)
                } else {
                    line
                };
                if effective == pending.delimiter.as_bytes() {
                    break;
                }
                body_buf.extend_from_slice(effective);
                if had_nl {
                    body_buf.push(b'\n');
                }
            }
            let span = self
                .unit
                .redir(pending.redir_id)
                .map_or_else(|| self.lexer.current_span(), |r| r.1);
            let body = if pending.quoted {
                HereDocBody::Literal(SmallBytes::from(body_buf))
            } else {
                let word = {
                    let mut ctx = self.word_ctx();
                    parse_heredoc_word(&body_buf, span, &mut ctx)?
                };
                let wid = self.unit.alloc_word(word, span);
                HereDocBody::Expanded(wid)
            };
            if let Some((redir, _)) = self.unit.redirs.get_mut(pending.redir_id.index()) {
                redir.kind = RedirKind::HereDoc {
                    strip_tabs: pending.strip_tabs,
                    body,
                };
            }
        }
        Ok(())
    }

    /// Parses one complete top-level command unit (a single physical line's list,
    /// spanning lines as needed for compound commands, line continuations, and heredocs).
    pub(crate) fn parse_top_unit(&mut self) -> Result<Option<StmtId>, Diagnostic> {
        self.skip_newlines()?;
        if self.peek(true)?.kind == TokenKind::Eof {
            return Ok(None);
        }
        let (mut lhs, mut prev_async) = self.parse_list_item()?;
        loop {
            if prev_async {
                match self.peek(true)?.kind {
                    TokenKind::Newline => {
                        self.next_tok(true)?;
                        self.drain_heredocs()?;
                        break;
                    }
                    TokenKind::Eof => {
                        self.drain_heredocs()?;
                        break;
                    }
                    TokenKind::Semi => {
                        self.next_tok(false)?;
                        match self.peek(true)?.kind {
                            TokenKind::Newline => {
                                self.next_tok(true)?;
                                self.drain_heredocs()?;
                                break;
                            }
                            TokenKind::Eof => break,
                            _ => {}
                        }
                    }
                    _ => {}
                }
                let span = self.lexer.current_span();
                let (rhs, rhs_async) = self.parse_list_item()?;
                lhs = self.unit.alloc_stmt(
                    Stmt::List {
                        first: lhs,
                        op: ListOp::Seq,
                        second: rhs,
                    },
                    span,
                );
                prev_async = rhs_async;
                continue;
            }
            match self.peek(false)?.kind {
                TokenKind::Semi => {
                    let sep = self.next_tok(false)?;
                    match self.peek(true)?.kind {
                        TokenKind::Newline => {
                            self.next_tok(true)?;
                            self.drain_heredocs()?;
                            break;
                        }
                        TokenKind::Eof => break,
                        _ => {
                            let (rhs, rhs_async) = self.parse_list_item()?;
                            lhs = self.unit.alloc_stmt(
                                Stmt::List {
                                    first: lhs,
                                    op: ListOp::Seq,
                                    second: rhs,
                                },
                                sep.span,
                            );
                            prev_async = rhs_async;
                        }
                    }
                }
                TokenKind::Newline => {
                    self.next_tok(false)?;
                    self.drain_heredocs()?;
                    break;
                }
                TokenKind::Eof => {
                    self.drain_heredocs()?;
                    break;
                }
                _ => {
                    let bad = self.next_tok(false)?;
                    return Err(Diagnostic::new(bad.span, "unexpected token at command end"));
                }
            }
        }
        self.drain_heredocs()?;
        Ok(Some(lhs))
    }

    pub(crate) fn parse_compound_list(
        &mut self,
        stop: impl Fn(&Token) -> bool,
    ) -> Result<StmtId, Diagnostic> {
        loop {
            self.skip_newlines()?;
            if self.peek(true)?.kind == TokenKind::Semi {
                let _s = self.next_tok(true)?;
                continue;
            }
            break;
        }
        if stop(self.peek(true)?) || self.peek(true)?.kind == TokenKind::Eof {
            let span = self.lexer.current_span();
            return Ok(self.unit.alloc_stmt(Stmt::Empty, span));
        }
        let (mut lhs, mut prev_async) = self.parse_list_item()?;
        loop {
            if prev_async {
                loop {
                    self.skip_newlines()?;
                    if self.peek(true)?.kind == TokenKind::Semi {
                        let _ = self.next_tok(true)?;
                        continue;
                    }
                    break;
                }
                if stop(self.peek(true)?) || self.peek(true)?.kind == TokenKind::Eof {
                    return Ok(lhs);
                }
                let span = self.lexer.current_span();
                let (rhs, rhs_async) = self.parse_list_item()?;
                lhs = self.unit.alloc_stmt(
                    Stmt::List {
                        first: lhs,
                        op: ListOp::Seq,
                        second: rhs,
                    },
                    span,
                );
                prev_async = rhs_async;
                continue;
            }
            match self.peek(false)?.kind {
                TokenKind::Semi | TokenKind::Newline => {
                    let sep = self.next_tok(false)?;
                    if sep.kind == TokenKind::Newline {
                        self.drain_heredocs()?;
                    }
                    loop {
                        self.skip_newlines()?;
                        if self.peek(true)?.kind == TokenKind::Semi {
                            let _ = self.next_tok(true)?;
                            continue;
                        }
                        break;
                    }
                    if stop(self.peek(true)?) || self.peek(true)?.kind == TokenKind::Eof {
                        return Ok(lhs);
                    }
                    let (rhs, rhs_async) = self.parse_list_item()?;
                    lhs = self.unit.alloc_stmt(
                        Stmt::List {
                            first: lhs,
                            op: ListOp::Seq,
                            second: rhs,
                        },
                        sep.span,
                    );
                    prev_async = rhs_async;
                }
                _ => return Ok(lhs),
            }
        }
    }

    fn parse_list_item(&mut self) -> Result<(StmtId, bool), Diagnostic> {
        let item = self.parse_and_or()?;
        match self.peek(false)?.kind {
            TokenKind::Amp | TokenKind::AmpBang | TokenKind::AmpPipe => {
                let sep = self.next_tok(false)?;
                let op = if sep.kind == TokenKind::Amp {
                    ListOp::Async
                } else {
                    ListOp::Disown
                };
                let empty = self.unit.alloc_stmt(Stmt::Empty, sep.span);
                Ok((
                    self.unit.alloc_stmt(
                        Stmt::List {
                            first: item,
                            op,
                            second: empty,
                        },
                        sep.span,
                    ),
                    true,
                ))
            }
            _ => Ok((item, false)),
        }
    }

    pub(crate) fn parse_and_or(&mut self) -> Result<StmtId, Diagnostic> {
        let first = self.parse_pipeline()?;
        self.finish_and_or_from(first)
    }

    pub(crate) fn finish_and_or_from(&mut self, mut lhs: StmtId) -> Result<StmtId, Diagnostic> {
        loop {
            let op = match self.peek(false)?.kind {
                TokenKind::AndIf => ListOp::And,
                TokenKind::OrIf => ListOp::Or,
                _ => return Ok(lhs),
            };
            let op_tok = self.next_tok(false)?;
            self.skip_newlines_and_semis()?;
            let rhs = self.parse_pipeline()?;
            lhs = self.unit.alloc_stmt(
                Stmt::List {
                    first: lhs,
                    op,
                    second: rhs,
                },
                op_tok.span,
            );
        }
    }

    fn parse_pipeline(&mut self) -> Result<StmtId, Diagnostic> {
        let mut timed = false;
        let mut negated = false;
        let start_span = self.peek(true)?.span;

        let mut saw_bang = false;
        loop {
            if !timed && self.peek(true)?.is_keyword(b"time") {
                let _t = self.next_tok(true)?;
                timed = true;
            } else if self.peek(true)?.is_keyword(b"!") {
                let _b = self.next_tok(true)?;
                negated = !negated;
                saw_bang = true;
            } else {
                break;
            }
        }

        let brace_depth = self.brace_depth;
        if saw_bang && is_standalone_bang_end(self.peek(true)?, brace_depth) {
            let stmt = self.make_standalone_bang(negated, start_span);
            return self.finish_pipeline_from(stmt, start_span, false, timed);
        }

        let first = self.parse_command()?;
        self.finish_pipeline_from(first, start_span, negated, timed)
    }

    pub(crate) fn finish_pipeline_from(
        &mut self,
        first: StmtId,
        start_span: Span,
        negated: bool,
        timed: bool,
    ) -> Result<StmtId, Diagnostic> {
        let mut stages: SmallVec<[StmtId; 4]> = SmallVec::new();
        let mut pipe_stderr: SmallVec<[bool; 4]> = SmallVec::new();
        stages.push(first);

        loop {
            let is_err = match self.peek(false)?.kind {
                TokenKind::Pipe => false,
                TokenKind::PipeAmp => true,
                _ => break,
            };
            let _op = self.next_tok(false)?;
            self.skip_newlines_and_semis()?;
            pipe_stderr.push(is_err);
            stages.push(self.parse_command()?);
        }

        if stages.len() == 1 && !negated && !timed {
            return Ok(first);
        }
        Ok(self.unit.alloc_stmt(
            Stmt::Pipeline {
                stages,
                pipe_stderr,
                negated,
                timed,
            },
            start_span,
        ))
    }

    pub(crate) fn parse_command(&mut self) -> Result<StmtId, Diagnostic> {
        let tok = self.peek(true)?;
        match tok.kind {
            TokenKind::ArithCmd(_) => self.parse_arith_cmd(),
            TokenKind::LParen => self.parse_subshell_or_anon_func(),
            _ => match tok.unquoted_word() {
                Some(b"{" | b"{}") => self.parse_brace_or_try_always(),
                Some(b"[[") => self.parse_cond_cmd(),
                Some(b"if") => self.parse_if(),
                Some(b"while") => self.parse_while_until(false),
                Some(b"until") => self.parse_while_until(true),
                Some(b"for") => self.parse_for_or_select(false),
                Some(b"foreach") => self.parse_foreach(),
                Some(b"select") => self.parse_for_or_select(true),
                Some(b"repeat") => self.parse_repeat(),
                Some(b"case") => self.parse_case(),
                Some(b"function") => self.parse_function_kw(),
                Some(b"coproc") => self.parse_coproc(),
                _ => self.parse_simple_or_funcdef(),
            },
        }
    }

    fn parse_simple_or_funcdef(&mut self) -> Result<StmtId, Diagnostic> {
        let start_span = self.peek(true)?.span;
        let mut assigns: SmallVec<[Assignment; 2]> = SmallVec::new();
        let mut args: SmallVec<[WordId; 4]> = SmallVec::new();
        let mut redirs: SmallVec<[osh_hir::RedirId; 2]> = SmallVec::new();
        let mut next_alias_cmd_pos = true;
        let mut decl_scope: Option<AssignScope> = None;
        let mut decl_is_local = false;
        let mut decl_is_readonly = false;
        let mut decl_needs_predeclare = false;
        let mut decl_flags_done = false;
        let mut decl_has_non_flag_args = false;
        let mut decl_array_assigns: SmallVec<[Assignment; 2]> = SmallVec::new();

        loop {
            let cmd_pos = args.is_empty() || next_alias_cmd_pos;
            if let Some(r) = self.try_parse_redir_with_pos(cmd_pos)? {
                redirs.push(r);
                continue;
            }
            if self.brace_depth > 0 && self.peek(cmd_pos)?.is_keyword(b"}") {
                break;
            }
            match self.peek(cmd_pos)?.kind {
                TokenKind::Word(_) => {
                    let tok = self.next_tok(cmd_pos)?;
                    next_alias_cmd_pos = tok.alias_allows_next;
                    let TokenKind::Word(raw) = tok.kind else {
                        unreachable!();
                    };
                    if args.is_empty()
                        && let Some(assign) = self.try_parse_assignment(&raw, tok.span)?
                    {
                        assigns.push(assign);
                        continue;
                    }
                    if args.is_empty() && !tok.quoted {
                        decl_scope = decl_builtin_base_scope(raw.as_bytes());
                        decl_is_local = matches!(raw.as_bytes(), b"local" | b"private");
                        decl_is_readonly = raw.as_bytes() == b"readonly";
                        if matches!(raw.as_bytes(), b"readonly" | b"export") {
                            decl_needs_predeclare = true;
                        }
                    } else if let Some(scope) = decl_scope.as_mut() {
                        if !decl_flags_done && !tok.quoted && is_decl_flag_arg(raw.as_bytes()) {
                            if raw.as_bytes() == b"--" {
                                decl_flags_done = true;
                            } else {
                                let fb = raw.as_bytes();
                                if fb.first() == Some(&b'-') {
                                    for &ch in &fb[1..] {
                                        if ch == b'r' {
                                            decl_is_readonly = true;
                                            decl_needs_predeclare = true;
                                        } else if matches!(
                                            ch,
                                            b'U' | b'l' | b'u' | b'x' | b'H' | b'g'
                                        ) || (decl_is_local && ch == b'A')
                                        {
                                            decl_needs_predeclare = true;
                                        }
                                    }
                                }
                                update_decl_scope(scope, fb);
                            }
                        } else if let Some(arr_assign) =
                            self.try_parse_decl_array_assign(&raw, tok.span, *scope)?
                        {
                            decl_array_assigns.push(arr_assign);
                            continue;
                        } else if let Some(wid) =
                            self.try_alloc_decl_scalar_assign_word(&raw, tok.span)?
                        {
                            decl_has_non_flag_args = true;
                            args.push(wid);
                            continue;
                        } else {
                            decl_has_non_flag_args = true;
                        }
                    }
                    args.push(self.alloc_word(raw.as_bytes(), tok.span)?);
                }
                TokenKind::LParen
                    if assigns.is_empty()
                        && redirs.is_empty()
                        && !args.is_empty()
                        && decl_array_assigns.is_empty() =>
                {
                    let _lp = self.next_tok(false)?;
                    let rp = self.next_tok(false)?;
                    if rp.kind != TokenKind::RParen {
                        return Err(Diagnostic::new(
                            rp.span,
                            "expected ')' after '(' in function definition",
                        ));
                    }
                    self.skip_newlines()?;
                    let body_start = self.peek(true)?.span.start as usize;
                    let body = self.parse_command()?;
                    let body_end = self.peeked.as_ref().map_or_else(
                        || self.lexer.current_span().start as usize,
                        |t| t.span.start as usize,
                    );
                    let source_text = self
                        .lexer
                        .source_slice(body_start, body_end)
                        .map(|s| SmallBytes::from_slice(s.trim_ascii()));
                    let trailing = self.parse_trailing_redirs()?;
                    let has_trailing_redirs = !trailing.is_empty();
                    let body = if has_trailing_redirs {
                        self.unit.alloc_stmt(
                            Stmt::Block {
                                body,
                                scope: BlockScopeKind::Shared,
                                redirs: trailing,
                            },
                            start_span,
                        )
                    } else {
                        body
                    };
                    let names: SmallVec<[WordId; 1]> = args.into_iter().collect();
                    return Ok(self.unit.alloc_stmt(
                        Stmt::FuncDef {
                            names,
                            body,
                            attrs: FuncDefAttrs {
                                sticky_emulation: None,
                                has_trailing_redirs,
                                traced: false,
                                source_text,
                            },
                        },
                        start_span,
                    ));
                }
                _ => break,
            }
        }

        if !decl_array_assigns.is_empty() {
            if !decl_has_non_flag_args && assigns.is_empty() && !decl_needs_predeclare {
                return Ok(self.unit.alloc_stmt(
                    Stmt::Simple(SimpleCmd {
                        assigns: decl_array_assigns,
                        args: SmallVec::new(),
                        redirs,
                    }),
                    start_span,
                ));
            }
            if decl_needs_predeclare {
                let mut decl_args = args;
                for arr_a in &mut decl_array_assigns {
                    if let osh_hir::AssignTarget::Var(sym) = arr_a.target
                        && let Some(name) = self.interner.try_resolve(sym).map(<[u8]>::to_vec)
                    {
                        let wid = self
                            .unit
                            .alloc_word(osh_hir::WordExpr::literal(name, true), start_span);
                        decl_args.push(wid);
                    }
                    arr_a.scope = AssignScope::Default;
                }
                for a in &mut assigns {
                    a.scope = AssignScope::EnvPrefix;
                }
                let decl_stmt = self.unit.alloc_stmt(
                    Stmt::Simple(SimpleCmd {
                        assigns,
                        args: decl_args,
                        redirs: SmallVec::new(),
                    }),
                    start_span,
                );
                let array_stmt = self.unit.alloc_stmt(
                    Stmt::Simple(SimpleCmd {
                        assigns: decl_array_assigns,
                        args: SmallVec::new(),
                        redirs,
                    }),
                    start_span,
                );
                let (first, second) = if decl_is_readonly {
                    (array_stmt, decl_stmt)
                } else {
                    (decl_stmt, array_stmt)
                };
                return Ok(self.unit.alloc_stmt(
                    Stmt::List {
                        first,
                        op: ListOp::Seq,
                        second,
                    },
                    start_span,
                ));
            }
            let array_stmt = self.unit.alloc_stmt(
                Stmt::Simple(SimpleCmd {
                    assigns: decl_array_assigns,
                    args: SmallVec::new(),
                    redirs: SmallVec::new(),
                }),
                start_span,
            );
            for a in &mut assigns {
                a.scope = AssignScope::EnvPrefix;
            }
            let rest_stmt = self.unit.alloc_stmt(
                Stmt::Simple(SimpleCmd {
                    assigns,
                    args,
                    redirs,
                }),
                start_span,
            );
            return Ok(self.unit.alloc_stmt(
                Stmt::List {
                    first: array_stmt,
                    op: ListOp::Seq,
                    second: rest_stmt,
                },
                start_span,
            ));
        }

        if assigns.is_empty() && args.is_empty() && redirs.is_empty() {
            let bad = self.next_tok(false)?;
            return Err(Diagnostic::new(bad.span, "expected command"));
        }

        if !args.is_empty() {
            for a in &mut assigns {
                a.scope = AssignScope::EnvPrefix;
            }
        }

        Ok(self.unit.alloc_stmt(
            Stmt::Simple(SimpleCmd {
                assigns,
                args,
                redirs,
            }),
            start_span,
        ))
    }
}

/// Recursively parses a nested shell snippet (for `$(...)`, `` `...` ``, `<(...)`, etc.)
/// directly into `unit`.
pub(crate) fn parse_nested_stmt(
    bytes: &[u8],
    source_id: SourceId,
    view: &SyntaxView<'_>,
    interner: &mut Interner,
    unit: &mut HirUnit,
) -> Result<StmtId, Diagnostic> {
    let mut cursor = SourceCursor::new(source_id, bytes);
    let mut parser = ZshParser::new(&mut cursor, *view, interner, unit);
    let stmt = parser.parse_compound_list(|t| t.kind == TokenKind::Eof)?;
    parser.drain_heredocs()?;
    Ok(stmt)
}

fn strip_leading_tabs(line: &[u8]) -> &[u8] {
    let start = line.iter().take_while(|&&b| b == b'\t').count();
    &line[start..]
}
