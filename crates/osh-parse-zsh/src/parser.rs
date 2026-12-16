use osh_core::{Interner, SmallBytes, SourceId, Span};
use osh_frontend::{Diagnostic, HereDocQueue, SourceCursor, SyntaxView};
use osh_hir::{
    ArrayInitItem, AssignRhs, AssignScope, AssignTarget, Assignment, BlockScopeKind, FuncDefAttrs,
    HereDocBody, HirUnit, ListOp, RedirKind, SimpleCmd, Stmt, StmtId, WordId,
};
use smallvec::SmallVec;

use crate::lexer::{Lexer, Token, TokenKind, is_valid_ident};
use crate::word::{WordCtx, parse_heredoc_word, parse_word_expr};

/// Incremental recursive-descent Zsh parser lowering directly into [`HirUnit`].
pub(crate) struct ZshParser<'src, 'view, 'b, 'c> {
    pub(crate) lexer: Lexer<'src, 'view, 'c>,
    pub(crate) interner: &'b mut Interner,
    pub(crate) unit: &'b mut HirUnit,
    pub(crate) heredocs: HereDocQueue,
    pub(crate) brace_depth: usize,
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

    pub(crate) fn skip_newlines(&mut self) -> Result<(), Diagnostic> {
        while self.peek(true)?.kind == TokenKind::Newline {
            let _nl = self.next_tok(true)?;
            self.drain_heredocs()?;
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
            while let Some(line) = self.lexer.read_heredoc_line() {
                let effective = if pending.strip_tabs {
                    strip_leading_tabs(line)
                } else {
                    line
                };
                if effective == pending.delimiter.as_bytes() {
                    break;
                }
                body_buf.extend_from_slice(effective);
                body_buf.push(b'\n');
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
        let mut lhs = self.parse_and_or()?;
        loop {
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
                            let rhs = self.parse_and_or()?;
                            lhs = self.unit.alloc_stmt(
                                Stmt::List {
                                    first: lhs,
                                    op: ListOp::Seq,
                                    second: rhs,
                                },
                                sep.span,
                            );
                        }
                    }
                }
                TokenKind::Amp | TokenKind::AmpBang | TokenKind::AmpPipe => {
                    let sep = self.next_tok(false)?;
                    let op = if sep.kind == TokenKind::Amp {
                        ListOp::Async
                    } else {
                        ListOp::Disown
                    };
                    match self.peek(true)?.kind {
                        TokenKind::Newline => {
                            self.next_tok(true)?;
                            self.drain_heredocs()?;
                            let empty = self.unit.alloc_stmt(Stmt::Empty, sep.span);
                            lhs = self.unit.alloc_stmt(
                                Stmt::List {
                                    first: lhs,
                                    op,
                                    second: empty,
                                },
                                sep.span,
                            );
                            break;
                        }
                        TokenKind::Eof => {
                            let empty = self.unit.alloc_stmt(Stmt::Empty, sep.span);
                            lhs = self.unit.alloc_stmt(
                                Stmt::List {
                                    first: lhs,
                                    op,
                                    second: empty,
                                },
                                sep.span,
                            );
                            break;
                        }
                        _ => {
                            let rhs = self.parse_and_or()?;
                            lhs = self.unit.alloc_stmt(
                                Stmt::List {
                                    first: lhs,
                                    op,
                                    second: rhs,
                                },
                                sep.span,
                            );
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
        self.skip_newlines()?;
        if stop(self.peek(true)?) || self.peek(true)?.kind == TokenKind::Eof {
            let span = self.lexer.current_span();
            return Ok(self.unit.alloc_stmt(Stmt::Empty, span));
        }
        let mut lhs = self.parse_and_or()?;
        loop {
            match self.peek(false)?.kind {
                TokenKind::Semi | TokenKind::Newline => {
                    let sep = self.next_tok(false)?;
                    if sep.kind == TokenKind::Newline {
                        self.drain_heredocs()?;
                    }
                    self.skip_newlines()?;
                    if stop(self.peek(true)?) || self.peek(true)?.kind == TokenKind::Eof {
                        return Ok(lhs);
                    }
                    let rhs = self.parse_and_or()?;
                    lhs = self.unit.alloc_stmt(
                        Stmt::List {
                            first: lhs,
                            op: ListOp::Seq,
                            second: rhs,
                        },
                        sep.span,
                    );
                }
                TokenKind::Amp | TokenKind::AmpBang | TokenKind::AmpPipe => {
                    let sep = self.next_tok(false)?;
                    let op = if sep.kind == TokenKind::Amp {
                        ListOp::Async
                    } else {
                        ListOp::Disown
                    };
                    self.skip_newlines()?;
                    if stop(self.peek(true)?) || self.peek(true)?.kind == TokenKind::Eof {
                        let empty = self.unit.alloc_stmt(Stmt::Empty, sep.span);
                        return Ok(self.unit.alloc_stmt(
                            Stmt::List {
                                first: lhs,
                                op,
                                second: empty,
                            },
                            sep.span,
                        ));
                    }
                    let rhs = self.parse_and_or()?;
                    lhs = self.unit.alloc_stmt(
                        Stmt::List {
                            first: lhs,
                            op,
                            second: rhs,
                        },
                        sep.span,
                    );
                }
                _ => return Ok(lhs),
            }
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
            self.skip_newlines()?;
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

        loop {
            if !timed && self.peek(true)?.is_keyword(b"time") {
                let _t = self.next_tok(true)?;
                timed = true;
            } else if self.peek(true)?.is_keyword(b"!") {
                let _b = self.next_tok(true)?;
                negated = !negated;
            } else {
                break;
            }
        }

        let first = self.parse_command()?;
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
            self.skip_newlines()?;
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
                Some(b"{") => self.parse_brace_or_try_always(),
                Some(b"[[") => self.parse_cond_cmd(),
                Some(b"if") => self.parse_if(),
                Some(b"while") => self.parse_while_until(false),
                Some(b"until") => self.parse_while_until(true),
                Some(b"for") => self.parse_for_or_select(false),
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
                    args.push(self.alloc_word(raw.as_bytes(), tok.span)?);
                }
                TokenKind::LParen
                    if assigns.is_empty() && redirs.is_empty() && !args.is_empty() =>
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
                    let body = self.parse_command()?;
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
                            },
                        },
                        start_span,
                    ));
                }
                _ => break,
            }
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

    fn try_parse_assignment(
        &mut self,
        raw: &SmallBytes,
        span: Span,
    ) -> Result<Option<Assignment>, Diagnostic> {
        let bytes = raw.as_bytes();
        let Some((lhs, append, rhs_bytes)) = split_assignment(bytes) else {
            return Ok(None);
        };
        let target = if let Some(lb) = lhs.iter().position(|&b| b == b'[') {
            if !lhs.ends_with(b"]") || !is_valid_ident(&lhs[..lb]) {
                return Ok(None);
            }
            let var = self.interner.intern(&lhs[..lb]);
            let index = self.alloc_word(&lhs[lb + 1..lhs.len() - 1], span)?;
            AssignTarget::Subscript { var, index }
        } else if is_valid_ident(lhs) {
            AssignTarget::Var(self.interner.intern(lhs))
        } else {
            return Ok(None);
        };

        let rhs = if rhs_bytes.is_empty()
            && self.peek(false)?.kind == TokenKind::LParen
            && self.peek(false)?.span.start == span.end
        {
            let _lp = self.next_tok(false)?;
            let items = self.parse_array_items()?;
            AssignRhs::Array(items)
        } else {
            AssignRhs::Scalar(self.alloc_word(rhs_bytes, span)?)
        };

        Ok(Some(Assignment {
            scope: AssignScope::Default,
            target,
            append,
            rhs,
        }))
    }

    fn parse_array_items(&mut self) -> Result<SmallVec<[ArrayInitItem; 4]>, Diagnostic> {
        let mut items = SmallVec::new();
        loop {
            self.skip_newlines()?;
            match self.peek(false)?.kind {
                TokenKind::RParen => {
                    self.next_tok(false)?;
                    return Ok(items);
                }
                TokenKind::Word(_) => {
                    let tok = self.next_tok(false)?;
                    let TokenKind::Word(raw) = tok.kind else {
                        unreachable!();
                    };
                    if let Some((key_raw, val_raw)) = split_keyed_array_item(raw.as_bytes()) {
                        let key = self.alloc_word(key_raw, tok.span)?;
                        let value = self.alloc_word(val_raw, tok.span)?;
                        items.push(ArrayInitItem::Keyed { key, value });
                    } else {
                        let w = self.alloc_word(raw.as_bytes(), tok.span)?;
                        items.push(ArrayInitItem::Value(w));
                    }
                }
                _ => {
                    let bad = self.next_tok(false)?;
                    return Err(Diagnostic::new(
                        bad.span,
                        "expected array element or ')' in array literal",
                    ));
                }
            }
        }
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

fn split_assignment(bytes: &[u8]) -> Option<(&[u8], bool, &[u8])> {
    let mut bracket_depth = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'\'' | b'"' | b'\\' | b'$' if bracket_depth == 0 => return None,
            b'[' => bracket_depth += 1,
            b']' => bracket_depth = bracket_depth.saturating_sub(1),
            b'=' if bracket_depth == 0 => {
                if i == 0 {
                    return None;
                }
                if bytes[i - 1] == b'+' {
                    return Some((&bytes[..i - 1], true, &bytes[i + 1..]));
                }
                return Some((&bytes[..i], false, &bytes[i + 1..]));
            }
            _ => {}
        }
    }
    None
}

fn split_keyed_array_item(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    if bytes.first() != Some(&b'[') {
        return None;
    }
    let mut depth = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 && bytes.get(i + 1) == Some(&b'=') {
                    return Some((&bytes[1..i], &bytes[i + 2..]));
                }
                if depth == 0 {
                    return None;
                }
            }
            _ => {}
        }
    }
    None
}

fn strip_leading_tabs(line: &[u8]) -> &[u8] {
    let start = line.iter().take_while(|&&b| b == b'\t').count();
    &line[start..]
}
