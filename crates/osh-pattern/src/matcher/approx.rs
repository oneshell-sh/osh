//! Approximate pattern matching (`(#aN)`) with Damerau-Levenshtein edit distance.
//!
//! Follows Zsh's `Src/pattern.c` semantics:
//! - Insertions (skipping an unmatched character in text) cost 1 error anywhere in an approximate
//!   region.
//! - Substitutions, deletions, and adjacent transpositions cost 1 error on literal characters
//!   (respecting `CaseMode`).
//! - Bracket classes (`[...]`), `?`, and `<N-M>` must match a real character/number (cost 0);
//!   they are never substituted or deleted.

use crate::compiled::{CaseMode, GlobNode};
use crate::matcher::engine::match_node_span;
use crate::matcher::linear::{MatchFlags, is_utf8_boundary, utf8_char_len};

const INF: u8 = u8::MAX;

/// Returns `true` if `node` matches `full_text[start..end]` within `max_errors` edits.
pub(super) fn match_approx_span(
    node: &GlobNode,
    full_text: &[u8],
    start: usize,
    end: usize,
    max_errors: u8,
    nocase: bool,
    multibyte: bool,
) -> bool {
    let rem = end - start;
    let costs = approx_costs(node, full_text, start, end, max_errors, nocase, multibyte);
    costs[rem] <= max_errors
}

fn relax_insertions(dp: &mut [u8], slice: &[u8], budget: u8, multibyte: bool) {
    let rem = slice.len();
    for p in 0..rem {
        let c = dp[p];
        if c < budget && (!multibyte || is_utf8_boundary(slice, p)) {
            let step = if multibyte {
                utf8_char_len(&slice[p..])
            } else {
                1
            };
            let next = p + step;
            if next <= rem && c + 1 < dp[next] {
                dp[next] = c + 1;
            }
        }
    }
}

#[inline]
fn eq_approx_byte(text_b: u8, pat_b: u8, mode: CaseMode) -> bool {
    match mode {
        CaseMode::Sensitive => text_b == pat_b,
        CaseMode::Insensitive => text_b.eq_ignore_ascii_case(&pat_b),
        CaseMode::LowerMatchesUpper => {
            text_b == pat_b || (pat_b.is_ascii_lowercase() && text_b == pat_b.to_ascii_uppercase())
        }
    }
}

fn approx_literal_costs(
    lit: &[u8],
    slice: &[u8],
    budget: u8,
    mode: CaseMode,
    multibyte: bool,
) -> Vec<u8> {
    let rem = slice.len();
    let mut out = vec![INF; rem + 1];

    // Collect character slices (bytes when !multibyte, UTF-8 char slices when multibyte).
    let mut p_bounds: Vec<usize> = Vec::with_capacity(lit.len() + 1);
    let mut pi = 0;
    while pi < lit.len() {
        p_bounds.push(pi);
        pi += if multibyte {
            utf8_char_len(&lit[pi..])
        } else {
            1
        };
    }
    p_bounds.push(lit.len());

    let mut t_bounds: Vec<usize> = Vec::with_capacity(rem + 1);
    let mut ti = 0;
    while ti < rem {
        t_bounds.push(ti);
        ti += if multibyte {
            utf8_char_len(&slice[ti..])
        } else {
            1
        };
    }
    t_bounds.push(rem);

    let m = p_bounds.len() - 1;
    let n = t_bounds.len() - 1;
    let eq_item = |pi_idx: usize, ti_idx: usize| -> bool {
        let ps = &lit[p_bounds[pi_idx]..p_bounds[pi_idx + 1]];
        let ts = &slice[t_bounds[ti_idx]..t_bounds[ti_idx + 1]];
        if ps.len() == 1 && ts.len() == 1 {
            eq_approx_byte(ts[0], ps[0], mode)
        } else {
            ps == ts
        }
    };

    // Standard Damerau-Levenshtein (OSA) DP table over character units.
    let stride = n + 1;
    let mut dp = vec![INF; (m + 1) * stride];
    for (j, slot) in dp.iter_mut().enumerate().take(n + 1) {
        if j <= usize::from(budget) {
            *slot = j as u8;
        }
    }
    for i in 1..=m {
        if i <= usize::from(budget) {
            dp[i * stride] = i as u8;
        }
        for j in 1..=n {
            let cost_sub = u8::from(!eq_item(i - 1, j - 1));
            let mut best = dp[(i - 1) * stride + (j - 1)].saturating_add(cost_sub);
            let del = dp[(i - 1) * stride + j].saturating_add(1);
            let ins = dp[i * stride + (j - 1)].saturating_add(1);
            best = best.min(del).min(ins);
            if i >= 2 && j >= 2 && eq_item(i - 1, j - 2) && eq_item(i - 2, j - 1) {
                let trans = dp[(i - 2) * stride + (j - 2)].saturating_add(1);
                best = best.min(trans);
            }
            if best <= budget {
                dp[i * stride + j] = best;
            }
        }
    }

    for j in 0..=n {
        let c = dp[m * stride + j];
        if c <= budget {
            out[t_bounds[j]] = c;
        }
    }
    out
}

fn approx_costs(
    node: &GlobNode,
    full_text: &[u8],
    start: usize,
    end: usize,
    budget: u8,
    nocase: bool,
    multibyte: bool,
) -> Vec<u8> {
    let slice = &full_text[start..end];
    let rem = slice.len();
    let mut costs = vec![INF; rem + 1];

    match node {
        GlobNode::NeverMatch => costs,
        GlobNode::Literal(lit) => {
            let mode = if nocase {
                CaseMode::Insensitive
            } else {
                CaseMode::Sensitive
            };
            approx_literal_costs(lit.as_bytes(), slice, budget, mode, multibyte)
        }
        GlobNode::LiteralCase { bytes, mode } => {
            approx_literal_costs(bytes.as_bytes(), slice, budget, *mode, multibyte)
        }
        GlobNode::AnyByte => {
            if !slice.is_empty() {
                let step = if multibyte { utf8_char_len(slice) } else { 1 };
                costs[step] = 0;
            }
            costs
        }
        GlobNode::CharClass(set) => {
            if !slice.is_empty()
                && (!multibyte || utf8_char_len(slice) == 1)
                && set.contains(slice[0])
            {
                costs[1] = 0;
            }
            costs
        }
        GlobNode::UnicodeClass(uc) => {
            if let Some(step) = uc.match_at(slice, 0, multibyte) {
                costs[step] = 0;
            }
            costs
        }
        GlobNode::Star => {
            for (off, slot) in costs.iter_mut().enumerate() {
                if !multibyte || is_utf8_boundary(slice, off) {
                    *slot = 0;
                }
            }
            costs
        }
        GlobNode::StartAnchor => {
            if start == 0 {
                costs[0] = 0;
            }
            costs
        }
        GlobNode::EndAnchor => {
            if start == full_text.len() {
                costs[0] = 0;
            }
            costs
        }
        GlobNode::NumericRange { .. } | GlobNode::Negate(_) => {
            let flags = MatchFlags {
                nocase,
                multibyte,
                period: false,
                pathname: false,
                has_anchors: true,
            };
            for (off, slot) in costs.iter_mut().enumerate() {
                if (!multibyte || is_utf8_boundary(slice, off))
                    && match_node_span(node, full_text, start, start + off, flags)
                {
                    *slot = 0;
                }
            }
            costs
        }
        GlobNode::Capture { inner, .. } => {
            approx_costs(inner, full_text, start, end, budget, nocase, multibyte)
        }
        GlobNode::Alt(branches) => {
            for branch in branches {
                let sub = approx_costs(branch, full_text, start, end, budget, nocase, multibyte);
                for off in 0..=rem {
                    if sub[off] < costs[off] {
                        costs[off] = sub[off];
                    }
                }
            }
            costs
        }
        GlobNode::Exclude { include, excludes } => {
            let flags = MatchFlags {
                nocase,
                multibyte,
                period: false,
                pathname: false,
                has_anchors: true,
            };
            let mut inc = approx_costs(include, full_text, start, end, budget, nocase, multibyte);
            for (off, c) in inc.iter_mut().enumerate() {
                if *c <= budget
                    && excludes
                        .iter()
                        .any(|ex| match_node_span(ex, full_text, start, start + off, flags))
                {
                    *c = INF;
                }
            }
            inc
        }
        GlobNode::Approx { max_errors, inner } => {
            let eff = (*max_errors).min(budget);
            approx_costs(inner, full_text, start, end, eff, nocase, multibyte)
        }
        GlobNode::Seq(nodes) => {
            let mut dp = vec![INF; rem + 1];
            dp[0] = 0;
            relax_insertions(&mut dp, slice, budget, multibyte);
            for item in nodes {
                let mut next = vec![INF; rem + 1];
                for p in 0..=rem {
                    let base_c = dp[p];
                    if base_c > budget {
                        continue;
                    }
                    let sub_budget = budget - base_c;
                    let sub = approx_costs(
                        item,
                        full_text,
                        start + p,
                        end,
                        sub_budget,
                        nocase,
                        multibyte,
                    );
                    for (off, &sc) in sub.iter().enumerate() {
                        if sc <= sub_budget {
                            let tot = base_c + sc;
                            if tot < next[p + off] {
                                next[p + off] = tot;
                            }
                        }
                    }
                }
                dp = next;
                relax_insertions(&mut dp, slice, budget, multibyte);
            }
            dp
        }
        GlobNode::Repeat { inner, min, max } => {
            let min_u = usize::from(*min);
            if let Some(hi) = *max
                && usize::from(hi) < min_u
            {
                return costs;
            }
            let mut cur = vec![INF; rem + 1];
            cur[0] = 0;
            if min_u == 0 {
                costs[0] = 0;
            }
            // Run exact step DP for k = 1..=min_u.
            for _ in 0..min_u {
                cur = step_repeat_approx(
                    inner, &cur, full_text, start, end, budget, nocase, multibyte,
                );
                if cur.iter().all(|&c| c > budget) {
                    return costs;
                }
            }
            for off in 0..=rem {
                costs[off] = costs[off].min(cur[off]);
            }
            match *max {
                Some(hi) => {
                    for _ in min_u..usize::from(hi) {
                        cur = step_repeat_approx(
                            inner, &cur, full_text, start, end, budget, nocase, multibyte,
                        );
                        let mut any = false;
                        for off in 0..=rem {
                            if cur[off] <= budget {
                                any = true;
                                costs[off] = costs[off].min(cur[off]);
                            }
                        }
                        if !any {
                            break;
                        }
                    }
                }
                None => {
                    // Unbounded closure: relax until fixed point.
                    let mut frontier = cur;
                    loop {
                        let next = step_repeat_approx(
                            inner, &frontier, full_text, start, end, budget, nocase, multibyte,
                        );
                        let mut improved = vec![INF; rem + 1];
                        let mut any = false;
                        for off in 0..=rem {
                            if next[off] < costs[off] {
                                costs[off] = next[off];
                                improved[off] = next[off];
                                any = true;
                            }
                        }
                        if !any {
                            break;
                        }
                        frontier = improved;
                    }
                }
            }
            costs
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "single repetition DP step passes inner node, cost vector, full text bounds, budget, nocase, and multibyte"
)]
fn step_repeat_approx(
    inner: &GlobNode,
    cur: &[u8],
    full_text: &[u8],
    start: usize,
    end: usize,
    budget: u8,
    nocase: bool,
    multibyte: bool,
) -> Vec<u8> {
    let rem = end - start;
    let mut next = vec![INF; rem + 1];
    for (p, &base_c) in cur.iter().enumerate() {
        if base_c > budget {
            continue;
        }
        let sub_budget = budget - base_c;
        let sub = approx_costs(
            inner,
            full_text,
            start + p,
            end,
            sub_budget,
            nocase,
            multibyte,
        );
        for (off, &sc) in sub.iter().enumerate() {
            if sc <= sub_budget {
                let tot = base_c + sc;
                if tot < next[p + off] {
                    next[p + off] = tot;
                }
            }
        }
    }
    next
}
