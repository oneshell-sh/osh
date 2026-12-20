//! Parses what starts with `$` or `` ` ``.

use osh_core::{SmallBytes, Span};
use osh_hir::{CmdSubstMode, ParamExpand, ParamTarget, SpecialParam, WordPart};

use super::ansi_c::parse_ansi_c_quoted;
use super::{ParsedPart, WordCtx, WordSyntax, parse_double_quoted};
use crate::context::Diagnostic;
use crate::scan::{MultibyteEncoding, skip_backtick};

/// Parses the expansion whose `$` is at `pos`. A `$` that starts nothing is a literal.
///
/// # Errors
///
/// Returns a [`Diagnostic`] if the expansion is malformed.
pub fn parse_dollar_part<S: WordSyntax>(
    raw: &[u8],
    pos: usize,
    in_double: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_, S>,
) -> ParsedPart {
    if let Some(prefixed) = S::parse_prefixed_param(raw, pos, in_double, span, ctx) {
        return prefixed;
    }
    let start = pos + 1;
    let literal = WordPart::Literal {
        bytes: SmallBytes::from("$"),
        quoted: in_double,
    };
    let Some(&b) = raw.get(start) else {
        return Ok((literal, start));
    };
    let target = match b {
        b'\'' if !in_double => return parse_ansi_c_quoted(raw, pos, span, ctx),
        // `$"..."` is a string that the locale can translate.
        b'"' if !in_double && !S::ZSH && ctx.has_extensions() => {
            let (parts, end) = parse_double_quoted(raw, start, span, ctx)?;
            return Ok((WordPart::DoubleQuoted(parts), end));
        }
        b'{' => {
            let posix = !S::ZSH
                && (ctx.view.options.dialect == osh_core::DialectId::Posix
                    || ctx.view.options.posix_aliases);
            let end = S::SCAN
                .find_matching_param_brace_in(raw, start, in_double, posix)
                .ok_or_else(|| {
                    Diagnostic::unclosed(span, b'}', "unterminated '${...}' parameter expansion")
                })?;
            let body = &raw[start + 1..end];
            let part = if !S::ZSH
                && ctx.has_extensions()
                && matches!(body.first(), Some(b' ' | b'\t' | b'\n' | b'\r' | b'|'))
            {
                let (code, mode) = if let Some(rest) = body.strip_prefix(b"|") {
                    (rest, CmdSubstMode::FunsubReply)
                } else {
                    (body, CmdSubstMode::NoFork)
                };
                WordPart::CmdSubst {
                    body: ctx.parse_code(code, span)?,
                    mode,
                }
            } else {
                let mut param = S::parse_braced_param(body, in_double, span, ctx)?;
                param.braced = true;
                WordPart::Param(Box::new(param))
            };
            return Ok((part, end + 1));
        }
        b'[' if ctx.has_extensions() => {
            let end = S::SCAN
                .find_bracket_arith_end(raw, start + 1)
                .ok_or_else(|| {
                    Diagnostic::unclosed(span, b']', "unterminated '$[...]' arithmetic expansion")
                })?;
            let arith = S::parse_arith(&raw[start + 1..end], span, ctx)?;
            return Ok((WordPart::Arith(arith), end + 1));
        }
        b'(' => {
            if raw.get(start + 1) == Some(&b'(')
                && let Some(end) = S::SCAN.find_arith_end(raw, start + 2)
            {
                let arith = S::parse_arith(&raw[start + 2..end], span, ctx)?;
                return Ok((WordPart::Arith(arith), end + 2));
            }
            let end = S::SCAN
                .find_matching_paren_shell(raw, start)
                .ok_or_else(|| {
                    Diagnostic::unclosed(span, b')', "unterminated '$(...)' command substitution")
                })?;
            let body = ctx.parse_paren_code(&raw[start + 1..end], span)?;
            return Ok((
                WordPart::CmdSubst {
                    body,
                    mode: CmdSubstMode::DollarParen,
                },
                end + 1,
            ));
        }
        b'1'..=b'9' => ParamTarget::Positional(u32::from(b - b'0')),
        _ if let Some(special) = special_param(b) => {
            let target = ParamTarget::Special(special);
            if !matches!(b, b'@' | b'*' | b'0') {
                let param = ParamExpand::of(target);
                return Ok((WordPart::Param(Box::new(param)), start + 1));
            }
            target
        }
        _ => {
            let end = S::name_end(raw, start, ctx);
            if end == start {
                return Ok((literal, start));
            }
            let param = ParamExpand::named(ctx.interner.intern(&raw[start..end]));
            return finish_param(param, raw, end, in_double, span, ctx);
        }
    };
    finish_param(
        ParamExpand::of(target),
        raw,
        start + 1,
        in_double,
        span,
        ctx,
    )
}

/// Returns the special parameter that `b` names.
#[must_use]
pub const fn special_param(b: u8) -> Option<SpecialParam> {
    Some(match b {
        b'@' => SpecialParam::AllAt,
        b'*' => SpecialParam::AllStar,
        b'#' => SpecialParam::ArgCount,
        b'?' => SpecialParam::Status,
        b'-' => SpecialParam::Flags,
        b'$' => SpecialParam::Pid,
        b'!' => SpecialParam::LastBgPid,
        b'0' => SpecialParam::Arg0,
        _ => return None,
    })
}

fn finish_param<S: WordSyntax>(
    param: ParamExpand,
    raw: &[u8],
    end: usize,
    in_double: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_, S>,
) -> ParsedPart {
    let (param, end) = S::parse_unbraced_suffix(param, raw, end, in_double, span, ctx)?;
    Ok((WordPart::Param(Box::new(param)), end))
}

/// Parses the command substitution whose first `` ` `` is at `open`.
///
/// # Errors
///
/// Returns a [`Diagnostic`] if the code is malformed or has no end.
pub fn parse_backtick_part<S: WordSyntax>(
    raw: &[u8],
    open: usize,
    in_double: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_, S>,
) -> ParsedPart {
    let end = skip_backtick(raw, open).ok_or_else(|| {
        Diagnostic::unclosed(span, b'`', "unterminated backtick command substitution")
    })?;
    let mb = ctx.multibyte();
    let inner = &raw[open + 1..end - 1];
    let mut source = Vec::with_capacity(inner.len());
    let mut i = 0usize;
    while i < inner.len() {
        if mb != MultibyteEncoding::None && inner[i] >= 0x80 {
            let n = mb.char_len(inner, i);
            if n > 1 {
                source.extend_from_slice(&inner[i..i + n]);
                i += n;
                continue;
            }
        }
        let b = inner[i];
        if b == b'\\' {
            match inner.get(i + 1).copied() {
                Some(b'\n') => {
                    i += 2;
                    continue;
                }
                Some(next)
                    if matches!(next, b'$' | b'`' | b'\\') || (in_double && next == b'"') =>
                {
                    source.push(next);
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        source.push(b);
        i += 1;
    }
    let body = ctx.parse_code(&source, span)?;
    Ok((
        WordPart::CmdSubst {
            body,
            mode: CmdSubstMode::Backtick,
        },
        end,
    ))
}
