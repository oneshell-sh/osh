//! Tildes, braces and extended globs.

use osh_core::Span;
use osh_hir::{BraceExpr, ExtGlobKind, GlobPart, TildePrefix, WordId, WordPart};
use smallvec::SmallVec;

use super::{WordCtx, WordSyntax, parse_word_pattern};
use crate::context::Diagnostic;
use crate::scan::Scanner;

/// Parses the tilde prefix at the start of `raw` and returns its length.
pub(super) fn parse_tilde<S: WordSyntax>(
    raw: &[u8],
    in_assignment: bool,
    ctx: &mut WordCtx<'_, '_, S>,
) -> Option<(TildePrefix, usize)> {
    let end = raw
        .iter()
        .position(|&b| b == b'/' || (in_assignment && b == b':'))
        .unwrap_or(raw.len());
    let name = &raw[1..end];
    let offset = || std::str::from_utf8(name).ok()?.parse().ok();
    let prefix = match name {
        b"" => TildePrefix::Home,
        b"+" => TildePrefix::Pwd,
        b"-" => TildePrefix::OldPwd,
        [b'+' | b'-', digits @ ..]
            if S::ZSH && !digits.is_empty() && digits.iter().all(u8::is_ascii_digit) =>
        {
            if name.starts_with(b"-") && digits.iter().all(|&b| b == b'0') {
                TildePrefix::User(osh_core::SmallBytes::from_slice(name))
            } else {
                TildePrefix::DirStack { offset: offset()? }
            }
        }
        _ if name
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')) =>
        {
            S::tilde_name(name, ctx)
        }
        _ => return None,
    };
    Some((prefix, end))
}

/// Parses the brace expression whose `{` is at `open`. `None` means that the `{` is a literal.
pub(super) fn parse_brace<S: WordSyntax>(
    raw: &[u8],
    open: usize,
    span: Span,
    ctx: &mut WordCtx<'_, '_, S>,
) -> Result<Option<(BraceExpr, usize)>, Diagnostic> {
    let Some(close) = S::SCAN.find_matching_brace(raw, open) else {
        return Ok(None);
    };
    let inner = &raw[open + 1..close];
    let items = S::SCAN.split_top_level(inner, b',');
    let brace = if items.len() > 1 {
        BraceExpr::Alternation(alloc_patterns(&items, span, ctx)?)
    } else if let Some(sequence) = parse_sequence(inner, S::ZSH) {
        sequence
    } else if S::ZSH
        && inner.len() > 1
        && !inner
            .iter()
            .any(|b| matches!(b, b'{' | b'}') || b.is_ascii_whitespace())
    {
        let word = parse_word_pattern(inner, span, ctx)?;
        BraceExpr::Ccl(ctx.unit.alloc_word(word, span))
    } else {
        return Ok(None);
    };
    Ok(Some((brace, close + 1)))
}

/// Parses `start..end` or `start..end..step`.
fn parse_sequence(inner: &[u8], zsh: bool) -> Option<BraceExpr> {
    let mut items = std::str::from_utf8(inner).ok()?.split("..");
    let (start, end, step_text) = (items.next()?, items.next()?, items.next());
    if items.next().is_some() {
        return None;
    }
    let step = step_text.map(str::parse).transpose().ok()?;
    if let (Ok(first), Ok(last)) = (start.parse(), end.parse()) {
        let mut pad_width = leading_zero_width(start).max(leading_zero_width(end));
        if zsh {
            pad_width = pad_width.max(step_text.map_or(0, leading_zero_width));
        }
        return Some(BraceExpr::IntSeq {
            start: first,
            end: last,
            step,
            pad_width,
        });
    }
    let only_char = |text: &str| {
        let mut chars = text.chars();
        let first = chars.next().filter(|&c| {
            if zsh {
                c.is_ascii()
            } else {
                c.is_ascii_alphabetic()
            }
        })?;
        chars.next().is_none().then_some(first)
    };
    Some(BraceExpr::CharSeq {
        start: only_char(start)?,
        end: only_char(end)?,
        step,
    })
}

/// Returns the length of a number that starts with a zero, which pads the sequence.
fn leading_zero_width(text: &str) -> u8 {
    let digits = text.strip_prefix('-').unwrap_or(text);
    if digits.len() > 1 && digits.starts_with('0') {
        u8::try_from(text.len()).unwrap_or(u8::MAX)
    } else {
        0
    }
}

/// Parses `operator(body)`.
pub(super) fn parse_extglob<S: WordSyntax>(
    operator: u8,
    body: &[u8],
    span: Span,
    ctx: &mut WordCtx<'_, '_, S>,
) -> Result<WordPart, Diagnostic> {
    let kind = match operator {
        b'?' => ExtGlobKind::ZeroOrOne,
        b'*' => ExtGlobKind::ZeroOrMore,
        b'+' => ExtGlobKind::OneOrMore,
        b'@' => ExtGlobKind::ExactlyOne,
        _ => ExtGlobKind::Not,
    };
    let patterns: SmallVec<[WordId; 2]> =
        alloc_patterns(&S::SCAN.split_top_level(body, b'|'), span, ctx)?;
    Ok(WordPart::Glob(GlobPart::ExtGlob {
        kind,
        patterns: patterns.into_vec(),
    }))
}

fn alloc_patterns<S: WordSyntax, A>(
    items: &[&[u8]],
    span: Span,
    ctx: &mut WordCtx<'_, '_, S>,
) -> Result<SmallVec<A>, Diagnostic>
where
    A: smallvec::Array<Item = WordId>,
{
    items
        .iter()
        .map(|item| {
            let word = parse_word_pattern(item, span, ctx)?;
            Ok(ctx.unit.alloc_word(word, span))
        })
        .collect()
}

/// Expands Bash lexical braces that become unquoted inside nested `"..."` within `"${...}"`
/// (e.g. `"${letters["{2..6}"]}"` or `"${foo:-"{a,b}"}"`).
pub(crate) fn try_expand_cross_quote_brace(raw: &[u8]) -> Option<Vec<Vec<u8>>> {
    expand_cross_quote_rec(raw, 0)
}

fn expand_cross_quote_rec(raw: &[u8], depth: usize) -> Option<Vec<Vec<u8>>> {
    if depth >= 8 {
        return None;
    }
    let mut in_dquote = false;
    let mut in_squote = false;
    let mut param_depth = 0usize;
    let mut i = 0usize;
    while i < raw.len() {
        let b = raw[i];
        match b {
            b'\\' if !in_squote => {
                i = (i + 2).min(raw.len());
                continue;
            }
            b'\'' if !in_dquote => in_squote = !in_squote,
            b'"' if !in_squote => in_dquote = !in_dquote,
            b'$' if !in_squote && raw.get(i + 1) == Some(&b'{') => {
                if !in_dquote {
                    i = Scanner::BASH.find_matching_param_brace(raw, i + 1, false)? + 1;
                    continue;
                }
                param_depth += 1;
                i += 2;
                continue;
            }
            b'$' if !in_squote && raw.get(i + 1) == Some(&b'(') => {
                if raw.get(i + 2) == Some(&b'(')
                    && let Some(end) = Scanner::BASH.find_arith_end(raw, i + 3)
                {
                    i = end + 2;
                    continue;
                }
                i = Scanner::BASH.find_matching_paren_shell(raw, i + 1)? + 1;
                continue;
            }
            b'}' if !in_squote && !in_dquote && param_depth > 0 => param_depth -= 1,
            b'{' if !in_squote && !in_dquote && param_depth > 0 => {
                if let Some(close) = Scanner::BASH.find_matching_brace(raw, i)
                    && let Some(items) = expand_bash_brace_items(&raw[i + 1..close])
                {
                    let mut out = Vec::with_capacity(items.len());
                    for item in items {
                        let mut branch = Vec::with_capacity(raw.len());
                        branch.extend_from_slice(&raw[..i]);
                        branch.extend_from_slice(&item);
                        branch.extend_from_slice(&raw[close + 1..]);
                        if let Some(nested) = expand_cross_quote_rec(&branch, depth + 1) {
                            out.extend(nested);
                        } else {
                            out.push(branch);
                        }
                    }
                    return Some(out);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

pub(crate) fn expand_bash_brace_items(inner: &[u8]) -> Option<Vec<Vec<u8>>> {
    let parts = Scanner::BASH.split_top_level(inner, b',');
    if parts.len() > 1 {
        return Some(parts.into_iter().map(<[u8]>::to_vec).collect());
    }
    match parse_sequence(inner, false)? {
        BraceExpr::IntSeq {
            start,
            end,
            step,
            pad_width,
        } => {
            let step = step.unwrap_or(1);
            if step == 0 {
                return None;
            }
            let step = step.unsigned_abs();
            let steps = start.abs_diff(end) / step;
            if steps >= 4096 {
                return None;
            }
            let count = steps + 1;
            let mut out = Vec::with_capacity(count as usize);
            let mut cur = start;
            loop {
                let s = if pad_width > 0 {
                    if cur < 0 {
                        format!(
                            "-{:0width$}",
                            cur.unsigned_abs(),
                            width = (pad_width as usize).saturating_sub(1)
                        )
                    } else {
                        format!("{cur:0width$}", width = pad_width as usize)
                    }
                } else {
                    cur.to_string()
                };
                out.push(s.into_bytes());
                if start <= end {
                    match cur.checked_add_unsigned(step) {
                        Some(next) if next <= end => cur = next,
                        _ => break,
                    }
                } else {
                    match cur.checked_sub_unsigned(step) {
                        Some(next) if next >= end => cur = next,
                        _ => break,
                    }
                }
            }
            Some(out)
        }
        BraceExpr::CharSeq { start, end, step } => {
            let step = step.map_or(1, i64::unsigned_abs).max(1);
            let (a, b) = (u64::from(start as u32), u64::from(end as u32));
            let mut out = Vec::new();
            let mut cur = a;
            loop {
                let code = u32::try_from(cur).ok()?;
                let ch = char::from_u32(code)?;
                out.push(vec![ch as u8]);
                if a <= b {
                    match cur.checked_add(step) {
                        Some(next) if next <= b => cur = next,
                        _ => break,
                    }
                } else if cur < step || cur - step < b {
                    break;
                } else {
                    cur -= step;
                }
            }
            Some(out)
        }
        BraceExpr::Alternation(_) | BraceExpr::Ccl(_) => None,
    }
}
