use osh_core::{SmallBytes, Span};
use osh_frontend::Diagnostic;
use osh_hir::{
    CaseMode, ParamExpand, ParamOp, ParamTarget, ReplaceMode, SpecialParam, Subscript, TrimSide,
    WordId, ZshModifier, ZshParamFlag,
};
use smallvec::SmallVec;

use crate::arith::parse_arith_expr;
use crate::word::{WordCtx, find_matching_brace, find_matching_paren, parse_word_expr};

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
    if body.is_empty() {
        return Err(Diagnostic::new(span, "empty '${}' parameter expansion"));
    }

    let mut pos = 0usize;
    let mut zsh_flags: SmallVec<[ZshParamFlag; 2]> = SmallVec::new();
    while pos < body.len() && body[pos] == b'(' {
        let end = find_matching_paren(body, pos).ok_or_else(|| {
            Diagnostic::new(span, "unterminated Zsh parameter flags '(...)' in '${...}'")
        })?;
        parse_zsh_flags(&body[pos + 1..end], &mut zsh_flags);
        pos = end + 1;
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
                split_override = Some(true);
                pos += 1;
                if body.get(pos) == Some(&b'=') {
                    pos += 1;
                }
            }
            b'~' if pos + 1 < body.len() => {
                glob_override = Some(true);
                pos += 1;
                if body.get(pos) == Some(&b'~') {
                    pos += 1;
                }
            }
            b'^' if pos + 1 < body.len() => {
                rc_expand_override = Some(true);
                pos += 1;
                if body.get(pos) == Some(&b'^') {
                    pos += 1;
                }
            }
            b'#' if pos + 1 < body.len() && is_param_start(body[pos + 1]) => {
                prefix_len = true;
                pos += 1;
            }
            b'!' if pos + 1 < body.len() && is_param_start(body[pos + 1]) => {
                prefix_bang = true;
                pos += 1;
            }
            _ => break,
        }
    }

    let (target, embedded_value) = parse_param_target(body, &mut pos, span, ctx)?;

    let mut subscript = None;
    if pos < body.len() && body[pos] == b'[' {
        let end = find_matching_bracket(body, pos).ok_or_else(|| {
            Diagnostic::new(
                span,
                "unterminated subscript '[...]' in parameter expansion",
            )
        })?;
        subscript = Some(parse_subscript(&body[pos + 1..end], span, ctx)?);
        pos = end + 1;
    }

    let mut modifiers: SmallVec<[ZshModifier; 2]> = SmallVec::new();
    let mut op = if prefix_len {
        ParamOp::Length
    } else if prefix_bang {
        match subscript {
            Some(Subscript::At) => ParamOp::Keys { splice: false },
            Some(Subscript::Star) => ParamOp::Keys { splice: true },
            _ => ParamOp::Indirect,
        }
    } else {
        ParamOp::None
    };

    if pos < body.len() && !prefix_len {
        if is_history_modifier_start(&body[pos..]) {
            parse_modifiers(&body[pos..], span, ctx, &mut modifiers)?;
        } else {
            op = parse_param_op(&body[pos..], span, ctx)?;
        }
    }

    let (final_target, final_op) = if let Some(word_id) = embedded_value {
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
                target,
                subscript: None,
                op: ParamOp::Default {
                    colon_null: true,
                    word: word_id,
                },
                zsh_flags: SmallVec::new(),
                modifiers: SmallVec::new(),
                split_override: None,
                glob_override: None,
                rc_expand_override: None,
                exists_test: false,
            };
            (ParamTarget::Nested(Box::new(inner)), op)
        }
    } else {
        (target, op)
    };

    Ok(ParamExpand {
        target: final_target,
        subscript,
        op: final_op,
        zsh_flags,
        modifiers,
        split_override,
        glob_override,
        rc_expand_override,
        exists_test,
    })
}

fn parse_param_target(
    body: &[u8],
    pos: &mut usize,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<(ParamTarget, Option<WordId>), Diagnostic> {
    if *pos >= body.len() {
        return Err(Diagnostic::new(
            span,
            "missing parameter name in '${...}' expansion",
        ));
    }
    let rest = &body[*pos..];
    if rest.starts_with(b"${") {
        let end = find_matching_brace(body, *pos + 1).ok_or_else(|| {
            Diagnostic::new(span, "unterminated nested '${...}' parameter expansion")
        })?;
        let inner = parse_braced_param(&body[*pos + 2..end], span, ctx)?;
        *pos = end + 1;
        return Ok((ParamTarget::Nested(Box::new(inner)), None));
    }
    if rest.starts_with(b"$(") {
        let end = if rest.starts_with(b"$((") {
            find_matching_double_paren(body, *pos + 2)
                .ok_or_else(|| Diagnostic::new(span, "unterminated '$((...))' inside '${...}'"))?
        } else {
            find_matching_paren(body, *pos + 1)
                .ok_or_else(|| Diagnostic::new(span, "unterminated '$(...)' inside '${...}'"))?
        };
        let slice = &body[*pos..=end];
        let word = parse_word_expr(slice, span, ctx)?;
        let word_id = ctx.unit.alloc_word(word, span);
        *pos = end + 1;
        let empty = ctx.interner.intern(b"");
        return Ok((ParamTarget::Named(empty), Some(word_id)));
    }
    if rest.starts_with(b":") || rest.starts_with(b"-") {
        let empty = ctx.interner.intern(b"");
        return Ok((ParamTarget::Named(empty), None));
    }
    let b = body[*pos];
    if b.is_ascii_alphabetic() || b == b'_' {
        let start = *pos;
        while *pos < body.len() && (body[*pos].is_ascii_alphanumeric() || body[*pos] == b'_') {
            *pos += 1;
        }
        let sym = ctx.interner.intern(&body[start..*pos]);
        return Ok((ParamTarget::Named(sym), None));
    }
    if b.is_ascii_digit() {
        let start = *pos;
        while *pos < body.len() && body[*pos].is_ascii_digit() {
            *pos += 1;
        }
        let s = std::str::from_utf8(&body[start..*pos]).expect("ascii digits");
        let n: u32 = s
            .parse()
            .map_err(|_| Diagnostic::new(span, "invalid positional parameter index"))?;
        if n == 0 {
            return Ok((ParamTarget::Special(SpecialParam::Arg0), None));
        }
        return Ok((ParamTarget::Positional(n), None));
    }
    let special = match b {
        b'@' => SpecialParam::AllAt,
        b'*' => SpecialParam::AllStar,
        b'#' => SpecialParam::ArgCount,
        b'?' => SpecialParam::Status,
        b'-' => SpecialParam::Flags,
        b'$' => SpecialParam::Pid,
        b'!' => SpecialParam::LastBgPid,
        b'_' => SpecialParam::LastArg,
        _ => {
            return Err(Diagnostic::new(
                span,
                format!("invalid parameter name starting with '{}'", b as char),
            ));
        }
    };
    *pos += 1;
    Ok((ParamTarget::Special(special), None))
}

fn parse_zsh_flags(raw: &[u8], out: &mut SmallVec<[ZshParamFlag; 2]>) {
    let mut i = 0usize;
    while i < raw.len() {
        let b = raw[i];
        i += 1;
        match b {
            b'f' => out.push(ZshParamFlag::SplitLines),
            b's' => {
                let arg = read_flag_arg(raw, &mut i);
                out.push(ZshParamFlag::SplitOn(arg));
            }
            b'j' => {
                let arg = read_flag_arg(raw, &mut i);
                out.push(ZshParamFlag::JoinWith(arg));
            }
            b'U' => out.push(ZshParamFlag::Upper),
            b'L' => out.push(ZshParamFlag::Lower),
            b'C' => out.push(ZshParamFlag::Capitalize),
            b'k' => out.push(ZshParamFlag::Keys),
            b'v' => out.push(ZshParamFlag::Values),
            b'u' => out.push(ZshParamFlag::Unique),
            b'o' => out.push(ZshParamFlag::SortAsc),
            b'O' => out.push(ZshParamFlag::SortDesc),
            b'z' => out.push(ZshParamFlag::SplitWords),
            b'P' => out.push(ZshParamFlag::EvalParam),
            b'q' => {
                let start = i - 1;
                while i < raw.len() && matches!(raw[i], b'q' | b'-' | b'+') {
                    i += 1;
                }
                if i - start == 1 {
                    out.push(ZshParamFlag::Quote);
                } else {
                    out.push(ZshParamFlag::Raw(SmallBytes::from_slice(&raw[start..i])));
                }
            }
            other => out.push(ZshParamFlag::Raw(SmallBytes::from_slice(&[other]))),
        }
    }
}

fn read_flag_arg(raw: &[u8], pos: &mut usize) -> SmallBytes {
    let Some(&open) = raw.get(*pos) else {
        return SmallBytes::empty();
    };
    *pos += 1;
    let close = match open {
        b'(' => b')',
        b'[' => b']',
        b'{' => b'}',
        b'<' => b'>',
        c => c,
    };
    let start = *pos;
    while *pos < raw.len() && raw[*pos] != close {
        if raw[*pos] == b'\\' && *pos + 1 < raw.len() {
            *pos += 2;
        } else {
            *pos += 1;
        }
    }
    let arg = SmallBytes::from_slice(&raw[start..*pos]);
    if *pos < raw.len() && raw[*pos] == close {
        *pos += 1;
    }
    arg
}

fn parse_subscript(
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
    if let Some(comma) = find_top_level_comma(raw) {
        let lhs = &raw[..comma];
        let rhs = &raw[comma + 1..];
        let start = parse_arith_expr(lhs, span, ctx)?;
        let end = if rhs.iter().all(|b| b.is_ascii_whitespace()) {
            None
        } else {
            Some(parse_arith_expr(rhs, span, ctx)?)
        };
        return Ok(Subscript::Slice { start, end });
    }
    if let Ok(arith_id) = parse_arith_expr(raw, span, ctx) {
        return Ok(Subscript::Index(arith_id));
    }
    let word = parse_word_expr(raw, span, ctx)?;
    let word_id = ctx.unit.alloc_word(word, span);
    Ok(Subscript::Key(word_id))
}

fn parse_param_op(
    rest: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<ParamOp, Diagnostic> {
    if let Some(after) = rest.strip_prefix(b":-") {
        let w = alloc_subword(after, span, ctx)?;
        return Ok(ParamOp::Default {
            colon_null: true,
            word: w,
        });
    }
    if let Some(after) = rest.strip_prefix(b"-") {
        let w = alloc_subword(after, span, ctx)?;
        return Ok(ParamOp::Default {
            colon_null: false,
            word: w,
        });
    }
    if let Some(after) = rest.strip_prefix(b":=") {
        let w = alloc_subword(after, span, ctx)?;
        return Ok(ParamOp::AssignDefault {
            colon_null: true,
            word: w,
        });
    }
    if let Some(after) = rest.strip_prefix(b"=") {
        let w = alloc_subword(after, span, ctx)?;
        return Ok(ParamOp::AssignDefault {
            colon_null: false,
            word: w,
        });
    }
    if let Some(after) = rest.strip_prefix(b":?") {
        let msg = if after.is_empty() {
            None
        } else {
            Some(alloc_subword(after, span, ctx)?)
        };
        return Ok(ParamOp::ErrorIfUnset {
            colon_null: true,
            msg,
        });
    }
    if let Some(after) = rest.strip_prefix(b"?") {
        let msg = if after.is_empty() {
            None
        } else {
            Some(alloc_subword(after, span, ctx)?)
        };
        return Ok(ParamOp::ErrorIfUnset {
            colon_null: false,
            msg,
        });
    }
    if let Some(after) = rest.strip_prefix(b":+") {
        let w = alloc_subword(after, span, ctx)?;
        return Ok(ParamOp::Alternate {
            colon_null: true,
            word: w,
        });
    }
    if let Some(after) = rest.strip_prefix(b"+") {
        let w = alloc_subword(after, span, ctx)?;
        return Ok(ParamOp::Alternate {
            colon_null: false,
            word: w,
        });
    }
    if let Some(after) = rest.strip_prefix(b"##") {
        let p = alloc_subword(after, span, ctx)?;
        return Ok(ParamOp::Trim {
            side: TrimSide::Prefix,
            longest: true,
            pattern: p,
        });
    }
    if let Some(after) = rest.strip_prefix(b"#") {
        let p = alloc_subword(after, span, ctx)?;
        return Ok(ParamOp::Trim {
            side: TrimSide::Prefix,
            longest: false,
            pattern: p,
        });
    }
    if let Some(after) = rest.strip_prefix(b"%%") {
        let p = alloc_subword(after, span, ctx)?;
        return Ok(ParamOp::Trim {
            side: TrimSide::Suffix,
            longest: true,
            pattern: p,
        });
    }
    if let Some(after) = rest.strip_prefix(b"%") {
        let p = alloc_subword(after, span, ctx)?;
        return Ok(ParamOp::Trim {
            side: TrimSide::Suffix,
            longest: false,
            pattern: p,
        });
    }
    if let Some(after) = rest.strip_prefix(b"//") {
        return parse_replace_op(ReplaceMode::All, after, span, ctx);
    }
    if let Some(after) = rest.strip_prefix(b"/#") {
        return parse_replace_op(ReplaceMode::Prefix, after, span, ctx);
    }
    if let Some(after) = rest.strip_prefix(b"/%") {
        return parse_replace_op(ReplaceMode::Suffix, after, span, ctx);
    }
    if let Some(after) = rest.strip_prefix(b"/") {
        return parse_replace_op(ReplaceMode::First, after, span, ctx);
    }
    if let Some(after) = rest.strip_prefix(b"^^") {
        return parse_case_op(CaseMode::UpperAll, after, span, ctx);
    }
    if let Some(after) = rest.strip_prefix(b"^") {
        return parse_case_op(CaseMode::UpperFirst, after, span, ctx);
    }
    if let Some(after) = rest.strip_prefix(b",,") {
        return parse_case_op(CaseMode::LowerAll, after, span, ctx);
    }
    if let Some(after) = rest.strip_prefix(b",") {
        return parse_case_op(CaseMode::LowerFirst, after, span, ctx);
    }
    Err(Diagnostic::new(
        span,
        format!(
            "unsupported parameter expansion operator '{}'",
            String::from_utf8_lossy(&rest[..rest.len().min(8)])
        ),
    ))
}

fn parse_replace_op(
    mode: ReplaceMode,
    after: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<ParamOp, Diagnostic> {
    let (pat_raw, rep_raw) = split_unescaped_slash(after);
    let pattern = alloc_subword(pat_raw, span, ctx)?;
    let replacement = alloc_subword(rep_raw, span, ctx)?;
    Ok(ParamOp::Replace {
        mode,
        pattern,
        replacement,
    })
}

fn parse_case_op(
    mode: CaseMode,
    after: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<ParamOp, Diagnostic> {
    let pattern = if after.is_empty() {
        None
    } else {
        Some(alloc_subword(after, span, ctx)?)
    };
    Ok(ParamOp::CaseMod { mode, pattern })
}

fn parse_modifiers(
    rest: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
    out: &mut SmallVec<[ZshModifier; 2]>,
) -> Result<(), Diagnostic> {
    let mut i = 0usize;
    while i < rest.len() {
        if rest[i] != b':' {
            return Err(Diagnostic::new(
                span,
                "expected ':' before Zsh history modifier",
            ));
        }
        i += 1;
        let Some(&m) = rest.get(i) else {
            return Err(Diagnostic::new(span, "incomplete Zsh ':' modifier"));
        };
        i += 1;
        match m {
            b'h' => out.push(ZshModifier::Head),
            b't' => out.push(ZshModifier::Tail),
            b'r' => out.push(ZshModifier::Root),
            b'e' => out.push(ZshModifier::Extension),
            b'a' => out.push(ZshModifier::Absolute),
            b'A' => out.push(ZshModifier::Realpath),
            b'u' => out.push(ZshModifier::Upper),
            b'l' => out.push(ZshModifier::Lower),
            b'q' => out.push(ZshModifier::Quote),
            b'Q' => out.push(ZshModifier::Unquote),
            b'g' if rest.get(i) == Some(&b's') => {
                i += 1;
                out.push(parse_subst_modifier(rest, &mut i, true, span, ctx)?);
            }
            b's' => {
                out.push(parse_subst_modifier(rest, &mut i, false, span, ctx)?);
            }
            _ => {
                return Err(Diagnostic::new(
                    span,
                    format!("unknown Zsh modifier ':{}'", m as char),
                ));
            }
        }
    }
    Ok(())
}

fn parse_subst_modifier(
    rest: &[u8],
    pos: &mut usize,
    global: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<ZshModifier, Diagnostic> {
    let Some(&delim) = rest.get(*pos) else {
        return Err(Diagnostic::new(span, "missing delimiter after ':s'"));
    };
    *pos += 1;
    let pat_start = *pos;
    while *pos < rest.len() && rest[*pos] != delim {
        if rest[*pos] == b'\\' && *pos + 1 < rest.len() {
            *pos += 2;
        } else {
            *pos += 1;
        }
    }
    let pat_slice = &rest[pat_start..*pos];
    if *pos < rest.len() {
        *pos += 1;
    }
    let rep_start = *pos;
    while *pos < rest.len() && rest[*pos] != delim {
        if rest[*pos] == b'\\' && *pos + 1 < rest.len() {
            *pos += 2;
        } else {
            *pos += 1;
        }
    }
    let rep_slice = &rest[rep_start..*pos];
    if *pos < rest.len() && rest[*pos] == delim {
        *pos += 1;
    }
    let pattern = alloc_subword(pat_slice, span, ctx)?;
    let replacement = alloc_subword(rep_slice, span, ctx)?;
    Ok(ZshModifier::Substitute {
        pattern,
        replacement,
        global,
    })
}

fn alloc_subword(raw: &[u8], span: Span, ctx: &mut WordCtx<'_, '_>) -> Result<WordId, Diagnostic> {
    let word = parse_word_expr(raw, span, ctx)?;
    Ok(ctx.unit.alloc_word(word, span))
}

fn is_param_start(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$' | b'@' | b'*' | b'#' | b'?' | b'-' | b'!')
}

fn is_history_modifier_start(rest: &[u8]) -> bool {
    rest.first() == Some(&b':')
        && rest.get(1).is_some_and(|&c| {
            matches!(
                c,
                b'h' | b't' | b'r' | b'e' | b'a' | b'A' | b'l' | b'u' | b'q' | b'Q' | b's' | b'g'
            )
        })
}

fn find_matching_bracket(bytes: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = open;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 1,
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn find_matching_double_paren(bytes: &[u8], open_second: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = open_second + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 1,
            b'(' => depth += 1,
            b')' if depth > 0 => depth -= 1,
            b')' if bytes.get(i + 1) == Some(&b')') => return Some(i + 1),
            _ => {}
        }
        i += 1;
    }
    None
}

fn find_top_level_comma(bytes: &[u8]) -> Option<usize> {
    let mut depth = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => return Some(i),
            _ => {}
        }
    }
    None
}

fn split_unescaped_slash(bytes: &[u8]) -> (&[u8], &[u8]) {
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == b'/' {
            return (&bytes[..i], &bytes[i + 1..]);
        }
        i += 1;
    }
    (bytes, b"")
}
