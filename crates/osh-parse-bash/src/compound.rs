//! Compound statement parsers (`if`, `for`, `while`, `until`, `select`, `case`,
//! `{ ... }`, `( ... )`, `function`, `coproc`, `[[ ... ]]`, `(( ... ))`).

use osh_core::SmallBytes;
use osh_frontend::Diagnostic;
use osh_hir::{
    BlockScopeKind, CaseArm, CaseTerminator, FuncDefAttrs, LoopStmt, Stmt, StmtId, WordId,
};
use smallvec::SmallVec;

use crate::arith::parse_arith_deferred;
use crate::cond::parse_cond_expr;
use crate::lexer::TokenKind;
use crate::parser::BashParser;
use crate::scan::is_valid_ident;

impl BashParser<'_, '_, '_, '_> {
    pub(crate) fn parse_if(&mut self) -> Result<StmtId, Diagnostic> {
        let kw = self.next_tok(true)?;
        let mut branches: SmallVec<[(StmtId, StmtId); 2]> = SmallVec::new();
        let cond = self.parse_compound_list(|t| t.is_keyword(b"then"))?;
        let then_tok = self.next_tok(true)?;
        if !then_tok.is_keyword(b"then") {
            return Err(Diagnostic::new(then_tok.span, "expected keyword 'then'"));
        }
        let body = self.parse_compound_list(|t| {
            t.is_keyword(b"elif") || t.is_keyword(b"else") || t.is_keyword(b"fi")
        })?;
        branches.push((cond, body));

        while self.peek(true)?.is_keyword(b"elif") {
            let _ = self.next_tok(true)?;
            let ec = self.parse_compound_list(|t| t.is_keyword(b"then"))?;
            let tt = self.next_tok(true)?;
            if !tt.is_keyword(b"then") {
                return Err(Diagnostic::new(
                    tt.span,
                    "expected keyword 'then' after 'elif'",
                ));
            }
            let eb = self.parse_compound_list(|t| {
                t.is_keyword(b"elif") || t.is_keyword(b"else") || t.is_keyword(b"fi")
            })?;
            branches.push((ec, eb));
        }

        let else_body = if self.peek(true)?.is_keyword(b"else") {
            let _ = self.next_tok(true)?;
            Some(self.parse_compound_list(|t| t.is_keyword(b"fi"))?)
        } else {
            None
        };

        let fi = self.next_tok(true)?;
        if !fi.is_keyword(b"fi") {
            return Err(Diagnostic::new(fi.span, "expected keyword 'fi'"));
        }
        let redirs = self.parse_trailing_redirs()?;
        Ok(self.unit.alloc_stmt(
            Stmt::If {
                branches,
                else_body,
                redirs,
            },
            kw.span,
        ))
    }

    pub(crate) fn parse_while_until(&mut self, is_until: bool) -> Result<StmtId, Diagnostic> {
        let kw = self.next_tok(true)?;
        let cond = self.parse_compound_list(|t| t.is_keyword(b"do"))?;
        let do_tok = self.next_tok(true)?;
        if !do_tok.is_keyword(b"do") {
            return Err(Diagnostic::new(do_tok.span, "expected keyword 'do'"));
        }
        let body = self.parse_compound_list(|t| t.is_keyword(b"done"))?;
        let done_tok = self.next_tok(true)?;
        if !done_tok.is_keyword(b"done") {
            return Err(Diagnostic::new(done_tok.span, "expected keyword 'done'"));
        }
        let redirs = self.parse_trailing_redirs()?;
        let lp = if is_until {
            LoopStmt::Until { cond, body, redirs }
        } else {
            LoopStmt::While { cond, body, redirs }
        };
        Ok(self.unit.alloc_stmt(Stmt::Loop(lp), kw.span))
    }

    pub(crate) fn parse_for(&mut self) -> Result<StmtId, Diagnostic> {
        let kw = self.next_tok(true)?;
        if self.is_bash() && !self.has_peeked() && self.lexer.starts_with_double_lparen() {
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
        let items = self.parse_in_word_list()?;
        let do_tok = self.next_tok(true)?;
        if !do_tok.is_keyword(b"do") {
            return Err(Diagnostic::new(do_tok.span, "expected keyword 'do'"));
        }
        let body = self.parse_compound_list(|t| t.is_keyword(b"done"))?;
        let done_tok = self.next_tok(true)?;
        if !done_tok.is_keyword(b"done") {
            return Err(Diagnostic::new(done_tok.span, "expected keyword 'done'"));
        }
        let redirs = self.parse_trailing_redirs()?;
        Ok(self.unit.alloc_stmt(
            Stmt::Loop(LoopStmt::ForIn {
                var,
                items,
                body,
                redirs,
            }),
            kw.span,
        ))
    }

    fn parse_c_for(&mut self, kw_span: osh_core::Span) -> Result<StmtId, Diagnostic> {
        let (raw, span) = self.lexer.scan_double_paren_body()?;
        let parts = split_c_for_clauses(raw.as_bytes());
        if parts.len() != 3 {
            return Err(Diagnostic::new(
                span,
                "C-style 'for (( init; cond; step ))' requires three clauses",
            ));
        }
        let parens = span.len().saturating_sub(raw.len() as u32) / 2;
        let mut rest = span.trim(parens, parens);
        let mut parse_clause = |bytes: &[u8], parser: &mut Self| -> Result<Option<_>, Diagnostic> {
            let clause_span = rest.trim(0, rest.len().saturating_sub(bytes.len() as u32));
            rest = rest.trim(bytes.len() as u32 + 1, 0);
            if bytes.iter().all(u8::is_ascii_whitespace) {
                return Ok(None);
            }
            let mut wctx = parser.word_ctx();
            Ok(Some(parse_arith_deferred(bytes, clause_span, &mut wctx)?))
        };
        let init = parse_clause(parts[0], self)?;
        let cond = parse_clause(parts[1], self)?;
        let step = parse_clause(parts[2], self)?;

        if self.peek(true)?.kind == TokenKind::Semi {
            let _ = self.next_tok(true)?;
        }
        self.skip_newlines()?;
        let do_tok = self.next_tok(true)?;
        if !do_tok.is_keyword(b"do") {
            return Err(Diagnostic::new(
                do_tok.span,
                "expected keyword 'do' after C-style 'for'",
            ));
        }
        let body = self.parse_compound_list(|t| t.is_keyword(b"done"))?;
        let done_tok = self.next_tok(true)?;
        if !done_tok.is_keyword(b"done") {
            return Err(Diagnostic::new(done_tok.span, "expected keyword 'done'"));
        }
        let redirs = self.parse_trailing_redirs()?;
        Ok(self.unit.alloc_stmt(
            Stmt::Loop(LoopStmt::CFor {
                init,
                cond,
                step,
                body,
                redirs,
            }),
            kw_span,
        ))
    }

    pub(crate) fn parse_select(&mut self) -> Result<StmtId, Diagnostic> {
        let kw = self.next_tok(true)?;
        let var_tok = self.next_tok(false)?;
        let TokenKind::Word(var_raw) = var_tok.kind else {
            return Err(Diagnostic::new(
                var_tok.span,
                "expected variable name after 'select'",
            ));
        };
        let var = self.interner.intern(var_raw.as_bytes());
        let items = self.parse_in_word_list()?;
        let do_tok = self.next_tok(true)?;
        if !do_tok.is_keyword(b"do") {
            return Err(Diagnostic::new(do_tok.span, "expected keyword 'do'"));
        }
        let body = self.parse_compound_list(|t| t.is_keyword(b"done"))?;
        let done_tok = self.next_tok(true)?;
        if !done_tok.is_keyword(b"done") {
            return Err(Diagnostic::new(done_tok.span, "expected keyword 'done'"));
        }
        let redirs = self.parse_trailing_redirs()?;
        Ok(self.unit.alloc_stmt(
            Stmt::Loop(LoopStmt::Select {
                var,
                items,
                body,
                redirs,
            }),
            kw.span,
        ))
    }

    fn parse_in_word_list(&mut self) -> Result<Option<SmallVec<[WordId; 4]>>, Diagnostic> {
        self.skip_newlines()?;
        if self.peek(false)?.is_keyword(b"in") {
            let _ = self.next_tok(false)?;
            let mut words = SmallVec::new();
            while let TokenKind::Word(_) = self.peek(false)?.kind {
                let tok = self.next_tok(false)?;
                if let TokenKind::Word(raw) = tok.kind {
                    words.push(self.alloc_word(raw.as_bytes(), tok.span)?);
                }
            }
            if matches!(self.peek(true)?.kind, TokenKind::Semi | TokenKind::Newline) {
                let _ = self.next_tok(true)?;
            }
            self.skip_newlines()?;
            Ok(Some(words))
        } else {
            if self.peek(true)?.kind == TokenKind::Semi {
                let _ = self.next_tok(true)?;
            }
            self.skip_newlines()?;
            Ok(None)
        }
    }

    pub(crate) fn parse_case(&mut self) -> Result<StmtId, Diagnostic> {
        let kw = self.next_tok(true)?;
        let scrut_tok = self.next_tok(false)?;
        let TokenKind::Word(scrut_raw) = scrut_tok.kind else {
            return Err(Diagnostic::new(
                scrut_tok.span,
                "expected word after 'case'",
            ));
        };
        let scrutinee = self.alloc_word(scrut_raw.as_bytes(), scrut_tok.span)?;
        self.skip_newlines()?;
        let in_tok = self.next_tok(false)?;
        if !in_tok.is_keyword(b"in") {
            return Err(Diagnostic::new(in_tok.span, "expected keyword 'in'"));
        }

        let mut arms: SmallVec<[CaseArm; 4]> = SmallVec::new();
        loop {
            self.skip_newlines()?;
            if self.has_peeked() {
                if self.peek(true)?.is_keyword(b"esac") {
                    let _ = self.next_tok(true)?;
                    break;
                }
                if self.peek(true)?.kind == TokenKind::Eof {
                    return Err(Diagnostic::at_end(kw.span, "unterminated 'case' statement"));
                }
            } else {
                if self.lexer.is_keyword_ahead(b"esac") {
                    let _ = self.next_tok(true)?;
                    break;
                }
                if self.lexer.peek_byte().is_none() {
                    return Err(Diagnostic::at_end(kw.span, "unterminated 'case' statement"));
                }
                if self.lexer.starts_case_arm_open_paren() {
                    let _ = self.lexer.bump_byte();
                }
            }

            let mut patterns: SmallVec<[WordId; 2]> = SmallVec::new();
            loop {
                let (raw, span) = if self.has_peeked() {
                    let tok = self.next_tok(false)?;
                    let TokenKind::Word(r) = tok.kind else {
                        return Err(Diagnostic::new(tok.span, "expected pattern in 'case' arm"));
                    };
                    (r, tok.span)
                } else {
                    self.lexer.scan_case_pattern()?
                };
                if raw.is_empty() && !matches!(self.lexer.peek_byte(), Some(b'|' | b')')) {
                    return Err(Diagnostic::new(span, "expected pattern in 'case' arm"));
                }
                patterns.push(self.alloc_word(raw.as_bytes(), span)?);
                self.lexer.skip_ws_and_comments();
                match self.lexer.peek_byte() {
                    Some(b'|') => {
                        let _ = self.lexer.bump_byte();
                    }
                    Some(b')') => {
                        let _ = self.lexer.bump_byte();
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

            let body = self.parse_optional_list(|t| {
                matches!(
                    t.kind,
                    TokenKind::DoubleSemi | TokenKind::SemiAmp | TokenKind::DoubleSemiAmp
                ) || t.is_keyword(b"esac")
            })?;
            let terminator = match self.peek(true)?.kind {
                TokenKind::DoubleSemi => {
                    let _ = self.next_tok(true)?;
                    CaseTerminator::Break
                }
                TokenKind::SemiAmp => {
                    let _ = self.next_tok(true)?;
                    CaseTerminator::Fallthrough
                }
                TokenKind::DoubleSemiAmp => {
                    let _ = self.next_tok(true)?;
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

    pub(crate) fn parse_brace_group(&mut self) -> Result<StmtId, Diagnostic> {
        let open = self.next_tok(true)?;
        let body = self.parse_compound_list(|t| t.is_keyword(b"}"))?;
        let close = self.next_tok(true)?;
        if !close.is_keyword(b"}") {
            return Err(Diagnostic::new(close.span, "expected '}' closing group"));
        }
        let redirs = self.parse_trailing_redirs()?;
        Ok(self.unit.alloc_stmt(
            Stmt::Block {
                body,
                scope: BlockScopeKind::Shared,
                redirs,
            },
            open.span,
        ))
    }

    pub(crate) fn parse_subshell(&mut self) -> Result<StmtId, Diagnostic> {
        let open = self.next_tok(true)?;
        let body = self.parse_compound_list(|t| t.kind == TokenKind::RParen)?;
        let close = self.next_tok(true)?;
        if close.kind != TokenKind::RParen {
            return Err(Diagnostic::new(close.span, "expected ')' closing subshell"));
        }
        let redirs = self.parse_trailing_redirs()?;
        Ok(self
            .unit
            .alloc_stmt(Stmt::Subshell { body, redirs }, open.span))
    }

    pub(crate) fn parse_function_kw(&mut self) -> Result<StmtId, Diagnostic> {
        let kw = self.next_tok(true)?;
        let name_tok = self.next_tok(false)?;
        let TokenKind::Word(name_raw) = name_tok.kind else {
            return Err(Diagnostic::new(
                name_tok.span,
                "expected function name after 'function'",
            ));
        };
        let name_wid = self.alloc_word(name_raw.as_bytes(), name_tok.span)?;
        if self.peek(false)?.kind == TokenKind::LParen {
            let _ = self.next_tok(false)?;
            let rp = self.next_tok(false)?;
            if rp.kind != TokenKind::RParen {
                return Err(Diagnostic::new(
                    rp.span,
                    "expected ')' in function definition header",
                ));
            }
        }
        self.skip_newlines()?;
        self.finish_func_def(name_wid, kw.span)
    }

    pub(crate) fn finish_func_def(
        &mut self,
        name_wid: WordId,
        start_span: osh_core::Span,
    ) -> Result<StmtId, Diagnostic> {
        let body_start = self.current_source_pos();
        let body = self.parse_command()?;
        let body_end = self.current_source_pos();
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
        let mut names = SmallVec::new();
        names.push(name_wid);
        Ok(self.unit.alloc_stmt(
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
        ))
    }

    pub(crate) fn parse_coproc(&mut self) -> Result<StmtId, Diagnostic> {
        let kw = self.next_tok(true)?;
        // Bash: `coproc NAME compound_cmd` vs `coproc compound_cmd` vs `coproc simple_cmd`.
        let mut name = None;
        if let TokenKind::Word(first) = self.peek(false)?.kind.clone()
            && !self.peek(false)?.quoted
            && !is_compound_start_word(first.as_bytes())
        {
            let first_tok = self.next_tok(false)?;
            let next_is_compound = matches!(self.peek(true)?.kind, TokenKind::LParen)
                || self
                    .peek(true)?
                    .unquoted_word()
                    .is_some_and(is_compound_start_word);
            if next_is_compound {
                name = Some(self.interner.intern(first.as_bytes()));
            } else {
                self.put_back(first_tok, crate::parser::LexMode::CmdPos);
            }
        }
        let body = self.parse_command()?;
        Ok(self.unit.alloc_stmt(Stmt::Coproc { name, body }, kw.span))
    }

    pub(crate) fn parse_cond_cmd(&mut self) -> Result<StmtId, Diagnostic> {
        let kw = self.next_tok(true)?;
        let expr = {
            let source_id = self.lexer.source_id();
            let view = *self.lexer.view();
            let mut wctx = crate::word::WordCtx {
                source_id,
                view: &view,
                interner: self.interner,
                unit: self.unit,
            };
            parse_cond_expr(&mut self.lexer, &mut wctx, kw.span)?
        };
        let redirs = self.parse_trailing_redirs()?;
        Ok(self
            .unit
            .alloc_stmt(Stmt::CondCmd { expr, redirs }, kw.span))
    }

    pub(crate) fn parse_arith_cmd(&mut self) -> Result<StmtId, Diagnostic> {
        let tok = self.next_tok(true)?;
        let TokenKind::ArithCmd(raw) = tok.kind else {
            return Err(Diagnostic::new(tok.span, "expected arithmetic command"));
        };
        let expr = {
            let mut wctx = self.word_ctx();
            parse_arith_deferred(raw.as_bytes(), tok.span.trim(2, 2), &mut wctx)?
        };
        let redirs = self.parse_trailing_redirs()?;
        Ok(self
            .unit
            .alloc_stmt(Stmt::ArithCmd { expr, redirs }, tok.span))
    }
}

fn is_compound_start_word(w: &[u8]) -> bool {
    matches!(
        w,
        b"{" | b"if" | b"for" | b"while" | b"until" | b"select" | b"case" | b"[["
    )
}

fn split_c_for_clauses(bytes: &[u8]) -> Vec<&[u8]> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b';' if depth == 0 => {
                parts.push(&bytes[start..i]);
                start = i + 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    parts.push(&bytes[start..]);
    parts
}
