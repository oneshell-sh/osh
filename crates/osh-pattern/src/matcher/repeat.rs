//! Bounded/unbounded repetition reachability (`#`, `##`, `(#cN,M)`) and sequence memoization.

use std::collections::VecDeque;

use crate::compiled::{GlobNode, node_bounds};
use crate::matcher::engine::match_node_span;
use crate::matcher::linear::{MatchFlags, SingleBytePred, at_period_dot, is_utf8_boundary};

pub(super) fn match_repeat_exact(
    inner: &GlobNode,
    min: u8,
    max: Option<u8>,
    full_text: &[u8],
    start: usize,
    end: usize,
    flags: MatchFlags,
) -> bool {
    let text = &full_text[start..end];
    if let Some(pred) = SingleBytePred::from_node(inner, flags.multibyte) {
        if text.len() < usize::from(min) {
            return false;
        }
        if let Some(m) = max
            && text.len() > usize::from(m)
        {
            return false;
        }
        let is_wildcard = !matches!(pred, SingleBytePred::Byte(_));
        return (0..text.len()).all(|off| {
            (!is_wildcard
                || (!at_period_dot(full_text, start + off, flags)
                    && !(flags.pathname && text[off] == b'/')))
                && pred.matches(text[off], flags.nocase)
        });
    }
    let valid = repeat_reachable_ends(inner, min, max, full_text, start, end, flags);
    valid[text.len()]
}

pub(super) fn repeat_reachable_ends(
    inner: &GlobNode,
    min: u8,
    max: Option<u8>,
    full_text: &[u8],
    start: usize,
    end: usize,
    flags: MatchFlags,
) -> Vec<bool> {
    let multibyte = flags.multibyte;
    let rem = end - start;
    let mut valid = vec![false; rem + 1];
    let min_u = usize::from(min);
    if let Some(hi) = max
        && usize::from(hi) < min_u
    {
        return valid;
    }
    if max == Some(0) {
        valid[0] = true;
        return valid;
    }
    let (min_step, max_step) = node_bounds(inner, multibyte);
    let hi_offset = max_step.map_or(rem, |m| m.min(rem));
    if max == Some(1) {
        if min_u == 0 {
            valid[0] = true;
        }
        let lo = if min_u == 0 {
            min_step.max(1)
        } else {
            min_step
        };
        for (offset, slot) in valid.iter_mut().enumerate().take(hi_offset + 1).skip(lo) {
            if (!multibyte || is_utf8_boundary(full_text, start + offset))
                && match_node_span(inner, full_text, start, start + offset, flags)
            {
                *slot = true;
            }
        }
        return valid;
    }

    let step_lo = min_step.max(1);
    // Fast unbounded closure (`min <= 1`, `max == None`): single BFS without step tracking.
    if max.is_none() && min_u <= 1 {
        if min_u == 0 || (min_step == 0 && match_node_span(inner, full_text, start, start, flags)) {
            valid[0] = true;
        }
        let mut visited = vec![false; rem + 1];
        let mut queue = VecDeque::new();
        visited[0] = true;
        queue.push_back(0usize);
        while let Some(p) = queue.pop_front() {
            let lo = p.saturating_add(step_lo);
            let hi = max_step.map_or(rem, |m| p.saturating_add(m).min(rem));
            if lo > hi {
                continue;
            }
            for next in lo..=hi {
                if (!multibyte || is_utf8_boundary(full_text, start + next))
                    && !visited[next]
                    && match_node_span(inner, full_text, start + p, start + next, flags)
                {
                    visited[next] = true;
                    valid[next] = true;
                    queue.push_back(next);
                }
            }
        }
        return valid;
    }

    // Exact bounded/counted repetition DP (`(#cN,M)`, `(#cN,)`, `(#c,M)`).
    let mut edges: Vec<Vec<usize>> = vec![Vec::new(); rem + 1];
    let mut eps = vec![false; rem + 1];
    for p in 0..=rem {
        if multibyte && !is_utf8_boundary(full_text, start + p) {
            continue;
        }
        if min_step == 0 && match_node_span(inner, full_text, start + p, start + p, flags) {
            eps[p] = true;
        }
        let lo = p.saturating_add(step_lo);
        let hi = max_step.map_or(rem, |m| p.saturating_add(m).min(rem));
        if lo > hi {
            continue;
        }
        for next in lo..=hi {
            if (!multibyte || is_utf8_boundary(full_text, start + next))
                && match_node_span(inner, full_text, start + p, start + next, flags)
            {
                edges[p].push(next);
            }
        }
    }

    let mut cur = vec![false; rem + 1];
    cur[0] = true;
    if min_u == 0 {
        valid[0] = true;
    }
    let step_once = |src: &[bool]| -> Vec<bool> {
        let mut dst = vec![false; rem + 1];
        for (p, &active) in src.iter().enumerate() {
            if !active {
                continue;
            }
            if eps[p] {
                dst[p] = true;
            }
            for &next in &edges[p] {
                dst[next] = true;
            }
        }
        dst
    };

    for _ in 0..min_u {
        cur = step_once(&cur);
        if !cur.iter().any(|&v| v) {
            return valid;
        }
    }
    for off in 0..=rem {
        valid[off] |= cur[off];
    }

    match max {
        Some(hi) => {
            for _ in min_u..usize::from(hi) {
                cur = step_once(&cur);
                if !cur.iter().any(|&v| v) {
                    break;
                }
                for off in 0..=rem {
                    valid[off] |= cur[off];
                }
            }
        }
        None => {
            let mut visited = cur.clone();
            let mut queue = VecDeque::new();
            for (p, &active) in cur.iter().enumerate() {
                if active {
                    queue.push_back(p);
                }
            }
            while let Some(p) = queue.pop_front() {
                for &next in &edges[p] {
                    if !visited[next] {
                        visited[next] = true;
                        valid[next] = true;
                        queue.push_back(next);
                    }
                }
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

pub(super) struct FailMemo {
    stride: usize,
    bits: MemoBits,
}

impl FailMemo {
    pub(super) fn new(rows: usize, cols: usize) -> Self {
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
    pub(super) fn is_failed(&self, row: usize, col: usize) -> bool {
        let idx = row * self.stride + col;
        (self.words()[idx >> 6] & (1u64 << (idx & 63))) != 0
    }

    #[inline]
    pub(super) fn mark_failed(&mut self, row: usize, col: usize) {
        let idx = row * self.stride + col;
        self.words_mut()[idx >> 6] |= 1u64 << (idx & 63);
    }
}
