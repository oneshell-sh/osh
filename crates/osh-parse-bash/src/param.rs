//! Bash 5.x and POSIX `${...}` parameter expansion parser.

use osh_core::{DialectId, SmallBytes, Span};
use osh_frontend::Diagnostic;
use osh_frontend::scan::is_valid_ident;
use osh_frontend::word::{bad_subst_param, is_param_start, parse_param_name, parse_param_op};
use osh_hir::{BashTransform, ParamExpand, ParamOp, ParamTarget, Subscript};

use crate::arith::{parse_arith_deferred, parse_arith_expr};
use crate::word::{SCAN, WordCtx, parse_word_no_glob};

/// Parses the body inside `${...}` (excluding outer `${` and `}`) using Bash/POSIX rules.
///
/// An expansion that the rules do not allow fails when it is evaluated, with its source text.
pub(crate) fn parse_braced_param(
    body: &[u8],
    in_double: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<ParamExpand, Diagnostic> {
    let mut param = parse_param_body(body, in_double, span, ctx)?;
    if let ParamOp::BadSubst(message) = &mut param.op {
        *message = SmallBytes::from([b"${", body, b"}: bad substitution"].concat());
    }
    Ok(param)
}

fn parse_param_body(
    body: &[u8],
    in_double: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<ParamExpand, Diagnostic> {
    if body.is_empty()
        || (body.len() == 2
            && body[0] == b'#'
            && matches!(body[1], b':' | b'/' | b'%' | b'=' | b'+'))
    {
        return Ok(bad_subst_param(
            SmallBytes::from_slice(b"bad substitution"),
            ctx.interner,
        ));
    }
    let is_bash = ctx.view.options.dialect != DialectId::Posix;

    // 1. Bash `${!prefix*}` and `${!prefix@}` variable-name prefix expansion.
    if is_bash && body.starts_with(b"!") && body.len() >= 3 {
        let last = body[body.len() - 1];
        let prefix = &body[1..body.len() - 1];
        if matches!(last, b'*' | b'@') && is_valid_ident(prefix) {
            let sym = ctx.interner.intern(prefix);
            return Ok(ParamExpand {
                op: ParamOp::NamesWithPrefix {
                    separate: last == b'@',
                },
                ..ParamExpand::named(sym)
            });
        }
    }

    let mut pos = 0usize;
    let mut prefix_len = false;
    let mut prefix_bang = false;

    if body[0] == b'#' && body.len() > 1 && is_param_start(body[1]) {
        // Distinguish `${#}` (argc) and `${##pat}` (trim `#` from `$#`) from `${#var}`.
        let is_argc_op = matches!(
            body[1],
            b'-' | b'+' | b'=' | b'?' | b':' | b'#' | b'%' | b'/'
        ) && !(body.len() == 2 && matches!(body[1], b'#' | b'?' | b'-'));
        if !is_argc_op {
            prefix_len = true;
            pos = 1;
        }
    } else if is_bash && body[0] == b'!' && body.len() > 1 && is_param_start(body[1]) {
        let is_lastbg_op = matches!(
            body[1],
            b'-' | b'+' | b'=' | b'?' | b':' | b'#' | b'%' | b'/'
        ) && !(body.len() == 2 && matches!(body[1], b'#' | b'?'));
        if !is_lastbg_op {
            prefix_bang = true;
            pos = 1;
        }
    }

    if !body.get(pos).is_some_and(|&b| is_param_start(b)) {
        return Ok(bad_subst_param(
            SmallBytes::from_slice(b"bad substitution"),
            ctx.interner,
        ));
    }
    let mut target = parse_param_name(body, &mut pos, span, ctx)?;
    let mut subscript: Option<Subscript> = None;

    if pos < body.len() && body[pos] == b'[' && matches!(target, ParamTarget::Named(_)) {
        let Some(end) = SCAN.find_matching_bracket(body, pos) else {
            return Ok(bad_subst_param(
                SmallBytes::from_slice(b"bad substitution"),
                ctx.interner,
            ));
        };
        if end == pos + 1 {
            return Ok(bad_subst_param(
                SmallBytes::from_slice(b"bad substitution"),
                ctx.interner,
            ));
        }
        subscript = Some(parse_subscript(&body[pos + 1..end], span, ctx)?);
        pos = end + 1;
    }

    if prefix_len {
        if pos < body.len() {
            return Ok(bad_subst_param(
                SmallBytes::from_slice(b"bad substitution"),
                ctx.interner,
            ));
        }
        return Ok(ParamExpand {
            subscript,
            op: ParamOp::Length,
            ..ParamExpand::of(target)
        });
    }

    if prefix_bang {
        if matches!(subscript, Some(Subscript::At | Subscript::Star)) && pos == body.len() {
            let splice = matches!(subscript, Some(Subscript::Star));
            return Ok(ParamExpand {
                subscript,
                op: ParamOp::Keys { splice },
                ..ParamExpand::of(target)
            });
        }
        target = ParamTarget::Indirect(Box::new(ParamExpand {
            subscript: subscript.take(),
            ..ParamExpand::of(target)
        }));
    }

    let mut op = ParamOp::None;
    if pos < body.len() {
        let rest = &body[pos..];
        op = if is_bash && let Some(slice) = try_parse_bash_colon_slice(rest, span, ctx)? {
            slice
        } else if is_bash && let Some(transform) = parse_bash_at_transform(rest) {
            ParamOp::Transform(transform)
        } else {
            parse_param_op(rest, in_double, span, ctx)?
        };
    }

    Ok(ParamExpand {
        subscript,
        op,
        ..ParamExpand::of(target)
    })
}

/// Parses a parameter reference that is the value of another variable (`${!ref}`, `[[ -v ref ]]`).
/// Returns `None` if `text` is not exactly one reference.
pub(crate) fn parse_var_ref(
    text: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<Option<ParamExpand>, Diagnostic> {
    let mut pos = 0;
    let Ok(target) = parse_param_name(text, &mut pos, span, ctx) else {
        return Ok(None);
    };
    let mut param = ParamExpand::of(target);
    if pos == text.len() {
        return Ok(Some(param));
    }
    if text[pos] != b'['
        || !matches!(param.target, ParamTarget::Named(_))
        || SCAN.find_matching_bracket(text, pos) != Some(text.len() - 1)
        || pos + 2 == text.len()
    {
        return Ok(None);
    }
    param.subscript = Some(parse_subscript(&text[pos + 1..text.len() - 1], span, ctx)?);
    Ok(Some(param))
}

/// Parses a Bash array subscript `[...]` inside `${arr[...]}`.
pub(crate) fn parse_subscript(
    raw: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<Subscript, Diagnostic> {
    if raw == b"@" {
        return Ok(Subscript::At);
    }
    if raw == b"*" {
        return Ok(Subscript::Star);
    }
    let key_word = parse_word_no_glob(raw, span, ctx)?;
    let key = ctx.add_word(key_word, raw, span);
    if let Ok(arith) = parse_arith_expr(raw, span, ctx) {
        Ok(Subscript::IndexOrKey { arith, key })
    } else {
        Ok(Subscript::Key(key))
    }
}

/// Parses Bash `${var:offset}` / `${var:offset:length}` substring/subarray expansion.
///
/// Any `:` NOT immediately followed by `-`, `=`, `?`, `+` starts a Bash slice expression
/// (unlike Zsh, Bash has no `:h`/`:t` history modifiers inside `${...}`).
fn try_parse_bash_colon_slice(
    rest: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<Option<ParamOp>, Diagnostic> {
    let Some(after) = rest.strip_prefix(b":") else {
        return Ok(None);
    };
    let Some(&first) = after.first() else {
        return Ok(None);
    };
    if matches!(first, b'-' | b'=' | b'?' | b'+') {
        return Ok(None);
    }
    let (offset, length) = SCAN.split_slice(after);
    Ok(Some(ParamOp::Slice {
        offset: parse_arith_deferred(offset, span, ctx)?,
        length: match length {
            Some(length) => Some(parse_arith_deferred(length, span, ctx)?),
            None => None,
        },
    }))
}

fn parse_bash_at_transform(rest: &[u8]) -> Option<BashTransform> {
    Some(match rest {
        b"@Q" => BashTransform::Quote,
        b"@E" => BashTransform::Escapes,
        b"@P" => BashTransform::Prompt,
        b"@U" => BashTransform::Upper,
        b"@u" => BashTransform::UpperFirst,
        b"@L" => BashTransform::Lower,
        b"@a" => BashTransform::Attributes,
        b"@A" => BashTransform::Assignment,
        b"@K" => BashTransform::QuotedPairs,
        b"@k" => BashTransform::Pairs,
        _ => return None,
    })
}
