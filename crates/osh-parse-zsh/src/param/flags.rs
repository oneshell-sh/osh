use osh_core::{SmallBytes, Span};
use osh_frontend::Diagnostic;
use osh_hir::{Subscript, WordId, ZshModifier, ZshParamFlag};
use smallvec::SmallVec;

use crate::arith::parse_arith_expr;
use crate::word::{
    WordCtx, find_arith_end, find_matching_brace, find_matching_paren_shell, parse_backtick_part,
    parse_dollar_part, skip_ansi_c_quoted, skip_backtick, skip_double_quoted, skip_single_quoted,
};

/// Finds the closing `)` of a Zsh parameter-expansion flag group `(...)`,
/// respecting delimited arguments such as `(s:):)`, `(j:,:)`, and `(l:11:: :)`.
pub(crate) fn find_zsh_flag_end(body: &[u8], open: usize) -> Option<usize> {
    if body.get(open) != Some(&b'(') {
        return None;
    }
    let mut i = open + 1;
    while i < body.len() {
        let b = body[i];
        if b == b')' {
            return Some(i);
        }
        i += 1;
        match b {
            b's' | b'j' | b'I' | b'g' | b'Z' => {
                skip_flag_delim_arg(body, &mut i)?;
            }
            b'l' | b'r' => {
                let delim = skip_flag_delim_arg(body, &mut i)?;
                for _ in 0..2 {
                    if body.get(i) == Some(&delim) {
                        skip_flag_delim_arg(body, &mut i)?;
                    } else {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn skip_flag_delim_arg(raw: &[u8], pos: &mut usize) -> Option<u8> {
    let &open = raw.get(*pos)?;
    *pos += 1;
    let close = matching_delim(open);
    while *pos < raw.len() && raw[*pos] != close {
        if raw[*pos] == b'\\' && *pos + 1 < raw.len() {
            *pos += 2;
        } else {
            *pos += 1;
        }
    }
    if *pos < raw.len() && raw[*pos] == close {
        *pos += 1;
        Some(open)
    } else {
        None
    }
}

fn matching_delim(open: u8) -> u8 {
    match open {
        b'(' => b')',
        b'[' => b']',
        b'{' => b'}',
        b'<' => b'>',
        c => c,
    }
}

pub(crate) fn parse_zsh_flags(
    raw: &[u8],
    full_body: &[u8],
    raw_offset_in_body: usize,
    out: &mut SmallVec<[ZshParamFlag; 2]>,
) -> Result<(), SmallBytes> {
    let mut i = 0usize;
    while i < raw.len() {
        let flag_start = i;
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
            b'Z' => {
                let Some(&open) = raw.get(i) else {
                    let pos = 3 + raw_offset_in_body + flag_start;
                    return Err(SmallBytes::from(format!(
                        "error in flags near position {pos} in '${{{}}}'",
                        String::from_utf8_lossy(full_body)
                    )));
                };
                let arg_start = i + 1;
                let arg = read_flag_arg(raw, &mut i);
                let close = matching_delim(open);
                if i == arg_start || raw.get(i.saturating_sub(1)) != Some(&close) {
                    let pos = 3 + raw_offset_in_body + flag_start;
                    return Err(SmallBytes::from(format!(
                        "error in flags near position {pos} in '${{{}}}'",
                        String::from_utf8_lossy(full_body)
                    )));
                }
                for (offset, &ch) in arg.as_bytes().iter().enumerate() {
                    if !matches!(ch, b'c' | b'C' | b'n') {
                        let pos = 3 + raw_offset_in_body + arg_start + offset;
                        return Err(SmallBytes::from(format!(
                            "error in flags near position {pos} in '${{{}}}'",
                            String::from_utf8_lossy(full_body)
                        )));
                    }
                }
                out.push(ZshParamFlag::SplitWordsZ(arg));
            }
            b'I' | b'g' => {
                let _ = read_flag_arg(raw, &mut i);
                out.push(ZshParamFlag::Raw(SmallBytes::from_slice(
                    &raw[flag_start..i],
                )));
            }
            b'l' | b'r' => {
                if let Some(&delim) = raw.get(i) {
                    let _ = read_flag_arg(raw, &mut i);
                    for _ in 0..2 {
                        if raw.get(i) == Some(&delim) {
                            let _ = read_flag_arg(raw, &mut i);
                        } else {
                            break;
                        }
                    }
                }
                out.push(ZshParamFlag::Raw(SmallBytes::from_slice(
                    &raw[flag_start..i],
                )));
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
            b'%' => {
                if raw.get(i) == Some(&b'%') {
                    i += 1;
                    out.push(ZshParamFlag::Raw(SmallBytes::from_slice(b"%%")));
                } else {
                    out.push(ZshParamFlag::Raw(SmallBytes::from_slice(b"%")));
                }
            }
            other => out.push(ZshParamFlag::Raw(SmallBytes::from_slice(&[other]))),
        }
    }
    Ok(())
}

fn read_flag_arg(raw: &[u8], pos: &mut usize) -> SmallBytes {
    let Some(&open) = raw.get(*pos) else {
        return SmallBytes::empty();
    };
    *pos += 1;
    let close = matching_delim(open);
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
    // Zsh subscript flags `[(r)...]`, `[(I)...]`, `[(i)...]`, `[(w)...]`, `[(b:pos:I)...]`
    if raw.starts_with(b"(") {
        let word = parse_subscript_word(raw, span, ctx)?;
        let word_id = ctx.unit.alloc_word(word, span);
        return Ok(Subscript::Key(word_id));
    }
    if let Some(comma) = find_top_level_comma(raw) {
        let lhs = &raw[..comma];
        let rhs = &raw[comma + 1..];
        let word = parse_subscript_word(raw, span, ctx)?;
        let word_id = ctx.unit.alloc_word(word, span);
        if let Ok(start) = parse_arith_expr(lhs, span, ctx) {
            if rhs.iter().all(u8::is_ascii_whitespace) {
                return Ok(Subscript::Slice {
                    start,
                    end: None,
                    raw_key: Some(word_id),
                });
            }
            if let Ok(end) = parse_arith_expr(rhs, span, ctx) {
                return Ok(Subscript::Slice {
                    start,
                    end: Some(end),
                    raw_key: Some(word_id),
                });
            }
        }
        return Ok(Subscript::Key(word_id));
    }
    if is_plain_decimal_or_ident(raw)
        && let Ok(arith_id) = parse_arith_expr(raw, span, ctx)
    {
        return Ok(Subscript::Index(arith_id));
    }
    let word = parse_subscript_word(raw, span, ctx)?;
    let word_id = ctx.unit.alloc_word(word, span);
    if let Ok(arith_id) = parse_arith_expr(raw, span, ctx) {
        return Ok(Subscript::IndexOrKey {
            arith: arith_id,
            key: word_id,
        });
    }
    Ok(Subscript::Key(word_id))
}

/// Parses a Zsh subscript `[...]` word: preserves single/double quotes literally,
/// expands `$` and backticks, and honors backslash escapes for metacharacters.
pub(crate) fn parse_subscript_word(
    raw: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<osh_hir::WordExpr, Diagnostic> {
    let mut parts: SmallVec<[osh_hir::WordPart; 4]> = SmallVec::new();
    let mut lit_buf = Vec::new();
    let mut pos = 0usize;

    while pos < raw.len() {
        match raw[pos] {
            b'\\' => {
                if let Some(&next) = raw.get(pos + 1)
                    && matches!(
                        next,
                        b'\\'
                            | b'$'
                            | b'`'
                            | b']'
                            | b'['
                            | b'*'
                            | b'?'
                            | b'('
                            | b')'
                            | b'|'
                            | b'~'
                            | b'^'
                            | b'#'
                    )
                {
                    if !lit_buf.is_empty() {
                        parts.push(osh_hir::WordPart::Literal {
                            bytes: SmallBytes::from(std::mem::take(&mut lit_buf)),
                            quoted: false,
                        });
                    }
                    parts.push(osh_hir::WordPart::Literal {
                        bytes: SmallBytes::from_slice(&[next]),
                        quoted: true,
                    });
                    pos += 2;
                    continue;
                }
                lit_buf.push(b'\\');
                pos += 1;
            }
            b'$' => {
                if !lit_buf.is_empty() {
                    parts.push(osh_hir::WordPart::Literal {
                        bytes: SmallBytes::from(std::mem::take(&mut lit_buf)),
                        quoted: false,
                    });
                }
                let (part, next) = parse_dollar_part(raw, pos, true, span, ctx)?;
                parts.push(part);
                pos = next;
            }
            b'`' => {
                if !lit_buf.is_empty() {
                    parts.push(osh_hir::WordPart::Literal {
                        bytes: SmallBytes::from(std::mem::take(&mut lit_buf)),
                        quoted: false,
                    });
                }
                let (part, next) = parse_backtick_part(raw, pos, true, span, ctx)?;
                parts.push(part);
                pos = next;
            }
            other => {
                lit_buf.push(other);
                pos += 1;
            }
        }
    }
    if !lit_buf.is_empty() {
        parts.push(osh_hir::WordPart::Literal {
            bytes: SmallBytes::from(lit_buf),
            quoted: false,
        });
    }
    Ok(osh_hir::WordExpr {
        parts,
        concat_override: None,
    })
}

fn is_plain_decimal_or_ident(raw: &[u8]) -> bool {
    let Some(&first) = raw.first() else {
        return false;
    };
    if first.is_ascii_digit() {
        return (raw.len() == 1 || first != b'0') && raw.iter().all(u8::is_ascii_digit);
    }
    (first.is_ascii_alphabetic() || first == b'_')
        && raw.iter().all(|&b| b.is_ascii_alphanumeric() || b == b'_')
}

pub(crate) fn find_matching_bracket(bytes: &[u8], open: usize) -> Option<usize> {
    if bytes.get(open) != Some(&b'[') {
        return None;
    }
    let mut depth = 0usize;
    let mut i = open;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'\'' => i = skip_single_quoted(bytes, i)?,
            b'"' => i = skip_double_quoted(bytes, i)?,
            b'`' => i = skip_backtick(bytes, i)?,
            b'$' if bytes.get(i + 1) == Some(&b'\'') => {
                i = skip_ansi_c_quoted(bytes, i)?;
            }
            b'$' if bytes.get(i + 1) == Some(&b'{') => {
                i = find_matching_brace(bytes, i + 1)? + 1;
            }
            b'$' if bytes.get(i + 1) == Some(&b'(') => {
                if bytes.get(i + 2) == Some(&b'(') {
                    i = find_arith_end(bytes, i + 3)? + 2;
                } else {
                    i = find_matching_paren_shell(bytes, i + 1)? + 1;
                }
            }
            b'[' => {
                depth += 1;
                i += 1;
            }
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

pub(crate) fn is_history_modifier_start(rest: &[u8]) -> bool {
    rest.first() == Some(&b':')
        && rest.get(1).is_some_and(|&c| {
            matches!(
                c,
                b'h' | b't'
                    | b'r'
                    | b'e'
                    | b'a'
                    | b'A'
                    | b'P'
                    | b'c'
                    | b'p'
                    | b'l'
                    | b'u'
                    | b'q'
                    | b'Q'
                    | b's'
                    | b'g'
                    | b'G'
                    | b'f'
                    | b'F'
                    | b'w'
                    | b'W'
                    | b'&'
            )
        })
}

pub(crate) fn parse_modifiers(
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
        if let Some(m) = parse_single_modifier(rest, &mut i, true, span, ctx)? {
            out.push(m);
        }
    }
    Ok(())
}

/// Greedily parses zero or more trailing unbraced Zsh history modifiers (`$1:P`, `$@:a`, `$foo:gs/a/b/`).
pub(crate) fn parse_unbraced_modifiers(
    raw: &[u8],
    mut pos: usize,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
    out: &mut SmallVec<[ZshModifier; 2]>,
) -> Result<usize, Diagnostic> {
    while raw.get(pos) == Some(&b':') && is_history_modifier_start(&raw[pos..]) {
        let saved = pos;
        pos += 1;
        match parse_single_modifier(raw, &mut pos, false, span, ctx) {
            Ok(Some(m)) => out.push(m),
            Ok(None) => {}
            Err(_) => {
                pos = saved;
                break;
            }
        }
    }
    Ok(pos)
}

fn parse_single_modifier(
    rest: &[u8],
    i: &mut usize,
    allow_count: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<Option<ZshModifier>, Diagnostic> {
    let Some(&m) = rest.get(*i) else {
        return Err(Diagnostic::new(span, "incomplete Zsh ':' modifier"));
    };
    *i += 1;
    match m {
        b'h' => {
            if allow_count {
                let start = *i;
                while rest.get(*i).is_some_and(u8::is_ascii_digit) {
                    *i += 1;
                }
                if *i > start
                    && let Ok(n) = std::str::from_utf8(&rest[start..*i])
                        .unwrap_or("0")
                        .parse::<u32>()
                    && n > 0
                {
                    return Ok(Some(ZshModifier::HeadCount(n)));
                }
            }
            Ok(Some(ZshModifier::Head))
        }
        b't' => {
            if allow_count {
                let start = *i;
                while rest.get(*i).is_some_and(u8::is_ascii_digit) {
                    *i += 1;
                }
                if *i > start
                    && let Ok(n) = std::str::from_utf8(&rest[start..*i])
                        .unwrap_or("0")
                        .parse::<u32>()
                    && n > 0
                {
                    return Ok(Some(ZshModifier::TailCount(n)));
                }
            }
            Ok(Some(ZshModifier::Tail))
        }
        b'r' => Ok(Some(ZshModifier::Root)),
        b'e' => Ok(Some(ZshModifier::Extension)),
        b'a' => Ok(Some(ZshModifier::Absolute)),
        b'A' => Ok(Some(ZshModifier::Realpath)),
        b'P' => Ok(Some(ZshModifier::Physical)),
        b'u' => Ok(Some(ZshModifier::Upper)),
        b'l' => Ok(Some(ZshModifier::Lower)),
        b'q' => Ok(Some(ZshModifier::Quote)),
        b'Q' => Ok(Some(ZshModifier::Unquote)),
        b'c' | b'p' | b'&' => Ok(None),
        b'w' | b'W' => {
            let sep = (m == b'W' && *i < rest.len()).then(|| read_flag_arg(rest, i));
            if *i < rest.len() && rest[*i] != b':' {
                let inner = parse_single_modifier(rest, i, allow_count, span, ctx)?;
                Ok(inner.map(|im| ZshModifier::WordApply {
                    sep,
                    inner: Box::new(im),
                }))
            } else {
                Ok(None)
            }
        }
        b'f' => {
            if *i < rest.len() && rest[*i] != b':' {
                let inner = parse_single_modifier(rest, i, allow_count, span, ctx)?;
                Ok(inner.map(|m| ZshModifier::Repeat {
                    max: None,
                    inner: Box::new(m),
                }))
            } else {
                Ok(None)
            }
        }
        b'F' => {
            let arg = read_flag_arg(rest, i);
            let max = std::str::from_utf8(arg.as_bytes())
                .ok()
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0);
            if *i < rest.len() && rest[*i] != b':' {
                let inner = parse_single_modifier(rest, i, allow_count, span, ctx)?;
                Ok(inner.map(|m| ZshModifier::Repeat {
                    max: Some(max),
                    inner: Box::new(m),
                }))
            } else {
                Ok(None)
            }
        }
        b'g' | b'G' if rest.get(*i) == Some(&b's') => {
            *i += 1;
            Ok(Some(parse_subst_modifier(rest, i, true, span, ctx)?))
        }
        b'g' | b'G' if rest.get(*i) == Some(&b'&') => {
            *i += 1;
            Ok(None)
        }
        b's' => Ok(Some(parse_subst_modifier(rest, i, false, span, ctx)?)),
        _ => Err(Diagnostic::new(
            span,
            format!("unknown Zsh modifier ':{}'", m as char),
        )),
    }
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
    let pat_unesc = unescape_subst_lhs(pat_slice, delim);
    let rep_unesc = prepare_subst_rhs(rep_slice, delim);
    let pattern = alloc_subst_word(&pat_unesc, span, ctx)?;
    let replacement = alloc_subst_word(&rep_unesc, span, ctx)?;
    Ok(ZshModifier::Substitute {
        pattern,
        replacement,
        global,
    })
}

fn unescape_subst_lhs(raw: &[u8], delim: u8) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        if raw[i] == b'\\' && i + 1 < raw.len() && (raw[i + 1] == delim || raw[i + 1] == b'\\') {
            out.push(raw[i + 1]);
            i += 2;
        } else {
            out.push(raw[i]);
            i += 1;
        }
    }
    out
}

fn prepare_subst_rhs(raw: &[u8], delim: u8) -> Vec<u8> {
    // Preserve `\\` and `\&` for modifiers.rs RHS ampersand substitution, unescaping only `\<delim>`.
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        if raw[i] == b'\\' && i + 1 < raw.len() && raw[i + 1] == delim && delim != b'\\' {
            out.push(delim);
            i += 2;
        } else {
            out.push(raw[i]);
            i += 1;
        }
    }
    out
}

fn alloc_subst_word(
    raw: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<WordId, Diagnostic> {
    // Expand only `$` and backticks inside `:s` LHS/RHS while keeping backslashes literal.
    let mut parts: SmallVec<[osh_hir::WordPart; 4]> = SmallVec::new();
    let mut lit = Vec::new();
    let mut i = 0usize;
    while i < raw.len() {
        if raw[i] == b'$' {
            if !lit.is_empty() {
                parts.push(osh_hir::WordPart::Literal {
                    bytes: SmallBytes::from(std::mem::take(&mut lit)),
                    quoted: true,
                });
            }
            let (part, next) = parse_dollar_part(raw, i, true, span, ctx)?;
            parts.push(part);
            i = next;
        } else {
            lit.push(raw[i]);
            i += 1;
        }
    }
    if !lit.is_empty() {
        parts.push(osh_hir::WordPart::Literal {
            bytes: SmallBytes::from(lit),
            quoted: true,
        });
    }
    Ok(ctx.unit.alloc_word(
        osh_hir::WordExpr {
            parts,
            concat_override: None,
        },
        span,
    ))
}

fn find_top_level_comma(bytes: &[u8]) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'\'' => i = skip_single_quoted(bytes, i).unwrap_or(bytes.len()),
            b'"' => i = skip_double_quoted(bytes, i).unwrap_or(bytes.len()),
            b'`' => i = skip_backtick(bytes, i).unwrap_or(bytes.len()),
            b'$' if bytes.get(i + 1) == Some(&b'\'') => {
                i = skip_ansi_c_quoted(bytes, i).unwrap_or(bytes.len());
            }
            b'(' | b'[' | b'{' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' | b'}' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b',' if depth == 0 => return Some(i),
            _ => i += 1,
        }
    }
    None
}
