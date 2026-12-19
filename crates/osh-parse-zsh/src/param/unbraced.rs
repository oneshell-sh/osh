use osh_core::{Interner, SmallBytes, Span};
use osh_frontend::Diagnostic;
use osh_hir::{ParamExpand, ParamOp, ParamTarget, SpecialParam, WordPart};

use super::{find_matching_bracket, parse_subscript, parse_unbraced_modifiers};
use crate::arith::parse_arith_expr;
use crate::word::{WordCtx, parse_word_expr, skip_double_quoted, skip_single_quoted};

pub(crate) fn has_unbraced_zsh_prefixed_param(
    raw: &[u8],
    start: usize,
    is_posix: bool,
    posix_identifiers: bool,
) -> bool {
    let mut i = start;
    let mut saw_prefix = false;
    while let Some(&b) = raw.get(i) {
        match b {
            b'+' => {
                saw_prefix = true;
                i += 1;
            }
            b'=' | b'~' | b'^' => {
                saw_prefix = true;
                i += 1;
                if raw.get(i) == Some(&b) {
                    i += 1;
                }
            }
            b'#' => {
                saw_prefix = true;
                i += 1;
            }
            _ => break,
        }
    }
    if crate::lexer::scan_ident_end(raw, i, posix_identifiers) > i {
        return !is_posix || raw[start] != b'#';
    }
    match raw.get(i).copied() {
        Some(b) if b.is_ascii_digit() => !is_posix || raw[start] != b'#',
        Some(b'*' | b'@') if saw_prefix && !is_posix => true,
        _ => false,
    }
}

pub(crate) fn parse_unbraced_zsh_prefixed_param(
    raw: &[u8],
    start: usize,
    in_double: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<(WordPart, usize), Diagnostic> {
    let mut i = start;
    let mut exists_test = false;
    let mut split_override = None;
    let mut glob_override = None;
    let mut rc_expand_override = None;
    let mut prefix_len = false;

    while let Some(&b) = raw.get(i) {
        match b {
            b'+' => {
                exists_test = true;
                i += 1;
            }
            b'=' => {
                i += 1;
                if raw.get(i) == Some(&b'=') {
                    i += 1;
                    split_override = Some(false);
                } else {
                    split_override = Some(true);
                }
            }
            b'~' => {
                i += 1;
                if raw.get(i) == Some(&b'~') {
                    i += 1;
                    glob_override = Some(false);
                } else {
                    glob_override = Some(true);
                }
            }
            b'^' => {
                i += 1;
                if raw.get(i) == Some(&b'^') {
                    i += 1;
                    rc_expand_override = Some(false);
                } else {
                    rc_expand_override = Some(true);
                }
            }
            b'#' => {
                prefix_len = true;
                i += 1;
            }
            _ => break,
        }
    }

    let (target, end) = match raw[i] {
        b'*' => (ParamTarget::Special(SpecialParam::AllStar), i + 1),
        b'@' => (ParamTarget::Special(SpecialParam::AllAt), i + 1),
        b if b.is_ascii_digit() => {
            let num_start = i;
            while i < raw.len() && raw[i].is_ascii_digit() {
                i += 1;
            }
            let n = std::str::from_utf8(&raw[num_start..i])
                .ok()
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0);
            if n == 0 {
                (ParamTarget::Special(SpecialParam::Arg0), i)
            } else {
                (ParamTarget::Positional(n), i)
            }
        }
        _ => {
            let end_id = crate::lexer::scan_ident_end(raw, i, ctx.view.options.posix_identifiers);
            let sym = ctx.interner.intern(&raw[i..end_id]);
            (ParamTarget::Named(sym), end_id)
        }
    };

    let param = ParamExpand {
        op: if prefix_len {
            ParamOp::Length
        } else {
            ParamOp::None
        },
        split_override,
        glob_override,
        rc_expand_override,
        exists_test,
        ..ParamExpand::of(target)
    };
    let (param, next) = attach_unbraced_subscripts(param, raw, end, in_double, span, ctx)?;
    Ok((WordPart::Param(Box::new(param)), next))
}

pub(crate) fn attach_unbraced_subscripts(
    mut param: ParamExpand,
    raw: &[u8],
    mut pos: usize,
    in_double: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<(ParamExpand, usize), Diagnostic> {
    while raw.get(pos) == Some(&b'[') {
        let Some(end) = find_matching_bracket(raw, pos) else {
            break;
        };
        let next_sub = parse_subscript(&raw[pos + 1..end], in_double, span, ctx)?;
        if param.subscript.is_some() {
            param = ParamExpand::of(ParamTarget::Nested(Box::new(param)));
        }
        param.subscript = Some(next_sub);
        param.bare_subscript = true;
        pos = end + 1;
    }
    pos = parse_unbraced_modifiers(raw, pos, in_double, span, ctx, &mut param)?;
    Ok((param, pos))
}

pub(crate) fn bad_subst_param(msg: SmallBytes, interner: &mut Interner) -> ParamExpand {
    ParamExpand {
        op: ParamOp::BadSubst(msg),
        ..ParamExpand::named(interner.intern(b""))
    }
}

/// Parses `:offset` / `:offset:length`; `None` if `rest` is some other operator.
pub(crate) fn try_parse_colon_slice(
    rest: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<Option<ParamOp>, Diagnostic> {
    if rest.starts_with(b"::=") {
        return Ok(None);
    }
    let Some(after) = rest.strip_prefix(b":") else {
        return Ok(None);
    };
    if !matches!(
        after.first(),
        Some(b'0'..=b'9' | b' ' | b'\t' | b'$' | b'(' | b':')
    ) {
        return Ok(None);
    }
    let (offset, length) = split_top_level_colon(after);
    let Ok(offset) = parse_arith_expr(offset, span, ctx) else {
        let word = parse_word_expr(after, span, ctx)?;
        return Ok(Some(ParamOp::SliceText(ctx.unit.alloc_word(word, span))));
    };
    let length = match length {
        None => None,
        Some(b"") => {
            return Ok(Some(ParamOp::BadSubst(SmallBytes::from_slice(
                b"unrecognized modifier",
            ))));
        }
        Some(bytes) => match parse_arith_expr(bytes, span, ctx) {
            Ok(id) => Some(id),
            Err(_) => {
                return Ok(Some(ParamOp::BadSubst(SmallBytes::from(format!(
                    "unrecognized modifier `{}'",
                    bytes[0] as char
                )))));
            }
        },
    };
    Ok(Some(ParamOp::Slice { offset, length }))
}

fn split_top_level_colon(bytes: &[u8]) -> (&[u8], Option<&[u8]>) {
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'\'' => i = skip_single_quoted(bytes, i).unwrap_or(bytes.len()),
            b'"' => i = skip_double_quoted(bytes, i).unwrap_or(bytes.len()),
            b'(' | b'[' | b'{' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' | b'}' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b':' if depth == 0 => return (&bytes[..i], Some(&bytes[i + 1..])),
            _ => i += 1,
        }
    }
    (bytes, None)
}
