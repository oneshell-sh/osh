use osh_core::{SmallBytes, Span, split_subscript};
use osh_frontend::Diagnostic;
use osh_hir::{
    ArrayInitItem, AssignRhs, AssignScope, AssignTarget, Assignment, ListOp, RedirId, SimpleCmd,
    Stmt, StmtId, WordExpr, WordId, WordPart,
};
use smallvec::SmallVec;

use crate::lexer::{TokenKind, is_valid_ident_with};
use crate::parser::ZshParser;
use crate::word::{parse_assign_rhs_word, parse_word_no_glob};

impl ZshParser<'_, '_, '_, '_> {
    pub(crate) fn try_parse_assignment(
        &mut self,
        raw: &SmallBytes,
        span: Span,
    ) -> Result<Option<Assignment>, Diagnostic> {
        let bytes = raw.as_bytes();
        let Some((lhs, append, rhs_bytes)) = split_assignment(bytes) else {
            return Ok(None);
        };
        let Some(target) = self.parse_assign_target(lhs, span)? else {
            return Ok(None);
        };

        let next_is_attached_lparen = if self.has_peeked() {
            self.peek(false)?.kind == TokenKind::LParen && self.peek(false)?.span.start == span.end
        } else {
            self.lexer.peek_byte() == Some(b'(')
        };
        let rhs = if rhs_bytes.is_empty() && next_is_attached_lparen {
            let _lp = self.next_tok(false)?;
            let items = self.parse_array_items()?;
            AssignRhs::Array(items)
        } else {
            let eq_offset = (lhs.len() + if append { 2 } else { 1 }) as u32;
            let rhs_span = Span::new(
                span.source,
                span.start.saturating_add(eq_offset).min(span.end),
                span.end,
            );
            AssignRhs::Scalar(self.alloc_word(rhs_bytes, rhs_span)?)
        };

        Ok(Some(Assignment {
            scope: AssignScope::Default,
            target,
            append,
            rhs,
        }))
    }

    pub(crate) fn try_parse_decl_array_assign(
        &mut self,
        raw: &SmallBytes,
        span: Span,
        scope: AssignScope,
    ) -> Result<Option<Assignment>, Diagnostic> {
        let Some((lhs, append, rhs_bytes)) = split_assignment(raw.as_bytes()) else {
            return Ok(None);
        };
        let next_is_attached_lparen = if self.has_peeked() {
            self.peek(false)?.kind == TokenKind::LParen && self.peek(false)?.span.start == span.end
        } else {
            self.lexer.peek_byte() == Some(b'(')
        };
        if !rhs_bytes.is_empty() || !next_is_attached_lparen {
            return Ok(None);
        }
        let Some(target) = self.parse_assign_target(lhs, span)? else {
            return Ok(None);
        };
        let _lp = self.next_tok(false)?;
        let items = self.parse_array_items()?;
        Ok(Some(Assignment {
            scope,
            target,
            append,
            rhs: AssignRhs::Array(items),
        }))
    }

    pub(crate) fn try_alloc_decl_scalar_assign_word(
        &mut self,
        raw: &SmallBytes,
        span: Span,
    ) -> Result<Option<WordId>, Diagnostic> {
        let Some((lhs, append, rhs_bytes)) = split_assignment(raw.as_bytes()) else {
            return Ok(None);
        };
        if !is_valid_decl_assign_lhs(lhs, self.lexer.view().options.posix_identifiers) {
            return Ok(None);
        }
        let lhs_expr = {
            let mut ctx = self.word_ctx();
            parse_word_no_glob(lhs, span, &mut ctx)?
        };
        let rhs_expr = {
            let mut ctx = self.word_ctx();
            parse_assign_rhs_word(rhs_bytes, span, &mut ctx)?
        };
        let mut combined: Vec<WordPart> =
            Vec::with_capacity(lhs_expr.parts.len() + rhs_expr.parts.len() + 1);
        combined.extend(lhs_expr.parts);
        combined.push(WordPart::Literal {
            bytes: SmallBytes::from_slice(if append { b"+=" } else { b"=" }),
            quoted: true,
        });
        combined.extend(rhs_expr.parts);

        let word = if combined
            .iter()
            .all(|p| matches!(p, WordPart::Literal { .. }))
        {
            let mut merged = Vec::new();
            for p in combined {
                if let WordPart::Literal { bytes, .. } = p {
                    merged.extend_from_slice(bytes.as_bytes());
                }
            }
            WordExpr::literal(merged, true)
        } else {
            let mut parts = SmallVec::new();
            parts.push(WordPart::DoubleQuoted(combined));
            WordExpr {
                parts,
                concat_override: None,
            }
        };
        Ok(Some(self.unit.alloc_word(word, span)))
    }

    fn parse_assign_target(
        &mut self,
        lhs: &[u8],
        span: Span,
    ) -> Result<Option<AssignTarget>, Diagnostic> {
        let posix_id = self.lexer.view().options.posix_identifiers;
        if let Some((name, raw)) = split_subscript(lhs) {
            if !is_valid_ident_with(name, posix_id) {
                return Ok(None);
            }
            let var = self.interner.intern(name);
            let index = {
                let start = name.len() as u32 + 1;
                let end = start + raw.len() as u32;
                let span = span.trim(start, span.len().saturating_sub(end));
                let mut ctx = self.word_ctx();
                let word = crate::param::parse_subscript_word(raw, false, span, &mut ctx)?;
                let word_id = ctx.unit.alloc_word(word, span);
                if osh_hir::HirUnit::subscript_is_operator_expr(raw)
                    && let Ok(arith) = crate::arith::parse_arith_expr(raw, span, &mut ctx)
                {
                    ctx.unit.subscript_ariths.push((word_id, arith));
                }
                word_id
            };
            Ok(Some(AssignTarget::Subscript { var, index }))
        } else if is_valid_assign_var(lhs, posix_id) {
            Ok(Some(AssignTarget::Var(self.interner.intern(lhs))))
        } else {
            Ok(None)
        }
    }

    pub(crate) fn parse_array_items(&mut self) -> Result<SmallVec<[ArrayInitItem; 4]>, Diagnostic> {
        let mut items = SmallVec::new();
        loop {
            self.skip_newlines()?;
            match self.peek(false)?.kind {
                TokenKind::Semi => {
                    let _ = self.next_tok(false)?;
                }
                TokenKind::RParen => {
                    self.next_tok(false)?;
                    return Ok(items);
                }
                TokenKind::LParen => {
                    let _lp = self.next_tok(false)?;
                    let (raw, span) = self.lexer.scan_word_after_lparen()?;
                    let w = self.alloc_word(raw.as_bytes(), span)?;
                    items.push(ArrayInitItem::Value(w));
                }
                TokenKind::Word(_) => {
                    let tok = self.next_tok(false)?;
                    let TokenKind::Word(raw) = tok.kind else {
                        unreachable!();
                    };
                    if let Some((key_raw, append, val_raw)) = split_keyed_array_item(raw.as_bytes())
                    {
                        let key_start = tok.span.start.saturating_add(1).min(tok.span.end);
                        let key_end = key_start
                            .saturating_add(key_raw.len() as u32)
                            .min(tok.span.end);
                        let key_span = Span::new(tok.span.source, key_start, key_end);
                        let sep_len: u32 = if append { 3 } else { 2 };
                        let val_start = key_end.saturating_add(sep_len).min(tok.span.end);
                        let val_span = Span::new(tok.span.source, val_start, tok.span.end);
                        let key_word = {
                            let mut ctx = self.word_ctx();
                            parse_word_no_glob(key_raw, key_span, &mut ctx)?
                        };
                        let key = self.unit.alloc_word(key_word, key_span);
                        let val_word = {
                            let mut ctx = self.word_ctx();
                            parse_assign_rhs_word(val_raw, val_span, &mut ctx)?
                        };
                        let value = self.unit.alloc_word(val_word, val_span);
                        items.push(ArrayInitItem::Keyed { key, value, append });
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

    #[expect(
        clippy::too_many_arguments,
        reason = "finalizes declaration builtin with parsed assigns, args, redirs, and flags"
    )]
    pub(crate) fn finalize_decl_array_assigns(
        &mut self,
        mut assigns: SmallVec<[Assignment; 2]>,
        args: SmallVec<[WordId; 4]>,
        redirs: SmallVec<[RedirId; 2]>,
        mut decl_array_assigns: SmallVec<[Assignment; 2]>,
        decl_has_non_flag_args: bool,
        decl_needs_predeclare: bool,
        decl_is_readonly: bool,
        start_span: Span,
    ) -> StmtId {
        if !decl_has_non_flag_args && assigns.is_empty() && !decl_needs_predeclare {
            return self.unit.alloc_stmt(
                Stmt::Simple(SimpleCmd {
                    assigns: decl_array_assigns,
                    args: SmallVec::new(),
                    redirs,
                }),
                start_span,
            );
        }
        if decl_needs_predeclare {
            let mut decl_args = args;
            for arr_a in &mut decl_array_assigns {
                if let AssignTarget::Var(sym) = arr_a.target
                    && let Some(name) = self.interner.try_resolve(sym).map(<[u8]>::to_vec)
                {
                    let wid = self
                        .unit
                        .alloc_word(WordExpr::literal(name, true), start_span);
                    decl_args.push(wid);
                }
                arr_a.scope = AssignScope::Default;
            }
            for a in &mut assigns {
                a.scope = AssignScope::EnvPrefix;
            }
            let decl_is_tied = self.decl_args_has_flag(&decl_args, b'T');
            if decl_is_readonly && !decl_is_tied {
                let mut pre_args: SmallVec<[WordId; 4]> = SmallVec::with_capacity(decl_args.len());
                for (i, &wid) in decl_args.iter().enumerate() {
                    if i == 0
                        && let Some(w) = self.unit.word(wid)
                        && w.0.parts.len() == 1
                        && let osh_hir::WordPart::Literal { bytes, .. } = &w.0.parts[0]
                        && bytes.as_bytes() == b"readonly"
                    {
                        pre_args.push(
                            self.unit.alloc_word(
                                WordExpr::literal(b"typeset".to_vec(), true),
                                start_span,
                            ),
                        );
                        continue;
                    }
                    if i > 0
                        && let Some(w) = self.unit.word(wid)
                        && w.0.parts.len() == 1
                        && let osh_hir::WordPart::Literal {
                            bytes,
                            quoted: false,
                        } = &w.0.parts[0]
                        && bytes.as_bytes().starts_with(b"-")
                        && bytes.as_bytes() != b"--"
                        && bytes.as_bytes().contains(&b'r')
                    {
                        let stripped: Vec<u8> = bytes
                            .as_bytes()
                            .iter()
                            .copied()
                            .filter(|&b| b != b'r')
                            .collect();
                        if stripped.len() > 1 {
                            pre_args.push(
                                self.unit
                                    .alloc_word(WordExpr::literal(stripped, false), start_span),
                            );
                        }
                        continue;
                    }
                    pre_args.push(wid);
                }
                let pre_stmt = self.unit.alloc_stmt(
                    Stmt::Simple(SimpleCmd {
                        assigns: assigns.clone(),
                        args: pre_args,
                        redirs: SmallVec::new(),
                    }),
                    start_span,
                );
                let array_stmt = self.unit.alloc_stmt(
                    Stmt::Simple(SimpleCmd {
                        assigns: decl_array_assigns,
                        args: SmallVec::new(),
                        redirs: SmallVec::new(),
                    }),
                    start_span,
                );
                let ro_stmt = self.unit.alloc_stmt(
                    Stmt::Simple(SimpleCmd {
                        assigns,
                        args: decl_args,
                        redirs,
                    }),
                    start_span,
                );
                let pre_and_arr = self.unit.alloc_stmt(
                    Stmt::List {
                        first: pre_stmt,
                        op: ListOp::And,
                        second: array_stmt,
                    },
                    start_span,
                );
                return self.unit.alloc_stmt(
                    Stmt::List {
                        first: pre_and_arr,
                        op: ListOp::And,
                        second: ro_stmt,
                    },
                    start_span,
                );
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
            return self.unit.alloc_stmt(
                Stmt::List {
                    first: decl_stmt,
                    op: ListOp::And,
                    second: array_stmt,
                },
                start_span,
            );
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
        self.unit.alloc_stmt(
            Stmt::List {
                first: array_stmt,
                op: ListOp::Seq,
                second: rest_stmt,
            },
            start_span,
        )
    }

    fn decl_args_has_flag(&self, decl_args: &[WordId], flag: u8) -> bool {
        for &wid in decl_args.iter().skip(1) {
            let Some(w) = self.unit.word(wid) else {
                continue;
            };
            if w.0.parts.len() != 1 {
                continue;
            }
            let osh_hir::WordPart::Literal {
                bytes,
                quoted: false,
            } = &w.0.parts[0]
            else {
                continue;
            };
            let raw = bytes.as_bytes();
            if raw == b"--" {
                break;
            }
            if raw.starts_with(b"-") && raw[1..].contains(&flag) {
                return true;
            }
        }
        false
    }
}

pub(crate) fn decl_builtin_base_scope(word: &[u8]) -> Option<AssignScope> {
    match word {
        b"local" | b"private" | b"typeset" | b"declare" => Some(AssignScope::Local),
        b"export" => Some(AssignScope::Export),
        b"readonly" => Some(AssignScope::Readonly),
        b"integer" => Some(AssignScope::Integer),
        b"float" => Some(AssignScope::Float),
        _ => None,
    }
}

pub(crate) fn is_decl_flag_arg(word: &[u8]) -> bool {
    word.len() >= 2 && matches!(word[0], b'-' | b'+')
}

pub(crate) fn update_decl_scope(scope: &mut AssignScope, flag_word: &[u8]) {
    if flag_word.first() != Some(&b'-') {
        return;
    }
    for &b in &flag_word[1..] {
        match b {
            b'A' => *scope = AssignScope::Assoc,
            b'g' if *scope != AssignScope::Assoc => *scope = AssignScope::Global,
            b'a' if *scope == AssignScope::Default => *scope = AssignScope::Array,
            b'x' if *scope == AssignScope::Default => *scope = AssignScope::Export,
            b'r' if *scope == AssignScope::Default => *scope = AssignScope::Readonly,
            _ => {}
        }
    }
}

#[inline]
fn is_valid_assign_var(bytes: &[u8], posix_id: bool) -> bool {
    is_valid_ident_with(bytes, posix_id)
        || (!bytes.is_empty() && bytes.iter().all(u8::is_ascii_digit))
}

fn is_valid_decl_assign_lhs(lhs: &[u8], posix_id: bool) -> bool {
    match split_subscript(lhs) {
        Some((name, _)) => is_valid_ident_with(name, posix_id),
        None => is_valid_assign_var(lhs, posix_id),
    }
}

fn split_assignment(bytes: &[u8]) -> Option<(&[u8], bool, &[u8])> {
    let mut bracket_depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'\\' if bracket_depth > 0 => {
                i += if i + 1 < bytes.len() { 2 } else { 1 };
                continue;
            }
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
        i += 1;
    }
    None
}

fn split_keyed_array_item(bytes: &[u8]) -> Option<(&[u8], bool, &[u8])> {
    if bytes.first() != Some(&b'[') {
        return None;
    }
    let end = crate::param::find_matching_bracket(bytes, 0)?;
    if bytes.get(end + 1) == Some(&b'=') {
        Some((&bytes[1..end], false, &bytes[end + 2..]))
    } else if bytes.get(end + 1) == Some(&b'+') && bytes.get(end + 2) == Some(&b'=') {
        Some((&bytes[1..end], true, &bytes[end + 3..]))
    } else {
        None
    }
}

pub(crate) fn is_standalone_bang_end(tok: &crate::lexer::Token, brace_depth: usize) -> bool {
    matches!(
        tok.kind,
        TokenKind::Semi
            | TokenKind::Newline
            | TokenKind::Eof
            | TokenKind::AndIf
            | TokenKind::OrIf
            | TokenKind::Amp
            | TokenKind::AmpBang
            | TokenKind::AmpPipe
            | TokenKind::RParen
            | TokenKind::DoubleSemi
            | TokenKind::SemiAmp
            | TokenKind::SemiPipe
            | TokenKind::DoubleSemiAmp
    ) || (brace_depth > 0 && tok.is_keyword(b"}"))
        || matches!(
            tok.unquoted_word(),
            Some(b"then" | b"elif" | b"else" | b"fi" | b"do" | b"done" | b"esac")
        )
}

pub(super) fn is_stray_closing_resword(bytes: &[u8]) -> bool {
    matches!(
        bytes,
        b"then" | b"elif" | b"else" | b"fi" | b"do" | b"done" | b"esac" | b"}" | b"end"
    )
}

impl ZshParser<'_, '_, '_, '_> {
    /// Skips whitespace, comments, and newlines (draining pending heredocs) without lexing
    /// the following non-newline token, so caller `LexMode` is never poisoned.
    pub(crate) fn skip_newlines(&mut self) -> Result<(), Diagnostic> {
        if self
            .take_peeked_if(|t| t.kind == TokenKind::Newline)
            .is_some()
        {
            self.drain_heredocs()?;
        } else if self.has_peeked() {
            return Ok(());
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

    pub(crate) fn skip_newlines_and_semis(&mut self) -> Result<(), Diagnostic> {
        if let Some(sep) =
            self.take_peeked_if(|t| matches!(t.kind, TokenKind::Newline | TokenKind::Semi))
        {
            if sep.kind == TokenKind::Newline {
                self.drain_heredocs()?;
            }
        } else if self.has_peeked() {
            return Ok(());
        }
        loop {
            self.lexer.skip_ws_and_comments();
            match self.lexer.peek_byte() {
                Some(b'\n') => {
                    let _ = self.lexer.bump_byte();
                    self.drain_heredocs()?;
                }
                Some(b';') if !matches!(self.lexer.peek_byte_n(1), Some(b';' | b'&' | b'|')) => {
                    let _ = self.lexer.bump_byte();
                }
                _ => break,
            }
        }
        Ok(())
    }

    pub(crate) fn expect_keyword(&mut self, kw: &[u8]) -> Result<crate::lexer::Token, Diagnostic> {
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
            let mut continued = false;
            let mut closed = false;
            while let Some((line, had_nl)) = self.lexer.read_heredoc_line_with_nl() {
                let effective = if !continued {
                    let stripped = if pending.strip_tabs {
                        let i = line.iter().take_while(|&&b| b == b'\t').count();
                        &line[i..]
                    } else {
                        line
                    };
                    if stripped == pending.delimiter.as_bytes() {
                        closed = true;
                        break;
                    }
                    stripped
                } else {
                    line
                };
                if !pending.quoted && had_nl {
                    let trailing_bs = effective.iter().rev().take_while(|&&b| b == b'\\').count();
                    if trailing_bs % 2 == 1 {
                        body_buf.extend_from_slice(&effective[..effective.len() - 1]);
                        continued = true;
                        continue;
                    }
                }
                body_buf.extend_from_slice(effective);
                if had_nl {
                    body_buf.push(b'\n');
                }
                continued = false;
            }
            if !closed {
                self.lexer.set_open_heredoc(pending.delimiter.clone());
            }
            let span = self
                .unit
                .redir(pending.redir_id)
                .map_or_else(|| self.lexer.current_span(), |r| r.1);
            let body = if pending.quoted {
                osh_hir::HereDocBody::Literal(SmallBytes::from(body_buf))
            } else {
                let word = {
                    let mut ctx = self.word_ctx();
                    crate::word::parse_heredoc_word(&body_buf, span, &mut ctx)?
                };
                let wid = self.unit.alloc_word(word, span);
                osh_hir::HereDocBody::Expanded(wid)
            };
            if let Some((redir, _)) = self.unit.redirs.get_mut(pending.redir_id.index()) {
                redir.kind = osh_hir::RedirKind::HereDoc {
                    strip_tabs: pending.strip_tabs,
                    delimiter: pending.delimiter.clone(),
                    body,
                };
            }
        }
        Ok(())
    }

    pub(crate) fn make_standalone_bang(&mut self, negated: bool, span: Span) -> osh_hir::StmtId {
        let val = i64::from(!negated);
        let aid = self.unit.alloc_arith(osh_hir::ArithExpr::Int(val), span);
        self.unit.alloc_stmt(
            osh_hir::Stmt::ArithCmd {
                expr: aid,
                redirs: SmallVec::new(),
            },
            span,
        )
    }
}

/// Formats a token for Zsh's `parse error near \`<tok>'` diagnostic.
pub(crate) fn token_display_near(tok: &crate::lexer::Token) -> std::borrow::Cow<'_, str> {
    use crate::lexer::TokenKind;
    use std::borrow::Cow;
    match &tok.kind {
        TokenKind::Word(b) => String::from_utf8_lossy(b.as_bytes()),
        TokenKind::IoNumber(fd) => Cow::Owned(fd.as_raw().to_string()),
        TokenKind::IoVar(v) => Cow::Owned(format!("{{{}}}", String::from_utf8_lossy(v.as_bytes()))),
        TokenKind::Newline | TokenKind::Eof => Cow::Borrowed("\\n"),
        TokenKind::Semi => Cow::Borrowed(";"),
        TokenKind::DoubleSemi => Cow::Borrowed(";;"),
        TokenKind::SemiAmp => Cow::Borrowed(";&"),
        TokenKind::SemiPipe => Cow::Borrowed(";|"),
        TokenKind::DoubleSemiAmp => Cow::Borrowed(";;&"),
        TokenKind::Amp => Cow::Borrowed("&"),
        TokenKind::AmpBang => Cow::Borrowed("&!"),
        TokenKind::AmpPipe => Cow::Borrowed("&|"),
        TokenKind::AndIf => Cow::Borrowed("&&"),
        TokenKind::Pipe => Cow::Borrowed("|"),
        TokenKind::OrIf => Cow::Borrowed("||"),
        TokenKind::PipeAmp => Cow::Borrowed("|&"),
        TokenKind::LParen => Cow::Borrowed("("),
        TokenKind::RParen => Cow::Borrowed(")"),
        TokenKind::ArithCmd(_) => Cow::Borrowed("(("),
        TokenKind::Less => Cow::Borrowed("<"),
        TokenKind::Greater => Cow::Borrowed(">"),
        TokenKind::DGreater => Cow::Borrowed(">>"),
        TokenKind::Clobber => Cow::Borrowed(">|"),
        TokenKind::AppendClobber => Cow::Borrowed(">>|"),
        TokenKind::LessGreat => Cow::Borrowed("<>"),
        TokenKind::LessAmp => Cow::Borrowed("<&"),
        TokenKind::GreatAmp => Cow::Borrowed(">&"),
        TokenKind::AmpGreat => Cow::Borrowed("&>"),
        TokenKind::AmpGreatClobber => Cow::Borrowed("&>|"),
        TokenKind::AmpDGreat => Cow::Borrowed("&>>"),
        TokenKind::AmpDGreatClobber => Cow::Borrowed("&>>|"),
        TokenKind::DLess => Cow::Borrowed("<<"),
        TokenKind::DLessDash => Cow::Borrowed("<<-"),
        TokenKind::TLess => Cow::Borrowed("<<<"),
    }
}
