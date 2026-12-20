//! Parses assignments and array literals.

use osh_core::{DialectId, SmallBytes, Span};
use osh_hir::{
    ArrayInitItem, AssignRhs, AssignScope, AssignTarget, Assignment, HirUnit, WordExpr, WordId,
    WordPart,
};
use smallvec::{SmallVec, smallvec};

use super::Grammar;
use crate::context::Diagnostic;
use crate::scan::{AssignText, Scanner};
use crate::token::TokenKind;
use crate::word::{
    WordSyntax, parse_assign_rhs_word, parse_word_expr, parse_word_no_glob, unexpected,
};

/// Parsing of assignments, for every [`Grammar`].
pub trait AssignGrammar<'src: 'c, 'view, 'c>: Grammar<'src, 'view, 'c> {
    /// Parses `raw` as an assignment, with the array literal after it, if any.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if the subscript or the value is malformed.
    fn parse_assignment(
        &mut self,
        raw: &[u8],
        span: Span,
    ) -> Result<Option<Assignment>, Diagnostic> {
        if let Some(assignment) = self.parse_array_assignment(raw, span, AssignScope::Default)? {
            return Ok(Some(assignment));
        }
        let Some(text) = self.split_assignment(raw) else {
            return Ok(None);
        };
        let target = self.parse_assign_target(&text, span)?;
        let span = span.trim((raw.len() - text.value.len()) as u32, 0);
        let ctx = &mut self.word_ctx();
        // `MAGIC_EQUAL_SUBST` and `GLOB_ASSIGN` need all expansions of a Zsh value.
        let word = if Self::Syntax::ZSH {
            parse_word_expr(text.value, span, ctx)?
        } else {
            parse_assign_rhs_word(text.value, span, ctx)?
        };
        Ok(Some(Assignment {
            scope: AssignScope::Default,
            target,
            append: text.append,
            rhs: AssignRhs::Scalar(ctx.add_word(word, text.value, span)),
        }))
    }

    /// Parses `raw` as an assignment if it ends with `=` and an array literal follows it.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if the subscript or an item is malformed.
    fn parse_array_assignment(
        &mut self,
        raw: &[u8],
        span: Span,
        scope: AssignScope,
    ) -> Result<Option<Assignment>, Diagnostic> {
        if !raw.ends_with(b"=") || !self.is_array_ahead() {
            return Ok(None);
        }
        let Some(text) = self.split_assignment(raw).filter(|t| t.value.is_empty()) else {
            return Ok(None);
        };
        let target = self.parse_assign_target(&text, span)?;
        self.input().skip(1);
        let outer = std::mem::replace(&mut self.input().in_array_items, true);
        let items = self.parse_array_items(span);
        self.input().in_array_items = outer;
        Ok(Some(Assignment {
            scope,
            target,
            append: text.append,
            rhs: AssignRhs::Array(items?.into_vec()),
        }))
    }

    /// Parses `raw` as an assignment that stays an argument, as for `export name=value`.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if an expansion is malformed.
    fn parse_assignment_arg(
        &mut self,
        raw: &[u8],
        span: Span,
    ) -> Result<Option<WordId>, Diagnostic> {
        let Some(text) = self.split_assignment(raw) else {
            return Ok(None);
        };
        let value = text.value;
        let operator = if text.append { &b"+="[..] } else { b"=" };
        let target = &raw[..raw.len() - value.len() - operator.len()];
        let ctx = &mut self.word_ctx();
        let mut parts = parse_word_no_glob(target, span, ctx)?.parts.into_vec();
        parts.push(WordPart::Literal {
            bytes: SmallBytes::from_slice(operator),
            quoted: true,
        });
        parts.extend(parse_assign_rhs_word(value, span, ctx)?.parts);
        let mut text = Vec::new();
        let is_literal = parts.iter().all(|part| match part {
            WordPart::Literal { bytes, .. } => {
                text.extend_from_slice(bytes.as_bytes());
                true
            }
            _ => false,
        });
        let word = if is_literal {
            WordExpr::literal(text, true)
        } else {
            WordExpr {
                parts: smallvec![WordPart::DoubleQuoted(parts)],
                concat_override: None,
            }
        };
        Ok(Some(ctx.add_word(word, raw, span)))
    }

    /// Splits `raw` if its name can be assigned to.
    fn split_assignment<'t>(&mut self, raw: &'t [u8]) -> Option<AssignText<'t>> {
        let text = Scanner::split_assignment(Self::Syntax::SCAN, raw)?;
        let ctx = self.word_ctx();
        let has_arrays = ctx.view.options.dialect != DialectId::Posix;
        let is_name =
            !text.name.is_empty() && Self::Syntax::name_end(text.name, 0, &ctx) == text.name.len();
        let is_positional = Self::Syntax::ZSH && text.name.iter().all(u8::is_ascii_digit);
        let is_valid = match text.subscript {
            Some(_) => is_name && has_arrays,
            None => is_name || (is_positional && !text.name.is_empty()),
        };
        is_valid.then_some(text)
    }

    /// Returns `true` if an array literal starts right after the word that was read last.
    fn is_array_ahead(&mut self) -> bool {
        debug_assert!(!self.has_peeked(), "the token after the word has been read");
        let has_arrays =
            Self::Syntax::ZSH || self.word_ctx().view.options.dialect != DialectId::Posix;
        if !has_arrays || self.input().peek_raw() != Some(b'(') {
            return false;
        }
        if Self::Syntax::ZSH {
            return true;
        }
        self.input().is_complete_array_literal_ahead()
    }

    /// Parses the name and the subscript of an assignment whose word is at `span`.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if an expansion in the subscript is malformed.
    fn parse_assign_target(
        &mut self,
        text: &AssignText<'_>,
        span: Span,
    ) -> Result<AssignTarget, Diagnostic> {
        let ctx = &mut self.word_ctx();
        let var = ctx.interner.intern(text.name);
        let Some(raw) = text.subscript else {
            return Ok(AssignTarget::Var(var));
        };
        let span = part_span(span, text.name.len() + 1, raw);
        let word = Self::Syntax::parse_assign_subscript(raw, span, ctx)?;
        let index = ctx.add_word(word, raw, span);
        if HirUnit::subscript_is_operator_expr(raw)
            && let Ok(arith) = Self::Syntax::parse_strict_arith(raw, span, ctx)
        {
            ctx.unit.subscript_ariths.push((index, arith));
        }
        Ok(AssignTarget::Subscript { var, index })
    }

    /// Parses the items of an array literal after its `(`, and the `)`.
    ///
    /// # Errors
    ///
    /// Returns a [`Diagnostic`] if an item is malformed or the `)` is missing.
    fn parse_array_items(
        &mut self,
        open_span: Span,
    ) -> Result<SmallVec<[ArrayInitItem; 4]>, Diagnostic> {
        let mut items = SmallVec::new();
        loop {
            self.skip_newlines()?;
            let token = match self.peek(false)?.kind {
                TokenKind::Word(_) => self.next_tok(false)?,
                TokenKind::Semi if Self::Syntax::ZSH => {
                    self.next_tok(false)?;
                    continue;
                }
                TokenKind::RParen => {
                    self.next_tok(false)?;
                    return Ok(items);
                }
                _ => {
                    let bad = self.peek(false)?;
                    let message = "expected array element or ')' in array literal";
                    if bad.kind == TokenKind::Eof {
                        return Err(Diagnostic::unclosed(open_span, b')', message));
                    }
                    return Err(Diagnostic {
                        discards_line: true,
                        ..unexpected::<Self::Syntax>(bad, message)
                    });
                }
            };
            let TokenKind::Word(raw) = token.kind else {
                continue;
            };
            let raw = raw.as_bytes();
            let keyed = Scanner::split_assignment(Self::Syntax::SCAN, raw)
                .filter(|text| text.name.is_empty());
            let Some((key, text)) = keyed.and_then(|text| Some((text.subscript?, text))) else {
                items.push(ArrayInitItem::Value(self.alloc_word(raw, token.span)?));
                continue;
            };
            let key_span = part_span(token.span, 1, key);
            let value_span = token.span.trim((raw.len() - text.value.len()) as u32, 0);
            let ctx = &mut self.word_ctx();
            let key_word = parse_word_no_glob(key, key_span, ctx)?;
            let value = parse_assign_rhs_word(text.value, value_span, ctx)?;
            items.push(ArrayInitItem::Keyed {
                key: ctx.add_word(key_word, key, key_span),
                value: ctx.add_word(value, text.value, value_span),
                append: text.append,
            });
        }
    }
}

impl<'src: 'c, 'view, 'c, G: Grammar<'src, 'view, 'c>> AssignGrammar<'src, 'view, 'c> for G {}

/// Returns the span of `part`, which is `offset` bytes into the word at `span`.
const fn part_span(span: Span, offset: usize, part: &[u8]) -> Span {
    let end = offset + part.len();
    span.trim(offset as u32, span.len().saturating_sub(end as u32))
}
