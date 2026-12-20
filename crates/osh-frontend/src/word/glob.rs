//! Tildes, braces and extended globs.

use osh_core::Span;
use osh_hir::{BraceExpr, ExtGlobKind, GlobPart, TildePrefix, WordId, WordPart};
use smallvec::SmallVec;

use super::{WordCtx, WordSyntax, parse_word_pattern};
use crate::context::Diagnostic;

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
        [b'+' | b'-', digits @ ..] if S::ZSH && digits.iter().all(u8::is_ascii_digit) => {
            TildePrefix::DirStack { offset: offset()? }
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
