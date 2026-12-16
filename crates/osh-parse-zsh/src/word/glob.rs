use osh_core::{SmallBytes, Span};
use osh_frontend::Diagnostic;
use osh_hir::{BraceExpr, CharClassItem, GlobPart, TildePrefix, WordId, ZshGlobQualifier};
use smallvec::SmallVec;

use super::case_paren::CaseParenTracker;
use super::{WordCtx, parse_word_expr};

pub(super) fn try_parse_tilde(raw: &[u8]) -> Option<(TildePrefix, usize)> {
    let end = raw.iter().position(|&b| b == b'/').unwrap_or(raw.len());
    let prefix = &raw[1..end];
    if prefix.is_empty() {
        return Some((TildePrefix::Home, 1));
    }
    if prefix == b"+" {
        return Some((TildePrefix::Pwd, end));
    }
    if prefix == b"-" {
        return Some((TildePrefix::OldPwd, end));
    }
    if (prefix[0] == b'+' || prefix[0] == b'-')
        && prefix.len() > 1
        && prefix[1..].iter().all(u8::is_ascii_digit)
    {
        let s = std::str::from_utf8(prefix).ok()?;
        let offset: i32 = s.parse().ok()?;
        return Some((TildePrefix::DirStack { offset }, end));
    }
    if prefix
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Some((TildePrefix::User(SmallBytes::from_slice(prefix)), end));
    }
    None
}

pub(super) fn try_parse_brace(
    raw: &[u8],
    open: usize,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<Option<(BraceExpr, usize)>, Diagnostic> {
    let Some(close) = find_matching_brace(raw, open) else {
        return Ok(None);
    };
    let inner = &raw[open + 1..close];
    let alts = split_top_level(inner, b',');
    if alts.len() >= 2 {
        let mut words: SmallVec<[WordId; 4]> = SmallVec::new();
        for alt in alts {
            let w = parse_word_expr(alt, span, ctx)?;
            words.push(ctx.unit.alloc_word(w, span));
        }
        return Ok(Some((BraceExpr::Alternation(words), close + 1)));
    }
    if let Some(seq) = try_parse_brace_seq(inner) {
        return Ok(Some((seq, close + 1)));
    }
    if inner.len() >= 2
        && !inner.contains(&b'{')
        && !inner.contains(&b'}')
        && !inner.iter().any(u8::is_ascii_whitespace)
    {
        let w = parse_word_expr(inner, span, ctx)?;
        let wid = ctx.unit.alloc_word(w, span);
        return Ok(Some((BraceExpr::Ccl(wid), close + 1)));
    }
    Ok(None)
}

fn try_parse_brace_seq(inner: &[u8]) -> Option<BraceExpr> {
    let s = std::str::from_utf8(inner).ok()?;
    let parts: Vec<&str> = s.split("..").collect();
    if parts.len() != 2 && parts.len() != 3 {
        return None;
    }
    let step = if parts.len() == 3 {
        Some(parts[2].parse::<i64>().ok()?)
    } else {
        None
    };
    if let (Ok(start), Ok(end)) = (parts[0].parse::<i64>(), parts[1].parse::<i64>()) {
        let pad_width = leading_zero_width(parts[0])
            .max(leading_zero_width(parts[1]))
            .max(parts.get(2).map_or(0, |st| leading_zero_width(st)));
        return Some(BraceExpr::IntSeq {
            start,
            end,
            step,
            pad_width,
        });
    }
    let mut c0 = parts[0].chars();
    let mut c1 = parts[1].chars();
    if let (Some(start), None, Some(end), None) = (c0.next(), c0.next(), c1.next(), c1.next())
        && start.is_ascii()
        && end.is_ascii()
    {
        return Some(BraceExpr::CharSeq { start, end, step });
    }
    None
}

fn leading_zero_width(s: &str) -> u8 {
    let digits = s.strip_prefix('-').unwrap_or(s);
    if digits.len() > 1 && digits.starts_with('0') {
        u8::try_from(digits.len()).unwrap_or(u8::MAX)
    } else {
        0
    }
}

pub(super) fn try_parse_char_class(raw: &[u8], start: usize) -> Option<(GlobPart, usize)> {
    let mut i = start + 1;
    let negated = matches!(raw.get(i), Some(b'!' | b'^'));
    if negated {
        i += 1;
    }
    let mut items: SmallVec<[CharClassItem; 4]> = SmallVec::new();
    let mut first = true;
    while i < raw.len() {
        if raw[i] == b']' && !first {
            return Some((GlobPart::CharClass { negated, items }, i + 1));
        }
        first = false;
        if raw[i] == b'$' || raw[i] == b'`' {
            return None;
        }
        if raw[i] == b'\'' {
            i += 1;
            while i < raw.len() && raw[i] != b'\'' {
                items.push(CharClassItem::Byte(raw[i]));
                i += 1;
            }
            if i < raw.len() {
                i += 1;
            }
            continue;
        }
        if raw[i] == b'"' {
            i += 1;
            while i < raw.len() && raw[i] != b'"' {
                if raw[i] == b'$' || raw[i] == b'`' {
                    return None;
                }
                if raw[i] == b'\\' && i + 1 < raw.len() {
                    i += 1;
                }
                items.push(CharClassItem::Byte(raw[i]));
                i += 1;
            }
            if i < raw.len() {
                i += 1;
            }
            continue;
        }
        if raw[i..].starts_with(b"[:")
            && let Some(rel) = raw[i + 2..].windows(2).position(|w| w == b":]")
        {
            let name = SmallBytes::from_slice(&raw[i + 2..i + 2 + rel]);
            items.push(CharClassItem::Named(name));
            i += 4 + rel;
            continue;
        }
        let ch = if raw[i] == b'\\' && i + 1 < raw.len() {
            i += 1;
            raw[i]
        } else {
            raw[i]
        };
        i += 1;
        if raw.get(i) == Some(&b'-') && raw.get(i + 1).is_some_and(|&c| c != b']') {
            i += 1;
            let hi = if raw[i] == b'\\' && i + 1 < raw.len() {
                i += 1;
                raw[i]
            } else {
                raw[i]
            };
            i += 1;
            items.push(CharClassItem::Range(ch, hi));
        } else {
            items.push(CharClassItem::Byte(ch));
        }
    }
    None
}

pub(super) fn parse_extglob_alts(
    inner: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<SmallVec<[WordId; 2]>, Diagnostic> {
    let mut out = SmallVec::new();
    for alt in split_top_level(inner, b'|') {
        let w = parse_word_expr(alt, span, ctx)?;
        out.push(ctx.unit.alloc_word(w, span));
    }
    Ok(out)
}

pub(super) fn try_parse_static_zsh_qualifiers(
    raw: &[u8],
) -> Option<SmallVec<[ZshGlobQualifier; 2]>> {
    if raw.is_empty() || raw.contains(&b'$') || raw.contains(&b'`') {
        return None;
    }
    let parsed = parse_zsh_qualifiers(raw);
    if parsed.iter().any(|q| matches!(q, ZshGlobQualifier::Raw(_))) {
        None
    } else {
        Some(parsed)
    }
}

pub(super) fn parse_zsh_qualifiers(raw: &[u8]) -> SmallVec<[ZshGlobQualifier; 2]> {
    let mut out = SmallVec::new();
    let mut i = 0usize;
    while i < raw.len() {
        match raw[i] {
            b'.' => {
                out.push(ZshGlobQualifier::PlainFile);
                i += 1;
            }
            b'/' => {
                out.push(ZshGlobQualifier::Directory);
                i += 1;
            }
            b'@' => {
                out.push(ZshGlobQualifier::Symlink);
                i += 1;
            }
            b'*' => {
                out.push(ZshGlobQualifier::Executable);
                i += 1;
            }
            b'N' => {
                out.push(ZshGlobQualifier::NullGlob);
                i += 1;
            }
            b'D' => {
                out.push(ZshGlobQualifier::DotGlob);
                i += 1;
            }
            b'o' | b'O' if i + 1 < raw.len() => {
                let reverse = raw[i] == b'O';
                let key = raw[i + 1];
                out.push(ZshGlobQualifier::SortBy { key, reverse });
                i += 2;
            }
            b'[' => {
                if let Some(rel) = raw[i + 1..].iter().position(|&c| c == b']') {
                    let body = &raw[i + 1..i + 1 + rel];
                    if let Ok(s) = std::str::from_utf8(body) {
                        if let Some((a, b)) = s.split_once(',') {
                            if let (Ok(start), Ok(end)) = (a.parse::<i32>(), b.parse::<i32>()) {
                                out.push(ZshGlobQualifier::Slice {
                                    start,
                                    end: Some(end),
                                });
                                i += rel + 2;
                                continue;
                            }
                        } else if let Ok(start) = s.parse::<i32>() {
                            out.push(ZshGlobQualifier::Slice { start, end: None });
                            i += rel + 2;
                            continue;
                        }
                    }
                    out.push(ZshGlobQualifier::Raw(SmallBytes::from_slice(
                        &raw[i..i + rel + 2],
                    )));
                    i += rel + 2;
                } else {
                    out.push(ZshGlobQualifier::Raw(SmallBytes::from_slice(&raw[i..])));
                    break;
                }
            }
            _ => {
                out.push(ZshGlobQualifier::Raw(SmallBytes::from_slice(&raw[i..=i])));
                i += 1;
            }
        }
    }
    out
}

pub(crate) fn skip_single_quoted(bytes: &[u8], open: usize) -> Option<usize> {
    let mut i = open + 1;
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            return Some(i + 1);
        }
        i += 1;
    }
    None
}

pub(crate) fn skip_ansi_c_quoted(bytes: &[u8], dollar: usize) -> Option<usize> {
    let mut i = dollar + 2;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i = (i + 2).min(bytes.len());
            continue;
        }
        if bytes[i] == b'\'' {
            return Some(i + 1);
        }
        i += 1;
    }
    None
}

pub(crate) fn skip_backtick(bytes: &[u8], open: usize) -> Option<usize> {
    let mut i = open + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i = (i + 2).min(bytes.len());
            continue;
        }
        if bytes[i] == b'`' {
            return Some(i + 1);
        }
        i += 1;
    }
    None
}

pub(crate) fn skip_double_quoted(bytes: &[u8], open: usize) -> Option<usize> {
    let mut i = open + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i = (i + 2).min(bytes.len()),
            b'"' => return Some(i + 1),
            b'$' if bytes.get(i + 1) == Some(&b'{') => {
                i = find_matching_param_brace(bytes, i + 1, true)? + 1;
            }
            b'$' if bytes.get(i + 1) == Some(&b'(') => {
                if bytes.get(i + 2) == Some(&b'(') {
                    i = find_arith_end(bytes, i + 3)? + 2;
                } else {
                    i = find_matching_paren_shell(bytes, i + 1)? + 1;
                }
            }
            b'$' if bytes.get(i + 1) == Some(&b'\'') => {
                i = skip_ansi_c_quoted(bytes, i)?;
            }
            b'`' => {
                i = skip_backtick(bytes, i)?;
            }
            _ => i += 1,
        }
    }
    None
}

pub(crate) fn find_matching_param_brace(
    bytes: &[u8],
    open: usize,
    in_double: bool,
) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = open;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'\'' if !in_double => i = skip_single_quoted(bytes, i)?,
            b'"' => i = skip_double_quoted(bytes, i)?,
            b'`' => i = skip_backtick(bytes, i)?,
            b'$' if bytes.get(i + 1) == Some(&b'\'') => {
                i = skip_ansi_c_quoted(bytes, i)?;
            }
            b'$' if bytes.get(i + 1) == Some(&b'{') => {
                if i == open {
                    depth += 1;
                    i += 1;
                } else {
                    i = find_matching_param_brace(bytes, i + 1, in_double)? + 1;
                }
            }
            b'$' if bytes.get(i + 1) == Some(&b'(') => {
                if bytes.get(i + 2) == Some(&b'(') {
                    i = find_arith_end(bytes, i + 3)? + 2;
                } else {
                    i = find_matching_paren_shell(bytes, i + 1)? + 1;
                }
            }
            b'{' if i == open || !in_double => {
                depth += 1;
                i += 1;
            }
            b'}' => {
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

pub(crate) fn find_matching_brace(bytes: &[u8], open: usize) -> Option<usize> {
    find_matching_param_brace(bytes, open, false)
}

pub(crate) fn find_matching_paren_shell(bytes: &[u8], open: usize) -> Option<usize> {
    if bytes.get(open) != Some(&b'(') {
        return None;
    }
    let mut tracker = CaseParenTracker::new();
    let mut i = open + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                tracker.on_opaque_part();
                i = (i + 2).min(bytes.len());
            }
            b'\'' => {
                tracker.on_opaque_part();
                i = skip_single_quoted(bytes, i)?;
            }
            b'"' => {
                tracker.on_opaque_part();
                i = skip_double_quoted(bytes, i)?;
            }
            b'`' => {
                tracker.on_opaque_part();
                i = skip_backtick(bytes, i)?;
            }
            b'$' if bytes.get(i + 1) == Some(&b'\'') => {
                tracker.on_opaque_part();
                i = skip_ansi_c_quoted(bytes, i)?;
            }
            b'$' if bytes.get(i + 1) == Some(&b'{') => {
                tracker.on_opaque_part();
                i = find_matching_brace(bytes, i + 1)? + 1;
            }
            b'$' if bytes.get(i + 1) == Some(&b'(') => {
                tracker.on_opaque_part();
                if bytes.get(i + 2) == Some(&b'(') {
                    i = find_arith_end(bytes, i + 3)? + 2;
                } else {
                    i = find_matching_paren_shell(bytes, i + 1)? + 1;
                }
            }
            b'#' if i == open + 1 || matches!(bytes[i - 1], b' ' | b'\t' | b'\n' | b';' | b'(') => {
                tracker.on_comment();
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'[' if tracker.in_case_pattern() => {
                tracker.on_opaque_part();
                i = skip_bracket_class(bytes, i);
            }
            b' ' | b'\t' | b'\r' => {
                tracker.on_whitespace();
                i += 1;
            }
            b'\n' => {
                tracker.on_newline();
                i += 1;
            }
            b';' => {
                if tracker.on_semi(bytes.get(i + 1).copied()) {
                    i += 2;
                    if bytes.get(i - 1) == Some(&b';') && bytes.get(i) == Some(&b'&') {
                        i += 1;
                    }
                } else {
                    i += 1;
                }
            }
            b'&' | b'|' => {
                tracker.on_amp_or_pipe();
                i += 1;
            }
            b'(' => {
                tracker.on_lparen();
                i += 1;
            }
            b')' => {
                if tracker.on_rparen(bytes.get(i + 1).copied()) {
                    return Some(i);
                }
                i += 1;
            }
            other => {
                tracker.on_word_byte(other);
                i += 1;
            }
        }
    }
    None
}

fn skip_bracket_class(bytes: &[u8], open: usize) -> usize {
    let mut i = open + 1;
    let mut first = true;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i = (i + 2).min(bytes.len());
            first = false;
            continue;
        }
        if bytes[i] == b'[' && bytes.get(i + 1) == Some(&b':') {
            i += 2;
            while i < bytes.len() {
                if bytes[i] == b':' && bytes.get(i + 1) == Some(&b']') {
                    i += 2;
                    break;
                }
                i += 1;
            }
            first = false;
            continue;
        }
        let b = bytes[i];
        i += 1;
        if b == b']' && !first {
            return i;
        }
        if !(first && matches!(b, b'!' | b'^')) {
            first = false;
        }
    }
    i
}

pub(crate) fn find_matching_paren(bytes: &[u8], open: usize) -> Option<usize> {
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
            b'#' if i > open && matches!(bytes[i - 1], b' ' | b'\t' | b'\n' | b';' | b'(') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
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

pub(crate) fn find_arith_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = start;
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
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' if depth > 0 => {
                depth -= 1;
                i += 1;
            }
            b')' if bytes.get(i + 1) == Some(&b')') => return Some(i),
            b')' => return None,
            _ => i += 1,
        }
    }
    None
}

fn split_top_level(bytes: &[u8], sep: u8) -> Vec<&[u8]> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                i = (i + 2).min(bytes.len());
                continue;
            }
            b'\'' => {
                i = skip_single_quoted(bytes, i).unwrap_or(bytes.len());
                continue;
            }
            b'"' => {
                i = skip_double_quoted(bytes, i).unwrap_or(bytes.len());
                continue;
            }
            b'`' => {
                i = skip_backtick(bytes, i).unwrap_or(bytes.len());
                continue;
            }
            b'$' if bytes.get(i + 1) == Some(&b'\'') => {
                i = skip_ansi_c_quoted(bytes, i).unwrap_or(bytes.len());
                continue;
            }
            b'$' if bytes.get(i + 1) == Some(&b'{') => {
                i = find_matching_brace(bytes, i + 1).map_or(bytes.len(), |e| e + 1);
                continue;
            }
            b'$' if bytes.get(i + 1) == Some(&b'(') => {
                i = if bytes.get(i + 2) == Some(&b'(') {
                    find_arith_end(bytes, i + 3).map_or(bytes.len(), |e| e + 2)
                } else {
                    find_matching_paren_shell(bytes, i + 1).map_or(bytes.len(), |e| e + 1)
                };
                continue;
            }
            b'{' => brace_depth += 1,
            b'}' => brace_depth = brace_depth.saturating_sub(1),
            b'(' => paren_depth += 1,
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b if b == sep && brace_depth == 0 && paren_depth == 0 => {
                parts.push(&bytes[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    parts.push(&bytes[start..]);
    parts
}

/// Strips shell quotes from a here-document delimiter, returning `(delimiter, was_quoted)`.
#[must_use]
pub(crate) fn unquote_heredoc_delimiter(raw: &[u8], rc_quotes: bool) -> (SmallBytes, bool) {
    let mut out = Vec::with_capacity(raw.len());
    let mut quoted = false;
    let mut i = 0usize;
    while i < raw.len() {
        match raw[i] {
            b'$' if raw.get(i + 1) == Some(&b'\'') => {
                quoted = true;
                if let Ok((decoded, next_i)) = crate::word::ansi_c::parse_ansi_c_quoted(
                    raw,
                    i,
                    osh_core::Span::new(osh_core::SourceId(0), 0, 0),
                ) {
                    out.extend_from_slice(decoded.as_bytes());
                    i = next_i;
                } else {
                    out.push(b'$');
                    i += 1;
                }
            }
            b'\'' => {
                quoted = true;
                i += 1;
                while i < raw.len() {
                    if raw[i] == b'\'' {
                        if rc_quotes && raw.get(i + 1) == Some(&b'\'') {
                            out.push(b'\'');
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    out.push(raw[i]);
                    i += 1;
                }
            }
            b'"' => {
                quoted = true;
                i += 1;
                while i < raw.len() && raw[i] != b'"' {
                    if raw[i] == b'\\'
                        && matches!(raw.get(i + 1), Some(b'"' | b'\\' | b'$' | b'`' | b'\n'))
                    {
                        i += 1;
                    }
                    out.push(raw[i]);
                    i += 1;
                }
                if i < raw.len() {
                    i += 1;
                }
            }
            b'\\' => {
                quoted = true;
                i += 1;
                if i < raw.len() {
                    out.push(raw[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    (SmallBytes::from(out), quoted)
}
