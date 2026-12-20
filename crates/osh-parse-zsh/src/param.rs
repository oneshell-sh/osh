mod flags;
mod unbraced;
mod zsh_flags;

use osh_core::{SmallBytes, Span};
use osh_frontend::Diagnostic;
use osh_hir::{
    ArrayOp, ParamExpand, ParamOp, ParamTarget, Subscript, TrimSide, WordId, ZshModifier,
};
use smallvec::SmallVec;

pub(crate) use flags::{parse_subscript, parse_subscript_word, parse_unbraced_modifiers};
pub(crate) use unbraced::{
    attach_unbraced_subscripts, has_unbraced_zsh_prefixed_param, parse_unbraced_zsh_prefixed_param,
    try_parse_colon_slice,
};

use crate::word::{SCAN, WordCtx, parse_word_expr};
use flags::{is_history_modifier_start, parse_modifiers};
use osh_frontend::word::{
    alloc_pattern_subword, alloc_subword, bad_subst_param, is_param_start, parse_param_name,
    parse_param_op,
};
use zsh_flags::parse_zsh_flags;

/// Parses the body inside `${ ... }` (without the outer `${` and `}`) into [`ParamExpand`].
///
/// # Errors
///
/// Returns [`Diagnostic`] if the parameter expansion syntax is invalid.
pub(crate) fn parse_braced_param(
    body: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<ParamExpand, Diagnostic> {
    parse_braced_param_with_quote(body, false, span, ctx)
}

pub(crate) fn parse_braced_param_with_quote(
    body: &[u8],
    in_double: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<ParamExpand, Diagnostic> {
    if body.is_empty() {
        return Ok(bad_subst_param(
            SmallBytes::from_slice(b"bad substitution"),
            ctx.interner,
        ));
    }

    let mut pos = 0usize;
    let mut zsh_flags = None;
    let mut indirect = false;
    if body.starts_with(b"(") {
        match parse_zsh_flags(body, span, ctx) {
            Ok(parsed) => {
                zsh_flags = Some(Box::new(parsed.flags));
                indirect = parsed.indirect;
                pos = parsed.end;
            }
            Err(msg) => return Ok(bad_subst_param(msg, ctx.interner)),
        }
        if body.get(pos) == Some(&b'(') {
            return Ok(bad_subst_param(
                SmallBytes::from_slice(b"bad substitution"),
                ctx.interner,
            ));
        }
    }

    let mut exists_test = false;
    let mut split_override = None;
    let mut glob_override = None;
    let mut rc_expand_override = None;
    let mut prefix_len = false;
    let mut prefix_bang = false;

    while pos < body.len() {
        match body[pos] {
            b'+' if pos + 1 < body.len() => {
                exists_test = true;
                pos += 1;
            }
            b'=' if pos + 1 < body.len() => {
                pos += 1;
                if body.get(pos) == Some(&b'=') {
                    pos += 1;
                    split_override = Some(false);
                } else {
                    split_override = Some(true);
                }
            }
            b'~' if pos + 1 < body.len() => {
                pos += 1;
                if body.get(pos) == Some(&b'~') {
                    pos += 1;
                    glob_override = Some(false);
                } else {
                    glob_override = Some(true);
                }
            }
            b'^' if pos + 1 < body.len() => {
                pos += 1;
                if body.get(pos) == Some(&b'^') {
                    pos += 1;
                    rc_expand_override = Some(false);
                } else {
                    rc_expand_override = Some(true);
                }
            }
            b'#' if starts_length(&body[pos + 1..]) => {
                prefix_len = true;
                pos += 1;
            }
            b'!' if !(ctx.view.options.sh_glob
                && ctx.view.options.ignore_braces
                && ctx.view.options.posix_strings)
                && pos + 1 < body.len()
                && is_param_start(body[pos + 1]) =>
            {
                prefix_bang = true;
                pos += 1;
            }
            _ => break,
        }
    }

    let (mut target, mut embedded_value) =
        parse_param_target(body, &mut pos, zsh_flags.is_some(), in_double, span, ctx)?;

    let mut subscript = None;
    while pos < body.len() && body[pos] == b'[' {
        let end = SCAN.find_matching_bracket(body, pos).ok_or_else(|| {
            Diagnostic::unclosed(
                span,
                b']',
                "unterminated subscript '[...]' in parameter expansion",
            )
        })?;
        let next_sub = parse_subscript(&body[pos + 1..end], in_double, span, ctx)?;
        if let Some(prev_sub) = subscript.take() {
            let inner = ParamExpand {
                subscript: Some(prev_sub),
                ..ParamExpand::of(target)
            };
            target = ParamTarget::Nested(Box::new(inner));
        }
        subscript = Some(next_sub);
        pos = end + 1;
    }

    let keys = prefix_bang && matches!(subscript, Some(Subscript::At | Subscript::Star));
    if indirect || (prefix_bang && !keys) {
        let mut inner = ParamExpand {
            subscript: subscript.take(),
            ..ParamExpand::of(target)
        };
        if let Some(word) = embedded_value.take() {
            inner.op = ParamOp::Default {
                colon_null: true,
                word,
            };
        }
        target = ParamTarget::Indirect(Box::new(inner));
    }

    let mut modifiers: SmallVec<[ZshModifier; 2]> = SmallVec::new();
    let mut op = if keys {
        ParamOp::Keys {
            splice: matches!(subscript, Some(Subscript::Star)),
        }
    } else {
        ParamOp::None
    };

    if pos < body.len() {
        let rest = &body[pos..];
        if is_history_modifier_start(rest) {
            if let Err(diag) = parse_modifiers(rest, span, ctx, &mut modifiers) {
                op = ParamOp::BadSubst(SmallBytes::from(diag.message));
            }
        } else {
            op = match try_parse_colon_slice(rest, span, ctx)? {
                Some(slice) => slice,
                None => match parse_zsh_param_op(rest, in_double, span, ctx)? {
                    Some(op) => op,
                    None => parse_param_op(rest, in_double, span, ctx)?,
                },
            };
        }
    }

    let (final_target, final_op) = if let Some(word_id) = embedded_value.take() {
        if matches!(op, ParamOp::None) {
            (
                target,
                ParamOp::Default {
                    colon_null: true,
                    word: word_id,
                },
            )
        } else {
            let inner = ParamExpand {
                op: ParamOp::Default {
                    colon_null: true,
                    word: word_id,
                },
                ..ParamExpand::of(target)
            };
            (ParamTarget::Nested(Box::new(inner)), op)
        }
    } else {
        (target, op)
    };

    let param = ParamExpand {
        target: final_target,
        subscript,
        braced: true,
        bare_subscript: false,
        op: final_op,
        zsh_flags,
        modifiers,
        split_override,
        glob_override,
        rc_expand_override,
        exists_test,
    };
    Ok(if prefix_len { length_of(param) } else { param })
}

/// Wraps `param` in `${#...}`. The count comes after the operators and modifiers and ignores
/// quotes, so `${#name%pat}` is `${#${(@)name%pat}}`.
fn length_of(mut param: ParamExpand) -> ParamExpand {
    if matches!(param.op, ParamOp::None) && param.modifiers.is_empty() {
        param.op = ParamOp::Length;
        return param;
    }
    let (mut inner_flags, outer_flags) = param.flags().clone().split_for_length();
    inner_flags.keep_array = true;
    let zsh_flags = param.zsh_flags.take().map(|_| Box::new(outer_flags));
    let (split_override, glob_override, rc_expand_override) = (
        param.split_override.take(),
        param.glob_override.take(),
        param.rc_expand_override.take(),
    );
    param.zsh_flags = Some(Box::new(inner_flags));
    ParamExpand {
        op: ParamOp::Length,
        zsh_flags,
        split_override,
        glob_override,
        rc_expand_override,
        ..ParamExpand::of(ParamTarget::Nested(Box::new(param)))
    }
}

/// Parses the parameter reference at the start of `text`: a name and at most one subscript.
/// Returns it with its length, or `None` if `text` does not start with a name.
pub(crate) fn parse_var_ref(
    text: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<Option<(ParamExpand, usize)>, Diagnostic> {
    let mut pos = 0;
    if text.is_empty() {
        return Ok(None);
    }
    let Ok(target) = parse_param_name(text, &mut pos, span, ctx) else {
        return Ok(None);
    };
    let mut param = ParamExpand::of(target);
    if text.get(pos) == Some(&b'[') {
        let end = SCAN
            .find_matching_bracket(text, pos)
            .ok_or_else(|| Diagnostic::new(span, "invalid subscript"))?;
        param.subscript = Some(parse_subscript(&text[pos + 1..end], false, span, ctx)?);
        pos = end + 1;
    }
    Ok(Some((param, pos)))
}

fn parse_param_target(
    body: &[u8],
    pos: &mut usize,
    has_flags: bool,
    in_double: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<(ParamTarget, Option<WordId>), Diagnostic> {
    if *pos >= body.len() {
        if has_flags {
            let empty = ctx.interner.intern(b"");
            return Ok((ParamTarget::Named(empty), None));
        }
        return Err(Diagnostic::new(
            span,
            "missing parameter name in '${...}' expansion",
        ));
    }
    let rest = &body[*pos..];
    if rest.starts_with(b"${") {
        let end = SCAN
            .find_matching_param_brace(body, *pos + 1, in_double)
            .ok_or_else(|| {
                Diagnostic::unclosed(
                    span,
                    b'}',
                    "unterminated nested '${...}' parameter expansion",
                )
            })?;
        let inner = parse_braced_param_with_quote(&body[*pos + 2..end], in_double, span, ctx)?;
        *pos = end + 1;
        return Ok((ParamTarget::Nested(Box::new(inner)), None));
    }
    if rest[0] != b'\\'
        && let Some(end) = SCAN.try_skip_atom(body, *pos, false)
    {
        let end = end.ok_or_else(|| {
            let close = match rest {
                [b'$', b'(', ..] => b')',
                [b'$', b'[', ..] => b']',
                [b'$', quote, ..] | [quote, ..] => *quote,
                [] => b'}',
            };
            Diagnostic::unclosed(span, close, "unterminated quote or expansion in '${...}'")
        })?;
        let word = parse_word_expr(&body[*pos..end], span, ctx)?;
        let word = ctx.unit.alloc_word(word, span);
        *pos = end;
        let empty = ctx.interner.intern(b"");
        return Ok((ParamTarget::Named(empty), Some(word)));
    }
    if rest.starts_with(b":") || (rest.starts_with(b"-") && rest.len() > 1) {
        let empty = ctx.interner.intern(b"");
        return Ok((ParamTarget::Named(empty), None));
    }
    parse_param_name(body, pos, span, ctx).map(|target| (target, None))
}

/// Parses the operators that only Zsh has.
fn parse_zsh_param_op(
    rest: &[u8],
    in_double: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<Option<ParamOp>, Diagnostic> {
    if let Some(word) = rest.strip_prefix(b"::=") {
        let word = alloc_subword(word, in_double, span, ctx)?;
        return Ok(Some(ParamOp::AssignAlways { word }));
    }
    if let Some(pattern) = rest.strip_prefix(b":#") {
        return Ok(Some(ParamOp::Filter {
            pattern: alloc_pattern_subword(pattern, in_double, span, ctx)?,
        }));
    }
    if let Some(pattern) = rest.strip_prefix(b":%") {
        return Ok(Some(ParamOp::Trim {
            side: TrimSide::Suffix,
            longest: false,
            pattern: alloc_pattern_subword(pattern, in_double, span, ctx)?,
        }));
    }
    for (operator, op) in [
        (b":|".as_slice(), ArrayOp::Exclude),
        (b":*", ArrayOp::Intersect),
        (b":^^", ArrayOp::ZipLongest),
        (b":^", ArrayOp::Zip),
    ] {
        if let Some(word) = rest.strip_prefix(operator) {
            let word = alloc_subword(word, in_double, span, ctx)?;
            return Ok(Some(ParamOp::Combine { op, word }));
        }
    }
    Ok(None)
}

/// Whether a `#` before `rest` asks for a length instead of naming the argument count.
fn starts_length(rest: &[u8]) -> bool {
    match rest {
        [b'#'] | [b':', b'-', ..] | [b'"' | b'\'' | b'`', ..] => true,
        [b'#' | b'!', ..] => false,
        [first, ..] => is_param_start(*first),
        [] => false,
    }
}
