use osh_core::Span;
use osh_frontend::Diagnostic;
use osh_hir::{
    BlockScopeKind, CaseArm, CaseTerminator, FuncDefAttrs, ListOp, LoopStmt, RedirId, Stmt, StmtId,
    WordId,
};
use smallvec::SmallVec;

use crate::arith::{parse_arith_expr, split_cfor_clauses};
use crate::cond::parse_cond_expr;
use crate::lexer::{Token, TokenKind, is_valid_ident};
use crate::parser::ZshParser;
use crate::word::WordCtx;

impl ZshParser<'_, '_, '_, '_> {
    pub(crate) fn parse_subshell_or_anon_func(&mut self) -> Result<StmtId, Diagnostic> {
        let lp = self.next_tok(true)?;
        if self.peek(true)?.kind == TokenKind::RParen {
            let _rp = self.next_tok(true)?;
            self.skip_newlines()?;
            let body = self.parse_command()?;
            let mut args: SmallVec<[WordId; 4]> = SmallVec::new();
            let mut redirs: SmallVec<[RedirId; 2]> = SmallVec::new();
            loop {
                if let Some(r) = self.try_parse_redir()? {
                    redirs.push(r);
                    continue;
                }
                if let TokenKind::Word(_) = self.peek(false)?.kind {
                    let tok = self.next_tok(false)?;
                    if let TokenKind::Word(raw) = tok.kind {
                        args.push(self.alloc_word(raw.as_bytes(), tok.span)?);
                    }
                } else {
                    break;
                }
            }
            return Ok(self
                .unit
                .alloc_stmt(Stmt::AnonFunc { body, args, redirs }, lp.span));
        }
        let body = self.parse_compound_list(|t| t.kind == TokenKind::RParen)?;
        let close = self.next_tok(true)?;
        if close.kind != TokenKind::RParen {
            return Err(Diagnostic::new(close.span, "expected ')' closing subshell"));
        }
        let redirs = self.parse_trailing_redirs()?;
        Ok(self
            .unit
            .alloc_stmt(Stmt::Subshell { body, redirs }, lp.span))
    }

    pub(crate) fn parse_brace_or_try_always(&mut self) -> Result<StmtId, Diagnostic> {
        let open = self.next_tok(true)?;
        self.brace_depth += 1;
        let body = self.parse_compound_list(|t| t.is_keyword(b"}"))?;
        self.brace_depth -= 1;
        let close = self.next_tok(true)?;
        if !close.is_keyword(b"}") {
            return Err(Diagnostic::new(
                close.span,
                "expected '}' closing brace group",
            ));
        }
        let redirs = self.parse_trailing_redirs()?;
        let try_stmt = self.unit.alloc_stmt(
            Stmt::Block {
                body,
                scope: BlockScopeKind::Shared,
                redirs,
            },
            open.span,
        );
        if self.peek(true)?.is_keyword(b"always") {
            let _always = self.next_tok(true)?;
            self.skip_newlines()?;
            let always_open = self.next_tok(true)?;
            if !always_open.is_keyword(b"{") {
                return Err(Diagnostic::new(
                    always_open.span,
                    "expected '{' after 'always'",
                ));
            }
            self.brace_depth += 1;
            let always_inner = self.parse_compound_list(|t| t.is_keyword(b"}"))?;
            self.brace_depth -= 1;
            let always_close = self.next_tok(true)?;
            if !always_close.is_keyword(b"}") {
                return Err(Diagnostic::new(
                    always_close.span,
                    "expected '}' closing 'always' block",
                ));
            }
            let always_redirs = self.parse_trailing_redirs()?;
            let always_body = if always_redirs.is_empty() {
                always_inner
            } else {
                self.unit.alloc_stmt(
                    Stmt::Block {
                        body: always_inner,
                        scope: BlockScopeKind::Shared,
                        redirs: always_redirs,
                    },
                    always_open.span,
                )
            };
            return Ok(self.unit.alloc_stmt(
                Stmt::TryAlways {
                    try_body: try_stmt,
                    always_body,
                },
                open.span,
            ));
        }
        Ok(try_stmt)
    }

    pub(crate) fn parse_arith_cmd(&mut self) -> Result<StmtId, Diagnostic> {
        let tok = self.next_tok(true)?;
        let TokenKind::ArithCmd(raw) = tok.kind else {
            unreachable!("checked ArithCmd");
        };
        let expr = {
            let mut ctx = self.word_ctx();
            parse_arith_expr(raw.as_bytes(), tok.span, &mut ctx)?
        };
        let redirs = self.parse_trailing_redirs()?;
        Ok(self
            .unit
            .alloc_stmt(Stmt::ArithCmd { expr, redirs }, tok.span))
    }

    pub(crate) fn parse_cond_cmd(&mut self) -> Result<StmtId, Diagnostic> {
        let open = self.next_tok(true)?;
        let expr = {
            let source_id = self.lexer.source_id();
            let view = *self.lexer.view();
            let mut ctx = WordCtx {
                source_id,
                view: &view,
                interner: self.interner,
                unit: self.unit,
            };
            parse_cond_expr(&mut self.lexer, &mut ctx, open.span)?
        };
        let redirs = self.parse_trailing_redirs()?;
        Ok(self
            .unit
            .alloc_stmt(Stmt::CondCmd { expr, redirs }, open.span))
    }

    pub(crate) fn parse_if(&mut self) -> Result<StmtId, Diagnostic> {
        let if_tok = self.next_tok(true)?;
        let mut branches: SmallVec<[(StmtId, StmtId); 2]> = SmallVec::new();
        let mut else_body = None;

        if self.lexer.view().options.short_loops && self.is_short_cond_start()? {
            let cond = self.parse_command()?;
            let next = self.peek(true)?;
            if !matches!(
                next.kind,
                TokenKind::Semi | TokenKind::Newline | TokenKind::Eof
            ) && !next.is_keyword(b"then")
            {
                let body = self.parse_and_or()?;
                branches.push((cond, body));
                let redirs = self.parse_trailing_redirs()?;
                return Ok(self.unit.alloc_stmt(
                    Stmt::If {
                        branches,
                        else_body: None,
                        redirs,
                    },
                    if_tok.span,
                ));
            }
            let cond_full = self.finish_cond_list(cond, |t| t.is_keyword(b"then"))?;
            self.expect_keyword(b"then")?;
            let body = self.parse_compound_list(|t| {
                t.is_keyword(b"elif") || t.is_keyword(b"else") || t.is_keyword(b"fi")
            })?;
            branches.push((cond_full, body));
        } else {
            let cond = self.parse_compound_list(|t| t.is_keyword(b"then"))?;
            self.expect_keyword(b"then")?;
            let body = self.parse_compound_list(|t| {
                t.is_keyword(b"elif") || t.is_keyword(b"else") || t.is_keyword(b"fi")
            })?;
            branches.push((cond, body));
        }

        while self.peek(true)?.is_keyword(b"elif") {
            let _elif = self.next_tok(true)?;
            let cond = self.parse_compound_list(|t| t.is_keyword(b"then"))?;
            self.expect_keyword(b"then")?;
            let body = self.parse_compound_list(|t| {
                t.is_keyword(b"elif") || t.is_keyword(b"else") || t.is_keyword(b"fi")
            })?;
            branches.push((cond, body));
        }

        if self.peek(true)?.is_keyword(b"else") {
            let _else = self.next_tok(true)?;
            else_body = Some(self.parse_compound_list(|t| t.is_keyword(b"fi"))?);
        }

        self.expect_keyword(b"fi")?;
        let redirs = self.parse_trailing_redirs()?;
        Ok(self.unit.alloc_stmt(
            Stmt::If {
                branches,
                else_body,
                redirs,
            },
            if_tok.span,
        ))
    }

    pub(crate) fn parse_while_until(&mut self, is_until: bool) -> Result<StmtId, Diagnostic> {
        let kw = self.next_tok(true)?;
        let (cond, body) = if self.lexer.view().options.short_loops && self.is_short_cond_start()? {
            let first = self.parse_command()?;
            let next = self.peek(true)?;
            if !matches!(
                next.kind,
                TokenKind::Semi | TokenKind::Newline | TokenKind::Eof
            ) && !next.is_keyword(b"do")
            {
                let body = self.parse_and_or()?;
                (first, body)
            } else {
                let cond = self.finish_cond_list(first, |t| t.is_keyword(b"do"))?;
                self.expect_keyword(b"do")?;
                let body = self.parse_compound_list(|t| t.is_keyword(b"done"))?;
                self.expect_keyword(b"done")?;
                (cond, body)
            }
        } else {
            let cond = self.parse_compound_list(|t| t.is_keyword(b"do"))?;
            self.expect_keyword(b"do")?;
            let body = self.parse_compound_list(|t| t.is_keyword(b"done"))?;
            self.expect_keyword(b"done")?;
            (cond, body)
        };
        let redirs = self.parse_trailing_redirs()?;
        let lp = if is_until {
            LoopStmt::Until { cond, body, redirs }
        } else {
            LoopStmt::While { cond, body, redirs }
        };
        Ok(self.unit.alloc_stmt(Stmt::Loop(lp), kw.span))
    }

    pub(crate) fn parse_for_or_select(&mut self, is_select: bool) -> Result<StmtId, Diagnostic> {
        let kw = self.next_tok(true)?;
        if !is_select && let TokenKind::ArithCmd(_) = self.peek(true)?.kind {
            return self.parse_c_for(kw.span);
        }
        let var_tok = self.next_tok(false)?;
        let TokenKind::Word(var_raw) = var_tok.kind else {
            return Err(Diagnostic::new(
                var_tok.span,
                "expected loop variable name after 'for'",
            ));
        };
        if !is_valid_ident(var_raw.as_bytes()) {
            return Err(Diagnostic::new(
                var_tok.span,
                "invalid loop variable identifier",
            ));
        }
        let var = self.interner.intern(var_raw.as_bytes());

        if !is_select && self.peek(false)?.kind == TokenKind::LParen {
            let _lp = self.next_tok(false)?;
            let mut items: SmallVec<[WordId; 4]> = SmallVec::new();
            loop {
                self.skip_newlines()?;
                if self.peek(false)?.kind == TokenKind::RParen {
                    let _rp = self.next_tok(false)?;
                    break;
                }
                let tok = self.next_tok(false)?;
                let TokenKind::Word(w) = tok.kind else {
                    return Err(Diagnostic::new(
                        tok.span,
                        "expected word or ')' in short 'for' list",
                    ));
                };
                items.push(self.alloc_word(w.as_bytes(), tok.span)?);
            }
            self.skip_list_sep()?;
            let body = self.parse_loop_body()?;
            let redirs = self.parse_trailing_redirs()?;
            return Ok(self.unit.alloc_stmt(
                Stmt::Loop(LoopStmt::ForIn {
                    var,
                    items: Some(items),
                    body,
                    redirs,
                }),
                kw.span,
            ));
        }

        self.skip_newlines()?;
        let items = if self.peek(false)?.is_keyword(b"in") {
            let _in_tok = self.next_tok(false)?;
            let mut words: SmallVec<[WordId; 4]> = SmallVec::new();
            loop {
                match self.peek(false)?.kind {
                    TokenKind::Semi | TokenKind::Newline | TokenKind::Eof => break,
                    TokenKind::Word(_) => {
                        let tok = self.next_tok(false)?;
                        if let TokenKind::Word(w) = tok.kind {
                            words.push(self.alloc_word(w.as_bytes(), tok.span)?);
                        }
                    }
                    _ => break,
                }
            }
            Some(words)
        } else {
            None
        };

        self.skip_list_sep()?;
        let body = self.parse_loop_body()?;
        let redirs = self.parse_trailing_redirs()?;
        let lp = if is_select {
            LoopStmt::Select {
                var,
                items,
                body,
                redirs,
            }
        } else {
            LoopStmt::ForIn {
                var,
                items,
                body,
                redirs,
            }
        };
        Ok(self.unit.alloc_stmt(Stmt::Loop(lp), kw.span))
    }

    fn parse_c_for(&mut self, span: Span) -> Result<StmtId, Diagnostic> {
        let hdr = self.next_tok(true)?;
        let TokenKind::ArithCmd(raw) = hdr.kind else {
            unreachable!("checked ArithCmd");
        };
        let clauses = split_cfor_clauses(raw.as_bytes(), hdr.span)?;
        let mut parsed = [None, None, None];
        for (slot, clause) in parsed.iter_mut().zip(clauses) {
            if !clause.iter().all(u8::is_ascii_whitespace) {
                let mut ctx = self.word_ctx();
                *slot = Some(parse_arith_expr(clause, hdr.span, &mut ctx)?);
            }
        }
        self.skip_list_sep()?;
        let body = self.parse_loop_body()?;
        let redirs = self.parse_trailing_redirs()?;
        Ok(self.unit.alloc_stmt(
            Stmt::Loop(LoopStmt::CFor {
                init: parsed[0],
                cond: parsed[1],
                step: parsed[2],
                body,
                redirs,
            }),
            span,
        ))
    }

    pub(crate) fn parse_repeat(&mut self) -> Result<StmtId, Diagnostic> {
        let kw = self.next_tok(true)?;
        let count_tok = self.next_tok(false)?;
        let TokenKind::Word(raw) = count_tok.kind else {
            return Err(Diagnostic::new(
                count_tok.span,
                "expected count expression after 'repeat'",
            ));
        };
        let count = self.alloc_word(raw.as_bytes(), count_tok.span)?;
        self.skip_list_sep()?;
        let body = if self.peek(true)?.is_keyword(b"do") {
            let _do = self.next_tok(true)?;
            let b = self.parse_compound_list(|t| t.is_keyword(b"done"))?;
            self.expect_keyword(b"done")?;
            b
        } else {
            self.parse_and_or()?
        };
        let redirs = self.parse_trailing_redirs()?;
        Ok(self.unit.alloc_stmt(
            Stmt::Loop(LoopStmt::Repeat {
                count,
                body,
                redirs,
            }),
            kw.span,
        ))
    }

    pub(crate) fn parse_case(&mut self) -> Result<StmtId, Diagnostic> {
        let kw = self.next_tok(true)?;
        let word_tok = self.next_tok(false)?;
        let TokenKind::Word(scrut_raw) = word_tok.kind else {
            return Err(Diagnostic::new(
                word_tok.span,
                "expected scrutinee word after 'case'",
            ));
        };
        let scrutinee = self.alloc_word(scrut_raw.as_bytes(), word_tok.span)?;
        self.skip_newlines()?;
        let brace_form = if self.peek(true)?.is_keyword(b"{") {
            let _open = self.next_tok(true)?;
            true
        } else {
            self.expect_keyword(b"in")?;
            false
        };
        let mut arms: SmallVec<[CaseArm; 4]> = SmallVec::new();
        loop {
            self.skip_newlines()?;
            let end_kw: &[u8] = if brace_form { b"}" } else { b"esac" };
            if self.peek(true)?.is_keyword(end_kw) {
                let _close = self.next_tok(true)?;
                break;
            }
            if self.peek(true)?.kind == TokenKind::Eof {
                return Err(Diagnostic::new(kw.span, "unterminated 'case' statement"));
            }
            if self.peek(false)?.kind == TokenKind::LParen {
                let _lp = self.next_tok(false)?;
            }
            let mut patterns: SmallVec<[WordId; 2]> = SmallVec::new();
            loop {
                let pat_tok = self.next_tok(false)?;
                let TokenKind::Word(raw) = pat_tok.kind else {
                    return Err(Diagnostic::new(
                        pat_tok.span,
                        "expected pattern in 'case' arm",
                    ));
                };
                patterns.push(self.alloc_word(raw.as_bytes(), pat_tok.span)?);
                match self.peek(false)?.kind {
                    TokenKind::Pipe => {
                        let _p = self.next_tok(false)?;
                    }
                    TokenKind::RParen => {
                        let _rp = self.next_tok(false)?;
                        break;
                    }
                    _ => {
                        let bad = self.next_tok(false)?;
                        return Err(Diagnostic::new(
                            bad.span,
                            "expected '|' or ')' after 'case' pattern",
                        ));
                    }
                }
            }
            let body = self.parse_compound_list(|t| {
                matches!(
                    t.kind,
                    TokenKind::DoubleSemi
                        | TokenKind::SemiAmp
                        | TokenKind::SemiPipe
                        | TokenKind::DoubleSemiAmp
                ) || t.is_keyword(end_kw)
            })?;
            let terminator = match self.peek(true)?.kind {
                TokenKind::DoubleSemi => {
                    self.next_tok(true)?;
                    CaseTerminator::Break
                }
                TokenKind::SemiAmp => {
                    self.next_tok(true)?;
                    CaseTerminator::Fallthrough
                }
                TokenKind::SemiPipe | TokenKind::DoubleSemiAmp => {
                    self.next_tok(true)?;
                    CaseTerminator::ContinueTest
                }
                _ => CaseTerminator::Break,
            };
            arms.push(CaseArm {
                patterns,
                body,
                terminator,
            });
        }
        let redirs = self.parse_trailing_redirs()?;
        Ok(self.unit.alloc_stmt(
            Stmt::Case {
                scrutinee,
                arms,
                redirs,
            },
            kw.span,
        ))
    }

    pub(crate) fn parse_function_kw(&mut self) -> Result<StmtId, Diagnostic> {
        let kw = self.next_tok(true)?;
        if self.peek(true)?.is_keyword(b"{") {
            let body = self.parse_brace_or_try_always()?;
            let mut args: SmallVec<[WordId; 4]> = SmallVec::new();
            let mut redirs: SmallVec<[RedirId; 2]> = SmallVec::new();
            loop {
                if let Some(r) = self.try_parse_redir()? {
                    redirs.push(r);
                } else if let TokenKind::Word(_) = self.peek(false)?.kind {
                    let tok = self.next_tok(false)?;
                    if let TokenKind::Word(raw) = tok.kind {
                        args.push(self.alloc_word(raw.as_bytes(), tok.span)?);
                    }
                } else {
                    break;
                }
            }
            return Ok(self
                .unit
                .alloc_stmt(Stmt::AnonFunc { body, args, redirs }, kw.span));
        }
        let mut names: SmallVec<[WordId; 1]> = SmallVec::new();
        while let TokenKind::Word(_) = self.peek(false)?.kind {
            if self.peek(false)?.is_keyword(b"{") {
                break;
            }
            let tok = self.next_tok(false)?;
            if let TokenKind::Word(raw) = tok.kind {
                names.push(self.alloc_word(raw.as_bytes(), tok.span)?);
            }
            if self.peek(false)?.kind == TokenKind::LParen {
                let _lp = self.next_tok(false)?;
                let rp = self.next_tok(false)?;
                if rp.kind != TokenKind::RParen {
                    return Err(Diagnostic::new(rp.span, "expected ')' in function header"));
                }
                break;
            }
        }
        if names.is_empty() {
            return Err(Diagnostic::new(
                kw.span,
                "expected function name after 'function'",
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
                kw.span,
            )
        } else {
            body
        };
        Ok(self.unit.alloc_stmt(
            Stmt::FuncDef {
                names,
                body,
                attrs: FuncDefAttrs {
                    sticky_emulation: None,
                    has_trailing_redirs,
                },
            },
            kw.span,
        ))
    }

    pub(crate) fn parse_coproc(&mut self) -> Result<StmtId, Diagnostic> {
        let kw = self.next_tok(true)?;
        let body = self.parse_command()?;
        Ok(self
            .unit
            .alloc_stmt(Stmt::Coproc { name: None, body }, kw.span))
    }

    fn is_short_cond_start(&mut self) -> Result<bool, Diagnostic> {
        let tok = self.peek(true)?;
        Ok(
            matches!(tok.kind, TokenKind::ArithCmd(_) | TokenKind::LParen)
                || tok.is_keyword(b"[[")
                || tok.is_keyword(b"{"),
        )
    }

    fn parse_loop_body(&mut self) -> Result<StmtId, Diagnostic> {
        if self.peek(true)?.is_keyword(b"do") {
            let _do = self.next_tok(true)?;
            let body = self.parse_compound_list(|t| t.is_keyword(b"done"))?;
            self.expect_keyword(b"done")?;
            Ok(body)
        } else if self.lexer.view().options.short_loops {
            self.parse_and_or()
        } else {
            let tok = self.next_tok(true)?;
            Err(Diagnostic::new(
                tok.span,
                "expected 'do' starting loop body",
            ))
        }
    }

    fn skip_list_sep(&mut self) -> Result<(), Diagnostic> {
        if self.peek(false)?.kind == TokenKind::Semi {
            let _s = self.next_tok(false)?;
        }
        self.skip_newlines()
    }

    fn finish_cond_list(
        &mut self,
        first: StmtId,
        stop: impl Fn(&Token) -> bool,
    ) -> Result<StmtId, Diagnostic> {
        let mut acc = self.finish_and_or_from(first)?;
        loop {
            match self.peek(true)?.kind {
                TokenKind::Semi | TokenKind::Newline => {
                    let sep = self.next_tok(true)?;
                    if sep.kind == TokenKind::Newline {
                        self.drain_heredocs()?;
                    }
                    self.skip_newlines()?;
                    if stop(self.peek(true)?) {
                        return Ok(acc);
                    }
                    let next = self.parse_and_or()?;
                    acc = self.unit.alloc_stmt(
                        Stmt::List {
                            first: acc,
                            op: ListOp::Seq,
                            second: next,
                        },
                        sep.span,
                    );
                }
                _ => return Ok(acc),
            }
        }
    }
}
