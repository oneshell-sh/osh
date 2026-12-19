//! Recursive-descent Bash 5.x and POSIX statement, pipeline, simple-command,
//! assignment, and redirection parser.

mod assign;

use osh_core::{DialectId, Interner, SmallBytes, SourceId, Span};
use osh_frontend::{Diagnostic, HereDocQueue, PendingHereDoc, SourceCursor, SyntaxView};
use osh_hir::{
    AssignScope, Assignment, HereDocBody, HirUnit, ListOp, OpenMode, Redir, RedirFd, RedirId,
    RedirKind, SimpleCmd, Stmt, StmtId, WordId,
};
use smallvec::SmallVec;

use crate::lexer::{Lexer, RedirOp, RedirPrefix, Token, TokenKind};
use crate::scan::unquote_heredoc_delimiter;
use crate::word::{WordCtx, parse_heredoc_word, parse_word_expr};
use assign::{decl_builtin_base_scope, update_decl_scope};

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum LexMode {
    CmdPos,
    ArgPos,
}

/// Incremental recursive-descent Bash/POSIX parser lowering into [`HirUnit`].
pub(crate) struct BashParser<'src, 'view, 'b, 'c> {
    pub(crate) lexer: Lexer<'src, 'view, 'c>,
    pub(crate) interner: &'b mut Interner,
    pub(crate) unit: &'b mut HirUnit,
    pub(crate) heredocs: HereDocQueue,
    dialect: DialectId,
    peeked: Option<(Token, LexMode)>,
}

impl<'src, 'view, 'b, 'c> BashParser<'src, 'view, 'b, 'c> {
    pub(crate) fn new(
        cursor: &'c mut SourceCursor<'src>,
        view: SyntaxView<'view>,
        interner: &'b mut Interner,
        unit: &'b mut HirUnit,
        dialect: DialectId,
    ) -> Self {
        Self {
            lexer: Lexer::new(cursor, view, dialect),
            interner,
            unit,
            heredocs: HereDocQueue::new(),
            dialect,
            peeked: None,
        }
    }

    #[inline]
    pub(crate) fn is_bash(&self) -> bool {
        self.dialect != DialectId::Posix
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
            |(t, _)| t.span.start as usize,
        )
    }

    pub(crate) fn peek(&mut self, cmd_pos: bool) -> Result<&Token, Diagnostic> {
        let mode = if cmd_pos {
            LexMode::CmdPos
        } else {
            LexMode::ArgPos
        };
        if self.peeked.is_none() {
            self.peeked = Some((self.lexer.next_token(cmd_pos)?, mode));
        }
        Ok(&self.peeked.as_ref().expect("just filled").0)
    }

    pub(crate) fn next_tok(&mut self, cmd_pos: bool) -> Result<Token, Diagnostic> {
        if let Some((tok, _)) = self.peeked.take() {
            return Ok(tok);
        }
        self.lexer.next_token(cmd_pos)
    }

    pub(crate) fn put_back(&mut self, tok: Token, mode: LexMode) {
        self.peeked = Some((tok, mode));
    }

    pub(crate) fn has_peeked(&self) -> bool {
        self.peeked.is_some()
    }

    pub(crate) fn skip_newlines(&mut self) -> Result<(), Diagnostic> {
        while self.peek(true)?.kind == TokenKind::Newline {
            let _ = self.next_tok(true)?;
            self.drain_heredocs()?;
        }
        Ok(())
    }

    pub(crate) fn drain_heredocs(&mut self) -> Result<(), Diagnostic> {
        while let Some(pending) = self.heredocs.pop_front() {
            let raw = self
                .lexer
                .read_heredoc_body(pending.delimiter.as_bytes(), pending.strip_tabs);
            let span = self.lexer.current_span();
            let body = if pending.quoted {
                HereDocBody::Literal(raw)
            } else {
                let word = {
                    let mut ctx = self.word_ctx();
                    parse_heredoc_word(raw.as_bytes(), span, &mut ctx)?
                };
                HereDocBody::Expanded(self.unit.alloc_word(word, span))
            };
            if let Some((redir, _)) = self.unit.redirs.get_mut(pending.redir_id.index()) {
                redir.kind = RedirKind::HereDoc {
                    strip_tabs: pending.strip_tabs,
                    delimiter: pending.delimiter,
                    body,
                };
            }
        }
        Ok(())
    }

    /// Parses one top-level command unit (a single physical line's list).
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
                        let _ = self.next_tok(true)?;
                        self.drain_heredocs()?;
                        break;
                    }
                    TokenKind::Eof => {
                        self.drain_heredocs()?;
                        break;
                    }
                    TokenKind::Semi => {
                        let _ = self.next_tok(true)?;
                        if matches!(self.peek(true)?.kind, TokenKind::Newline | TokenKind::Eof) {
                            if self.peek(true)?.kind == TokenKind::Newline {
                                let _ = self.next_tok(true)?;
                            }
                            self.drain_heredocs()?;
                            break;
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
            match self.peek(true)?.kind {
                TokenKind::Semi => {
                    let sep = self.next_tok(true)?;
                    match self.peek(true)?.kind {
                        TokenKind::Newline => {
                            let _ = self.next_tok(true)?;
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
                    let _ = self.next_tok(true)?;
                    self.drain_heredocs()?;
                    break;
                }
                TokenKind::Eof => {
                    self.drain_heredocs()?;
                    break;
                }
                _ => {
                    let bad = self.next_tok(true)?;
                    return Err(Diagnostic::new(bad.span, "unexpected token at command end"));
                }
            }
        }
        self.drain_heredocs()?;
        Ok(Some(lhs))
    }

    /// Parses the commands of a compound command, of which there must be at least one.
    pub(crate) fn parse_compound_list(
        &mut self,
        stop: impl Fn(&Token) -> bool,
    ) -> Result<StmtId, Diagnostic> {
        self.skip_newlines()?;
        let next = self.peek(true)?;
        if stop(next) || next.kind == TokenKind::Eof {
            return Err(Diagnostic::new(next.span, "expected command"));
        }
        self.parse_optional_list(stop)
    }

    /// Parses the commands of a `case` clause or a substitution, of which there may be none.
    pub(crate) fn parse_optional_list(
        &mut self,
        stop: impl Fn(&Token) -> bool,
    ) -> Result<StmtId, Diagnostic> {
        self.skip_newlines()?;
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
                    break;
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
            match self.peek(true)?.kind {
                TokenKind::Semi | TokenKind::Newline => {
                    let sep = self.next_tok(true)?;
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
                        break;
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
                _ => break,
            }
        }
        Ok(lhs)
    }

    fn parse_list_item(&mut self) -> Result<(StmtId, bool), Diagnostic> {
        let mut lhs = self.parse_and_or()?;
        if self.peek(true)?.kind == TokenKind::Amp {
            let amp = self.next_tok(true)?;
            let empty = self.unit.alloc_stmt(Stmt::Empty, amp.span);
            lhs = self.unit.alloc_stmt(
                Stmt::List {
                    first: lhs,
                    op: ListOp::Async,
                    second: empty,
                },
                amp.span,
            );
            return Ok((lhs, true));
        }
        Ok((lhs, false))
    }

    fn parse_and_or(&mut self) -> Result<StmtId, Diagnostic> {
        let mut lhs = self.parse_pipeline()?;
        loop {
            let op = match self.peek(true)?.kind {
                TokenKind::AndIf => ListOp::And,
                TokenKind::OrIf => ListOp::Or,
                _ => break,
            };
            let op_tok = self.next_tok(true)?;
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
        Ok(lhs)
    }

    fn parse_pipeline(&mut self) -> Result<StmtId, Diagnostic> {
        let start_span = self.peek(true)?.span;
        let mut timed = false;
        let mut negated = false;
        loop {
            if self.is_bash() && self.peek(true)?.is_keyword(b"time") {
                let _ = self.next_tok(true)?;
                timed = true;
                if self.peek(false)?.is_keyword(b"-p") {
                    let _ = self.next_tok(false)?;
                }
                continue;
            }
            if self.peek(true)?.is_keyword(b"!") {
                let _ = self.next_tok(true)?;
                negated = !negated;
                continue;
            }
            break;
        }
        // `!` and `time` may stand alone.
        let ends_here = (timed || negated)
            && matches!(
                self.peek(true)?.kind,
                TokenKind::Newline | TokenKind::Semi | TokenKind::Amp | TokenKind::Eof
            );
        let first = if ends_here {
            self.unit
                .alloc_stmt(Stmt::Simple(SimpleCmd::default()), start_span)
        } else {
            self.parse_command()?
        };
        let mut stages: SmallVec<[StmtId; 4]> = SmallVec::new();
        let mut pipe_stderr: SmallVec<[bool; 4]> = SmallVec::new();
        stages.push(first);
        while matches!(self.peek(true)?.kind, TokenKind::Pipe | TokenKind::PipeAmp) {
            let ptok = self.next_tok(true)?;
            pipe_stderr.push(ptok.kind == TokenKind::PipeAmp);
            self.skip_newlines()?;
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
        let is_bash = self.is_bash();
        let tok = self.peek(true)?;
        if tok.kind == TokenKind::LParen {
            return self.parse_subshell();
        }
        if matches!(tok.kind, TokenKind::ArithCmd(_)) {
            return self.parse_arith_cmd();
        }
        if let Some(kw) = tok.unquoted_word() {
            match kw {
                b"if" => return self.parse_if(),
                b"while" => return self.parse_while_until(false),
                b"until" => return self.parse_while_until(true),
                b"for" => return self.parse_for(),
                b"case" => return self.parse_case(),
                b"{" => return self.parse_brace_group(),
                b"select" if is_bash => return self.parse_select(),
                b"function" if is_bash => return self.parse_function_kw(),
                b"coproc" if is_bash => return self.parse_coproc(),
                b"[[" if is_bash => return self.parse_cond_cmd(),
                b"then" | b"elif" | b"else" | b"fi" | b"do" | b"done" | b"esac" | b"in" | b"}" => {
                    return Err(Diagnostic::new(
                        tok.span,
                        "reserved word where a command starts",
                    ));
                }
                _ => {}
            }
        }
        self.parse_simple_or_funcdef()
    }

    fn parse_simple_or_funcdef(&mut self) -> Result<StmtId, Diagnostic> {
        let start_span = self.peek(true)?.span;
        let mut assigns: SmallVec<[Assignment; 2]> = SmallVec::new();
        let mut args: SmallVec<[WordId; 4]> = SmallVec::new();
        let mut redirs: SmallVec<[RedirId; 2]> = SmallVec::new();
        let mut decl_scope: Option<AssignScope> = None;
        let mut decl_operands: SmallVec<[osh_hir::DeclOperand; 4]> = SmallVec::new();
        let mut decl_has_array = false;
        let mut decl_options_ended = false;

        loop {
            let cmd_pos = args.is_empty() && assigns.is_empty() && redirs.is_empty();
            match self.peek(cmd_pos)?.kind {
                TokenKind::Redir { .. } => {
                    redirs.push(self.parse_redir()?);
                }
                TokenKind::Word(_) => {
                    let tok = self.next_tok(cmd_pos)?;
                    let TokenKind::Word(raw) = tok.kind else {
                        unreachable!();
                    };

                    // `name() compound_cmd` function definition
                    if args.is_empty()
                        && assigns.is_empty()
                        && redirs.is_empty()
                        && !tok.quoted
                        && !raw.as_bytes().contains(&b'=')
                        && self.peek(false)?.kind == TokenKind::LParen
                    {
                        let lp = self.next_tok(false)?;
                        if self.peek(false)?.kind == TokenKind::RParen {
                            let _ = self.next_tok(false)?;
                            self.skip_newlines()?;
                            let name_wid = self.alloc_word(raw.as_bytes(), tok.span)?;
                            return self.finish_func_def(name_wid, start_span);
                        }
                        self.put_back(lp, LexMode::ArgPos);
                    }

                    // Prefix assignment before command word
                    if args.is_empty()
                        && let Some(assign) = self.try_parse_assignment(&raw, tok.span)?
                    {
                        assigns.push(assign);
                        continue;
                    }

                    // Declaration builtin tracking (`declare`, `typeset`, `local`, `export`, `readonly`)
                    if args.is_empty() && !tok.quoted {
                        decl_scope = decl_builtin_base_scope(raw.as_bytes());
                    } else if let Some(scope) = decl_scope {
                        if !decl_options_ended && raw.as_bytes() == b"--" {
                            decl_options_ended = true;
                        } else if !decl_options_ended
                            && let Some(next_sc) = update_decl_scope(scope, raw.as_bytes())
                        {
                            decl_scope = Some(next_sc);
                        } else if let Some(arr_a) =
                            self.try_parse_decl_array_assign(&raw, tok.span, scope)?
                        {
                            decl_options_ended = true;
                            decl_has_array = true;
                            decl_operands.push(osh_hir::DeclOperand::Array(arr_a));
                            continue;
                        } else if let Some(wid) = self.try_alloc_decl_scalar_word(&raw, tok.span)? {
                            decl_options_ended = true;
                            decl_operands.push(osh_hir::DeclOperand::Word(wid));
                            continue;
                        } else {
                            decl_options_ended = true;
                            let wid = self.alloc_word(raw.as_bytes(), tok.span)?;
                            decl_operands.push(osh_hir::DeclOperand::Word(wid));
                            continue;
                        }
                    }

                    args.push(self.alloc_word(raw.as_bytes(), tok.span)?);
                }
                _ => break,
            }
        }

        if assigns.is_empty() && args.is_empty() && redirs.is_empty() && decl_operands.is_empty() {
            let bad = self.next_tok(true)?;
            return Err(Diagnostic::new(bad.span, "unexpected token"));
        }

        // Prefix assignments on a command are EnvPrefix when a command word follows.
        if !args.is_empty() {
            for a in &mut assigns {
                a.scope = AssignScope::EnvPrefix;
            }
        }

        if decl_has_array {
            return Ok(self.finalize_decl_array_assigns(
                assigns,
                args,
                redirs,
                decl_operands,
                start_span,
            ));
        }

        for op in decl_operands {
            if let osh_hir::DeclOperand::Word(wid) = op {
                args.push(wid);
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

    pub(crate) fn parse_trailing_redirs(&mut self) -> Result<SmallVec<[RedirId; 2]>, Diagnostic> {
        let mut out = SmallVec::new();
        while matches!(self.peek(false)?.kind, TokenKind::Redir { .. }) {
            out.push(self.parse_redir()?);
        }
        Ok(out)
    }

    fn parse_redir(&mut self) -> Result<RedirId, Diagnostic> {
        let tok = self.next_tok(false)?;
        let TokenKind::Redir { prefix, op } = tok.kind else {
            return Err(Diagnostic::new(tok.span, "expected redirection"));
        };
        let fd = match prefix {
            RedirPrefix::None => RedirFd::Default,
            RedirPrefix::Fd(f) => RedirFd::Explicit(f),
            RedirPrefix::Var(v) => RedirFd::VarAlloc(self.interner.intern(v.as_bytes())),
        };
        let target_tok = self.next_tok(false)?;
        let TokenKind::Word(target_raw) = target_tok.kind else {
            return Err(Diagnostic::new(
                target_tok.span,
                "expected redirection target word",
            ));
        };
        match op {
            RedirOp::DLess | RedirOp::DLessDash => {
                let (delimiter, quoted) = unquote_heredoc_delimiter(target_raw.as_bytes());
                let strip_tabs = op == RedirOp::DLessDash;
                let rid = self.unit.alloc_redir(
                    Redir {
                        fd,
                        kind: RedirKind::HereDoc {
                            strip_tabs,
                            delimiter: delimiter.clone(),
                            body: HereDocBody::Literal(SmallBytes::empty()),
                        },
                    },
                    tok.span,
                );
                self.heredocs.push(PendingHereDoc {
                    redir_id: rid,
                    delimiter,
                    quoted,
                    strip_tabs,
                });
                Ok(rid)
            }
            RedirOp::TLess => {
                let w = self.alloc_word(target_raw.as_bytes(), target_tok.span)?;
                Ok(self.unit.alloc_redir(
                    Redir {
                        fd,
                        kind: RedirKind::HereString(w),
                    },
                    tok.span,
                ))
            }
            RedirOp::AndGreater | RedirOp::AndDGreater => {
                let w = self.alloc_word(target_raw.as_bytes(), target_tok.span)?;
                Ok(self.unit.alloc_redir(
                    Redir {
                        fd,
                        kind: RedirKind::BothOut {
                            append: op == RedirOp::AndDGreater,
                            clobber: false,
                            target: w,
                        },
                    },
                    tok.span,
                ))
            }
            RedirOp::LessAnd | RedirOp::GreaterAnd => {
                let fd = match fd {
                    RedirFd::Default => RedirFd::Explicit(if op == RedirOp::LessAnd {
                        osh_core::Fd::STDIN
                    } else {
                        osh_core::Fd::STDOUT
                    }),
                    other => other,
                };
                let kind = if !target_tok.quoted && target_raw.as_bytes() == b"-" {
                    RedirKind::Close
                } else {
                    let raw_b = target_raw.as_bytes();
                    let (slice, move_fd) = if raw_b.ends_with(b"-") && raw_b.len() > 1 {
                        (&raw_b[..raw_b.len() - 1], true)
                    } else {
                        (raw_b, false)
                    };
                    let w = self.alloc_word(slice, target_tok.span)?;
                    RedirKind::Dup { target: w, move_fd }
                };
                Ok(self.unit.alloc_redir(Redir { fd, kind }, tok.span))
            }
            _ => {
                let mode = match op {
                    RedirOp::Less => OpenMode::Read,
                    RedirOp::Greater => OpenMode::Write,
                    RedirOp::DGreater => OpenMode::Append,
                    RedirOp::LessGreater => OpenMode::ReadWrite,
                    RedirOp::Clobber => OpenMode::WriteClobber,
                    _ => unreachable!(),
                };
                let w = self.alloc_word(target_raw.as_bytes(), target_tok.span)?;
                Ok(self.unit.alloc_redir(
                    Redir {
                        fd,
                        kind: RedirKind::File { mode, target: w },
                    },
                    tok.span,
                ))
            }
        }
    }
}

/// Parses nested statements inside `$(...)`, `` `...` ``, `${ ...; }`, and `<(...)`
/// directly into the parent [`HirUnit`].
pub(crate) fn parse_nested_stmt(
    source: &[u8],
    source_id: SourceId,
    view: &SyntaxView<'_>,
    interner: &mut Interner,
    unit: &mut HirUnit,
) -> Result<StmtId, Diagnostic> {
    let dialect = match view.options.dialect {
        DialectId::Posix => DialectId::Posix,
        _ => DialectId::Bash,
    };
    let mut cursor = SourceCursor::new(source_id, source);
    let mut parser = BashParser::new(&mut cursor, *view, interner, unit, dialect);
    parser.parse_optional_list(|t| t.kind == TokenKind::Eof)
}
