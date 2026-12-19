use osh_core::SmallBytes;
use osh_frontend::Diagnostic;
use osh_hir::{
    BlockScopeKind, CaseArm, CaseTerminator, FuncDefAttrs, RedirId, Stmt, StmtId, WordId,
};
use smallvec::SmallVec;

use crate::lexer::TokenKind;
use crate::parser::ZshParser;

pub(super) struct AnonFuncTail {
    pub args: SmallVec<[WordId; 4]>,
    pub redirs: SmallVec<[RedirId; 2]>,
}

impl ZshParser<'_, '_, '_, '_> {
    pub(crate) fn parse_subshell_or_anon_func(&mut self) -> Result<StmtId, Diagnostic> {
        let lp = self.next_tok(true)?;
        if self.peek(true)?.kind == TokenKind::RParen {
            let rp = self.next_tok(true)?;
            let follow = self.peek(true)?;
            let is_empty_subshell = follow.is_keyword(b"}")
                || matches!(
                    follow.kind,
                    TokenKind::RParen
                        | TokenKind::Semi
                        | TokenKind::DoubleSemi
                        | TokenKind::SemiAmp
                        | TokenKind::SemiPipe
                        | TokenKind::DoubleSemiAmp
                        | TokenKind::Amp
                        | TokenKind::AmpBang
                        | TokenKind::AmpPipe
                        | TokenKind::AndIf
                        | TokenKind::Pipe
                        | TokenKind::OrIf
                        | TokenKind::PipeAmp
                        | TokenKind::IoNumber(_)
                        | TokenKind::IoVar(_)
                )
                || crate::redir::is_redir_op(&follow.kind)
                || (follow.kind == TokenKind::Eof && lp.span.end < rp.span.start);
            if is_empty_subshell {
                let empty = self.unit.alloc_stmt(Stmt::Empty, lp.span);
                let redirs = self.parse_trailing_redirs()?;
                return Ok(self.unit.alloc_stmt(
                    Stmt::Subshell {
                        body: empty,
                        redirs,
                    },
                    lp.span,
                ));
            }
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

    pub(crate) fn parse_case(&mut self) -> Result<StmtId, Diagnostic> {
        let kw = self.next_tok(true)?;
        let scrutinee = if self.peek(false)?.kind == TokenKind::LParen {
            let _lp = self.next_tok(false)?;
            let (raw, span) = self.lexer.scan_word_after_lparen()?;
            self.alloc_word(raw.as_bytes(), span)?
        } else {
            let word_tok = self.next_tok(false)?;
            let TokenKind::Word(scrut_raw) = word_tok.kind else {
                return Err(Diagnostic::new(
                    word_tok.span,
                    "expected scrutinee word after 'case'",
                ));
            };
            self.alloc_word(scrut_raw.as_bytes(), word_tok.span)?
        };
        if self.peek(false)?.kind == TokenKind::Semi {
            let _s = self.next_tok(false)?;
        }
        self.skip_newlines()?;
        let brace_form = if self.peek(false)?.is_keyword(b"{") {
            let _open = self.next_tok(false)?;
            true
        } else {
            let tok = self.next_tok(false)?;
            if !tok.is_keyword(b"in") {
                return Err(Diagnostic::new(tok.span, "expected keyword 'in'"));
            }
            false
        };
        let mut arms: SmallVec<[CaseArm; 4]> = SmallVec::new();
        loop {
            self.skip_newlines()?;
            let end_kw: &[u8] = if brace_form { b"}" } else { b"esac" };
            let mut has_leading_paren = false;
            if self.has_peeked() {
                if self.peek(true)?.is_keyword(end_kw) {
                    let _close = self.next_tok(true)?;
                    break;
                }
                if self.peek(true)?.kind == TokenKind::Eof {
                    return Err(Diagnostic::at_end(kw.span, "unterminated 'case' statement"));
                }
            } else {
                if self.lexer.is_keyword_ahead(end_kw) {
                    let _close = self.next_tok(true)?;
                    break;
                }
                if self.lexer.peek_byte().is_none() {
                    return Err(Diagnostic::at_end(kw.span, "unterminated 'case' statement"));
                }
                if self.lexer.starts_case_arm_open_paren() {
                    let _ = self.lexer.bump_byte();
                    has_leading_paren = true;
                }
            }
            let mut patterns: SmallVec<[WordId; 2]> = SmallVec::new();
            loop {
                if self.has_peeked() {
                    let pat_tok = self.next_tok(false)?;
                    let TokenKind::Word(raw) = pat_tok.kind else {
                        return Err(Diagnostic::new(
                            pat_tok.span,
                            "expected pattern in 'case' arm",
                        ));
                    };
                    patterns.push(self.alloc_word(raw.as_bytes(), pat_tok.span)?);
                } else {
                    let (raw, span, _quoted) = self.lexer.scan_case_pattern(has_leading_paren)?;
                    if raw.is_empty() && !matches!(self.lexer.peek_byte(), Some(b'|' | b')')) {
                        return Err(Diagnostic::new(span, "expected pattern in 'case' arm"));
                    }
                    patterns.push(self.alloc_word(raw.as_bytes(), span)?);
                }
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
        let mut traced = false;
        while let TokenKind::Word(raw) = &self.peek(false)?.kind {
            let b = raw.as_bytes();
            if b == b"--" {
                let _ = self.next_tok(false)?;
                break;
            }
            if b.len() >= 2
                && b[0] == b'-'
                && b[1..]
                    .iter()
                    .all(|c| matches!(c, b'T' | b'k' | b'z' | b'u' | b'U' | b'M' | b's'))
            {
                if b[1..].contains(&b'T') {
                    traced = true;
                }
                let _ = self.next_tok(false)?;
                continue;
            }
            break;
        }
        if self.peek(false)?.kind == TokenKind::LParen {
            let _lp = self.next_tok(false)?;
            let rp = self.next_tok(false)?;
            if rp.kind != TokenKind::RParen {
                return Err(Diagnostic::new(
                    rp.span,
                    "expected ')' in anonymous 'function ()' header",
                ));
            }
            self.skip_newlines()?;
            let body = self.parse_command()?;
            let tail = self.parse_anon_func_tail()?;
            return Ok(self.unit.alloc_stmt(
                Stmt::AnonFunc {
                    body,
                    args: tail.args,
                    redirs: tail.redirs,
                    traced,
                },
                kw.span,
            ));
        }
        let mut names: SmallVec<[WordId; 1]> = SmallVec::new();
        loop {
            let tok = self.next_tok(false)?;
            if tok.is_keyword(b"{") || tok.is_keyword(b"{}") {
                self.put_back(tok, crate::parser::LexMode::CmdPos);
                if names.is_empty() {
                    let body = self.parse_brace_or_try_always()?;
                    let tail = self.parse_anon_func_tail()?;
                    return Ok(self.unit.alloc_stmt(
                        Stmt::AnonFunc {
                            body,
                            args: tail.args,
                            redirs: tail.redirs,
                            traced,
                        },
                        kw.span,
                    ));
                }
                break;
            }
            let TokenKind::Word(raw) = tok.kind else {
                self.put_back(tok, crate::parser::LexMode::CmdPos);
                break;
            };
            names.push(self.alloc_word(raw.as_bytes(), tok.span)?);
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
        let body_start = self.peek(true)?.span.start as usize;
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
                    traced,
                    source_text,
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

    pub(super) fn parse_anon_func_tail(&mut self) -> Result<AnonFuncTail, Diagnostic> {
        let mut args: SmallVec<[WordId; 4]> = SmallVec::new();
        let mut redirs: SmallVec<[RedirId; 2]> = SmallVec::new();
        loop {
            if let Some(r) = self.try_parse_redir_with_pos(false)? {
                redirs.push(r);
            } else if self.peek(false)?.kind == TokenKind::LParen {
                let _lp = self.next_tok(false)?;
                let (raw, span) = self.lexer.scan_word_after_lparen()?;
                args.push(self.alloc_word(raw.as_bytes(), span)?);
            } else if let TokenKind::Word(_) = self.peek(false)?.kind {
                if self.brace_depth > 0 && self.peek(false)?.is_keyword(b"}") {
                    break;
                }
                let tok = self.next_tok(false)?;
                if let TokenKind::Word(raw) = tok.kind {
                    args.push(self.alloc_word(raw.as_bytes(), tok.span)?);
                }
            } else {
                break;
            }
        }
        Ok(AnonFuncTail { args, redirs })
    }
}

#[derive(Copy, Clone)]
pub(super) struct EnclosingScope {
    pub(super) in_brace: bool,
    pub(super) in_if: bool,
    pub(super) in_loop: bool,
}

impl EnclosingScope {
    pub(super) fn closes_on(self, tok: &crate::lexer::Token) -> bool {
        (self.in_brace && tok.is_keyword(b"}"))
            || (self.in_if && tok.is_keyword(b"fi"))
            || (self.in_loop && tok.is_keyword(b"done"))
    }
}

pub(super) fn is_valid_loop_var(bytes: &[u8]) -> bool {
    crate::lexer::is_valid_ident(bytes)
        || (!bytes.is_empty() && bytes.iter().all(u8::is_ascii_digit))
}

pub(super) fn is_cond_list_continuation(kind: &TokenKind) -> bool {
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
