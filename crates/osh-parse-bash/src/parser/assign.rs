//! Assignment, declaration-builtin, and array-literal parsing helpers for [`BashParser`].

use osh_core::{SmallBytes, Span};
use osh_frontend::Diagnostic;
use osh_hir::{
    ArrayInitItem, AssignRhs, AssignScope, AssignTarget, Assignment, ListOp, RedirId, SimpleCmd,
    Stmt, StmtId, WordExpr, WordId, WordPart,
};
use smallvec::SmallVec;

use crate::lexer::TokenKind;
use crate::scan::is_valid_ident;
use crate::word::{parse_assign_rhs_word, parse_word_no_glob};

use super::BashParser;

/// Source-ordered operand on a declaration builtin (`declare`/`typeset`/`local`/`export`/`readonly`).
pub(super) enum DeclOperand {
    Word(WordId),
    Array(Assignment),
}

enum DeclStep {
    Builtin {
        assigns: SmallVec<[Assignment; 2]>,
        args: SmallVec<[WordId; 4]>,
    },
    ArrayAssign(Assignment),
}

impl BashParser<'_, '_, '_, '_> {
    pub(super) fn try_parse_assignment(
        &mut self,
        raw: &SmallBytes,
        span: Span,
    ) -> Result<Option<Assignment>, Diagnostic> {
        let Some((lhs, append, rhs_bytes)) = split_assignment(raw.as_bytes()) else {
            return Ok(None);
        };
        let Some(target) = self.parse_assign_target(lhs, span)? else {
            return Ok(None);
        };
        let next_is_attached_lparen = self.is_bash()
            && if self.has_peeked() {
                self.peek(false)?.kind == TokenKind::LParen
                    && self.peek(false)?.span.start == span.end
            } else {
                self.lexer.peek_byte() == Some(b'(')
            };
        let rhs = if rhs_bytes.is_empty() && next_is_attached_lparen {
            let _ = self.next_tok(false)?;
            AssignRhs::Array(self.parse_array_items()?)
        } else {
            let word = {
                let mut ctx = self.word_ctx();
                parse_assign_rhs_word(rhs_bytes, span, &mut ctx)?
            };
            AssignRhs::Scalar(self.unit.alloc_word(word, span))
        };
        Ok(Some(Assignment {
            scope: AssignScope::Default,
            target,
            append,
            rhs,
        }))
    }

    pub(super) fn try_parse_decl_array_assign(
        &mut self,
        raw: &SmallBytes,
        span: Span,
        scope: AssignScope,
    ) -> Result<Option<Assignment>, Diagnostic> {
        if !self.is_bash() {
            return Ok(None);
        }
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
        let _ = self.next_tok(false)?;
        let items = self.parse_array_items()?;
        Ok(Some(Assignment {
            scope,
            target,
            append,
            rhs: AssignRhs::Array(items),
        }))
    }

    pub(super) fn try_alloc_decl_scalar_word(
        &mut self,
        raw: &SmallBytes,
        span: Span,
    ) -> Result<Option<WordId>, Diagnostic> {
        let Some((lhs, append, rhs_bytes)) = split_assignment(raw.as_bytes()) else {
            return Ok(None);
        };
        let lhs_name = match lhs.iter().position(|&b| b == b'[') {
            Some(lb) if lhs.ends_with(b"]") => &lhs[..lb],
            Some(_) => return Ok(None),
            None => lhs,
        };
        if !is_valid_ident(lhs_name) {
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
        let mut parts = SmallVec::new();
        parts.push(WordPart::DoubleQuoted(combined));
        Ok(Some(self.unit.alloc_word(
            WordExpr {
                parts,
                concat_override: None,
            },
            span,
        )))
    }

    fn parse_assign_target(
        &mut self,
        lhs: &[u8],
        span: Span,
    ) -> Result<Option<AssignTarget>, Diagnostic> {
        if let Some(lb) = lhs.iter().position(|&b| b == b'[') {
            if !self.is_bash() || !lhs.ends_with(b"]") || !is_valid_ident(&lhs[..lb]) {
                return Ok(None);
            }
            let var = self.interner.intern(&lhs[..lb]);
            let index = {
                let mut ctx = self.word_ctx();
                let word = parse_word_no_glob(&lhs[lb + 1..lhs.len() - 1], span, &mut ctx)?;
                ctx.unit.alloc_word(word, span)
            };
            Ok(Some(AssignTarget::Subscript { var, index }))
        } else if is_valid_ident(lhs) {
            Ok(Some(AssignTarget::Var(self.interner.intern(lhs))))
        } else {
            Ok(None)
        }
    }

    fn parse_array_items(&mut self) -> Result<SmallVec<[ArrayInitItem; 4]>, Diagnostic> {
        let mut items = SmallVec::new();
        loop {
            self.skip_newlines()?;
            match self.peek(false)?.kind {
                TokenKind::RParen => {
                    let _ = self.next_tok(false)?;
                    return Ok(items);
                }
                TokenKind::Word(_) => {
                    let tok = self.next_tok(false)?;
                    let TokenKind::Word(raw) = tok.kind else {
                        unreachable!();
                    };
                    if let Some((key_raw, append, val_raw)) = split_keyed_array_item(raw.as_bytes())
                    {
                        let key_word = {
                            let mut ctx = self.word_ctx();
                            parse_word_no_glob(key_raw, tok.span, &mut ctx)?
                        };
                        let key = self.unit.alloc_word(key_word, tok.span);
                        let val_word = {
                            let mut ctx = self.word_ctx();
                            parse_assign_rhs_word(val_raw, tok.span, &mut ctx)?
                        };
                        let value = self.unit.alloc_word(val_word, tok.span);
                        items.push(ArrayInitItem::Keyed { key, value, append });
                    } else {
                        items.push(ArrayInitItem::Value(
                            self.alloc_word(raw.as_bytes(), tok.span)?,
                        ));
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

    #[allow(
        clippy::too_many_arguments,
        reason = "finalizes declaration builtin with parsed assigns, header, redirs, and ordered operands"
    )]
    pub(super) fn finalize_decl_array_assigns(
        &mut self,
        mut assigns: SmallVec<[Assignment; 2]>,
        header: SmallVec<[WordId; 4]>,
        redirs: SmallVec<[RedirId; 2]>,
        operands: SmallVec<[DeclOperand; 4]>,
        decl_has_other_args: bool,
        decl_needs_predeclare: bool,
        decl_is_readonly: bool,
        start_span: Span,
    ) -> StmtId {
        if !decl_has_other_args && assigns.is_empty() && !decl_needs_predeclare {
            let array_assigns: SmallVec<[Assignment; 2]> = operands
                .into_iter()
                .filter_map(|op| match op {
                    DeclOperand::Array(a) => Some(a),
                    DeclOperand::Word(_) => None,
                })
                .collect();
            return self.unit.alloc_stmt(
                Stmt::Simple(SimpleCmd {
                    assigns: array_assigns,
                    args: SmallVec::new(),
                    redirs,
                }),
                start_span,
            );
        }
        for a in &mut assigns {
            a.scope = AssignScope::EnvPrefix;
        }
        let non_ro_header = self.build_non_readonly_header(&header, decl_is_readonly, start_span);

        // Emit steps strictly in source operand order so mixed scalar/array side effects
        // execute left-to-right, every builtin step carries >=1 real operand (never triggering
        // operand-free variable listing), and `-r` is applied per array after population.
        let mut steps: Vec<DeclStep> = Vec::with_capacity(operands.len() * 3 + 1);
        let mut pending_words: SmallVec<[WordId; 4]> = SmallVec::new();
        let mut last_array_name: Option<WordId> = None;

        for op in operands {
            match op {
                DeclOperand::Word(wid) => pending_words.push(wid),
                DeclOperand::Array(mut arr_a) => {
                    if !pending_words.is_empty() {
                        let mut cmd_args = header.clone();
                        cmd_args.extend(pending_words.drain(..));
                        steps.push(DeclStep::Builtin {
                            assigns: SmallVec::new(),
                            args: cmd_args,
                        });
                    }
                    let name_wid = if let AssignTarget::Var(sym) = arr_a.target
                        && let Some(name) = self.interner.try_resolve(sym).map(<[u8]>::to_vec)
                    {
                        Some(
                            self.unit
                                .alloc_word(WordExpr::literal(name, true), start_span),
                        )
                    } else {
                        None
                    };
                    arr_a.scope = AssignScope::Default;
                    if let Some(wid) = name_wid {
                        last_array_name = Some(wid);
                        let mut pre_args = non_ro_header.clone();
                        pre_args.push(wid);
                        steps.push(DeclStep::Builtin {
                            assigns: SmallVec::new(),
                            args: pre_args,
                        });
                    }
                    steps.push(DeclStep::ArrayAssign(arr_a));
                    if decl_is_readonly && let Some(wid) = name_wid {
                        let mut ro_args = header.clone();
                        ro_args.push(wid);
                        steps.push(DeclStep::Builtin {
                            assigns: SmallVec::new(),
                            args: ro_args,
                        });
                    }
                }
            }
        }
        if !pending_words.is_empty() {
            let mut cmd_args = header.clone();
            cmd_args.extend(pending_words.drain(..));
            steps.push(DeclStep::Builtin {
                assigns: SmallVec::new(),
                args: cmd_args,
            });
        }

        // Attach prefix assignments (`X=$((++i))`) ONCE after all operand evaluations on a
        // builtin invocation that carries a real operand (never an operand-free `declare`).
        if !assigns.is_empty() {
            if let Some(DeclStep::Builtin { assigns: dst, .. }) = steps.last_mut() {
                *dst = assigns;
            } else if let Some(wid) = last_array_name {
                let mut tail_args = non_ro_header;
                tail_args.push(wid);
                steps.push(DeclStep::Builtin {
                    assigns,
                    args: tail_args,
                });
            }
        }

        let mut body: Option<StmtId> = None;
        for step in steps {
            let next_stmt = match step {
                DeclStep::Builtin { assigns, args } => self.unit.alloc_stmt(
                    Stmt::Simple(SimpleCmd {
                        assigns,
                        args,
                        redirs: SmallVec::new(),
                    }),
                    start_span,
                ),
                DeclStep::ArrayAssign(arr_a) => {
                    let mut arr_assigns = SmallVec::new();
                    arr_assigns.push(arr_a);
                    self.unit.alloc_stmt(
                        Stmt::Simple(SimpleCmd {
                            assigns: arr_assigns,
                            args: SmallVec::new(),
                            redirs: SmallVec::new(),
                        }),
                        start_span,
                    )
                }
            };
            body = Some(match body {
                None => next_stmt,
                Some(first) => self.unit.alloc_stmt(
                    Stmt::List {
                        first,
                        op: ListOp::And,
                        second: next_stmt,
                    },
                    start_span,
                ),
            });
        }
        let body = body.unwrap_or_else(|| {
            self.unit.alloc_stmt(
                Stmt::Simple(SimpleCmd {
                    assigns: SmallVec::new(),
                    args: SmallVec::new(),
                    redirs: SmallVec::new(),
                }),
                start_span,
            )
        });
        if redirs.is_empty() {
            body
        } else {
            // Apply redirections once around the entire lowered declaration so a failing
            // redirection aborts before any array or variable mutation occurs.
            self.unit.alloc_stmt(
                Stmt::Block {
                    body,
                    scope: osh_hir::BlockScopeKind::Shared,
                    redirs,
                },
                start_span,
            )
        }
    }

    fn build_non_readonly_header(
        &mut self,
        header: &[WordId],
        decl_is_readonly: bool,
        span: Span,
    ) -> SmallVec<[WordId; 4]> {
        if !decl_is_readonly {
            return header.iter().copied().collect();
        }
        let mut out: SmallVec<[WordId; 4]> = SmallVec::with_capacity(header.len() + 1);
        for (i, &wid) in header.iter().enumerate() {
            if i == 0
                && let Some((w, _)) = self.unit.word(wid)
                && w.parts.len() == 1
                && let osh_hir::WordPart::Literal { bytes, .. } = &w.parts[0]
                && bytes.as_bytes() == b"readonly"
            {
                // `readonly` inside a function keeps global/existing scope (unlike `declare`),
                // so predeclare with `declare -g`.
                out.push(
                    self.unit
                        .alloc_word(WordExpr::literal(b"declare".to_vec(), true), span),
                );
                out.push(
                    self.unit
                        .alloc_word(WordExpr::literal(b"-g".to_vec(), false), span),
                );
                continue;
            }
            if i > 0
                && let Some((w, _)) = self.unit.word(wid)
                && w.parts.len() == 1
                && let osh_hir::WordPart::Literal {
                    bytes,
                    quoted: false,
                } = &w.parts[0]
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
                    out.push(
                        self.unit
                            .alloc_word(WordExpr::literal(stripped, false), span),
                    );
                }
                continue;
            }
            out.push(wid);
        }
        out
    }
}

pub(super) fn split_assignment(bytes: &[u8]) -> Option<(&[u8], bool, &[u8])> {
    let mut bracket_depth = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'[' => bracket_depth += 1,
            b']' => bracket_depth = bracket_depth.saturating_sub(1),
            b'=' if bracket_depth == 0 => {
                if i == 0 {
                    return None;
                }
                if bytes[i - 1] == b'+' && i >= 2 {
                    return Some((&bytes[..i - 1], true, &bytes[i + 1..]));
                }
                return Some((&bytes[..i], false, &bytes[i + 1..]));
            }
            _ => {}
        }
    }
    None
}

fn split_keyed_array_item(bytes: &[u8]) -> Option<(&[u8], bool, &[u8])> {
    if !bytes.starts_with(b"[") {
        return None;
    }
    let mut depth = 0usize;
    let mut close = None;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(i);
                    break;
                }
            }
            _ => {}
        }
    }
    let rb = close?;
    let after = &bytes[rb + 1..];
    if let Some(val) = after.strip_prefix(b"+=") {
        Some((&bytes[1..rb], true, val))
    } else if let Some(val) = after.strip_prefix(b"=") {
        Some((&bytes[1..rb], false, val))
    } else {
        None
    }
}

pub(super) fn decl_builtin_base_scope(name: &[u8]) -> Option<AssignScope> {
    match name {
        b"declare" | b"typeset" => Some(AssignScope::Default),
        b"local" => Some(AssignScope::Local),
        b"export" => Some(AssignScope::Export),
        b"readonly" => Some(AssignScope::Readonly),
        _ => None,
    }
}

pub(super) fn update_decl_scope(cur: AssignScope, arg: &[u8]) -> Option<AssignScope> {
    if arg.len() < 2 || !matches!(arg[0], b'-' | b'+') || arg == b"--" {
        return None;
    }
    let mut scope = cur;
    for &c in &arg[1..] {
        if !c.is_ascii_alphabetic() {
            return None;
        }
        if arg[0] == b'-' {
            match c {
                b'A' => scope = AssignScope::Assoc,
                b'a' => scope = AssignScope::Array,
                b'g' => scope = AssignScope::Global,
                _ => {}
            }
        }
    }
    Some(scope)
}
