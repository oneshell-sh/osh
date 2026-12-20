//! Bash 5.x and POSIX `${...}` parameter expansion parser.

use osh_core::{DialectId, SmallBytes, Span};
use osh_frontend::Diagnostic;
use osh_frontend::scan::{is_ident_cont, is_valid_ident};
use osh_frontend::word::{bad_subst_param, is_param_start, parse_param_name, parse_param_op};
use osh_hir::{ArithId, ArithText, BashTransform, ParamExpand, ParamOp, ParamTarget, Subscript};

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
        let shown = if ctx.view.options.dialect != DialectId::Posix {
            expand_ansi_c_in_bad_subst(body)
        } else {
            body.to_vec()
        };
        *message = SmallBytes::from([b"${", shown.as_slice(), b"}: bad substitution"].concat());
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

    let mut target = if is_bash && body.get(pos..pos + 2) == Some(b"$'") {
        let mut candidate = Vec::new();
        let mut end = pos;
        let mut valid_scan = true;
        while end < body.len() {
            if body.get(end..end + 2) == Some(b"$'") {
                let Some((bytes, next)) = decode_ansi_c_literal(body, end) else {
                    valid_scan = false;
                    break;
                };
                candidate.extend_from_slice(&bytes);
                end = next;
            } else if is_ident_cont(body[end]) {
                candidate.push(body[end]);
                end += 1;
            } else {
                break;
            }
        }
        let next_is_op_or_end = end == body.len()
            || matches!(
                body[end],
                b'[' | b':' | b'#' | b'%' | b'/' | b'^' | b',' | b'-' | b'=' | b'?' | b'+'
            );
        if !valid_scan || !next_is_op_or_end || !is_valid_ident(&candidate) {
            return Ok(bad_subst_param(
                SmallBytes::from_slice(b"bad substitution"),
                ctx.interner,
            ));
        }
        pos = end;
        ParamTarget::Named(ctx.interner.intern(&candidate))
    } else {
        if !body.get(pos).is_some_and(|&b| is_param_start(b)) {
            return Ok(bad_subst_param(
                SmallBytes::from_slice(b"bad substitution"),
                ctx.interner,
            ));
        }
        parse_param_name(body, &mut pos, span, ctx)?
    };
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
    let offset_id = parse_arith_deferred(offset, span, ctx)?;
    record_slice_arith_text(offset_id, offset, ctx.unit);
    let length_id = match length {
        Some(length) => {
            let id = parse_arith_deferred(length, span, ctx)?;
            record_slice_arith_text(id, length, ctx.unit);
            Some(id)
        }
        None => None,
    };
    Ok(Some(ParamOp::Slice {
        offset: offset_id,
        length: length_id,
    }))
}

fn record_slice_arith_text(id: ArithId, raw: &[u8], unit: &mut osh_hir::HirUnit) {
    if let Err(at) = unit.arith_texts.binary_search_by_key(&id, |t| t.id) {
        unit.arith_texts.insert(
            at,
            ArithText {
                id,
                text: SmallBytes::from_slice(raw),
                token: 0,
            },
        );
    }
}

fn expand_ansi_c_in_bad_subst(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len());
    let mut i = 0;
    while i < body.len() {
        if body.get(i..i + 2) == Some(b"$'")
            && let Some((decoded, next)) = decode_ansi_c_literal(body, i)
        {
            out.push(b'\'');
            out.extend_from_slice(&decoded);
            out.push(b'\'');
            i = next;
        } else {
            out.push(body[i]);
            i += 1;
        }
    }
    out
}

fn decode_ansi_c_literal(raw: &[u8], start: usize) -> Option<(Vec<u8>, usize)> {
    if raw.get(start..start + 2) != Some(b"$'") {
        return None;
    }
    let mut out = Vec::new();
    let mut i = start + 2;
    while i < raw.len() {
        match raw[i] {
            b'\'' => return Some((out, i + 1)),
            b'\\' => {
                i += 1;
                let &esc = raw.get(i)?;
                i += 1;
                match esc {
                    b'a' => out.push(0x07),
                    b'b' => out.push(0x08),
                    b'e' | b'E' => out.push(0x1b),
                    b'f' => out.push(0x0c),
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'v' => out.push(0x0b),
                    b'\\' | b'\'' | b'"' | b'?' => out.push(esc),
                    b'0'..=b'7' => {
                        let mut val = u32::from(esc - b'0');
                        for _ in 0..2 {
                            if let Some(&d @ b'0'..=b'7') = raw.get(i) {
                                val = val * 8 + u32::from(d - b'0');
                                i += 1;
                            } else {
                                break;
                            }
                        }
                        if val == 0 {
                            break;
                        }
                        out.push((val & 0xff) as u8);
                    }
                    b'x' => {
                        let mut val = 0u8;
                        let mut count = 0;
                        while count < 2 {
                            let Some(&d) = raw.get(i) else { break };
                            let Some(digit) = (d as char).to_digit(16) else {
                                break;
                            };
                            val = val * 16 + digit as u8;
                            i += 1;
                            count += 1;
                        }
                        if count == 0 {
                            out.extend_from_slice(b"\\x");
                        } else if val == 0 {
                            break;
                        } else {
                            out.push(val);
                        }
                    }
                    b'c' => {
                        let &ch = raw.get(i)?;
                        i += 1;
                        let ctrl = if ch == b'?' { 0x7f } else { ch & 0x1f };
                        if ctrl == 0 {
                            break;
                        }
                        out.push(ctrl);
                    }
                    other => {
                        out.push(b'\\');
                        out.push(other);
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    None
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
