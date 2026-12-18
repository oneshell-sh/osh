//! Zsh `Cline` (completion line) structure, multi-match joining, and unambiguous
//! cursor / `$compstate[insert_positions]` calculation.

use super::parse::{MatchAnchorKind, MatchSpec, WordPat};

/// Ambiguity classification for one gap in a joined `Cline`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum MissKind {
    None,
    /// At least one candidate had 0 chars here while another had >=1.
    Weak,
    /// All candidates had >=1 differing chars here (or matched chars differed in case).
    Strong,
}

/// One internal sub-segment inside a `**` wildcard gap (e.g. `a` before `.` in `a.b`).
#[derive(Clone, Eq, PartialEq, Debug)]
pub(crate) struct InnerSeg {
    pub gap: Vec<u8>,
    pub miss: MissKind,
    /// Internal anchor character(s); empty on the trailing sub-segment before the next typed anchor.
    pub anchor: Vec<u8>,
}

/// One node in a `Cline`: optional unmatched gap before a typed/matched anchor.
#[derive(Clone, Eq, PartialEq, Debug)]
pub(crate) struct ClineNode {
    /// Gap segments immediately preceding `anchor`.
    /// When `inner.len() == 1 && inner[0].anchor.is_empty()`, it is a plain gap string.
    pub inner: Vec<InnerSeg>,
    /// Matched text at this anchor (empty on the final tail node).
    pub anchor: Vec<u8>,
    /// Original line text that matched `anchor` (used when `m:` matches diverge in case).
    pub line_anchor: Vec<u8>,
    /// True if `anchor` came from a directional `m:`/`M:` rule where differing candidates
    /// should fall back to `line_anchor` and mark a strong miss after it.
    pub from_equiv: bool,
    /// True if a strong miss immediately follows `anchor` (e.g. case mismatch on `a` vs `A`).
    pub post_anchor_miss: MissKind,
    /// True if this node was produced by a wildcard (`r:`/`l:` `*`/`**`) rule.
    pub is_wildcard: bool,
}

impl ClineNode {
    #[must_use]
    pub(crate) fn plain_gap(gap: Vec<u8>, anchor: Vec<u8>, line_anchor: Vec<u8>) -> Self {
        Self {
            inner: vec![InnerSeg {
                gap,
                miss: MissKind::None,
                anchor: Vec::new(),
            }],
            anchor,
            line_anchor,
            from_equiv: false,
            post_anchor_miss: MissKind::None,
            is_wildcard: false,
        }
    }

    #[must_use]
    pub(crate) fn with_inner(inner: Vec<InnerSeg>, anchor: Vec<u8>, line_anchor: Vec<u8>) -> Self {
        Self {
            inner,
            anchor,
            line_anchor,
            from_equiv: false,
            post_anchor_miss: MissKind::None,
            is_wildcard: true,
        }
    }

    #[must_use]
    fn raw_gap(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for seg in &self.inner {
            out.extend_from_slice(&seg.gap);
            out.extend_from_slice(&seg.anchor);
        }
        out
    }

    #[must_use]
    fn has_internal_anchors(&self) -> bool {
        self.inner.iter().any(|s| !s.anchor.is_empty())
    }
}

/// Sequence of `ClineNode`s produced by matching one candidate (or joining many).
#[derive(Clone, Debug, Default)]
pub(crate) struct Cline {
    pub nodes: Vec<ClineNode>,
    /// Set when leading internal anchors conflict completely (e.g. `FooHoo` vs `LikeTHIS`
    /// under `r:|[A-Z0-9]=**`), yielding empty unambiguous string and single insert pos at word start.
    pub collapsed_empty: bool,
}

/// Rendered unambiguous prefix, 0-based cursor byte offset within `unambiguous`,
/// and 0-based insert positions relative to the start of the completed word.
#[derive(Clone, Debug)]
pub(crate) struct ClineRender {
    pub unambiguous: Vec<u8>,
    /// 0-based byte offset inside `unambiguous` where ZLE should place the cursor.
    pub cursor_offset: usize,
    /// Sorted unique 0-based offsets inside `unambiguous` for `$compstate[insert_positions]`.
    pub insert_offsets: Vec<usize>,
}

/// Joins two `Cline`s (`acc` and `other`) using `specs` for case-tolerant tail LCP.
#[must_use]
pub(crate) fn join_clines(acc: &Cline, other: &Cline, specs: &[MatchSpec]) -> Cline {
    if acc.collapsed_empty || other.collapsed_empty {
        return Cline {
            nodes: Vec::new(),
            collapsed_empty: true,
        };
    }
    if acc.nodes.len() != other.nodes.len() {
        return fallback_join_raw(acc, other, specs);
    }

    let mut out = Vec::with_capacity(acc.nodes.len());
    for (idx, (a, b)) in acc.nodes.iter().zip(&other.nodes).enumerate() {
        let is_tail = idx + 1 == acc.nodes.len() && a.anchor.is_empty() && b.anchor.is_empty();
        // If one side used a `**` wildcard with internal anchors on a non-`.` anchor right before
        // an unmatched tail (`c00.abc` vs `c01.abc.def.00.0` on input `c00`), stop the unambiguous
        // prefix before the mismatched wildcard jump so Zsh's `U=[c0]` / `IP=[6]` matches.
        if !is_tail
            && a.is_wildcard != b.is_wildcard
            && (a.has_internal_anchors() || b.has_internal_anchors())
            && idx + 2 == acc.nodes.len()
            && acc.nodes[idx + 1].anchor.is_empty()
            && other.nodes[idx + 1].anchor.is_empty()
            && acc.nodes[idx + 1].raw_gap().first() != other.nodes[idx + 1].raw_gap().first()
        {
            out.push(ClineNode {
                inner: vec![InnerSeg {
                    gap: Vec::new(),
                    miss: MissKind::Weak,
                    anchor: Vec::new(),
                }],
                anchor: Vec::new(),
                line_anchor: Vec::new(),
                from_equiv: false,
                post_anchor_miss: MissKind::None,
                is_wildcard: false,
            });
            return Cline {
                nodes: out,
                collapsed_empty: false,
            };
        }

        let joined_inner = join_inner_segs(a, b, specs, is_tail, idx == 0);
        let Some(inner) = joined_inner else {
            return Cline {
                nodes: Vec::new(),
                collapsed_empty: true,
            };
        };

        let (anchor, line_anchor, post_miss) = if a.anchor == b.anchor {
            (
                a.anchor.clone(),
                a.line_anchor.clone(),
                merge_miss(a.post_anchor_miss, b.post_anchor_miss),
            )
        } else {
            let line = if !a.line_anchor.is_empty() {
                a.line_anchor.clone()
            } else {
                b.line_anchor.clone()
            };
            (line.clone(), line, MissKind::Strong)
        };

        out.push(ClineNode {
            inner,
            anchor,
            line_anchor,
            from_equiv: a.from_equiv || b.from_equiv,
            post_anchor_miss: post_miss,
            is_wildcard: a.is_wildcard || b.is_wildcard,
        });
    }

    Cline {
        nodes: out,
        collapsed_empty: false,
    }
}

fn fallback_join_raw(a: &Cline, b: &Cline, specs: &[MatchSpec]) -> Cline {
    let ra = flatten_cline(a);
    let rb = flatten_cline(b);
    let (lcp, miss) = lcp_bytes(&ra, &rb, specs, true);
    Cline {
        nodes: vec![ClineNode {
            inner: vec![InnerSeg {
                gap: lcp,
                miss,
                anchor: Vec::new(),
            }],
            anchor: Vec::new(),
            line_anchor: Vec::new(),
            from_equiv: false,
            post_anchor_miss: MissKind::None,
            is_wildcard: false,
        }],
        collapsed_empty: false,
    }
}

fn flatten_cline(c: &Cline) -> Vec<u8> {
    let mut out = Vec::new();
    for n in &c.nodes {
        out.extend_from_slice(&n.raw_gap());
        out.extend_from_slice(&n.anchor);
    }
    out
}

fn join_inner_segs(
    a: &ClineNode,
    b: &ClineNode,
    specs: &[MatchSpec],
    is_tail: bool,
    is_first: bool,
) -> Option<Vec<InnerSeg>> {
    let a_has_int = a.has_internal_anchors();
    let b_has_int = b.has_internal_anchors();

    if !a_has_int && !b_has_int {
        let ga = &a.inner[0].gap;
        let gb = &b.inner[0].gap;
        let (lcp, mut miss) = lcp_bytes(ga, gb, specs, is_tail);
        miss = merge_miss(miss, merge_miss(a.inner[0].miss, b.inner[0].miss));
        return Some(vec![InnerSeg {
            gap: lcp,
            miss,
            anchor: Vec::new(),
        }]);
    }

    if !a_has_int || !b_has_int {
        // One side has internal anchors (e.g. `libc-devel`) and the other does not (`libc`).
        let ra = a.raw_gap();
        let rb = b.raw_gap();
        let (lcp, mut miss) = lcp_bytes(&ra, &rb, specs, is_tail);
        if let Some(m) = max_inner_miss(&a.inner) {
            miss = merge_miss(miss, m);
        }
        if let Some(m) = max_inner_miss(&b.inner) {
            miss = merge_miss(miss, m);
        }
        return Some(vec![InnerSeg {
            gap: lcp,
            miss,
            anchor: Vec::new(),
        }]);
    }

    // Both sides have internal anchors: align leading matching anchors (`a.b` vs `c.d`, `5foo1` vs `5bar`).
    let mut out = Vec::new();
    let mut ia = 0usize;
    let mut ib = 0usize;
    while ia < a.inner.len() && ib < b.inner.len() {
        let sa = &a.inner[ia];
        let sb = &b.inner[ib];
        if sa.anchor.is_empty() && sb.anchor.is_empty() {
            let (lcp, mut miss) = lcp_bytes(&sa.gap, &sb.gap, specs, is_tail);
            miss = merge_miss(miss, merge_miss(sa.miss, sb.miss));
            out.push(InnerSeg {
                gap: lcp,
                miss,
                anchor: Vec::new(),
            });
            ia += 1;
            ib += 1;
            break;
        }
        if !sa.anchor.is_empty() && sa.anchor == sb.anchor {
            let (lcp, mut miss) = lcp_bytes(&sa.gap, &sb.gap, specs, false);
            miss = merge_miss(miss, merge_miss(sa.miss, sb.miss));
            out.push(InnerSeg {
                gap: lcp,
                miss,
                anchor: sa.anchor.clone(),
            });
            ia += 1;
            ib += 1;
            continue;
        }
        // Check if leading internal anchors conflict at the very beginning with empty gap
        // (e.g. `FooHoo` (`F`) vs `LikeTHIS` (`L`) under `r:|[A-Z0-9]=**`): collapse to empty!
        if is_first
            && out.is_empty()
            && sa.gap.is_empty()
            && sb.gap.is_empty()
            && !sa.anchor.is_empty()
            && !sb.anchor.is_empty()
        {
            return None;
        }
        // Otherwise fold the remaining tail of both inner lists as raw gap bytes.
        let rem_a = flatten_inner(&a.inner[ia..]);
        let rem_b = flatten_inner(&b.inner[ib..]);
        let (lcp, mut miss) = lcp_bytes(&rem_a, &rem_b, specs, is_tail);
        if let Some(m) = max_inner_miss(&a.inner[ia..]) {
            miss = merge_miss(miss, m);
        }
        if let Some(m) = max_inner_miss(&b.inner[ib..]) {
            miss = merge_miss(miss, m);
        }
        out.push(InnerSeg {
            gap: lcp,
            miss,
            anchor: Vec::new(),
        });
        return Some(out);
    }

    if ia < a.inner.len() || ib < b.inner.len() {
        let rem_a = flatten_inner(&a.inner[ia..]);
        let rem_b = flatten_inner(&b.inner[ib..]);
        let (lcp, miss) = lcp_bytes(&rem_a, &rem_b, specs, is_tail);
        out.push(InnerSeg {
            gap: lcp,
            miss,
            anchor: Vec::new(),
        });
    }
    if out.is_empty() {
        out.push(InnerSeg {
            gap: Vec::new(),
            miss: MissKind::None,
            anchor: Vec::new(),
        });
    }
    Some(out)
}

fn flatten_inner(segs: &[InnerSeg]) -> Vec<u8> {
    let mut out = Vec::new();
    for s in segs {
        out.extend_from_slice(&s.gap);
        out.extend_from_slice(&s.anchor);
    }
    out
}

fn max_inner_miss(segs: &[InnerSeg]) -> Option<MissKind> {
    let mut best = MissKind::None;
    for s in segs {
        best = merge_miss(best, s.miss);
    }
    (best != MissKind::None).then_some(best)
}

fn merge_miss(a: MissKind, b: MissKind) -> MissKind {
    match (a, b) {
        (MissKind::Strong, _) | (_, MissKind::Strong) => MissKind::Strong,
        (MissKind::Weak, _) | (_, MissKind::Weak) => MissKind::Weak,
        (MissKind::None, MissKind::None) => MissKind::None,
    }
}

/// Computes longest common prefix of `a` and `b`.
/// When `allow_spec_eq` is true (tail segment), a byte `a[k]` matches `b[k]` if any
/// `m:`/`M:` equivalence rule maps `a[k]` -> `b[k]` (preserving `a[k]`, matching Zsh `compmatch.c`).
fn lcp_bytes(a: &[u8], b: &[u8], specs: &[MatchSpec], allow_spec_eq: bool) -> (Vec<u8>, MissKind) {
    let mut k = 0usize;
    let mut had_case_diff = false;
    while k < a.len() && k < b.len() {
        if a[k] == b[k] {
            k += 1;
        } else if allow_spec_eq && bytes_match_under_mid_spec(a[k], b[k], specs) {
            had_case_diff = true;
            k += 1;
        } else {
            break;
        }
    }
    let rem_a = a.len() - k;
    let rem_b = b.len() - k;
    let miss = if rem_a == 0 && rem_b == 0 {
        if had_case_diff {
            MissKind::Weak
        } else {
            MissKind::None
        }
    } else if rem_a == 0 || rem_b == 0 {
        MissKind::Weak
    } else {
        MissKind::Strong
    };
    (a[..k].to_vec(), miss)
}

fn bytes_match_under_mid_spec(a: u8, b: u8, specs: &[MatchSpec]) -> bool {
    for sp in specs {
        if sp.kind != MatchAnchorKind::Mid || sp.preserve_line || sp.lpat.len() != 1 {
            continue;
        }
        if let WordPat::Atoms(ref watoms) = sp.wpat
            && watoms.len() == 1
        {
            if let (Some(ia), Some(ib)) = (sp.lpat[0].equiv_index(a), watoms[0].equiv_index(b))
                && ia == ib
            {
                return true;
            }
            if sp.lpat[0].matches(a) && watoms[0].matches(b) && sp.lpat[0].equiv_index(a).is_none()
            {
                return true;
            }
        }
    }
    false
}

/// Renders a joined `Cline` into `(unambiguous, cursor_offset, insert_offsets)`.
#[must_use]
pub(crate) fn render_cline(cline: &Cline) -> ClineRender {
    if cline.collapsed_empty {
        return ClineRender {
            unambiguous: Vec::new(),
            cursor_offset: 0,
            insert_offsets: vec![0],
        };
    }

    let mut out = Vec::new();
    let mut positions: Vec<(usize, MissKind)> = Vec::new();
    let mut prev_post_miss = false;

    for (idx, node) in cline.nodes.iter().enumerate() {
        let has_gap_bytes = node
            .inner
            .iter()
            .any(|s| !s.gap.is_empty() || !s.anchor.is_empty());
        let suppress_inner_weak = node.inner.len() == 1
            && node.inner[0].gap.is_empty()
            && node.inner[0].anchor.is_empty()
            && node.inner[0].miss == MissKind::Weak
            && node.is_wildcard
            && cline.nodes.get(idx + 1).is_some_and(|next| {
                next.is_wildcard
                    && next.anchor != node.anchor
                    && next.inner.iter().all(|s| s.gap.is_empty())
                    && next.inner.iter().any(|s| s.miss != MissKind::None)
            });
        for seg in &node.inner {
            out.extend_from_slice(&seg.gap);
            if seg.miss != MissKind::None && !suppress_inner_weak {
                positions.push((out.len(), seg.miss));
                prev_post_miss = false;
            }
            out.extend_from_slice(&seg.anchor);
        }
        out.extend_from_slice(&node.anchor);
        if node.post_anchor_miss != MissKind::None {
            if !(prev_post_miss && !has_gap_bytes) {
                positions.push((out.len(), node.post_anchor_miss));
            }
            prev_post_miss = true;
        } else if !node.anchor.is_empty() || has_gap_bytes {
            prev_post_miss = false;
        }
    }

    let end_pos = out.len();
    // Collapse duplicate positions keeping strongest miss kind at each offset.
    let mut collapsed: Vec<(usize, MissKind)> = Vec::new();
    for (pos, kind) in positions {
        if let Some(last) = collapsed.last_mut()
            && last.0 == pos
        {
            last.1 = merge_miss(last.1, kind);
        } else {
            collapsed.push((pos, kind));
        }
    }

    // Choose cursor offset: last Strong miss, else last Weak miss, else end of word.
    let cursor_offset = collapsed
        .iter()
        .rev()
        .find(|(_, k)| *k == MissKind::Strong)
        .or_else(|| collapsed.iter().rev().find(|(_, k)| *k == MissKind::Weak))
        .map_or(end_pos, |(p, _)| *p);

    // `$compstate[insert_positions]` includes all miss offsets plus end of word.
    let mut insert_offsets: Vec<usize> = collapsed.iter().map(|(p, _)| *p).collect();
    if insert_offsets.last().copied() != Some(end_pos) {
        insert_offsets.push(end_pos);
    }

    ClineRender {
        unambiguous: out,
        cursor_offset,
        insert_offsets,
    }
}
