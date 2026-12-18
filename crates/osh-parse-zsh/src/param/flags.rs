use osh_core::{SmallBytes, Span};
use osh_frontend::Diagnostic;
use osh_hir::{Subscript, WordId, ZshModifier, ZshParamFlag};
use smallvec::SmallVec;

use crate::arith::parse_arith_expr;
use crate::word::{WordCtx, parse_backtick_part, parse_dollar_part, try_skip_shell_atom};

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
                scan_flag_delim_arg(body, &mut i)?;
            }
            b'l' | b'r' => {
                let (delim, _) = scan_flag_delim_arg(body, &mut i)?;
                for _ in 0..2 {
                    if body[i..].starts_with(delim) {
                        scan_flag_delim_arg(body, &mut i)?;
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

fn read_delim_pair<'a>(raw: &'a [u8], pos: &mut usize) -> Option<(&'a [u8], &'a [u8])> {
    let &b = raw.get(*pos)?;
    if b < 0x80 {
        let open = &raw[*pos..*pos + 1];
        *pos += 1;
        let close: &[u8] = match b {
            b'(' => b")",
            b'[' => b"]",
            b'{' => b"}",
            b'<' => b">",
            _ => open,
        };
        Some((open, close))
    } else {
        let len = crate::lexer::decode_utf8_char_at(raw, *pos).map_or(1, |(_, l)| l);
        let slice = &raw[*pos..*pos + len];
        *pos += len;
        Some((slice, slice))
    }
}

fn scan_escaped_until<'a>(raw: &'a [u8], pos: &mut usize, close: &[u8]) -> &'a [u8] {
    let start = *pos;
    while *pos < raw.len() && !raw[*pos..].starts_with(close) {
        *pos += if raw[*pos] == b'\\' && *pos + 1 < raw.len() {
            2
        } else {
            1
        };
    }
    &raw[start..*pos]
}

fn scan_flag_delim_arg<'a>(raw: &'a [u8], pos: &mut usize) -> Option<(&'a [u8], &'a [u8])> {
    let (open, close) = read_delim_pair(raw, pos)?;
    let slice = scan_escaped_until(raw, pos, close);
    raw[*pos..].starts_with(close).then(|| {
        *pos += close.len();
        (open, slice)
    })
}

fn read_flag_arg_checked(raw: &[u8], pos: &mut usize) -> Option<SmallBytes> {
    let (_, close) = read_delim_pair(raw, pos)?;
    let slice = scan_escaped_until(raw, pos, close);
    if !raw[*pos..].starts_with(close) {
        return None;
    }
    *pos += close.len();
    Some(SmallBytes::from_slice(slice))
}

fn read_flag_arg(raw: &[u8], pos: &mut usize) -> SmallBytes {
    let Some((_, close)) = read_delim_pair(raw, pos) else {
        return SmallBytes::empty();
    };
    let slice = scan_escaped_until(raw, pos, close);
    if raw[*pos..].starts_with(close) {
        *pos += close.len();
    }
    SmallBytes::from_slice(slice)
}

pub(crate) fn parse_zsh_flags(
    raw: &[u8],
    full_body: &[u8],
    raw_offset_in_body: usize,
    out: &mut SmallVec<[ZshParamFlag; 2]>,
) -> Result<(), SmallBytes> {
    let flag_err = |offset: usize| {
        SmallBytes::from(format!(
            "error in flags near position {} in '${{{}}}'",
            3 + raw_offset_in_body + offset,
            String::from_utf8_lossy(full_body)
        ))
    };
    let mut i = 0usize;
    while i < raw.len() {
        let flag_start = i;
        let b = raw[i];
        i += 1;
        match b {
            b'f' => out.push(ZshParamFlag::SplitLines),
            b's' => out.push(ZshParamFlag::SplitOn(read_flag_arg(raw, &mut i))),
            b'j' => out.push(ZshParamFlag::JoinWith(read_flag_arg(raw, &mut i))),
            b'Z' => {
                let arg_start = i + 1;
                let (_, slice) =
                    scan_flag_delim_arg(raw, &mut i).ok_or_else(|| flag_err(flag_start))?;
                for (offset, &ch) in slice.iter().enumerate() {
                    if !matches!(ch, b'c' | b'C' | b'n') {
                        return Err(flag_err(arg_start + offset));
                    }
                }
                out.push(ZshParamFlag::SplitWordsZ(SmallBytes::from_slice(slice)));
            }
            b'I' | b'g' => {
                let _ = read_flag_arg(raw, &mut i);
                out.push(ZshParamFlag::Raw(SmallBytes::from_slice(
                    &raw[flag_start..i],
                )));
            }
            b'l' | b'r' => {
                if let Some((delim, _)) = scan_flag_delim_arg(raw, &mut i) {
                    for _ in 0..2 {
                        if raw[i..].starts_with(delim) {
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
                out.push(if i - start == 1 {
                    ZshParamFlag::Quote
                } else {
                    ZshParamFlag::Raw(SmallBytes::from_slice(&raw[start..i]))
                });
            }
            b'%' => {
                let s: &[u8] = if raw.get(i) == Some(&b'%') {
                    i += 1;
                    b"%%"
                } else {
                    b"%"
                };
                out.push(ZshParamFlag::Raw(SmallBytes::from_slice(s)));
            }
            other => out.push(ZshParamFlag::Raw(SmallBytes::from_slice(&[other]))),
        }
    }
    Ok(())
}

pub(crate) fn parse_subscript(
    raw: &[u8],
    in_double: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<Subscript, Diagnostic> {
    if raw == b"@" {
        return Ok(Subscript::At);
    }
    if raw == b"*" {
        return Ok(Subscript::Star);
    }
    if raw.starts_with(b"(") {
        let word = parse_subscript_word(raw, in_double, span, ctx)?;
        return Ok(Subscript::Key(ctx.unit.alloc_word(word, span)));
    }
    if let Some(comma) = find_top_level_comma(raw) {
        let (lhs, rhs) = (&raw[..comma], &raw[comma + 1..]);
        let word = parse_subscript_word(raw, in_double, span, ctx)?;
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
    let word = parse_subscript_word(raw, in_double, span, ctx)?;
    let word_id = ctx.unit.alloc_word(word, span);
    Ok(if let Ok(arith) = parse_arith_expr(raw, span, ctx) {
        Subscript::IndexOrKey {
            arith,
            key: word_id,
        }
    } else {
        Subscript::Key(word_id)
    })
}

fn flush_lit(parts: &mut SmallVec<[osh_hir::WordPart; 4]>, lit: &mut Vec<u8>, quoted: bool) {
    if !lit.is_empty() {
        parts.push(osh_hir::WordPart::Literal {
            bytes: SmallBytes::from(std::mem::take(lit)),
            quoted,
        });
    }
}

/// Parses a Zsh subscript `[...]` word: preserves single/double quotes literally,
/// expands `$` and backticks, and honors backslash escapes for metacharacters
/// (plus `\"` when inside double quotes).
pub(crate) fn parse_subscript_word(
    raw: &[u8],
    in_double: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<osh_hir::WordExpr, Diagnostic> {
    let (mut parts, mut lit_buf, mut pos) = (SmallVec::new(), Vec::new(), 0usize);
    if raw.starts_with(b"(")
        && let Some(flag_end) = find_zsh_flag_end(raw, 0)
    {
        lit_buf.extend_from_slice(&raw[..=flag_end]);
        pos = flag_end + 1;
    }
    while pos < raw.len() {
        match raw[pos] {
            b'\\' if raw.get(pos + 1) == Some(&b'\\') => {
                lit_buf.push(b'\\');
                pos += 2;
            }
            b'\\'
                if raw.get(pos + 1).is_some_and(|&n| {
                    (in_double && n == b'"') || matches!(n, b'$' | b'`' | b']' | b'[' | b'(' | b')')
                }) =>
            {
                flush_lit(&mut parts, &mut lit_buf, false);
                parts.push(osh_hir::WordPart::Literal {
                    bytes: SmallBytes::from_slice(&[raw[pos + 1]]),
                    quoted: true,
                });
                pos += 2;
            }
            b'\\'
                if raw
                    .get(pos + 1)
                    .is_some_and(|&n| matches!(n, b'*' | b'?' | b'|' | b'~' | b'^' | b'#')) =>
            {
                lit_buf.push(b'\\');
                pos += 1;
            }
            b'\\' => {
                flush_lit(&mut parts, &mut lit_buf, false);
                parts.push(osh_hir::WordPart::Literal {
                    bytes: SmallBytes::from_slice(b"\\"),
                    quoted: true,
                });
                pos += 1;
            }
            b'$' => {
                flush_lit(&mut parts, &mut lit_buf, false);
                let (part, next) = parse_dollar_part(raw, pos, in_double, span, ctx)?;
                parts.push(part);
                pos = next;
            }
            b'`' => {
                flush_lit(&mut parts, &mut lit_buf, false);
                let (part, next) = parse_backtick_part(raw, pos, in_double, span, ctx)?;
                parts.push(part);
                pos = next;
            }
            other => {
                lit_buf.push(other);
                pos += 1;
            }
        }
    }
    flush_lit(&mut parts, &mut lit_buf, false);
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
        (raw.len() == 1 || first != b'0') && raw.iter().all(u8::is_ascii_digit)
    } else {
        (first.is_ascii_alphabetic() || first == b'_')
            && raw.iter().all(|&b| b.is_ascii_alphanumeric() || b == b'_')
    }
}

pub(crate) fn find_matching_bracket(bytes: &[u8], open: usize) -> Option<usize> {
    if bytes.get(open) != Some(&b'[') {
        return None;
    }
    let (mut depth, mut i) = (0usize, open);
    while i < bytes.len() {
        if let Some(res) = try_skip_shell_atom(bytes, i, false, true) {
            i = res.ok()?;
            continue;
        }
        match bytes[i] {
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
    in_double: bool,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
    param: &mut osh_hir::ParamExpand,
) -> Result<usize, Diagnostic> {
    let bound = if in_double {
        let mut k = pos;
        while k < raw.len() {
            if raw[k] == b'\\' && k + 1 < raw.len() {
                k += 2;
                continue;
            }
            if raw[k] == b'"' {
                break;
            }
            k += 1;
        }
        k
    } else {
        raw.len()
    };
    let slice = &raw[..bound];
    while slice.get(pos) == Some(&b':') && is_history_modifier_start(&slice[pos..]) {
        let saved = pos;
        let is_subst_mod = matches!(slice.get(pos + 1), Some(b's'))
            || (matches!(slice.get(pos + 1), Some(b'g' | b'G'))
                && slice.get(pos + 2) == Some(&b's'));
        pos += 1;
        match parse_single_modifier(slice, &mut pos, false, span, ctx) {
            Ok(Some(m)) => param.modifiers.push(m),
            Ok(None) => {}
            Err(_) if is_subst_mod => {
                param.op = osh_hir::ParamOp::BadSubst(SmallBytes::from_slice(b"bad substitution"));
                return Ok(bound);
            }
            Err(_) => {
                pos = saved;
                break;
            }
        }
    }
    Ok(pos)
}

fn read_opt_count(rest: &[u8], i: &mut usize, allow: bool) -> Option<u32> {
    if !allow {
        return None;
    }
    let start = *i;
    while rest.get(*i).is_some_and(u8::is_ascii_digit) {
        *i += 1;
    }
    (*i > start)
        .then(|| {
            std::str::from_utf8(&rest[start..*i])
                .ok()
                .and_then(|s| s.parse::<u32>().ok())
                .filter(|&n| n > 0)
        })
        .flatten()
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
        b'h' => Ok(Some(
            read_opt_count(rest, i, allow_count).map_or(ZshModifier::Head, ZshModifier::HeadCount),
        )),
        b't' => Ok(Some(
            read_opt_count(rest, i, allow_count).map_or(ZshModifier::Tail, ZshModifier::TailCount),
        )),
        b'r' => Ok(Some(ZshModifier::Root)),
        b'e' => Ok(Some(ZshModifier::Extension)),
        b'a' => Ok(Some(ZshModifier::Absolute)),
        b'A' => Ok(Some(ZshModifier::Realpath)),
        b'P' => Ok(Some(ZshModifier::Physical)),
        b'u' => Ok(Some(ZshModifier::Upper)),
        b'l' => Ok(Some(ZshModifier::Lower)),
        b'q' => Ok(Some(ZshModifier::Quote)),
        b'Q' => Ok(Some(ZshModifier::Unquote)),
        b'c' | b'&' => Ok(None),
        b'w' | b'W' => {
            let sep = if m == b'W' {
                let Some(s) = read_flag_arg_checked(rest, i) else {
                    return Err(Diagnostic::new(span, "unrecognized modifier `W'"));
                };
                Some(s)
            } else {
                None
            };
            if *i < rest.len() && rest[*i] != b':' {
                let inner = parse_single_modifier(rest, i, allow_count, span, ctx)?;
                Ok(inner.map(|im| ZshModifier::WordApply {
                    sep,
                    inner: Box::new(im),
                }))
            } else {
                Err(Diagnostic::new(
                    span,
                    format!("unrecognized modifier `{}'", m as char),
                ))
            }
        }
        b'f' | b'F' => {
            let max = if m == b'F' {
                let Some(arg) = read_flag_arg_checked(rest, i) else {
                    return Err(Diagnostic::new(span, "unrecognized modifier `F'"));
                };
                Some(
                    std::str::from_utf8(arg.as_bytes())
                        .ok()
                        .and_then(|s| s.parse::<u32>().ok())
                        .unwrap_or(0),
                )
            } else {
                None
            };
            if *i < rest.len() && rest[*i] != b':' {
                let inner = parse_single_modifier(rest, i, allow_count, span, ctx)?;
                Ok(inner.map(|m| ZshModifier::Repeat {
                    max,
                    inner: Box::new(m),
                }))
            } else {
                Err(Diagnostic::new(
                    span,
                    format!("unrecognized modifier `{}'", m as char),
                ))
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
    let Some((delim, _)) = read_delim_pair(rest, pos) else {
        return Err(Diagnostic::new(span, "bad substitution"));
    };
    let pat_slice = scan_escaped_until(rest, pos, delim);
    if !rest[*pos..].starts_with(delim) {
        return Err(Diagnostic::new(span, "bad substitution"));
    }
    *pos += delim.len();
    let rep_slice = scan_escaped_until(rest, pos, delim);
    if rest[*pos..].starts_with(delim) {
        *pos += delim.len();
    }
    let pat_unesc = unescape_subst(pat_slice, delim, true);
    let rep_unesc = unescape_subst(rep_slice, delim, false);
    Ok(ZshModifier::Substitute {
        pattern: alloc_subst_word(&pat_unesc, span, ctx)?,
        replacement: alloc_subst_word(&rep_unesc, span, ctx)?,
        global,
    })
}

fn unescape_subst(raw: &[u8], delim: &[u8], unescape_backslash: bool) -> Vec<u8> {
    let (mut out, mut i) = (Vec::with_capacity(raw.len()), 0usize);
    while i < raw.len() {
        if raw[i] == b'\\' && i + 1 < raw.len() {
            if raw[i + 1..].starts_with(delim) && (unescape_backslash || delim != b"\\") {
                out.extend_from_slice(delim);
                i += 1 + delim.len();
                continue;
            }
            if unescape_backslash && raw[i + 1] == b'\\' {
                out.push(b'\\');
                i += 2;
                continue;
            }
        }
        out.push(raw[i]);
        i += 1;
    }
    out
}

fn alloc_subst_word(
    raw: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<WordId, Diagnostic> {
    let (mut parts, mut lit, mut i) = (SmallVec::new(), Vec::new(), 0usize);
    while i < raw.len() {
        if raw[i] == b'$' {
            flush_lit(&mut parts, &mut lit, true);
            let (part, next) = parse_dollar_part(raw, i, true, span, ctx)?;
            parts.push(part);
            i = next;
        } else {
            lit.push(raw[i]);
            i += 1;
        }
    }
    flush_lit(&mut parts, &mut lit, true);
    Ok(ctx.unit.alloc_word(
        osh_hir::WordExpr {
            parts,
            concat_override: None,
        },
        span,
    ))
}

fn find_top_level_comma(bytes: &[u8]) -> Option<usize> {
    let (mut depth, mut i) = (0usize, 0usize);
    while i < bytes.len() {
        if (bytes[i] != b'$' || bytes.get(i + 1) == Some(&b'\''))
            && let Some(res) = try_skip_shell_atom(bytes, i, false, false)
        {
            i = res.unwrap_or(bytes.len());
            continue;
        }
        match bytes[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => return Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}
