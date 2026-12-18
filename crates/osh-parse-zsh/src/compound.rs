mod case_fn;
use case_fn::{EnclosingScope, is_cond_list_continuation, is_valid_loop_var};

use osh_core::Span;
use osh_frontend::Diagnostic;
use osh_hir::{BlockScopeKind, ListOp, LoopStmt, Stmt, StmtId, WordId};
use smallvec::SmallVec;

use crate::arith::{parse_arith_expr, parse_arith_expr_deferred, split_cfor_clauses};
use crate::cond::parse_cond_expr;
use crate::lexer::{Token, TokenKind};
use crate::parser::ZshParser;
use crate::word::WordCtx;

impl ZshParser<'_, '_, '_, '_> {
    pub(crate) fn parse_subshell_or_anon_func(&mut self) -> Result<StmtId, Diagnostic> {
        let lp = self.next_tok(true)?;
        if self.peek(true)?.kind == TokenKind::RParen {
            let _rp = self.next_tok(true)?;
            self.skip_newlines()?;
            let body = self.parse_command()?;
            let tail = self.parse_anon_func_tail()?;
            return Ok(self.unit.alloc_stmt(
                Stmt::AnonFunc {
                    body,
                    args: tail.args,
                    redirs: tail.redirs,
                    traced: false,
                },
                lp.span,
            ));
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
        let body = if open.is_keyword(b"{}") {
            self.unit.alloc_stmt(Stmt::Empty, open.span)
        } else {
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
            body
        };
        let redirs = self.parse_trailing_redirs()?;
        let try_stmt = self.unit.alloc_stmt(
            Stmt::Block {
                body,
                scope: BlockScopeKind::Shared,
                redirs,
            },
            open.span,
        );
        if (self.has_peeked() && self.peek(true)?.is_keyword(b"always"))
            || (!self.has_peeked() && self.lexer.is_keyword_ahead(b"always"))
        {
            let _always = self.next_tok(true)?;
            self.skip_newlines()?;
            let always_open = self.next_tok(true)?;
            let always_inner = if always_open.is_keyword(b"{}") {
                self.unit.alloc_stmt(Stmt::Empty, always_open.span)
            } else if always_open.is_keyword(b"{") {
                self.brace_depth += 1;
                let inner = self.parse_compound_list(|t| t.is_keyword(b"}"))?;
                self.brace_depth -= 1;
                let always_close = self.next_tok(true)?;
                if !always_close.is_keyword(b"}") {
                    return Err(Diagnostic::new(
                        always_close.span,
                        "expected '}' closing 'always' block",
                    ));
                }
                inner
            } else {
                return Err(Diagnostic::new(
                    always_open.span,
                    "expected '{' after 'always'",
                ));
            };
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
            parse_arith_expr_deferred(raw.as_bytes(), tok.span, &mut ctx)?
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
            parse_cond_expr(&mut self.lexer, &mut ctx)?
        };
        let redirs = self.parse_trailing_redirs()?;
        Ok(self
            .unit
            .alloc_stmt(Stmt::CondCmd { expr, redirs }, open.span))
    }

    pub(crate) fn parse_if(&mut self) -> Result<StmtId, Diagnostic> {
        let if_tok = self.next_tok(true)?;
        if self.peek(true)?.kind == TokenKind::Eof {
            return Err(Diagnostic::new(if_tok.span, "parse error near `if'"));
        }
        let mut branches: SmallVec<[(StmtId, StmtId); 2]> = SmallVec::new();
        let mut else_body = None;

        if self.lexer.view().options.short_loops && self.is_short_cond_start()? {
            let cond = self.parse_command()?;
            let next = self.peek(true)?;
            if !is_cond_list_continuation(&next.kind) && !next.is_keyword(b"then") {
                if next.is_keyword(b"{") || next.is_keyword(b"{}") {
                    let body = self.parse_brace_or_try_always()?;
                    branches.push((cond, body));
                    while self.peek(true)?.is_keyword(b"elif") {
                        let _elif = self.next_tok(true)?;
                        let ec = self.parse_command()?;
                        let eb = self.parse_brace_or_try_always()?;
                        branches.push((ec, eb));
                    }
                    if self.peek(true)?.is_keyword(b"else") {
                        let _else = self.next_tok(true)?;
                        else_body = Some(self.parse_brace_or_try_always()?);
                    }
                    let redirs = self.parse_trailing_redirs()?;
                    return Ok(self.unit.alloc_stmt(
                        Stmt::If {
                            branches,
                            else_body,
                            redirs,
                        },
                        if_tok.span,
                    ));
                }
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
            let enclosing = self.enclosing_scope();
            let cond_full =
                self.finish_cond_list(cond, |t| t.is_keyword(b"then") || enclosing.closes_on(t))?;
            if self.peek(true)?.is_keyword(b"then") {
                self.expect_keyword(b"then")?;
                self.if_depth += 1;
                let body = self.parse_compound_list(|t| {
                    t.is_keyword(b"elif") || t.is_keyword(b"else") || t.is_keyword(b"fi")
                });
                self.if_depth -= 1;
                branches.push((cond_full, body?));
            } else if enclosing.closes_on(self.peek(true)?) {
                let empty = self.unit.alloc_stmt(Stmt::Empty, if_tok.span);
                branches.push((cond_full, empty));
                let redirs = self.parse_trailing_redirs()?;
                return Ok(self.unit.alloc_stmt(
                    Stmt::If {
                        branches,
                        else_body: None,
                        redirs,
                    },
                    if_tok.span,
                ));
            } else {
                self.expect_keyword(b"then")?;
            }
        } else {
            let enclosing = self.enclosing_scope();
            let cond =
                self.parse_compound_list(|t| t.is_keyword(b"then") || enclosing.closes_on(t))?;
            if self.peek(true)?.is_keyword(b"then") {
                self.expect_keyword(b"then")?;
                self.if_depth += 1;
                let body = self.parse_compound_list(|t| {
                    t.is_keyword(b"elif") || t.is_keyword(b"else") || t.is_keyword(b"fi")
                });
                self.if_depth -= 1;
                branches.push((cond, body?));
            } else if enclosing.closes_on(self.peek(true)?) {
                let empty = self.unit.alloc_stmt(Stmt::Empty, if_tok.span);
                branches.push((cond, empty));
                let redirs = self.parse_trailing_redirs()?;
                return Ok(self.unit.alloc_stmt(
                    Stmt::If {
                        branches,
                        else_body: None,
                        redirs,
                    },
                    if_tok.span,
                ));
            } else {
                self.expect_keyword(b"then")?;
            }
        }

        while self.peek(true)?.is_keyword(b"elif") {
            let _elif = self.next_tok(true)?;
            let cond = self.parse_compound_list(|t| t.is_keyword(b"then"))?;
            self.expect_keyword(b"then")?;
            self.if_depth += 1;
            let body = self.parse_compound_list(|t| {
                t.is_keyword(b"elif") || t.is_keyword(b"else") || t.is_keyword(b"fi")
            });
            self.if_depth -= 1;
            branches.push((cond, body?));
        }

        if self.peek(true)?.is_keyword(b"else") {
            let _else = self.next_tok(true)?;
            self.if_depth += 1;
            let body = self.parse_compound_list(|t| t.is_keyword(b"fi"));
            self.if_depth -= 1;
            else_body = Some(body?);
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
        let (cond, body) = if self.lexer.view().options.csh_junkie_loops {
            let cond = if self.is_short_cond_start()? {
                let first = self.parse_command()?;
                let piped = self.finish_pipeline_from(first, kw.span, false, false)?;
                self.finish_and_or_from(piped)?
            } else {
                self.parse_and_or()?
            };
            self.skip_list_sep()?;
            let body = if self.peek(true)?.is_keyword(b"do") {
                let _do = self.next_tok(true)?;
                self.loop_depth += 1;
                let body = self.parse_compound_list(|t| t.is_keyword(b"done"));
                self.loop_depth -= 1;
                let body = body?;
                self.expect_keyword(b"done")?;
                body
            } else {
                self.loop_depth += 1;
                let body = self.parse_compound_list(|t| t.is_keyword(b"end"));
                self.loop_depth -= 1;
                let body = body?;
                self.expect_keyword(b"end")?;
                body
            };
            (cond, body)
        } else if self.lexer.view().options.short_loops && self.is_short_cond_start()? {
            let first = self.parse_command()?;
            let next = self.peek(true)?;
            if !is_cond_list_continuation(&next.kind) && !next.is_keyword(b"do") {
                let body = self.parse_and_or()?;
                (first, body)
            } else {
                let cond = self.finish_cond_list(first, |t| t.is_keyword(b"do"))?;
                self.expect_keyword(b"do")?;
                self.loop_depth += 1;
                let body = self.parse_compound_list(|t| t.is_keyword(b"done"));
                self.loop_depth -= 1;
                let body = body?;
                self.expect_keyword(b"done")?;
                (cond, body)
            }
        } else {
            let cond = self.parse_compound_list(|t| t.is_keyword(b"do"))?;
            self.expect_keyword(b"do")?;
            self.loop_depth += 1;
            let body = self.parse_compound_list(|t| t.is_keyword(b"done"));
            self.loop_depth -= 1;
            let body = body?;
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
        if !is_select && !self.has_peeked() && self.lexer.starts_with_double_lparen() {
            return self.parse_c_for(kw.span);
        }
        let var_tok = self.next_tok(false)?;
        let TokenKind::Word(var_raw) = var_tok.kind else {
            return Err(Diagnostic::new(
                var_tok.span,
                "expected loop variable name after 'for'",
            ));
        };
        if !is_valid_loop_var(var_raw.as_bytes()) {
            return Err(Diagnostic::new(
                var_tok.span,
                "invalid loop variable identifier",
            ));
        }
        let var = self.interner.intern(var_raw.as_bytes());
        let mut all_vars: SmallVec<[osh_core::Symbol; 4]> = smallvec::smallvec![var];

        // Zsh multi-variable `for k v in ...` / `for k v ( ... )` / `for 2 3 4 in ...`.
        if !is_select {
            while self.has_peeked()
                || (!self.lexer.is_keyword_ahead(b"in") && !self.lexer.is_keyword_ahead(b"do"))
            {
                let Some(extra) = self.peek(false)?.unquoted_word() else {
                    break;
                };
                if extra == b"in" || extra == b"do" || !is_valid_loop_var(extra) {
                    break;
                }
                let extra_tok = self.next_tok(false)?;
                if let TokenKind::Word(ew) = extra_tok.kind {
                    all_vars.push(self.interner.intern(ew.as_bytes()));
                }
            }
        }

        let has_lparen = if self.has_peeked() {
            self.peek(false)?.kind == TokenKind::LParen
        } else {
            self.lexer.starts_lparen_ahead()
        };
        if !is_select && has_lparen {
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
            let sid = self.unit.alloc_stmt(
                Stmt::Loop(LoopStmt::ForIn {
                    var,
                    items: Some(items),
                    body,
                    redirs,
                }),
                kw.span,
            );
            if all_vars.len() > 1 {
                self.unit
                    .for_extra_vars
                    .push((sid, all_vars[1..].iter().copied().collect()));
            }
            return Ok(sid);
        }

        self.skip_newlines()?;
        let has_in = if self.has_peeked() {
            self.peek(false)?.is_keyword(b"in")
        } else {
            self.lexer.is_keyword_ahead(b"in")
        };
        let items = if has_in {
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
        let sid = self.unit.alloc_stmt(Stmt::Loop(lp), kw.span);
        if !is_select && all_vars.len() > 1 {
            self.unit
                .for_extra_vars
                .push((sid, all_vars[1..].iter().copied().collect()));
        }
        Ok(sid)
    }

    pub(crate) fn parse_foreach(&mut self) -> Result<StmtId, Diagnostic> {
        let kw = self.next_tok(true)?;
        let var_tok = self.next_tok(false)?;
        let TokenKind::Word(var_raw) = var_tok.kind else {
            return Err(Diagnostic::new(
                var_tok.span,
                "expected loop variable name after 'foreach'",
            ));
        };
        if !is_valid_loop_var(var_raw.as_bytes()) {
            return Err(Diagnostic::new(
                var_tok.span,
                "invalid loop variable identifier",
            ));
        }
        let var = self.interner.intern(var_raw.as_bytes());
        while let Some(extra) = self.peek(false)?.unquoted_word() {
            if !is_valid_loop_var(extra) {
                break;
            }
            let _extra_var = self.next_tok(false)?;
        }
        let lp = self.next_tok(false)?;
        if lp.kind != TokenKind::LParen {
            return Err(Diagnostic::new(lp.span, "expected '(' in 'foreach' list"));
        }
        let mut items: SmallVec<[WordId; 4]> = SmallVec::new();
        loop {
            self.skip_newlines()?;
            match self.peek(false)?.kind {
                TokenKind::RParen => {
                    self.next_tok(false)?;
                    break;
                }
                TokenKind::LParen => {
                    let _ = self.next_tok(false)?;
                    let (raw, span) = self.lexer.scan_word_after_lparen()?;
                    items.push(self.alloc_word(raw.as_bytes(), span)?);
                }
                TokenKind::Word(_) => {
                    let tok = self.next_tok(false)?;
                    if let TokenKind::Word(w) = tok.kind {
                        items.push(self.alloc_word(w.as_bytes(), tok.span)?);
                    }
                }
                _ => {
                    let bad = self.next_tok(false)?;
                    return Err(Diagnostic::new(
                        bad.span,
                        "expected word or ')' in 'foreach' list",
                    ));
                }
            }
        }
        self.skip_list_sep()?;
        let body = if self.peek(true)?.is_keyword(b"do") {
            let _do = self.next_tok(true)?;
            let b = self.parse_compound_list(|t| t.is_keyword(b"done"))?;
            self.expect_keyword(b"done")?;
            b
        } else {
            let b = self.parse_compound_list(|t| t.is_keyword(b"end"))?;
            self.expect_keyword(b"end")?;
            b
        };
        let redirs = self.parse_trailing_redirs()?;
        Ok(self.unit.alloc_stmt(
            Stmt::Loop(LoopStmt::ForIn {
                var,
                items: Some(items),
                body,
                redirs,
            }),
            kw.span,
        ))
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
            self.loop_depth += 1;
            let b = self.parse_compound_list(|t| t.is_keyword(b"done"));
            self.loop_depth -= 1;
            let b = b?;
            self.expect_keyword(b"done")?;
            b
        } else if self.lexer.view().options.csh_junkie_loops {
            self.loop_depth += 1;
            let b = self.parse_compound_list(|t| t.is_keyword(b"end"));
            self.loop_depth -= 1;
            let b = b?;
            self.expect_keyword(b"end")?;
            b
        } else if self.peek(true)?.is_keyword(b"{") || self.peek(true)?.is_keyword(b"{}") {
            self.parse_brace_or_try_always()?
        } else if self.lexer.view().options.short_loops || self.lexer.view().options.short_repeat {
            self.parse_and_or()?
        } else {
            let tok = self.next_tok(true)?;
            let msg = if tok.kind == TokenKind::Eof {
                "expected 'do' starting 'repeat' loop body".to_owned()
            } else {
                format!(
                    "parse error near `{}'",
                    crate::parser::token_display_near(&tok)
                )
            };
            return Err(Diagnostic::new(tok.span, msg));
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

    fn is_short_cond_start(&mut self) -> Result<bool, Diagnostic> {
        let tok = self.peek(true)?;
        Ok(
            matches!(tok.kind, TokenKind::ArithCmd(_) | TokenKind::LParen)
                || tok.is_keyword(b"[[")
                || tok.is_keyword(b"{")
                || tok.is_keyword(b"{}"),
        )
    }

    fn enclosing_scope(&self) -> EnclosingScope {
        EnclosingScope {
            in_brace: self.brace_depth > 0,
            in_if: self.if_depth > 0,
            in_loop: self.loop_depth > 0,
        }
    }

    fn parse_loop_body(&mut self) -> Result<StmtId, Diagnostic> {
        if self.peek(true)?.is_keyword(b"do") {
            let _do = self.next_tok(true)?;
            self.loop_depth += 1;
            let body = self.parse_compound_list(|t| t.is_keyword(b"done"));
            self.loop_depth -= 1;
            let body = body?;
            self.expect_keyword(b"done")?;
            Ok(body)
        } else if self.lexer.view().options.csh_junkie_loops {
            self.loop_depth += 1;
            let body = self.parse_compound_list(|t| t.is_keyword(b"end"));
            self.loop_depth -= 1;
            let body = body?;
            self.expect_keyword(b"end")?;
            Ok(body)
        } else if self.lexer.view().options.short_loops {
            self.parse_and_or()
        } else {
            let tok = self.next_tok(true)?;
            let msg = if tok.kind == TokenKind::Eof {
                "expected 'do' starting loop body".to_owned()
            } else {
                format!(
                    "parse error near `{}'",
                    crate::parser::token_display_near(&tok)
                )
            };
            Err(Diagnostic::new(tok.span, msg))
        }
    }

    fn skip_list_sep(&mut self) -> Result<(), Diagnostic> {
        if self.take_peeked_if(|t| t.kind == TokenKind::Semi).is_none() && !self.has_peeked() {
            self.lexer.skip_ws_and_comments();
            if self.lexer.peek_byte() == Some(b';')
                && !matches!(self.lexer.peek_byte_n(1), Some(b';' | b'&' | b'|'))
            {
                let _ = self.lexer.bump_byte();
            }
        }
        self.skip_newlines()
    }

    fn finish_cond_list(
        &mut self,
        first: StmtId,
        stop: impl Fn(&Token) -> bool,
    ) -> Result<StmtId, Diagnostic> {
        let first_span = self
            .unit
            .stmt(first)
            .map_or_else(|| self.lexer.current_span(), |s| s.1);
        let piped = self.finish_pipeline_from(first, first_span, false, false)?;
        let mut acc = self.finish_and_or_from(piped)?;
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
