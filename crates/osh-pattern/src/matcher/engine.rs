//! Linear two-pointer and memoized general glob execution engine.

use std::collections::VecDeque;

use crate::compiled::{ByteSet, GlobNode, LinearAtom};

#[derive(Copy, Clone)]
enum SingleBytePred {
    Any,
    Byte(u8),
    Class(ByteSet),
}

impl SingleBytePred {
    #[inline]
    fn from_node(node: &GlobNode) -> Option<Self> {
        match node {
            GlobNode::AnyByte => Some(Self::Any),
            GlobNode::CharClass(set) => Some(Self::Class(*set)),
            GlobNode::Literal(lit) if lit.len() == 1 => Some(Self::Byte(lit.as_bytes()[0])),
            _ => None,
        }
    }

    #[inline]
    fn matches(self, byte: u8, nocase: bool) -> bool {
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
pub(super) fn match_linear(atoms: &[LinearAtom], text: &[u8], nocase: bool) -> bool {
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
                    ti += 1;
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
            star_ti += 1;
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

pub(super) fn match_node(node: &GlobNode, text: &[u8], nocase: bool) -> bool {
    match node {
        GlobNode::Literal(lit) => eq_bytes(text, lit.as_bytes(), nocase),
        GlobNode::AnyByte => text.len() == 1,
        GlobNode::CharClass(set) => text.len() == 1 && set.contains(text[0]),
        GlobNode::Star => true,
        GlobNode::Alt(branches) => branches.iter().any(|b| match_node(b, text, nocase)),
        GlobNode::Negate(inner) => !match_node(inner, text, nocase),
        GlobNode::Exclude { include, excludes } => {
            match_node(include, text, nocase)
                && !excludes.iter().any(|e| match_node(e, text, nocase))
        }
        GlobNode::NumericRange { start, end } => matches_numeric_range(text, *start, *end),
        GlobNode::StartAnchor | GlobNode::EndAnchor => text.is_empty(),
        GlobNode::Repeat { inner, min, max } => match_repeat_exact(inner, *min, *max, text, nocase),
        GlobNode::Seq(nodes) => match_seq_root(nodes, text, nocase),
    }
}

fn match_seq_root(mut nodes: &[GlobNode], mut text: &[u8], nocase: bool) -> bool {
    let has_anchors = nodes
        .iter()
        .any(|n| matches!(n, GlobNode::StartAnchor | GlobNode::EndAnchor));
    if !has_anchors {
        while let Some((first, rest)) = nodes.split_first() {
            match first {
                GlobNode::Literal(lit) => {
                    let b = lit.as_bytes();
                    if text.len() < b.len() || !eq_bytes(&text[..b.len()], b, nocase) {
                        return false;
                    }
                    text = &text[b.len()..];
                    nodes = rest;
                }
                GlobNode::AnyByte => {
                    if text.is_empty() {
                        return false;
                    }
                    text = &text[1..];
                    nodes = rest;
                }
                GlobNode::CharClass(set) => {
                    if text.is_empty() || !set.contains(text[0]) {
                        return false;
                    }
                    text = &text[1..];
                    nodes = rest;
                }
                _ => break,
            }
        }
        while let Some((last, rest)) = nodes.split_last() {
            match last {
                GlobNode::Literal(lit) => {
                    let b = lit.as_bytes();
                    if text.len() < b.len() || !eq_bytes(&text[text.len() - b.len()..], b, nocase) {
                        return false;
                    }
                    text = &text[..text.len() - b.len()];
                    nodes = rest;
                }
                GlobNode::AnyByte => {
                    if text.is_empty() {
                        return false;
                    }
                    text = &text[..text.len() - 1];
                    nodes = rest;
                }
                GlobNode::CharClass(set) => {
                    if text.is_empty() || !set.contains(text[text.len() - 1]) {
                        return false;
                    }
                    text = &text[..text.len() - 1];
                    nodes = rest;
                }
                _ => break,
            }
        }
    }
    match nodes {
        [] => text.is_empty(),
        [single] => match_node(single, text, nocase),
        _ => {
            let mut memo = FailMemo::new(nodes.len() + 1, text.len() + 1);
            match_seq(nodes, 0, text, 0, nocase, &mut memo)
        }
    }
}

fn match_repeat_exact(
    inner: &GlobNode,
    min: u8,
    max: Option<u8>,
    text: &[u8],
    nocase: bool,
) -> bool {
    if let Some(pred) = SingleBytePred::from_node(inner) {
        if text.len() < usize::from(min) {
            return false;
        }
        if let Some(m) = max
            && text.len() > usize::from(m)
        {
            return false;
        }
        return text.iter().all(|&b| pred.matches(b, nocase));
    }
    if max == Some(1) {
        return (min == 0 && text.is_empty()) || match_node(inner, text, nocase);
    }
    if text.is_empty() {
        return min == 0 || match_node(inner, b"", nocase);
    }
    let mut visited = vec![false; text.len() + 1];
    let mut queue = VecDeque::new();
    visited[0] = true;
    queue.push_back(0usize);

    while let Some(p) = queue.pop_front() {
        for next in (p + 1)..=text.len() {
            if !visited[next] && match_node(inner, &text[p..next], nocase) {
                if next == text.len() {
                    return true;
                }
                visited[next] = true;
                queue.push_back(next);
            }
        }
    }
    false
}

fn repeat_reachable_ends(
    inner: &GlobNode,
    min: u8,
    max: Option<u8>,
    text: &[u8],
    start: usize,
    nocase: bool,
) -> Vec<bool> {
    let rem = text.len() - start;
    let mut valid = vec![false; rem + 1];
    if min == 0 || match_node(inner, b"", nocase) {
        valid[0] = true;
    }
    if max == Some(1) {
        for offset in 1..=rem {
            if match_node(inner, &text[start..start + offset], nocase) {
                valid[offset] = true;
            }
        }
        return valid;
    }

    let mut visited = vec![false; rem + 1];
    let mut queue = VecDeque::new();
    visited[0] = true;
    queue.push_back(0usize);

    while let Some(p) = queue.pop_front() {
        for next in (p + 1)..=rem {
            if !visited[next] && match_node(inner, &text[start + p..start + next], nocase) {
                visited[next] = true;
                valid[next] = true;
                queue.push_back(next);
            }
        }
    }
    valid
}

const INLINE_MEMO_WORDS: usize = 16;

enum MemoBits {
    Inline([u64; INLINE_MEMO_WORDS]),
    Heap(Vec<u64>),
}

struct FailMemo {
    stride: usize,
    bits: MemoBits,
}

impl FailMemo {
    fn new(rows: usize, cols: usize) -> Self {
        let words = (rows * cols).div_ceil(64);
        let bits = if words <= INLINE_MEMO_WORDS {
            MemoBits::Inline([0u64; INLINE_MEMO_WORDS])
        } else {
            MemoBits::Heap(vec![0u64; words])
        };
        Self { stride: cols, bits }
    }

    #[inline]
    fn words(&self) -> &[u64] {
        match &self.bits {
            MemoBits::Inline(arr) => arr,
            MemoBits::Heap(vec) => vec,
        }
    }

    #[inline]
    fn words_mut(&mut self) -> &mut [u64] {
        match &mut self.bits {
            MemoBits::Inline(arr) => arr,
            MemoBits::Heap(vec) => vec,
        }
    }

    #[inline]
    fn is_failed(&self, row: usize, col: usize) -> bool {
        let idx = row * self.stride + col;
        (self.words()[idx >> 6] & (1u64 << (idx & 63))) != 0
    }

    #[inline]
    fn mark_failed(&mut self, row: usize, col: usize) {
        let idx = row * self.stride + col;
        self.words_mut()[idx >> 6] |= 1u64 << (idx & 63);
    }
}

fn match_seq(
    nodes: &[GlobNode],
    idx: usize,
    text: &[u8],
    pos: usize,
    nocase: bool,
    memo: &mut FailMemo,
) -> bool {
    if idx == nodes.len() {
        return pos == text.len();
    }
    if idx + 1 == nodes.len() {
        return match_node(&nodes[idx], &text[pos..], nocase);
    }
    if memo.is_failed(idx, pos) {
        return false;
    }

    let matched = match &nodes[idx] {
        GlobNode::Literal(lit) => {
            let b = lit.as_bytes();
            text.len() - pos >= b.len()
                && eq_bytes(&text[pos..pos + b.len()], b, nocase)
                && match_seq(nodes, idx + 1, text, pos + b.len(), nocase, memo)
        }
        GlobNode::AnyByte => {
            pos < text.len() && match_seq(nodes, idx + 1, text, pos + 1, nocase, memo)
        }
        GlobNode::CharClass(set) => {
            pos < text.len()
                && set.contains(text[pos])
                && match_seq(nodes, idx + 1, text, pos + 1, nocase, memo)
        }
        GlobNode::Star => (pos..=text.len())
            .rev()
            .any(|end| match_seq(nodes, idx + 1, text, end, nocase, memo)),
        GlobNode::NumericRange { start, end } => {
            let mut k = pos;
            while k < text.len() && text[k].is_ascii_digit() {
                k += 1;
            }
            ((pos + 1)..=k).rev().any(|e| {
                matches_numeric_range(&text[pos..e], *start, *end)
                    && match_seq(nodes, idx + 1, text, e, nocase, memo)
            })
        }
        GlobNode::StartAnchor => pos == 0 && match_seq(nodes, idx + 1, text, pos, nocase, memo),
        GlobNode::EndAnchor => {
            pos == text.len() && match_seq(nodes, idx + 1, text, pos, nocase, memo)
        }
        GlobNode::Repeat { inner, min, max } => {
            if let Some(pred) = SingleBytePred::from_node(inner) {
                let rem = text.len() - pos;
                let cap = max.map_or(rem, |m| rem.min(usize::from(m)));
                let mut run = 0usize;
                while run < cap && pred.matches(text[pos + run], nocase) {
                    run += 1;
                }
                let lo = usize::from(*min);
                run >= lo
                    && (lo..=run)
                        .rev()
                        .any(|off| match_seq(nodes, idx + 1, text, pos + off, nocase, memo))
            } else {
                let valid = repeat_reachable_ends(inner, *min, *max, text, pos, nocase);
                (0..valid.len()).rev().any(|off| {
                    valid[off] && match_seq(nodes, idx + 1, text, pos + off, nocase, memo)
                })
            }
        }
        other => (pos..=text.len()).rev().any(|end| {
            match_node(other, &text[pos..end], nocase)
                && match_seq(nodes, idx + 1, text, end, nocase, memo)
        }),
    };

    if !matched {
        memo.mark_failed(idx, pos);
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
