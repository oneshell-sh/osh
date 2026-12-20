//! The compound commands of Bash and POSIX shells.

use osh_core::{Span, Symbol};
use osh_frontend::grammar::{ClauseGrammar, Grammar, RedirGrammar};
use osh_frontend::scan::is_valid_ident;
use osh_frontend::token::TokenKind;
use osh_frontend::{Diagnostic, DiagnosticDetail, DiagnosticKind};
use osh_hir::{BlockScopeKind, LoopStmt, Stmt, StmtId, WordId};
use smallvec::{SmallVec, smallvec};

use crate::parser::BashParser;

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

impl BashParser<'_, '_, '_, '_> {
    pub(crate) fn parse_if(&mut self) -> Result<StmtId, Diagnostic> {
        let start = self.next_tok(true)?.span;
        let mut branches: SmallVec<[(StmtId, StmtId); 2]> = SmallVec::new();
        loop {
            let cond = with_open_command(self.parse_list_until("then"), "if", start)?;
            let body = with_open_command(
                self.parse_compound_list(|token| {
                    matches!(token.unquoted_word(), Some(b"elif" | b"else" | b"fi"))
                }),
                "if",
                start,
            )?;
            branches.push((cond, body));
            if !with_open_command(self.peek(true), "if", start)?.is_keyword(b"elif") {
                break;
            }
            self.next_tok(true)?;
        }
        let else_body = if with_open_command(self.peek(true), "if", start)?.is_keyword(b"else") {
            self.next_tok(true)?;
            Some(with_open_command(self.parse_list_until("fi"), "if", start)?)
        } else {
            with_open_command(self.expect_keyword("fi"), "if", start)?;
            None
        };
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
        let kw = if is_until { "until" } else { "while" };
        let cond = with_open_command(self.parse_list_until("do"), kw, start)?;
        let body = with_open_command(self.parse_list_until("done"), kw, start)?;
        let redirs = self.parse_trailing_redirs()?;
        let command = if is_until {
            LoopStmt::Until { cond, body, redirs }
        } else {
            LoopStmt::While { cond, body, redirs }
        };
        Ok(self.unit.alloc_stmt(Stmt::Loop(command), start))
    }

    pub(crate) fn parse_for(&mut self) -> Result<StmtId, Diagnostic> {
        let start = self.next_tok(true)?.span;
        if self.is_bash() && self.input().is_text_ahead(b"((") {
            let [init, cond, step] = with_open_command(self.parse_c_for_header(), "for", start)?;
            with_open_command(self.skip_list_sep(), "for", start)?;
            let body = with_open_command(self.parse_do_group(), "for", start)?;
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
        let (var, items) = with_open_command(self.parse_loop_header(), "for", start)?;
        let body = with_open_command(self.parse_do_group(), "for", start)?;
        let redirs = self.parse_trailing_redirs()?;
        let command = LoopStmt::ForIn {
            var,
            items,
            body,
            redirs,
        };
        Ok(self.unit.alloc_stmt(Stmt::Loop(command), start))
    }

    pub(crate) fn parse_select(&mut self) -> Result<StmtId, Diagnostic> {
        let start = self.next_tok(true)?.span;
        let (var, items) = with_open_command(self.parse_loop_header(), "select", start)?;
        let body = with_open_command(self.parse_do_group(), "select", start)?;
        let redirs = self.parse_trailing_redirs()?;
        let command = LoopStmt::Select {
            var,
            items,
            body,
            redirs,
        };
        Ok(self.unit.alloc_stmt(Stmt::Loop(command), start))
    }

    /// Parses `name in words` up to the body of the loop.
    #[expect(clippy::type_complexity, reason = "the two fields of a loop statement")]
    fn parse_loop_header(&mut self) -> Result<(Symbol, Option<SmallVec<[WordId; 4]>>), Diagnostic> {
        let token = self.next_tok(false)?;
        let is_bash_dialect = self.input().view.options.dialect == osh_core::DialectId::Bash;
        let name = match &token.kind {
            TokenKind::Word(name) if is_valid_ident(name.as_bytes()) && !token.quoted => {
                name.as_bytes()
            }
            TokenKind::Word(name) if is_bash_dialect => self
                .input()
                .source()
                .locate(token.span)
                .map_or(name.as_bytes(), |(_, raw)| raw),
            _ => return Err(Diagnostic::new(token.span, "expected loop variable name")),
        };
        let var = self.interner.intern(name);
        self.skip_newlines()?;
        let mut items = None;
        if self.input().is_keyword_ahead(b"in") {
            self.next_tok(false)?;
            let words = items.insert(SmallVec::new());
            while matches!(self.peek(false)?.kind, TokenKind::Word(_)) {
                words.extend(self.next_word()?);
            }
        }
        self.skip_list_sep()?;
        Ok((var, items))
    }

    /// Parses the body of a loop: `do ... done`, or `{ ... }` in Bash.
    fn parse_do_group(&mut self) -> Result<StmtId, Diagnostic> {
        if self.is_bash() && self.peek(true)?.is_keyword(b"{") {
            self.next_tok(true)?;
            return self.parse_list_until("}");
        }
        self.expect_keyword("do")?;
        self.parse_list_until("done")
    }

    pub(crate) fn parse_brace_group(&mut self) -> Result<StmtId, Diagnostic> {
        let start = self.next_tok(true)?.span;
        let body = with_open_command(self.parse_list_until("}"), "{", start)?;
        let redirs = self.parse_trailing_redirs()?;
        let group = Stmt::Block {
            body,
            scope: BlockScopeKind::Shared,
            redirs,
        };
        Ok(self.unit.alloc_stmt(group, start))
    }

    pub(crate) fn parse_function_kw(&mut self) -> Result<StmtId, Diagnostic> {
        let start = self.next_tok(true)?.span;
        let token = self.next_tok(false)?;
        let TokenKind::Word(name) = &token.kind else {
            let message = "expected function name after 'function'";
            return Err(Diagnostic::new(token.span, message));
        };
        let name = if self.is_bash() && !token.from_alias {
            let raw_name = self
                .input()
                .source()
                .locate(token.span)
                .map_or(name.as_bytes(), |(_, src)| src);
            let word = osh_hir::WordExpr::literal(raw_name, true);
            self.unit.alloc_word(word, token.span)
        } else {
            self.alloc_word(name.as_bytes(), token.span)?
        };
        // `function f (( ... ))` has arithmetic for a body.
        if self.input().is_text_ahead(b"(") && !self.input().is_text_ahead(b"((") {
            self.next_tok(false)?;
            self.expect_func_paren()?;
        }
        self.finish_func_def(smallvec![name], false, start)
    }

    pub(crate) fn parse_coproc(&mut self) -> Result<StmtId, Diagnostic> {
        let start = self.next_tok(true)?.span;
        // A name is only a name if a compound command follows it.
        let mut name = None;
        if let Some(word) = self.peek(true)?.unquoted_word()
            && !COMPOUND_STARTS.contains(&word)
        {
            let word = word.to_vec();
            let token = self.next_tok(true)?;
            let input = self.input();
            if input.is_text_ahead(b"(")
                || COMPOUND_STARTS.iter().any(|k| input.is_keyword_ahead(k))
            {
                name = Some(self.interner.intern(&word));
            } else {
                self.put_back(token, true);
            }
        }
        let body = self.parse_command()?;
        Ok(self.unit.alloc_stmt(Stmt::Coproc { name, body }, start))
    }
}

const COMPOUND_STARTS: [&[u8]; 8] = [
    b"{", b"if", b"for", b"while", b"until", b"select", b"case", b"[[",
];
