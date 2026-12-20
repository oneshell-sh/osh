//! Parses the parts of compound commands that all dialects write alike.

use osh_core::{SmallBytes, Span};
use osh_hir::{
    ArithId, BlockScopeKind, CaseArm, CaseTerminator, FuncDefAttrs, RedirId, Stmt, StmtId, WordId,
};
use smallvec::SmallVec;

use super::{Grammar, RedirGrammar};
use crate::cond::parse_cond_expr;
use crate::context::{Diagnostic, DiagnosticDetail, DiagnosticKind};
use crate::token::TokenKind;
use crate::word::{WordSyntax, unexpected};

fn with_open_command<T>(
    res: Result<T, Diagnostic>,
    keyword: &'static str,
    start: Span,
) -> Result<T, Diagnostic> {
    res.map_err(|mut diag| {
        if diag.kind == DiagnosticKind::AtEnd && matches!(diag.detail, DiagnosticDetail::None) {
            diag.detail = DiagnosticDetail::OpenCommand {
                keyword,
                open_offset: start.start,
            };
        }
        diag
    })
}

/// Parsing of clauses, for every [`Grammar`].
pub trait ClauseGrammar<'src: 'c, 'view, 'c>: Grammar<'src, 'view, 'c> {
    /// Parses `((init; cond; step))`.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if there are not three expressions or one is malformed.
    fn parse_c_for_header(&mut self) -> Result<[Option<ArithId>; 3], Diagnostic> {
        let token = self.next_tok(true)?;
        let TokenKind::ArithCmd(raw) = &token.kind else {
            let message = "unterminated '((' loop header";
            return Err(Diagnostic::unclosed(token.span, b')', message));
        };
        let texts = Self::Syntax::SCAN.split_top_level(raw.as_bytes(), b';');
        if texts.len() != 3 {
            let message = if texts.len() < 3 {
                "syntax error: arithmetic expression required"
            } else {
                "syntax error: `;' unexpected"
            };
            let detail = if texts.len() < 3 {
                DiagnosticDetail::ArithForRequired
            } else {
                DiagnosticDetail::ArithForSemiUnexpected
            };
            return Err(unexpected::<Self::Syntax>(&token, message).with_detail(detail));
        }
        let mut clauses = [None; 3];
        let mut rest = token.span.trim(2, 2);
        for (clause, text) in clauses.iter_mut().zip(texts) {
            let len = text.len() as u32;
            let span = rest.trim(0, rest.len().saturating_sub(len));
            rest = rest.trim(len + 1, 0);
            if !text.trim_ascii().is_empty() {
                *clause = Some(Self::Syntax::parse_arith(text, span, &mut self.word_ctx())?);
            }
        }
        Ok(clauses)
    }

    /// Parses the command `((...))`.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if an expansion in it or a redirection is malformed.
    fn parse_arith_cmd(&mut self) -> Result<StmtId, Diagnostic> {
        let token = self.next_tok(true)?;
        let TokenKind::ArithCmd(raw) = &token.kind else {
            return Err(unexpected::<Self::Syntax>(
                &token,
                "expected arithmetic command",
            ));
        };
        let span = token.span.trim(2, 2);
        let expr = Self::Syntax::parse_arith(raw.as_bytes(), span, &mut self.word_ctx())?;
        let redirs = self.parse_trailing_redirs()?;
        let command = Stmt::ArithCmd { expr, redirs };
        Ok(self.unit().alloc_stmt(command, token.span))
    }

    /// Parses the command `[[ ... ]]`.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if the expression or a redirection is malformed.
    fn parse_cond_cmd(&mut self) -> Result<StmtId, Diagnostic> {
        let start = self.next_tok(true)?.span;
        let (input, mut ctx) = self.input_and_ctx();
        let expr = parse_cond_expr(input, &mut ctx, start)?;
        let redirs = self.parse_trailing_redirs()?;
        Ok(self
            .unit()
            .alloc_stmt(Stmt::CondCmd { expr, redirs }, start))
    }

    /// Parses a `case` command.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if a part of it is missing or malformed.
    fn parse_case(&mut self) -> Result<StmtId, Diagnostic> {
        let start = self.next_tok(true)?.span;
        let Some(scrutinee) = self.next_word()? else {
            let token = self.next_tok(false)?;
            return Err(unexpected::<Self::Syntax>(
                &token,
                "expected word after 'case'",
            ));
        };
        if Self::Syntax::ZSH {
            self.skip_list_sep()?;
        }
        self.skip_newlines()?;
        let open = self.next_tok(false)?;
        let end: &[u8] = if open.is_keyword(b"in") {
            b"esac"
        } else if Self::Syntax::ZSH && open.is_keyword(b"{") {
            b"}"
        } else {
            return Err(unexpected::<Self::Syntax>(&open, "expected keyword 'in'"));
        };
        let mut arms: Vec<CaseArm> = Vec::new();
        loop {
            with_open_command(self.skip_newlines(), "case", start)?;
            let is_end = match self.lookahead() {
                Some((token, _)) => token.is_keyword(end),
                None => self.input().is_keyword_ahead(end),
            };
            if is_end {
                self.next_tok(true)?;
                break;
            }
            let is_text_end = match self.lookahead() {
                Some((token, _)) => token.kind == TokenKind::Eof,
                None => self.input().peek_raw().is_none(),
            };
            if is_text_end {
                let eof_span = self.input().current_span();
                return Err(
                    Diagnostic::at_end(eof_span, "unterminated 'case' statement").with_detail(
                        DiagnosticDetail::OpenCommand {
                            keyword: "case",
                            open_offset: start.start,
                        },
                    ),
                );
            }
            if self.has_peeked() {
                let span = self.peek(true)?.span;
                return Err(Diagnostic::new(span, "expected pattern in 'case' arm"));
            }
            arms.push(with_open_command(self.parse_case_arm(end), "case", start)?);
        }
        let redirs = self.parse_trailing_redirs()?;
        let case = Stmt::Case {
            scrutinee,
            arms,
            redirs,
        };
        Ok(self.unit().alloc_stmt(case, start))
    }

    /// Parses the patterns and the commands of a `case` clause.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if a pattern or a command is malformed.
    fn parse_case_arm(&mut self, end: &[u8]) -> Result<CaseArm, Diagnostic> {
        let after_paren = self.input().skip_case_paren();
        let mut patterns: SmallVec<[WordId; 2]> = SmallVec::new();
        loop {
            let (raw, span) = self.input().scan_case_pattern(after_paren)?;
            self.input().skip_ws_and_comments();
            let separator = self.input().peek_raw();
            let is_separator = matches!(separator, Some(b'|' | b')'));
            if raw.is_empty() && !is_separator {
                let token = self.next_tok(false)?;
                let message = "expected pattern in 'case' arm";
                return Err(unexpected::<Self::Syntax>(&token, message));
            }
            patterns.push(self.alloc_word(raw.as_bytes(), span)?);
            if !is_separator {
                let token = self.next_tok(false)?;
                let message = "expected '|' or ')' after 'case' pattern";
                return Err(unexpected::<Self::Syntax>(&token, message));
            }
            self.input().skip(1);
            if separator == Some(b')') {
                break;
            }
        }
        let body =
            self.parse_commands(|token| token.kind.ends_case_clause() || token.is_keyword(end))?;
        let terminator = match self.peek(true)?.kind {
            TokenKind::SemiAmp => CaseTerminator::Fallthrough,
            TokenKind::SemiPipe | TokenKind::DoubleSemiAmp => CaseTerminator::ContinueTest,
            _ => CaseTerminator::Break,
        };
        self.take_peeked_if(|token| token.kind.ends_case_clause());
        Ok(CaseArm {
            patterns,
            is_group: after_paren && self.input().joins_group(),
            body,
            terminator,
        })
    }

    /// Parses the commands of a subshell after its `(`, which is at `start`.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if a command is malformed or the `)` is missing.
    fn finish_subshell(&mut self, start: Span) -> Result<StmtId, Diagnostic> {
        let body = with_open_command(
            self.parse_compound_list(|token| token.kind == TokenKind::RParen),
            "(",
            start,
        )?;
        let close = with_open_command(self.next_tok(true), "(", start)?;
        if close.kind != TokenKind::RParen {
            if close.kind == TokenKind::Eof {
                return Err(
                    Diagnostic::at_end(close.span, "expected ')' closing subshell").with_detail(
                        DiagnosticDetail::OpenCommand {
                            keyword: "(",
                            open_offset: start.start,
                        },
                    ),
                );
            }
            return Err(unexpected::<Self::Syntax>(
                &close,
                "expected ')' closing subshell",
            ));
        }
        let redirs = self.parse_trailing_redirs()?;
        Ok(self
            .unit()
            .alloc_stmt(Stmt::Subshell { body, redirs }, start))
    }

    /// Takes the `)` of a function definition after its `(`.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if something else is next.
    fn expect_func_paren(&mut self) -> Result<(), Diagnostic> {
        let close = self.next_tok(false)?;
        if close.kind == TokenKind::RParen {
            return Ok(());
        }
        let message = "expected ')' after '(' in function definition";
        Err(unexpected::<Self::Syntax>(&close, message))
    }

    /// Parses the body of the function `names` after the header, which is at `start`.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if the body or a redirection is malformed.
    fn finish_func_def(
        &mut self,
        names: SmallVec<[WordId; 1]>,
        traced: bool,
        start: Span,
    ) -> Result<StmtId, Diagnostic> {
        self.skip_newlines()?;
        let mut body_span = self.peek(true)?.span;
        let body = self.parse_command()?;
        body_span.end = self.current_source_pos();
        let source_text = self
            .input()
            .source()
            .locate(body_span)
            .map(|(_, text)| SmallBytes::from_slice(text.trim_ascii()));
        let redirs = self.parse_trailing_redirs()?;
        let has_trailing_redirs = !redirs.is_empty();
        let body = self.redirect_stmt(body, redirs, start);
        let definition = Stmt::FuncDef {
            names,
            body,
            attrs: FuncDefAttrs {
                sticky_emulation: None,
                has_trailing_redirs,
                traced,
                source_text,
            },
        };
        let def_span = if Self::Syntax::ZSH {
            start
        } else {
            let end_pos = body_span.end.saturating_sub(1).max(start.start);
            Span::new(start.source, end_pos, body_span.end.max(end_pos))
        };
        Ok(self.unit().alloc_stmt(definition, def_span))
    }

    /// Applies `redirs`, if there are any, to `body`.
    fn redirect_stmt(
        &mut self,
        body: StmtId,
        redirs: SmallVec<[RedirId; 2]>,
        span: Span,
    ) -> StmtId {
        if redirs.is_empty() {
            return body;
        }
        let block = Stmt::Block {
            body,
            scope: BlockScopeKind::Shared,
            redirs,
        };
        self.unit().alloc_stmt(block, span)
    }
}

impl<'src: 'c, 'view, 'c, G: Grammar<'src, 'view, 'c>> ClauseGrammar<'src, 'view, 'c> for G {}
