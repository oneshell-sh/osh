//! Capture-aware glob matching for Zsh `(#b)` backreferences and `(#m)` full-match spans.

use osh_hir::ReplaceMode;
use smallvec::SmallVec;

use crate::compiled::{GlobNode, GlobProgram, Pattern, node_bounds};
use crate::matcher::approx::match_approx_span;
use crate::matcher::engine::{match_node_span, matches_numeric_range};
use crate::matcher::linear::{
    MatchFlags, SingleBytePred, at_period_dot, eq_bytes, eq_bytes_case, is_utf8_boundary,
    starts_with_literal_slash, utf8_char_len,
};
use crate::matcher::repeat::{FailMemo, repeat_reachable_ends};
use crate::matcher::{find_subslice, rfind_subslice};
use crate::regex::MatchCaptures;

type CapSave = SmallVec<[Option<(usize, usize)>; 8]>;

#[derive(Copy, Clone)]
struct CapEnv<'a> {
    text: &'a [u8],
    flags: MatchFlags,
}

impl Pattern {
    /// Returns the number of `(#b)` capture groups in this compiled pattern.
    #[must_use]
    pub fn capture_count(&self) -> usize {
        match self {
            Self::Glob(prog) => usize::from(prog.capture_count),
            _ => 0,
        }
    }

    /// Matches the entire `text` and returns full-match + `(#b)` capture spans.
    #[must_use]
    pub fn captures_whole(&self, text: &[u8]) -> Option<MatchCaptures> {
        match self {
            Self::Literal(lit) => (text == lit.as_bytes()).then(|| empty_caps(0, text.len())),
            Self::PrefixWildcard { suffix } => text
                .ends_with(suffix.as_bytes())
                .then(|| empty_caps(0, text.len())),
            Self::SuffixWildcard { prefix } => text
                .starts_with(prefix.as_bytes())
                .then(|| empty_caps(0, text.len())),
            Self::Contains(mid) => {
                find_subslice(text, mid.as_bytes()).map(|_| empty_caps(0, text.len()))
            }
            Self::Glob(prog) => prog.captures_whole(text),
        }
    }

    /// Searches for a match of this pattern starting at or after `pos` under `mode`,
    /// returning the full match span and any `(#b)` capture group spans.
    #[must_use]
    pub fn captures_at(&self, text: &[u8], pos: usize, mode: ReplaceMode) -> Option<MatchCaptures> {
        if pos > text.len() {
            return None;
        }
        match mode {
            ReplaceMode::Whole => (pos == 0).then(|| self.captures_whole(text)).flatten(),
            ReplaceMode::Prefix => self.captures_prefix_at(text, pos),
            ReplaceMode::Suffix => self.captures_suffix_at(text, pos),
            ReplaceMode::First | ReplaceMode::All => self.captures_search_at(text, pos),
        }
    }

    fn captures_prefix_at(&self, text: &[u8], pos: usize) -> Option<MatchCaptures> {
        if pos != 0 {
            return None;
        }
        match self {
            Self::Literal(lit) => text
                .starts_with(lit.as_bytes())
                .then(|| empty_caps(0, lit.len())),
            Self::PrefixWildcard { suffix } => {
                let suf = suffix.as_bytes();
                if suf.is_empty() {
                    return Some(empty_caps(0, text.len()));
                }
                rfind_subslice(text, suf).map(|idx| empty_caps(0, idx + suf.len()))
            }
            Self::SuffixWildcard { prefix } => text
                .starts_with(prefix.as_bytes())
                .then(|| empty_caps(0, text.len())),
            Self::Contains(mid) => {
                let m = mid.as_bytes();
                if m.is_empty() || find_subslice(text, m).is_some() {
                    Some(empty_caps(0, text.len()))
                } else {
                    None
                }
            }
            Self::Glob(prog) => prog.captures_prefix(text),
        }
    }

    fn captures_suffix_at(&self, text: &[u8], pos: usize) -> Option<MatchCaptures> {
        match self {
            Self::Literal(lit) => {
                let l = lit.as_bytes();
                text[pos..]
                    .ends_with(l)
                    .then(|| empty_caps(text.len() - l.len(), text.len()))
            }
            Self::PrefixWildcard { suffix } => text[pos..]
                .ends_with(suffix.as_bytes())
                .then(|| empty_caps(pos, text.len())),
            Self::SuffixWildcard { prefix } => {
                let pre = prefix.as_bytes();
                if pre.is_empty() {
                    return Some(empty_caps(pos, text.len()));
                }
                find_subslice(&text[pos..], pre).map(|rel| empty_caps(pos + rel, text.len()))
            }
            Self::Contains(mid) => {
                let m = mid.as_bytes();
                if m.is_empty() || find_subslice(&text[pos..], m).is_some() {
                    Some(empty_caps(pos, text.len()))
                } else {
                    None
                }
            }
            Self::Glob(prog) => prog.captures_suffix(text, pos),
        }
    }

    fn captures_search_at(&self, text: &[u8], pos: usize) -> Option<MatchCaptures> {
        match self {
            Self::Literal(lit) => {
                let l = lit.as_bytes();
                find_subslice(&text[pos..], l).map(|rel| empty_caps(pos + rel, pos + rel + l.len()))
            }
            Self::PrefixWildcard { suffix } => {
                let suf = suffix.as_bytes();
                if suf.is_empty() {
                    return Some(empty_caps(pos, text.len()));
                }
                rfind_subslice(&text[pos..], suf).map(|rel| empty_caps(pos, pos + rel + suf.len()))
            }
            Self::SuffixWildcard { prefix } => {
                let pre = prefix.as_bytes();
                if pre.is_empty() {
                    return Some(empty_caps(pos, text.len()));
                }
                find_subslice(&text[pos..], pre).map(|rel| empty_caps(pos + rel, text.len()))
            }
            Self::Contains(mid) => {
                let m = mid.as_bytes();
                if m.is_empty() || find_subslice(&text[pos..], m).is_some() {
                    Some(empty_caps(pos, text.len()))
                } else {
                    None
                }
            }
            Self::Glob(prog) => prog.captures_search(text, pos),
        }
    }
}

#[inline]
fn empty_caps(start: usize, end: usize) -> MatchCaptures {
    MatchCaptures {
        whole: (start, end),
        groups: Vec::new(),
    }
}

impl GlobProgram {
    pub(super) fn captures_whole(&self, text: &[u8]) -> Option<MatchCaptures> {
        if !self.anchors.quick_check(text, self.nocase) {
            return None;
        }
        let n = usize::from(self.capture_count);
        if n == 0 {
            return self
                .is_match_unchecked(text)
                .then(|| empty_caps(0, text.len()));
        }
        let env = CapEnv {
            text,
            flags: self.match_flags(),
        };
        let mut groups = vec![None; n];
        capture_node_span(&self.root, env, 0, text.len(), &mut groups).then_some(MatchCaptures {
            whole: (0, text.len()),
            groups,
        })
    }

    pub(super) fn captures_prefix(&self, text: &[u8]) -> Option<MatchCaptures> {
        if text.len() < self.anchors.min_len || !self.matches_start_anchor(text) {
            return None;
        }
        let lo = self.anchors.min_len;
        let hi = self
            .anchors
            .max_len
            .map_or(text.len(), |m| m.min(text.len()));
        self.captures_longest_at(text, 0, lo, hi)
    }

    pub(super) fn captures_suffix(&self, text: &[u8], min_pos: usize) -> Option<MatchCaptures> {
        if text.len() < self.anchors.min_len || !self.matches_end_anchor(text) {
            return None;
        }
        let max_start = text.len() - self.anchors.min_len;
        if min_pos > max_start {
            return None;
        }
        let min_start = self
            .anchors
            .max_len
            .map_or(min_pos, |m| text.len().saturating_sub(m).max(min_pos));
        let n = usize::from(self.capture_count);
        let env = CapEnv {
            text,
            flags: self.match_flags(),
        };
        for start in min_start..=max_start {
            if !self.valid_boundary(text, start) || !self.matches_start_anchor(&text[start..]) {
                continue;
            }
            if n == 0 {
                if self.is_match_span_unchecked(text, start, text.len()) {
                    return Some(empty_caps(start, text.len()));
                }
            } else {
                let mut groups = vec![None; n];
                if capture_node_span(&self.root, env, start, text.len(), &mut groups) {
                    return Some(MatchCaptures {
                        whole: (start, text.len()),
                        groups,
                    });
                }
            }
        }
        None
    }

    pub(super) fn captures_search(&self, text: &[u8], mut pos: usize) -> Option<MatchCaptures> {
        if text.len() < self.anchors.min_len {
            return None;
        }
        let max_start = text.len() - self.anchors.min_len;
        while let Some(cand) = self.next_candidate(text, pos, max_start) {
            if self.valid_boundary(text, cand) && self.matches_start_anchor(&text[cand..]) {
                let lo = cand + self.anchors.min_len;
                let hi = self
                    .anchors
                    .max_len
                    .map_or(text.len(), |m| cand.saturating_add(m).min(text.len()));
                if let Some(caps) = self.captures_longest_at(text, cand, lo, hi) {
                    return Some(caps);
                }
            }
            pos = cand + 1;
        }
        None
    }

    fn captures_longest_at(
        &self,
        text: &[u8],
        start: usize,
        lo: usize,
        hi: usize,
    ) -> Option<MatchCaptures> {
        let n = usize::from(self.capture_count);
        if n == 0 {
            let end = self.longest_match_bounded(text, start, lo, hi)?;
            return Some(empty_caps(start, end));
        }
        let env = CapEnv {
            text,
            flags: self.match_flags(),
        };
        let mut groups = vec![None; n];
        for end in (lo..=hi).rev() {
            if !self.valid_boundary(text, end) || !self.matches_end_anchor(&text[start..end]) {
                continue;
            }
            groups.fill(None);
            if capture_node_span(&self.root, env, start, end, &mut groups) {
                return Some(MatchCaptures {
                    whole: (start, end),
                    groups,
                });
            }
        }
        None
    }
}

fn contains_capture(node: &GlobNode) -> bool {
    match node {
        GlobNode::Capture { .. } => true,
        GlobNode::Seq(ns) | GlobNode::Alt(ns) => ns.iter().any(contains_capture),
        GlobNode::Repeat { inner, .. }
        | GlobNode::Negate(inner)
        | GlobNode::Approx { inner, .. } => contains_capture(inner),
        GlobNode::Exclude { include, .. } => contains_capture(include),
        _ => false,
    }
}

fn capture_node_span(
    node: &GlobNode,
    env: CapEnv<'_>,
    start: usize,
    end: usize,
    caps: &mut [Option<(usize, usize)>],
) -> bool {
    if !contains_capture(node) {
        return match_node_span(node, env.text, start, end, env.flags);
    }
    match node {
        GlobNode::Capture { slot, inner } => {
            if !contains_capture(inner) {
                let slot_idx = usize::from(*slot);
                let prev = caps.get(slot_idx).copied().flatten();
                if match_node_span(inner, env.text, start, end, env.flags) {
                    if let Some(entry) = caps.get_mut(slot_idx) {
                        *entry = Some((start, end));
                    }
                    return true;
                }
                if let Some(entry) = caps.get_mut(slot_idx) {
                    *entry = prev;
                }
                return false;
            }
            let saved = CapSave::from_slice(caps);
            if capture_node_span(inner, env, start, end, caps) {
                if let Some(entry) = caps.get_mut(usize::from(*slot)) {
                    *entry = Some((start, end));
                }
                true
            } else {
                caps.copy_from_slice(&saved);
                false
            }
        }
        GlobNode::Alt(branches) => {
            let saved = CapSave::from_slice(caps);
            for b in branches {
                if capture_node_span(b, env, start, end, caps) {
                    return true;
                }
                caps.copy_from_slice(&saved);
            }
            false
        }
        GlobNode::Exclude { include, excludes } => {
            let saved = CapSave::from_slice(caps);
            if capture_node_span(include, env, start, end, caps)
                && !excludes
                    .iter()
                    .any(|e| match_node_span(e, env.text, start, end, env.flags))
            {
                true
            } else {
                caps.copy_from_slice(&saved);
                false
            }
        }
        GlobNode::Approx { max_errors, inner } => match_approx_span(
            inner,
            env.text,
            start,
            end,
            *max_errors,
            env.flags.nocase,
            env.flags.multibyte,
        ),
        GlobNode::Repeat { inner, min, max } => {
            capture_repeat(inner, *min, *max, 0, env, start, end, caps)
        }
        GlobNode::Seq(nodes) => {
            let mut memo = FailMemo::new(nodes.len() + 1, (end - start) + 1);
            capture_seq(nodes, 0, env, start, start, end, caps, &mut memo)
        }
        _ => match_node_span(node, env.text, start, end, env.flags),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "recursive capture repeat threads pattern, bounds, repetition count, env, cursor, end, and capture slots"
)]
fn capture_repeat(
    inner: &GlobNode,
    min: u8,
    max: Option<u8>,
    count: usize,
    env: CapEnv<'_>,
    pos: usize,
    end: usize,
    caps: &mut [Option<(usize, usize)>],
) -> bool {
    let (min_step, max_step) = node_bounds(inner, env.flags.multibyte);
    let simple_cap = match inner {
        GlobNode::Capture { slot, inner: body } if !contains_capture(body) => {
            Some((*slot, body.as_ref()))
        }
        _ => None,
    };
    capture_repeat_bounded(
        inner,
        simple_cap,
        min_step,
        max_step,
        usize::from(min),
        max.map(usize::from),
        count,
        env,
        pos,
        end,
        caps,
    )
}

#[inline]
fn try_single_slot<F: FnOnce(&mut [Option<(usize, usize)>]) -> bool>(
    caps: &mut [Option<(usize, usize)>],
    slot: u16,
    span: (usize, usize),
    f: F,
) -> bool {
    let idx = usize::from(slot);
    let prev = caps.get(idx).copied().flatten();
    if let Some(entry) = caps.get_mut(idx) {
        *entry = Some(span);
    }
    if f(caps) {
        return true;
    }
    if let Some(entry) = caps.get_mut(idx) {
        *entry = prev;
    }
    false
}

#[expect(
    clippy::too_many_arguments,
    reason = "bounded capture repeat caches node_bounds and non-capturing body across recursion"
)]
fn capture_repeat_bounded(
    inner: &GlobNode,
    simple_cap: Option<(u16, &GlobNode)>,
    min_step: usize,
    max_step: Option<usize>,
    min_u: usize,
    max_u: Option<usize>,
    count: usize,
    env: CapEnv<'_>,
    pos: usize,
    end: usize,
    caps: &mut [Option<(usize, usize)>],
) -> bool {
    if pos == end && min_step >= 1 {
        return count >= min_u;
    }
    if max_u.is_none_or(|m| count < m) {
        let lo = pos.saturating_add(min_step.max(1));
        let hi = max_step.map_or(end, |m| pos.saturating_add(m).min(end));
        let step = |caps: &mut [Option<(usize, usize)>], next: usize| {
            capture_repeat_bounded(
                inner,
                simple_cap,
                min_step,
                max_step,
                min_u,
                max_u,
                count + 1,
                env,
                next,
                end,
                caps,
            )
        };
        if let Some((slot, body)) = simple_cap {
            if lo <= hi {
                for next in (lo..=hi).rev() {
                    if (!env.flags.multibyte || is_utf8_boundary(env.text, next))
                        && match_node_span(body, env.text, pos, next, env.flags)
                        && try_single_slot(caps, slot, (pos, next), |c| step(c, next))
                    {
                        return true;
                    }
                }
            }
            if count < min_u
                && pos == end
                && min_step == 0
                && match_node_span(body, env.text, pos, pos, env.flags)
                && try_single_slot(caps, slot, (pos, pos), |c| step(c, pos))
            {
                return true;
            }
        } else {
            let saved = CapSave::from_slice(caps);
            if lo <= hi {
                for next in (lo..=hi).rev() {
                    if (!env.flags.multibyte || is_utf8_boundary(env.text, next))
                        && capture_node_span(inner, env, pos, next, caps)
                        && step(caps, next)
                    {
                        return true;
                    }
                    caps.copy_from_slice(&saved);
                }
            }
            if count < min_u && pos == end && min_step == 0 {
                if capture_node_span(inner, env, pos, pos, caps) {
                    return step(caps, pos);
                }
                caps.copy_from_slice(&saved);
            }
        }
    }
    count >= min_u && pos == end
}

#[expect(
    clippy::too_many_arguments,
    reason = "memoized capture sequence matcher threads node slice, cursor, env, bounds, captures, and fail memo"
)]
fn capture_seq(
    nodes: &[GlobNode],
    idx: usize,
    env: CapEnv<'_>,
    base_start: usize,
    pos: usize,
    end: usize,
    caps: &mut [Option<(usize, usize)>],
    memo: &mut FailMemo,
) -> bool {
    if idx == nodes.len() {
        return pos == end;
    }
    if idx + 1 == nodes.len() {
        return capture_node_span(&nodes[idx], env, pos, end, caps);
    }
    let rel_pos = pos - base_start;
    if memo.is_failed(idx, rel_pos) {
        return false;
    }
    let (nocase, multibyte) = (env.flags.nocase, env.flags.multibyte);
    let step_next = |next_pos: usize, caps: &mut [Option<(usize, usize)>], memo: &mut FailMemo| {
        capture_seq(nodes, idx + 1, env, base_start, next_pos, end, caps, memo)
    };
    let try_saved = |next_pos: usize,
                     saved: &[Option<(usize, usize)>],
                     caps: &mut [Option<(usize, usize)>],
                     memo: &mut FailMemo| {
        if (!multibyte || is_utf8_boundary(env.text, next_pos)) && step_next(next_pos, caps, memo) {
            return true;
        }
        caps.copy_from_slice(saved);
        false
    };
    let matched = match &nodes[idx] {
        GlobNode::NeverMatch => false,
        GlobNode::Literal(lit) => {
            let b = lit.as_bytes();
            end - pos >= b.len()
                && eq_bytes(&env.text[pos..pos + b.len()], b, nocase)
                && (!multibyte
                    || (is_utf8_boundary(env.text, pos)
                        && is_utf8_boundary(env.text, pos + b.len())))
                && step_next(pos + b.len(), caps, memo)
        }
        GlobNode::LiteralCase { bytes, mode } => {
            let b = bytes.as_bytes();
            end - pos >= b.len()
                && eq_bytes_case(&env.text[pos..pos + b.len()], b, *mode)
                && (!multibyte
                    || (is_utf8_boundary(env.text, pos)
                        && is_utf8_boundary(env.text, pos + b.len())))
                && step_next(pos + b.len(), caps, memo)
        }
        GlobNode::AnyByte => {
            if pos < end
                && !at_period_dot(env.text, pos, env.flags)
                && !(env.flags.pathname && env.text[pos] == b'/')
            {
                let step = if multibyte {
                    utf8_char_len(&env.text[pos..end])
                } else {
                    1
                };
                step_next(pos + step, caps, memo)
            } else {
                false
            }
        }
        GlobNode::CharClass(set) => {
            pos < end
                && !at_period_dot(env.text, pos, env.flags)
                && !(env.flags.pathname && env.text[pos] == b'/')
                && (!multibyte || utf8_char_len(&env.text[pos..end]) == 1)
                && set.contains(env.text[pos])
                && step_next(pos + 1, caps, memo)
        }
        GlobNode::UnicodeClass(uc) => {
            !at_period_dot(env.text, pos, env.flags)
                && !(env.flags.pathname && env.text.get(pos) == Some(&b'/'))
                && uc
                    .match_at(&env.text[..end], pos, multibyte)
                    .is_some_and(|step| step_next(pos + step, caps, memo))
        }
        GlobNode::Star => {
            let saved = CapSave::from_slice(caps);
            if at_period_dot(env.text, pos, env.flags) {
                try_saved(pos, &saved, caps, memo)
            } else if env.flags.pathname {
                let slash_pos = env.text[pos..end]
                    .iter()
                    .position(|&b| b == b'/')
                    .map(|rel| pos + rel);
                match slash_pos {
                    Some(sp) if !starts_with_literal_slash(&nodes[idx + 1]) => {
                        (pos..sp).rev().any(|np| try_saved(np, &saved, caps, memo))
                    }
                    Some(sp) => (pos..=sp).rev().any(|np| try_saved(np, &saved, caps, memo)),
                    None => (pos..=end)
                        .rev()
                        .any(|np| try_saved(np, &saved, caps, memo)),
                }
            } else {
                (pos..=end)
                    .rev()
                    .any(|np| try_saved(np, &saved, caps, memo))
            }
        }
        GlobNode::NumericRange { start: lo, end: hi } => {
            let saved = CapSave::from_slice(caps);
            let mut k = pos;
            while k < end && env.text[k].is_ascii_digit() {
                k += 1;
            }
            ((pos + 1)..=k).rev().any(|e| {
                matches_numeric_range(&env.text[pos..e], *lo, *hi)
                    && try_saved(e, &saved, caps, memo)
            })
        }
        GlobNode::StartAnchor => pos == 0 && step_next(pos, caps, memo),
        GlobNode::EndAnchor => pos == env.text.len() && step_next(pos, caps, memo),
        GlobNode::Repeat { inner, min, max } if !contains_capture(inner) => {
            let saved = CapSave::from_slice(caps);
            if let Some(pred) = SingleBytePred::from_node(inner, multibyte) {
                let rem = end - pos;
                let cap = max.map_or(rem, |m| rem.min(usize::from(m)));
                let mut run = 0usize;
                let is_wildcard = !matches!(pred, SingleBytePred::Byte(_));
                while run < cap
                    && (!is_wildcard
                        || (!at_period_dot(env.text, pos + run, env.flags)
                            && !(env.flags.pathname && env.text[pos + run] == b'/')))
                    && pred.matches(env.text[pos + run], nocase)
                {
                    run += 1;
                }
                let lo = usize::from(*min);
                run >= lo
                    && (lo..=run)
                        .rev()
                        .any(|off| try_saved(pos + off, &saved, caps, memo))
            } else {
                let valid = repeat_reachable_ends(inner, *min, *max, env.text, pos, end, env.flags);
                (0..valid.len())
                    .rev()
                    .any(|off| valid[off] && try_saved(pos + off, &saved, caps, memo))
            }
        }
        GlobNode::Capture { slot, inner } => match inner.as_ref() {
            GlobNode::Repeat {
                inner: rep_inner,
                min,
                max,
            } if !contains_capture(rep_inner) => {
                let valid =
                    repeat_reachable_ends(rep_inner, *min, *max, env.text, pos, end, env.flags);
                (0..valid.len()).rev().any(|off| {
                    valid[off]
                        && try_single_slot(caps, *slot, (pos, pos + off), |c| {
                            step_next(pos + off, c, memo)
                        })
                })
            }
            body if !contains_capture(body) => {
                let (min_len, max_len) = node_bounds(body, multibyte);
                let lo = pos.saturating_add(min_len);
                let hi = max_len.map_or(end, |m| pos.saturating_add(m).min(end));
                lo <= hi
                    && (lo..=hi).rev().any(|np| {
                        (!multibyte || is_utf8_boundary(env.text, np))
                            && match_node_span(body, env.text, pos, np, env.flags)
                            && try_single_slot(caps, *slot, (pos, np), |c| step_next(np, c, memo))
                    })
            }
            _ => {
                let (min_len, max_len) = node_bounds(inner, multibyte);
                let lo = pos.saturating_add(min_len);
                let hi = max_len.map_or(end, |m| pos.saturating_add(m).min(end));
                let saved = CapSave::from_slice(caps);
                lo <= hi
                    && (lo..=hi).rev().any(|np| {
                        if (!multibyte || is_utf8_boundary(env.text, np))
                            && capture_node_span(inner, env, pos, np, caps)
                            && try_single_slot(caps, *slot, (pos, np), |c| step_next(np, c, memo))
                        {
                            return true;
                        }
                        caps.copy_from_slice(&saved);
                        false
                    })
            }
        },
        other => {
            let (min_len, max_len) = node_bounds(other, multibyte);
            let lo = pos.saturating_add(min_len);
            let hi = max_len.map_or(end, |m| pos.saturating_add(m).min(end));
            if lo > hi {
                false
            } else {
                let saved = CapSave::from_slice(caps);
                (lo..=hi).rev().any(|np| {
                    if (!multibyte || is_utf8_boundary(env.text, np))
                        && capture_node_span(other, env, pos, np, caps)
                        && step_next(np, caps, memo)
                    {
                        return true;
                    }
                    caps.copy_from_slice(&saved);
                    false
                })
            }
        }
    };
    if !matched {
        memo.mark_failed(idx, rel_pos);
    }
    matched
}
