//! The names and operators of `${name...}` that the dialects share.

use osh_core::{Interner, SmallBytes, Span};
use osh_hir::{
    CaseMode, ParamExpand, ParamOp, ParamTarget, ReplaceMode, SpecialParam, TrimSide, WordId,
};

use super::{
    WordCtx, WordSyntax, parse_dquoted_param_subword, parse_dquoted_subword, parse_word_expr,
    parse_word_pattern, special_param,
};
use crate::context::Diagnostic;

/// Returns an expansion that fails with `message` when it is evaluated.
pub fn bad_subst_param(message: SmallBytes, interner: &mut Interner) -> ParamExpand {
    ParamExpand {
        op: ParamOp::BadSubst(message),
        ..ParamExpand::named(interner.intern(b""))
    }
}

/// Returns `true` if `b` can start the name in `${...}`.
#[must_use]
pub const fn is_param_start(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$' | b'@' | b'*' | b'#' | b'?' | b'-' | b'!')
}

/// Parses the name at `pos`: a variable, a positional parameter or a special parameter.
///
/// # Errors
///
/// Returns a [`Diagnostic`] if no name starts there.
pub fn parse_param_name<S: WordSyntax>(
    body: &[u8],
    pos: &mut usize,
    span: Span,
    ctx: &mut WordCtx<'_, '_, S>,
) -> Result<ParamTarget, Diagnostic> {
    let start = *pos;
    let Some(&b) = body.get(start) else {
        return Err(Diagnostic::new(span, "missing parameter name in '${...}'"));
    };
    let name_end = S::name_end(body, start, ctx);
    if name_end > start {
        *pos = name_end;
        let name = ctx.interner.intern(&body[start..name_end]);
        return Ok(ParamTarget::Named(name));
    }
    if b.is_ascii_digit() {
        let digits = body[start..].iter().take_while(|b| b.is_ascii_digit());
        *pos = start + digits.count();
        let number = std::str::from_utf8(&body[start..*pos])
            .ok()
            .and_then(|digits| digits.parse().ok())
            .ok_or_else(|| Diagnostic::new(span, "invalid positional parameter index"))?;
        return Ok(match number {
            0 => ParamTarget::Special(SpecialParam::Arg0),
            number => ParamTarget::Positional(number),
        });
    }
    let Some(special) = special_param(b) else {
        let message = format!("bad substitution: unexpected '{}'", char::from(b));
        return Err(Diagnostic::new(span, message));
    };
    *pos += 1;
    Ok(ParamTarget::Special(special))
}

/// Parses the operator that follows the name in `${...}`, without `:offset`.
///
/// # Errors
///
/// Returns a [`Diagnostic`] if the word of the operator is malformed.
pub fn parse_param_op<S: WordSyntax>(
    source: &[u8],
    in_double: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_, S>,
) -> Result<ParamOp, Diagnostic> {
    let unary = source.strip_prefix(b":").unwrap_or(source);
    let colon_null = unary.len() != source.len();
    if let Some((&operator @ (b'-' | b'=' | b'?' | b'+'), word)) = unary.split_first() {
        if operator == b'?' && word.is_empty() {
            return Ok(ParamOp::ErrorIfUnset {
                colon_null,
                msg: None,
            });
        }
        let word = alloc_subword(word, in_double, span, ctx)?;
        return Ok(match operator {
            b'-' => ParamOp::Default { colon_null, word },
            b'=' => ParamOp::AssignDefault { colon_null, word },
            b'+' => ParamOp::Alternate { colon_null, word },
            _ => ParamOp::ErrorIfUnset {
                colon_null,
                msg: Some(word),
            },
        });
    }
    for (operator, side, longest) in [
        (b"##".as_slice(), TrimSide::Prefix, true),
        (b"#", TrimSide::Prefix, false),
        (b"%%", TrimSide::Suffix, true),
        (b"%", TrimSide::Suffix, false),
    ] {
        if let Some(pattern) = source.strip_prefix(operator) {
            return Ok(ParamOp::Trim {
                side,
                longest,
                pattern: alloc_pattern_subword(pattern, in_double, span, ctx)?,
            });
        }
    }
    if ctx.has_extensions() {
        for (operator, mode) in [
            (b"//".as_slice(), ReplaceMode::All),
            (b"/#", ReplaceMode::Prefix),
            (b"/%", ReplaceMode::Suffix),
            (b"/", ReplaceMode::First),
            // Zsh has these two. In Bash a `:` there starts an offset.
            (b"://", ReplaceMode::Whole),
            (b":/", ReplaceMode::Whole),
        ] {
            if let Some(rest) = source.strip_prefix(operator) {
                return parse_replace_op(mode, rest, in_double, span, ctx);
            }
        }
        for (operator, mode) in [
            (b"^^".as_slice(), CaseMode::UpperAll),
            (b"^", CaseMode::UpperFirst),
            (b",,", CaseMode::LowerAll),
            (b",", CaseMode::LowerFirst),
            (b"~~", CaseMode::ToggleAll),
            (b"~", CaseMode::ToggleFirst),
        ] {
            if let Some(pattern) = source.strip_prefix(operator)
                && !(S::ZSH && operator[0] == b'~')
            {
                let pattern = (!pattern.is_empty())
                    .then(|| alloc_pattern_subword(pattern, in_double, span, ctx))
                    .transpose()?;
                return Ok(ParamOp::CaseMod { mode, pattern });
            }
        }
    }
    Ok(ParamOp::BadSubst(SmallBytes::from_slice(
        b"bad substitution",
    )))
}

fn parse_replace_op<S: WordSyntax>(
    mode: ReplaceMode,
    source: &[u8],
    in_double: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_, S>,
) -> Result<ParamOp, Diagnostic> {
    // Bash reads a `'` in the pattern as a quote even if the expansion is in double quotes.
    let (pattern, replacement) = S::SCAN.split_replacement(source, in_double && S::ZSH);
    let pattern = alloc_pattern_subword(pattern, in_double, span, ctx)?;
    let replacement = if in_double && !S::ZSH {
        let word = parse_dquoted_subword(replacement, false, true, span, ctx)?;
        ctx.unit.alloc_word(word, span)
    } else {
        alloc_subword(replacement, in_double, span, ctx)?
    };
    Ok(ParamOp::Replace {
        mode,
        pattern,
        replacement,
    })
}

/// Parses the word of an operator such as `:-` and adds it to the unit.
///
/// # Errors
///
/// Returns a [`Diagnostic`] if the word is malformed.
pub fn alloc_subword<S: WordSyntax>(
    raw: &[u8],
    in_double: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_, S>,
) -> Result<WordId, Diagnostic> {
    let word = if in_double {
        parse_dquoted_param_subword(raw, false, span, ctx)?
    } else {
        parse_word_expr(raw, span, ctx)?
    };
    Ok(ctx.unit.alloc_word(word, span))
}

/// Parses the pattern of an operator such as `#` and adds it to the unit.
///
/// # Errors
///
/// Returns a [`Diagnostic`] if the pattern is malformed.
pub fn alloc_pattern_subword<S: WordSyntax>(
    raw: &[u8],
    in_double: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_, S>,
) -> Result<WordId, Diagnostic> {
    let word = if in_double {
        parse_dquoted_param_subword(raw, true, span, ctx)?
    } else {
        parse_word_pattern(raw, span, ctx)?
    };
    Ok(ctx.unit.alloc_word(word, span))
}
