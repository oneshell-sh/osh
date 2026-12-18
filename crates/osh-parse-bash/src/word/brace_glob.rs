//! Tilde, brace expansion, extglob, and character-class parsing helpers for `word.rs`.

use osh_core::{SmallBytes, Span};
use osh_frontend::Diagnostic;
use osh_hir::{BraceExpr, CharClassItem, GlobPart, TildePrefix, WordId};
use smallvec::SmallVec;

use crate::scan::{
    find_matching_brace, skip_ansi_c_quoted, skip_double_quoted, skip_single_quoted,
};

use super::{WordCtx, parse_word_expr};

pub(super) fn try_parse_tilde(raw: &[u8], stop_at_colon: bool) -> Option<(TildePrefix, usize)> {
    let end = raw
        .iter()
        .position(|&b| b == b'/' || (stop_at_colon && b == b':'))
        .unwrap_or(raw.len());
    let name = &raw[1..end];
    if name.is_empty() {
        return Some((TildePrefix::Home, 1));
    }
    if name == b"+" {
        return Some((TildePrefix::Pwd, end));
    }
    if name == b"-" {
        return Some((TildePrefix::OldPwd, end));
    }
    if name
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Some((TildePrefix::User(SmallBytes::from_slice(name)), end));
    }
    None
}

pub(super) fn try_parse_brace(
    raw: &[u8],
    start: usize,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<Option<(BraceExpr, usize)>, Diagnostic> {
    let Some(end) = find_matching_brace(raw, start) else {
        return Ok(None);
    };
    let inner = &raw[start + 1..end];
    if inner.is_empty() {
        return Ok(None);
    }
    let alts = split_brace_commas(inner);
    if alts.len() >= 2 {
        let mut ids: SmallVec<[WordId; 4]> = SmallVec::with_capacity(alts.len());
        for alt in alts {
            let w = parse_word_expr(alt, span, ctx)?;
            ids.push(ctx.unit.alloc_word(w, span));
        }
        return Ok(Some((BraceExpr::Alternation(ids), end + 1)));
    }
    if let Some(seq) = try_parse_brace_seq(inner) {
        return Ok(Some((seq, end + 1)));
    }
    Ok(None)
}

fn split_brace_commas(inner: &[u8]) -> Vec<&[u8]> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut i = 0usize;
    while i < inner.len() {
        match inner[i] {
            b'\\' => i += 2,
            b'\'' => i = skip_single_quoted(inner, i).unwrap_or(inner.len()),
            b'"' => i = skip_double_quoted(inner, i).unwrap_or(inner.len()),
            b'$' if inner.get(i + 1) == Some(&b'\'') => {
                i = skip_ansi_c_quoted(inner, i).unwrap_or(inner.len());
            }
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b',' if depth == 0 => {
                parts.push(&inner[start..i]);
                start = i + 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    parts.push(&inner[start..]);
    parts
}

fn try_parse_brace_seq(inner: &[u8]) -> Option<BraceExpr> {
    let s = std::str::from_utf8(inner).ok()?;
    let pieces: Vec<&str> = s.split("..").collect();
    if pieces.len() != 2 && pieces.len() != 3 {
        return None;
    }
    let step: Option<i64> = if pieces.len() == 3 {
        let v = pieces[2].parse::<i64>().ok()?;
        if v == 0 {
            return None;
        }
        Some(v)
    } else {
        None
    };
    if let (Ok(a), Ok(b)) = (pieces[0].parse::<i64>(), pieces[1].parse::<i64>()) {
        let pad_a = leading_zero_width(pieces[0]);
        let pad_b = leading_zero_width(pieces[1]);
        let pad_width = pad_a.max(pad_b);
        return Some(BraceExpr::IntSeq {
            start: a,
            end: b,
            step,
            pad_width,
        });
    }
    let a_chars: Vec<char> = pieces[0].chars().collect();
    let b_chars: Vec<char> = pieces[1].chars().collect();
    if a_chars.len() == 1
        && b_chars.len() == 1
        && a_chars[0].is_ascii_alphabetic()
        && b_chars[0].is_ascii_alphabetic()
    {
        return Some(BraceExpr::CharSeq {
            start: a_chars[0],
            end: b_chars[0],
            step,
        });
    }
    None
}

fn leading_zero_width(s: &str) -> u8 {
    let digits = s.strip_prefix('-').unwrap_or(s);
    if digits.len() > 1 && digits.starts_with('0') {
        s.len().min(u8::MAX as usize) as u8
    } else {
        0
    }
}

pub(super) fn parse_extglob_alts(
    inner: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> Result<SmallVec<[WordId; 2]>, Diagnostic> {
    let mut out = SmallVec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut i = 0usize;
    while i < inner.len() {
        match inner[i] {
            b'\\' => i += 2,
            b'\'' => i = skip_single_quoted(inner, i).unwrap_or(inner.len()),
            b'"' => i = skip_double_quoted(inner, i).unwrap_or(inner.len()),
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b'|' if depth == 0 => {
                let w = parse_word_expr(&inner[start..i], span, ctx)?;
                out.push(ctx.unit.alloc_word(w, span));
                start = i + 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    let w = parse_word_expr(&inner[start..], span, ctx)?;
    out.push(ctx.unit.alloc_word(w, span));
    Ok(out)
}

pub(super) fn try_parse_char_class(raw: &[u8], start: usize) -> Option<(GlobPart, usize)> {
    let mut i = start + 1;
    let mut negated = false;
    if matches!(raw.get(i), Some(b'!' | b'^')) {
        negated = true;
        i += 1;
    }
    let mut items: SmallVec<[CharClassItem; 4]> = SmallVec::new();
    let mut first = true;
    while i < raw.len() {
        if raw[i] == b']' && !first {
            return Some((GlobPart::CharClass { negated, items }, i + 1));
        }
        first = false;
        if raw[i] == b'['
            && raw.get(i + 1) == Some(&b':')
            && let Some(rel) = raw[i + 2..].windows(2).position(|w| w == b":]")
        {
            let name = SmallBytes::from_slice(&raw[i + 2..i + 2 + rel]);
            items.push(CharClassItem::Named(name));
            i += 2 + rel + 2;
            continue;
        }
        let ch = if raw[i] == b'\\' && i + 1 < raw.len() {
            i += 1;
            raw[i]
        } else {
            raw[i]
        };
        if raw.get(i + 1) == Some(&b'-')
            && let Some(&hi) = raw.get(i + 2)
            && hi != b']'
        {
            items.push(CharClassItem::Range(ch, hi));
            i += 3;
        } else {
            items.push(CharClassItem::Byte(ch));
            i += 1;
        }
    }
    None
}
