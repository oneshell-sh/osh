//! Linear two-pointer and memoized general glob execution engine.

use crate::compiled::{ByteSet, CaseMode, GlobNode, LinearAtom};
use crate::matcher::approx::match_approx_span;
use crate::matcher::repeat::{FailMemo, match_repeat_exact, repeat_reachable_ends};

/// Byte length of the UTF-8 character starting at `bytes[0]`, or `1` for an invalid byte.
#[inline]
pub(super) fn utf8_char_len(bytes: &[u8]) -> usize {
    let Some(&b0) = bytes.first() else {
        return 0;
    };
    if b0 < 0x80 {
        return 1;
    }
    let expected = match b0 {
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => return 1,
    };
    if bytes.len() >= expected && std::str::from_utf8(&bytes[..expected]).is_ok() {
        expected
    } else {
        1
    }
}

/// Byte length of the UTF-8 character ending at `bytes.len()`, or `1` for an invalid byte.
#[inline]
pub(super) fn prev_utf8_char_len(bytes: &[u8]) -> usize {
    let len = bytes.len();
    if len == 0 {
        return 0;
    }
    if bytes[len - 1] < 0x80 {
        return 1;
    }
    for back in 2..=len.min(4) {
        if utf8_char_len(&bytes[len - back..]) == back {
            return back;
        }
    }
    1
}

/// Returns `true` if `pos` is a UTF-8 character boundary within `text` (invalid bytes are 1-byte chars).
#[inline]
pub(super) fn is_utf8_boundary(text: &[u8], pos: usize) -> bool {
    if pos == 0 || pos == text.len() || (text[pos] & 0xC0) != 0x80 {
        return true;
    }
    for back in 1..=pos.min(3) {
        if utf8_char_len(&text[pos - back..]) > back {
            return false;
        }
    }
    true
}

#[derive(Copy, Clone)]
pub(super) enum SingleBytePred {
    Any,
    Byte(u8),
    Class(ByteSet),
}

impl SingleBytePred {
    #[inline]
    pub(super) fn from_node(node: &GlobNode, multibyte: bool) -> Option<Self> {
        match node {
            GlobNode::AnyByte if !multibyte => Some(Self::Any),
            GlobNode::CharClass(set) if !multibyte || set.is_ascii_only() => {
                Some(Self::Class(*set))
            }
            GlobNode::Literal(lit)
                if lit.len() == 1 && (!multibyte || lit.as_bytes()[0] < 0x80) =>
            {
                Some(Self::Byte(lit.as_bytes()[0]))
            }
            _ => None,
        }
    }

    #[inline]
    pub(super) fn matches(self, byte: u8, nocase: bool) -> bool {
        match self {
            Self::Any => true,
            Self::Byte(b) => eq_byte(byte, b, nocase),
            Self::Class(set) => set.contains(byte),
        }
    }
}

#[inline]
fn eq_byte(a: u8, b: u8, nocase: bool) -> bool {
    if nocase {
        a.eq_ignore_ascii_case(&b)
    } else {
        a == b
    }
}

#[inline]
fn eq_bytes(a: &[u8], b: &[u8], nocase: bool) -> bool {
    if nocase {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// Zero-allocation O(N) iterative two-pointer glob matcher for `*`, `?`, literals, and `[...]`.
pub(super) fn match_linear(
    atoms: &[LinearAtom],
    text: &[u8],
    nocase: bool,
    multibyte: bool,
) -> bool {
    let mut pi = 0usize;
    let mut ti = 0usize;
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < text.len() {
        if pi < atoms.len() {
            match atoms[pi] {
                LinearAtom::Star => {
                    star_pi = Some(pi);
                    star_ti = ti;
                    pi += 1;
                    continue;
                }
                LinearAtom::AnyByte => {
                    pi += 1;
                    ti += if multibyte {
                        utf8_char_len(&text[ti..])
                    } else {
                        1
                    };
                    continue;
                }
                LinearAtom::Byte(b) if eq_byte(text[ti], b, nocase) => {
                    pi += 1;
                    ti += 1;
                    continue;
                }
                LinearAtom::Class(set) if set.contains(text[ti]) => {
                    pi += 1;
                    ti += 1;
                    continue;
                }
                _ => {}
            }
        }
        if let Some(sp) = star_pi {
            star_ti += if multibyte {
                utf8_char_len(&text[star_ti..])
            } else {
                1
            };
            ti = star_ti;
            pi = sp + 1;
        } else {
            return false;
        }
    }

    while pi < atoms.len() && matches!(atoms[pi], LinearAtom::Star) {
        pi += 1;
    }
    pi == atoms.len()
}

#[inline]
fn eq_bytes_case(text: &[u8], pat: &[u8], mode: CaseMode) -> bool {
    if text.len() != pat.len() {
        return false;
    }
    match mode {
        CaseMode::Sensitive => text == pat,
        CaseMode::Insensitive => text.eq_ignore_ascii_case(pat),
        CaseMode::LowerMatchesUpper => text
            .iter()
            .zip(pat.iter())
            .all(|(&t, &p)| t == p || (p.is_ascii_lowercase() && t == p.to_ascii_uppercase())),
    }
}

fn contains_anchors(node: &GlobNode) -> bool {
    match node {
        GlobNode::StartAnchor | GlobNode::EndAnchor => true,
        GlobNode::Seq(ns) | GlobNode::Alt(ns) => ns.iter().any(contains_anchors),
        GlobNode::Repeat { inner, .. }
        | GlobNode::Negate(inner)
        | GlobNode::Approx { inner, .. } => contains_anchors(inner),
        GlobNode::Exclude { include, excludes } => {
            contains_anchors(include) || excludes.iter().any(contains_anchors)
        }
        GlobNode::Literal(_)
        | GlobNode::LiteralCase { .. }
        | GlobNode::AnyByte
        | GlobNode::CharClass(_)
        | GlobNode::UnicodeClass(_)
        | GlobNode::Star
        | GlobNode::NumericRange { .. }
        | GlobNode::NeverMatch => false,
    }
}

pub(super) fn match_node_span(
    node: &GlobNode,
    full_text: &[u8],
    start: usize,
    end: usize,
    nocase: bool,
    multibyte: bool,
) -> bool {
    let text = &full_text[start..end];
    match node {
        GlobNode::NeverMatch => false,
        GlobNode::Literal(lit) => eq_bytes(text, lit.as_bytes(), nocase),
        GlobNode::LiteralCase { bytes, mode } => eq_bytes_case(text, bytes.as_bytes(), *mode),
        GlobNode::AnyByte => {
            if multibyte {
                !text.is_empty() && utf8_char_len(text) == text.len()
            } else {
                text.len() == 1
            }
        }
        GlobNode::CharClass(set) => text.len() == 1 && set.contains(text[0]),
        GlobNode::UnicodeClass(uc) => uc.match_at(text, 0, multibyte) == Some(text.len()),
        GlobNode::Star => true,
        GlobNode::Alt(branches) => branches
            .iter()
            .any(|b| match_node_span(b, full_text, start, end, nocase, multibyte)),
        GlobNode::Negate(inner) => {
            !match_node_span(inner, full_text, start, end, nocase, multibyte)
        }
        GlobNode::Exclude { include, excludes } => {
            match_node_span(include, full_text, start, end, nocase, multibyte)
                && !excludes
                    .iter()
                    .any(|e| match_node_span(e, full_text, start, end, nocase, multibyte))
        }
        GlobNode::Approx { max_errors, inner } => {
            match_approx_span(inner, full_text, start, end, *max_errors, nocase, multibyte)
        }
        GlobNode::NumericRange { start: lo, end: hi } => matches_numeric_range(text, *lo, *hi),
        GlobNode::StartAnchor => start == 0 && end == 0,
        GlobNode::EndAnchor => start == full_text.len() && end == full_text.len(),
        GlobNode::Repeat { inner, min, max } => {
            match_repeat_exact(inner, *min, *max, full_text, start, end, nocase, multibyte)
        }
        GlobNode::Seq(nodes) => match_seq_root(nodes, full_text, start, end, nocase, multibyte),
    }
}

fn match_seq_root(
    mut nodes: &[GlobNode],
    full_text: &[u8],
    mut start: usize,
    mut end: usize,
    nocase: bool,
    multibyte: bool,
) -> bool {
    let has_anchors = nodes.iter().any(contains_anchors);
    if !has_anchors {
        while let Some((first, rest)) = nodes.split_first() {
            let text = &full_text[start..end];
            match first {
                GlobNode::Literal(lit) => {
                    let b = lit.as_bytes();
                    if text.len() < b.len()
                        || !eq_bytes(&text[..b.len()], b, nocase)
                        || (multibyte && !is_utf8_boundary(text, b.len()))
                    {
                        return false;
                    }
                    start += b.len();
                    nodes = rest;
                }
                GlobNode::LiteralCase { bytes, mode } => {
                    let b = bytes.as_bytes();
                    if text.len() < b.len()
                        || !eq_bytes_case(&text[..b.len()], b, *mode)
                        || (multibyte && !is_utf8_boundary(text, b.len()))
                    {
                        return false;
                    }
                    start += b.len();
                    nodes = rest;
                }
                GlobNode::AnyByte => {
                    if text.is_empty() {
                        return false;
                    }
                    let step = if multibyte { utf8_char_len(text) } else { 1 };
                    start += step;
                    nodes = rest;
                }
                GlobNode::CharClass(set) => {
                    if text.is_empty()
                        || (multibyte && utf8_char_len(text) != 1)
                        || !set.contains(text[0])
                    {
                        return false;
                    }
                    start += 1;
                    nodes = rest;
                }
                GlobNode::UnicodeClass(uc) => {
                    let Some(step) = uc.match_at(text, 0, multibyte) else {
                        return false;
                    };
                    start += step;
                    nodes = rest;
                }
                _ => break,
            }
        }
        while let Some((last, rest)) = nodes.split_last() {
            let text = &full_text[start..end];
            match last {
                GlobNode::Literal(lit) => {
                    let b = lit.as_bytes();
                    if text.len() < b.len()
                        || !eq_bytes(&text[text.len() - b.len()..], b, nocase)
                        || (multibyte && !is_utf8_boundary(text, text.len() - b.len()))
                    {
                        return false;
                    }
                    end -= b.len();
                    nodes = rest;
                }
                GlobNode::LiteralCase { bytes, mode } => {
                    let b = bytes.as_bytes();
                    if text.len() < b.len()
                        || !eq_bytes_case(&text[text.len() - b.len()..], b, *mode)
                        || (multibyte && !is_utf8_boundary(text, text.len() - b.len()))
                    {
                        return false;
                    }
                    end -= b.len();
                    nodes = rest;
                }
                GlobNode::AnyByte => {
                    if text.is_empty() {
                        return false;
                    }
                    let step = if multibyte {
                        prev_utf8_char_len(text)
                    } else {
                        1
                    };
                    end -= step;
                    nodes = rest;
                }
                GlobNode::CharClass(set) => {
                    if text.is_empty()
                        || (multibyte && prev_utf8_char_len(text) != 1)
                        || !set.contains(text[text.len() - 1])
                    {
                        return false;
                    }
                    end -= 1;
                    nodes = rest;
                }
                _ => break,
            }
        }
    }
    match nodes {
        [] => start == end,
        [single] => match_node_span(single, full_text, start, end, nocase, multibyte),
        _ => {
            let mut memo = FailMemo::new(nodes.len() + 1, (end - start) + 1);
            match_seq(
                nodes, 0, full_text, start, start, end, nocase, multibyte, &mut memo,
            )
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "memoized sequence matcher threads node slice, index, full text bounds, nocase, multibyte, and fail memo"
)]
fn match_seq(
    nodes: &[GlobNode],
    idx: usize,
    full_text: &[u8],
    base_start: usize,
    pos: usize,
    end: usize,
    nocase: bool,
    multibyte: bool,
    memo: &mut FailMemo,
) -> bool {
    if idx == nodes.len() {
        return pos == end;
    }
    if idx + 1 == nodes.len() {
        return match_node_span(&nodes[idx], full_text, pos, end, nocase, multibyte);
    }
    let rel_pos = pos - base_start;
    if memo.is_failed(idx, rel_pos) {
        return false;
    }

    let matched = match &nodes[idx] {
        GlobNode::NeverMatch => false,
        GlobNode::Literal(lit) => {
            let b = lit.as_bytes();
            end - pos >= b.len()
                && eq_bytes(&full_text[pos..pos + b.len()], b, nocase)
                && (!multibyte
                    || (is_utf8_boundary(full_text, pos)
                        && is_utf8_boundary(full_text, pos + b.len())))
                && match_seq(
                    nodes,
                    idx + 1,
                    full_text,
                    base_start,
                    pos + b.len(),
                    end,
                    nocase,
                    multibyte,
                    memo,
                )
        }
        GlobNode::LiteralCase { bytes, mode } => {
            let b = bytes.as_bytes();
            end - pos >= b.len()
                && eq_bytes_case(&full_text[pos..pos + b.len()], b, *mode)
                && (!multibyte
                    || (is_utf8_boundary(full_text, pos)
                        && is_utf8_boundary(full_text, pos + b.len())))
                && match_seq(
                    nodes,
                    idx + 1,
                    full_text,
                    base_start,
                    pos + b.len(),
                    end,
                    nocase,
                    multibyte,
                    memo,
                )
        }
        GlobNode::AnyByte => {
            if pos < end {
                let step = if multibyte {
                    utf8_char_len(&full_text[pos..end])
                } else {
                    1
                };
                match_seq(
                    nodes,
                    idx + 1,
                    full_text,
                    base_start,
                    pos + step,
                    end,
                    nocase,
                    multibyte,
                    memo,
                )
            } else {
                false
            }
        }
        GlobNode::CharClass(set) => {
            pos < end
                && (!multibyte || utf8_char_len(&full_text[pos..end]) == 1)
                && set.contains(full_text[pos])
                && match_seq(
                    nodes,
                    idx + 1,
                    full_text,
                    base_start,
                    pos + 1,
                    end,
                    nocase,
                    multibyte,
                    memo,
                )
        }
        GlobNode::UnicodeClass(uc) => {
            if let Some(step) = uc.match_at(&full_text[..end], pos, multibyte) {
                match_seq(
                    nodes,
                    idx + 1,
                    full_text,
                    base_start,
                    pos + step,
                    end,
                    nocase,
                    multibyte,
                    memo,
                )
            } else {
                false
            }
        }
        GlobNode::Star => (pos..=end).rev().any(|next_pos| {
            (!multibyte || is_utf8_boundary(full_text, next_pos))
                && match_seq(
                    nodes,
                    idx + 1,
                    full_text,
                    base_start,
                    next_pos,
                    end,
                    nocase,
                    multibyte,
                    memo,
                )
        }),
        GlobNode::NumericRange { start: lo, end: hi } => {
            let mut k = pos;
            while k < end && full_text[k].is_ascii_digit() {
                k += 1;
            }
            ((pos + 1)..=k).rev().any(|e| {
                matches_numeric_range(&full_text[pos..e], *lo, *hi)
                    && match_seq(
                        nodes,
                        idx + 1,
                        full_text,
                        base_start,
                        e,
                        end,
                        nocase,
                        multibyte,
                        memo,
                    )
            })
        }
        GlobNode::StartAnchor => {
            pos == 0
                && match_seq(
                    nodes,
                    idx + 1,
                    full_text,
                    base_start,
                    pos,
                    end,
                    nocase,
                    multibyte,
                    memo,
                )
        }
        GlobNode::EndAnchor => {
            pos == full_text.len()
                && match_seq(
                    nodes,
                    idx + 1,
                    full_text,
                    base_start,
                    pos,
                    end,
                    nocase,
                    multibyte,
                    memo,
                )
        }
        GlobNode::Repeat { inner, min, max } => {
            if let Some(pred) = SingleBytePred::from_node(inner, multibyte) {
                let rem = end - pos;
                let cap = max.map_or(rem, |m| rem.min(usize::from(m)));
                let mut run = 0usize;
                while run < cap && pred.matches(full_text[pos + run], nocase) {
                    run += 1;
                }
                let lo = usize::from(*min);
                run >= lo
                    && (lo..=run).rev().any(|off| {
                        match_seq(
                            nodes,
                            idx + 1,
                            full_text,
                            base_start,
                            pos + off,
                            end,
                            nocase,
                            multibyte,
                            memo,
                        )
                    })
            } else {
                let valid = repeat_reachable_ends(
                    inner, *min, *max, full_text, pos, end, nocase, multibyte,
                );
                (0..valid.len()).rev().any(|off| {
                    valid[off]
                        && match_seq(
                            nodes,
                            idx + 1,
                            full_text,
                            base_start,
                            pos + off,
                            end,
                            nocase,
                            multibyte,
                            memo,
                        )
                })
            }
        }
        other => (pos..=end).rev().any(|next_pos| {
            (!multibyte || is_utf8_boundary(full_text, next_pos))
                && match_node_span(other, full_text, pos, next_pos, nocase, multibyte)
                && match_seq(
                    nodes,
                    idx + 1,
                    full_text,
                    base_start,
                    next_pos,
                    end,
                    nocase,
                    multibyte,
                    memo,
                )
        }),
    };

    if !matched {
        memo.mark_failed(idx, rel_pos);
    }
    matched
}

fn matches_numeric_range(text: &[u8], start: Option<u64>, end: Option<u64>) -> bool {
    if text.is_empty() || !text.iter().all(u8::is_ascii_digit) {
        return false;
    }
    let mut val = 0u64;
    let mut overflowed = false;
    for &b in text {
        let digit = u64::from(b - b'0');
        match val.checked_mul(10).and_then(|v| v.checked_add(digit)) {
            Some(next) => val = next,
            None => {
                overflowed = true;
                break;
            }
        }
    }
    if overflowed {
        return end.is_none();
    }
    if let Some(lo) = start
        && val < lo
    {
        return false;
    }
    if let Some(hi) = end
        && val > hi
    {
        return false;
    }
    true
}
