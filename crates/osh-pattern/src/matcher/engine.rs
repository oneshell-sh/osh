//! Linear two-pointer and memoized general glob execution engine.

use crate::compiled::GlobNode;
use crate::matcher::approx::match_approx_span;
use crate::matcher::linear::{
    MatchFlags, SingleBytePred, at_period_dot, eq_bytes, eq_bytes_case, is_utf8_boundary,
    prev_utf8_char_len, starts_with_literal_slash, utf8_char_len,
};
use crate::matcher::repeat::{FailMemo, match_repeat_exact, repeat_reachable_ends};

pub(crate) fn contains_anchors(node: &GlobNode) -> bool {
    match node {
        GlobNode::StartAnchor | GlobNode::EndAnchor => true,
        GlobNode::Seq(ns) | GlobNode::Alt(ns) => ns.iter().any(contains_anchors),
        GlobNode::Capture { inner, .. }
        | GlobNode::Repeat { inner, .. }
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
    flags: MatchFlags,
) -> bool {
    let text = &full_text[start..end];
    let (nocase, multibyte) = (flags.nocase, flags.multibyte);
    match node {
        GlobNode::NeverMatch => false,
        GlobNode::Literal(lit) => eq_bytes(text, lit.as_bytes(), nocase),
        GlobNode::LiteralCase { bytes, mode } => eq_bytes_case(text, bytes.as_bytes(), *mode),
        GlobNode::AnyByte => {
            if at_period_dot(full_text, start, flags) {
                return false;
            }
            if flags.pathname && text.first() == Some(&b'/') {
                return false;
            }
            if multibyte {
                !text.is_empty() && utf8_char_len(text) == text.len()
            } else {
                text.len() == 1
            }
        }
        GlobNode::CharClass(set) => {
            !at_period_dot(full_text, start, flags)
                && !(flags.pathname && text.first() == Some(&b'/'))
                && text.len() == 1
                && set.contains(text[0])
        }
        GlobNode::UnicodeClass(uc) => {
            !at_period_dot(full_text, start, flags)
                && !(flags.pathname && text.first() == Some(&b'/'))
                && uc.match_at(text, 0, multibyte) == Some(text.len())
        }
        GlobNode::Star => {
            if start < end && at_period_dot(full_text, start, flags) {
                return false;
            }
            if flags.pathname && text.contains(&b'/') {
                return false;
            }
            true
        }
        GlobNode::Capture { inner, .. } => match_node_span(inner, full_text, start, end, flags),
        GlobNode::Alt(branches) => branches
            .iter()
            .any(|b| match_node_span(b, full_text, start, end, flags)),
        GlobNode::Negate(inner) => {
            !at_period_dot(full_text, start, flags)
                && !match_node_span(inner, full_text, start, end, flags)
        }
        GlobNode::Exclude { include, excludes } => {
            match_node_span(include, full_text, start, end, flags)
                && !excludes
                    .iter()
                    .any(|e| match_node_span(e, full_text, start, end, flags))
        }
        GlobNode::Approx { max_errors, inner } => {
            match_approx_span(inner, full_text, start, end, *max_errors, nocase, multibyte)
        }
        GlobNode::NumericRange { start: lo, end: hi } => matches_numeric_range(text, *lo, *hi),
        GlobNode::StartAnchor => start == 0 && end == 0,
        GlobNode::EndAnchor => start == full_text.len() && end == full_text.len(),
        GlobNode::Repeat { inner, min, max } => {
            match_repeat_exact(inner, *min, *max, full_text, start, end, flags)
        }
        GlobNode::Seq(nodes) => match_seq_root(nodes, full_text, start, end, flags),
    }
}

fn match_seq_root(
    mut nodes: &[GlobNode],
    full_text: &[u8],
    mut start: usize,
    mut end: usize,
    flags: MatchFlags,
) -> bool {
    let (nocase, multibyte) = (flags.nocase, flags.multibyte);
    let has_anchors = flags.has_anchors && nodes.iter().any(contains_anchors);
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
                    if text.is_empty()
                        || at_period_dot(full_text, start, flags)
                        || (flags.pathname && text[0] == b'/')
                    {
                        return false;
                    }
                    let step = if multibyte { utf8_char_len(text) } else { 1 };
                    start += step;
                    nodes = rest;
                }
                GlobNode::CharClass(set) => {
                    if text.is_empty()
                        || at_period_dot(full_text, start, flags)
                        || (flags.pathname && text[0] == b'/')
                        || (multibyte && utf8_char_len(text) != 1)
                        || !set.contains(text[0])
                    {
                        return false;
                    }
                    start += 1;
                    nodes = rest;
                }
                GlobNode::UnicodeClass(uc) => {
                    if at_period_dot(full_text, start, flags)
                        || (flags.pathname && text.first() == Some(&b'/'))
                    {
                        return false;
                    }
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
                    if at_period_dot(full_text, end - step, flags)
                        || (flags.pathname && full_text[end - step] == b'/')
                    {
                        return false;
                    }
                    end -= step;
                    nodes = rest;
                }
                GlobNode::CharClass(set) => {
                    if text.is_empty()
                        || at_period_dot(full_text, end - 1, flags)
                        || (flags.pathname && text[text.len() - 1] == b'/')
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
        [single] => match_node_span(single, full_text, start, end, flags),
        _ => {
            let mut memo = FailMemo::new(nodes.len() + 1, (end - start) + 1);
            match_seq(nodes, 0, full_text, start, start, end, flags, &mut memo)
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "memoized sequence matcher threads node slice, index, full text bounds, flags, and fail memo"
)]
fn match_seq(
    nodes: &[GlobNode],
    idx: usize,
    full_text: &[u8],
    base_start: usize,
    pos: usize,
    end: usize,
    flags: MatchFlags,
    memo: &mut FailMemo,
) -> bool {
    if idx == nodes.len() {
        return pos == end;
    }
    if idx + 1 == nodes.len() {
        return match_node_span(&nodes[idx], full_text, pos, end, flags);
    }
    let rel_pos = pos - base_start;
    if memo.is_failed(idx, rel_pos) {
        return false;
    }
    let (nocase, multibyte) = (flags.nocase, flags.multibyte);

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
                    flags,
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
                    flags,
                    memo,
                )
        }
        GlobNode::AnyByte => {
            if pos < end
                && !at_period_dot(full_text, pos, flags)
                && !(flags.pathname && full_text[pos] == b'/')
            {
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
                    flags,
                    memo,
                )
            } else {
                false
            }
        }
        GlobNode::CharClass(set) => {
            pos < end
                && !at_period_dot(full_text, pos, flags)
                && !(flags.pathname && full_text[pos] == b'/')
                && (!multibyte || utf8_char_len(&full_text[pos..end]) == 1)
                && set.contains(full_text[pos])
                && match_seq(
                    nodes,
                    idx + 1,
                    full_text,
                    base_start,
                    pos + 1,
                    end,
                    flags,
                    memo,
                )
        }
        GlobNode::UnicodeClass(uc) => {
            if !at_period_dot(full_text, pos, flags)
                && !(flags.pathname && full_text.get(pos) == Some(&b'/'))
                && let Some(step) = uc.match_at(&full_text[..end], pos, multibyte)
            {
                match_seq(
                    nodes,
                    idx + 1,
                    full_text,
                    base_start,
                    pos + step,
                    end,
                    flags,
                    memo,
                )
            } else {
                false
            }
        }
        GlobNode::Star => {
            if at_period_dot(full_text, pos, flags) {
                match_seq(nodes, idx + 1, full_text, base_start, pos, end, flags, memo)
            } else if flags.pathname {
                let slash_pos = full_text[pos..end]
                    .iter()
                    .position(|&b| b == b'/')
                    .map(|rel| pos + rel);
                match slash_pos {
                    Some(sp) if !starts_with_literal_slash(&nodes[idx + 1]) => {
                        (pos..sp).rev().any(|next_pos| {
                            (!multibyte || is_utf8_boundary(full_text, next_pos))
                                && match_seq(
                                    nodes,
                                    idx + 1,
                                    full_text,
                                    base_start,
                                    next_pos,
                                    end,
                                    flags,
                                    memo,
                                )
                        })
                    }
                    Some(sp) => (pos..=sp).rev().any(|next_pos| {
                        (!multibyte || is_utf8_boundary(full_text, next_pos))
                            && match_seq(
                                nodes,
                                idx + 1,
                                full_text,
                                base_start,
                                next_pos,
                                end,
                                flags,
                                memo,
                            )
                    }),
                    None => (pos..=end).rev().any(|next_pos| {
                        (!multibyte || is_utf8_boundary(full_text, next_pos))
                            && match_seq(
                                nodes,
                                idx + 1,
                                full_text,
                                base_start,
                                next_pos,
                                end,
                                flags,
                                memo,
                            )
                    }),
                }
            } else {
                (pos..=end).rev().any(|next_pos| {
                    (!multibyte || is_utf8_boundary(full_text, next_pos))
                        && match_seq(
                            nodes,
                            idx + 1,
                            full_text,
                            base_start,
                            next_pos,
                            end,
                            flags,
                            memo,
                        )
                })
            }
        }
        GlobNode::NumericRange { start: lo, end: hi } => {
            let mut k = pos;
            while k < end && full_text[k].is_ascii_digit() {
                k += 1;
            }
            ((pos + 1)..=k).rev().any(|e| {
                matches_numeric_range(&full_text[pos..e], *lo, *hi)
                    && match_seq(nodes, idx + 1, full_text, base_start, e, end, flags, memo)
            })
        }
        GlobNode::StartAnchor => {
            pos == 0 && match_seq(nodes, idx + 1, full_text, base_start, pos, end, flags, memo)
        }
        GlobNode::EndAnchor => {
            pos == full_text.len()
                && match_seq(nodes, idx + 1, full_text, base_start, pos, end, flags, memo)
        }
        GlobNode::Repeat { inner, min, max } => {
            if let Some(pred) = SingleBytePred::from_node(inner, multibyte) {
                let rem = end - pos;
                let cap = max.map_or(rem, |m| rem.min(usize::from(m)));
                let mut run = 0usize;
                let is_wildcard = !matches!(pred, SingleBytePred::Byte(_));
                while run < cap
                    && (!is_wildcard
                        || (!at_period_dot(full_text, pos + run, flags)
                            && !(flags.pathname && full_text[pos + run] == b'/')))
                    && pred.matches(full_text[pos + run], nocase)
                {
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
                            flags,
                            memo,
                        )
                    })
            } else {
                let valid = repeat_reachable_ends(inner, *min, *max, full_text, pos, end, flags);
                (0..valid.len()).rev().any(|off| {
                    valid[off]
                        && match_seq(
                            nodes,
                            idx + 1,
                            full_text,
                            base_start,
                            pos + off,
                            end,
                            flags,
                            memo,
                        )
                })
            }
        }
        other => (pos..=end).rev().any(|next_pos| {
            (!multibyte || is_utf8_boundary(full_text, next_pos))
                && match_node_span(other, full_text, pos, next_pos, flags)
                && match_seq(
                    nodes,
                    idx + 1,
                    full_text,
                    base_start,
                    next_pos,
                    end,
                    flags,
                    memo,
                )
        }),
    };

    if !matched {
        memo.mark_failed(idx, rel_pos);
    }
    matched
}

pub(super) fn matches_numeric_range(text: &[u8], start: Option<u64>, end: Option<u64>) -> bool {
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
