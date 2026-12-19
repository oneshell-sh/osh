//! Bash and POSIX arithmetic expressions.

mod lexer;
mod parser;

use osh_core::{SmallBytes, Span};
use osh_frontend::Diagnostic;
use osh_hir::{ArithExpr, ArithId};

use crate::word::{WordCtx, parse_arith_dynamic_word};
use parser::{Expansions, Parser};

/// Parses the expression of `((…))` or `$((…))`, where a syntax error is reported when the
/// expression is evaluated.
///
/// # Errors
///
/// Returns [`Diagnostic`] if an expansion in `input` is malformed.
pub(crate) fn parse_arith_deferred(
    input: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<ArithId, Diagnostic> {
    if needs_expansion(input) {
        return parse_unexpanded(input, span, ctx);
    }
    Ok(parse_expanded(input, span, ctx).unwrap_or_else(|err| {
        ctx.unit
            .alloc_arith(ArithExpr::Error(SmallBytes::from(err.message)), span)
    }))
}

/// Parses an arithmetic expression in source text.
///
/// # Errors
///
/// Returns [`Diagnostic`] if the expression or an expansion in it is malformed.
pub(crate) fn parse_arith_expr(
    input: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<ArithId, Diagnostic> {
    if needs_expansion(input) {
        parse_unexpanded(input, span, ctx)
    } else {
        parse_expanded(input, span, ctx)
    }
}

/// Parses an expression that has no expansions left.
///
/// # Errors
///
/// Returns [`Diagnostic`] on a syntax error.
pub(crate) fn parse_expanded(
    input: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<ArithId, Diagnostic> {
    Parser::new(input, span, ctx, Expansions::Done).parse()
}

/// Bash expands an expression like a double-quoted string and parses the resulting text, so the
/// value of `$a` in `$a*2` may contain operators. For the usual case of plain numbers the parse
/// is kept as well, which Tier-2 uses.
fn parse_unexpanded(
    input: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<ArithId, Diagnostic> {
    let word = parse_arith_dynamic_word(input, span, ctx)?;
    let word = ctx.unit.alloc_word(word, span);
    let dynamic = ctx.unit.alloc_arith(ArithExpr::Dynamic(word), span);
    if let Ok(fixed) = Parser::new(input, span, ctx, Expansions::Operands).parse() {
        ctx.unit.expanded_ariths.push((dynamic, fixed));
    }
    Ok(dynamic)
}

fn needs_expansion(text: &[u8]) -> bool {
    text.iter()
        .any(|b| matches!(b, b'$' | b'`' | b'"' | b'\'' | b'\\'))
}
