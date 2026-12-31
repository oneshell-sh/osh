//! The names and operators of `${name...}` that the dialects share.

use osh_core::{Interner, SmallBytes, Span};
use osh_hir::{
    CaseMode, ParamExpand, ParamOp, ParamTarget, ReplaceMode, SpecialParam, TrimSide, WordExpr,
    WordId, WordPart,
};

use super::builder::WordBuilder;
use super::{
    WordCtx, WordSyntax, parse_backtick_part, parse_dollar_part, parse_double_quoted,
    parse_single_quoted, parse_word_expr, parse_word_pattern, special_param,
};
use crate::context::{Diagnostic, DiagnosticKind};
use crate::scan::MultibyteEncoding;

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
        if S::ZSH {
            for (operator, mode) in [
                (b"//#%".as_slice(), ReplaceMode::Whole),
                (b"/#%", ReplaceMode::Whole),
                (b"//#", ReplaceMode::Prefix),
                (b"//%", ReplaceMode::Suffix),
            ] {
                if let Some(rest) = source.strip_prefix(operator) {
                    return parse_replace_op(mode, rest, in_double, span, ctx);
                }
            }
        }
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
    // Bash reads a `'` in the pattern as a quote even if the expansion is in double quotes,
    // and in `${var/pat/repl}` or `${var//pat/repl}` a leading `/` starts the pattern.
    let (pattern, replacement) = if !S::ZSH
        && matches!(mode, ReplaceMode::First | ReplaceMode::All)
        && source.starts_with(b"/")
    {
        let (rest_pat, repl) = S::SCAN.split_replacement(&source[1..], false);
        (&source[..1 + rest_pat.len()], repl)
    } else {
        S::SCAN.split_replacement(source, in_double && S::ZSH)
    };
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
        match parse_dquoted_param_subword(raw, false, span, ctx) {
            Ok(w) => w,
            Err(diag) if !S::ZSH && matches!(diag.kind, DiagnosticKind::Unclosed(_)) => {
                let mut w = WordExpr::new();
                w.parts.push(WordPart::Param(Box::new(bad_subst_param(
                    SmallBytes::from(diag.message),
                    ctx.interner,
                ))));
                w
            }
            Err(diag) => return Err(diag),
        }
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

/// Parses a word in a `${...}` that is in double quotes, such as that of `"${x:-word}"`.
///
/// In a pattern, quotes make glob operators ordinary characters. Elsewhere a `'` is an ordinary
/// character.
///
/// # Errors
///
/// Returns a [`Diagnostic`] if a quote or an expansion in the word is malformed.
pub fn parse_dquoted_param_subword<S: WordSyntax>(
    raw: &[u8],
    is_pattern: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_, S>,
) -> Result<WordExpr, Diagnostic> {
    parse_dquoted_subword(raw, is_pattern, false, span, ctx)
}

fn parse_dquoted_subword<S: WordSyntax>(
    raw: &[u8],
    is_pattern: bool,
    is_replacement: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_, S>,
) -> Result<WordExpr, Diagnostic> {
    // An unquoted `&` in a replacement stands for the match.
    let mut out = WordBuilder::new(!is_pattern && !is_replacement);
    let mb = ctx.multibyte();
    let mut pos = 0usize;
    while pos < raw.len() {
        if mb != MultibyteEncoding::None && raw[pos] >= 0x80 {
            let n = mb.char_len(raw, pos);
            if n > 1 {
                out.bytes(&raw[pos..pos + n]);
                pos += n;
                continue;
            }
        }
        let next = raw.get(pos + 1).copied();
        match raw[pos] {
            b'"' => {
                let (parts, end) = if !S::ZSH && !is_pattern && !is_replacement {
                    parse_dquoted_param_inner_quoted(raw, pos, span, ctx)?
                } else {
                    parse_double_quoted(raw, pos, span, ctx)?
                };
                out.push(WordPart::DoubleQuoted(parts));
                pos = end;
            }
            b'\''
                if (is_pattern || is_replacement)
                    && crate::scan::skip_single_quoted(raw, pos).is_some() =>
            {
                let (bytes, end) = parse_single_quoted(raw, pos, ctx.view.options.rc_quotes, span)?;
                out.push_quoted(bytes);
                pos = end;
            }
            b'\\'
                if (is_pattern || is_replacement)
                    && let Some(escaped) = next =>
            {
                let n = if mb != MultibyteEncoding::None && escaped >= 0x80 {
                    mb.char_len(raw, pos + 1)
                } else {
                    1
                };
                out.push_quoted(SmallBytes::from_slice(&raw[pos + 1..pos + 1 + n]));
                pos += 1 + n;
            }
            b'\\'
                if !is_pattern
                    && !is_replacement
                    && let Some(escaped @ (b'"' | b'\\' | b'$' | b'`' | b'}')) = next =>
            {
                out.byte(escaped);
                pos += 2;
            }
            b'$' => {
                let in_double = !((is_pattern || (!S::ZSH && !ctx.in_heredoc))
                    && matches!(next, Some(b'\'' | b'"')));
                let (part, end) = parse_dollar_part(raw, pos, in_double, span, ctx)?;
                out.push(part);
                pos = end;
            }
            b'`' => {
                let (part, end) = parse_backtick_part(raw, pos, true, span, ctx)?;
                out.push(part);
                pos = end;
            }
            other => {
                out.byte(other);
                pos += 1;
            }
        }
    }
    Ok(out.into_word())
}

/// Parses `"..."` inside double-quoted Bash/POSIX parameter expansion (`"${v:+"\p"}"`).
fn parse_dquoted_param_inner_quoted<S: WordSyntax>(
    raw: &[u8],
    open: usize,
    span: Span,
    ctx: &mut WordCtx<'_, '_, S>,
) -> Result<(Vec<WordPart>, usize), Diagnostic> {
    let mut out = WordBuilder::new(true);
    let mb = ctx.multibyte();
    let mut pos = open + 1;
    while pos < raw.len() {
        if mb != MultibyteEncoding::None && raw[pos] >= 0x80 {
            let n = mb.char_len(raw, pos);
            if n > 1 {
                out.bytes(&raw[pos..pos + n]);
                pos += n;
                continue;
            }
        }
        match raw[pos] {
            b'\\' => match raw.get(pos + 1) {
                Some(b'\n') => pos += 2,
                Some(&b) => {
                    let n = if mb != MultibyteEncoding::None && b >= 0x80 {
                        mb.char_len(raw, pos + 1)
                    } else {
                        1
                    };
                    out.bytes(&raw[pos + 1..pos + 1 + n]);
                    pos += 1 + n;
                }
                None => {
                    out.byte(b'\\');
                    pos += 1;
                }
            },
            b'$' => match parse_dollar_part(raw, pos, true, span, ctx) {
                Ok((part, end)) => {
                    out.push(part);
                    pos = end;
                }
                Err(diag)
                    if !S::ZSH
                        && ctx.in_heredoc
                        && matches!(diag.kind, DiagnosticKind::Unclosed(_)) =>
                {
                    let bad = bad_subst_param(SmallBytes::from(diag.message), ctx.interner);
                    out.push(WordPart::Param(Box::new(bad)));
                    pos = raw.len();
                }
                Err(diag) => return Err(diag),
            },
            b'`' => {
                let (part, end) = parse_backtick_part(raw, pos, true, span, ctx)?;
                out.push(part);
                pos = end;
            }
            b'"' => return Ok((out.into_parts().into_vec(), pos + 1)),
            b => {
                out.byte(b);
                pos += 1;
            }
        }
    }
    Ok((out.into_parts().into_vec(), pos))
}
