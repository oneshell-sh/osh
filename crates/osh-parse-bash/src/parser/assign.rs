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
        reason = "finalizes declaration builtin with parsed assigns, args, redirs, and flags"
    )]
    pub(super) fn finalize_decl_array_assigns(
        &mut self,
        mut assigns: SmallVec<[Assignment; 2]>,
        args: SmallVec<[WordId; 4]>,
        redirs: SmallVec<[RedirId; 2]>,
        mut decl_array_assigns: SmallVec<[Assignment; 2]>,
        decl_has_other_args: bool,
        decl_needs_predeclare: bool,
        decl_is_readonly: bool,
        decl_flag_count: usize,
        start_span: Span,
    ) -> StmtId {
        if !decl_has_other_args && assigns.is_empty() && !decl_needs_predeclare {
            return self.unit.alloc_stmt(
                Stmt::Simple(SimpleCmd {
                    assigns: decl_array_assigns,
                    args: SmallVec::new(),
                    redirs,
                }),
                start_span,
            );
        }
        let mut array_name_words: SmallVec<[WordId; 2]> =
            SmallVec::with_capacity(decl_array_assigns.len());
        for arr_a in &mut decl_array_assigns {
            if let AssignTarget::Var(sym) = arr_a.target
                && let Some(name) = self.interner.try_resolve(sym).map(<[u8]>::to_vec)
            {
                let wid = self
                    .unit
                    .alloc_word(WordExpr::literal(name, true), start_span);
                array_name_words.push(wid);
            }
            arr_a.scope = AssignScope::Default;
        }
        for a in &mut assigns {
            a.scope = AssignScope::EnvPrefix;
        }
        let header_end = (1 + decl_flag_count).min(args.len());
        let body = if decl_is_readonly {
            // Restrict synthetic predeclaration strictly to the command, non-`r` option flags,
            // and literal array names so non-array operands (e.g. `b=$((++i))`) and prefix
            // assignments are evaluated exactly once in the final `ro_stmt`.
            let mut pre_args: SmallVec<[WordId; 4]> =
                SmallVec::with_capacity(header_end + array_name_words.len() + 1);
            for (i, &wid) in args[..header_end].iter().enumerate() {
                if i == 0
                    && let Some((w, _)) = self.unit.word(wid)
                    && w.parts.len() == 1
                    && let osh_hir::WordPart::Literal { bytes, .. } = &w.parts[0]
                    && bytes.as_bytes() == b"readonly"
                {
                    // `readonly` inside a function keeps global/existing scope (unlike `declare`),
                    // so predeclare with `declare -g`.
                    pre_args.push(
                        self.unit
                            .alloc_word(WordExpr::literal(b"declare".to_vec(), true), start_span),
                    );
                    pre_args.push(
                        self.unit
                            .alloc_word(WordExpr::literal(b"-g".to_vec(), false), start_span),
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
                        pre_args.push(
                            self.unit
                                .alloc_word(WordExpr::literal(stripped, false), start_span),
                        );
                    }
                    continue;
                }
                pre_args.push(wid);
            }
            pre_args.extend_from_slice(&array_name_words);

            let mut ro_args: SmallVec<[WordId; 4]> =
                SmallVec::with_capacity(args.len() + array_name_words.len());
            ro_args.extend_from_slice(&args[..header_end]);
            ro_args.extend_from_slice(&array_name_words);
            ro_args.extend_from_slice(&args[header_end..]);

            let pre_stmt = self.unit.alloc_stmt(
                Stmt::Simple(SimpleCmd {
                    assigns: SmallVec::new(),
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
                    args: ro_args,
                    redirs: SmallVec::new(),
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
            self.unit.alloc_stmt(
                Stmt::List {
                    first: pre_and_arr,
                    op: ListOp::And,
                    second: ro_stmt,
                },
                start_span,
            )
        } else {
            let mut pre_args: SmallVec<[WordId; 4]> =
                SmallVec::with_capacity(header_end + array_name_words.len());
            pre_args.extend_from_slice(&args[..header_end]);
            pre_args.extend_from_slice(&array_name_words);
            let has_rest = args.len() > header_end || !assigns.is_empty();
            let pre_stmt = self.unit.alloc_stmt(
                Stmt::Simple(SimpleCmd {
                    assigns: SmallVec::new(),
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
            let pre_and_arr = self.unit.alloc_stmt(
                Stmt::List {
                    first: pre_stmt,
                    op: ListOp::And,
                    second: array_stmt,
                },
                start_span,
            );
            if has_rest {
                let rest_stmt = self.unit.alloc_stmt(
                    Stmt::Simple(SimpleCmd {
                        assigns,
                        args,
                        redirs: SmallVec::new(),
                    }),
                    start_span,
                );
                self.unit.alloc_stmt(
                    Stmt::List {
                        first: pre_and_arr,
                        op: ListOp::And,
                        second: rest_stmt,
                    },
                    start_span,
                )
            } else {
                pre_and_arr
            }
        };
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
