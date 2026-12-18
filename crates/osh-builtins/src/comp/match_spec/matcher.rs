//! Recursive memoized matcher aligning `(PREFIX, SUFFIX)` against candidate words
//! under Zsh `-M` match specifications and building per-match `Cline`s.

use rustc_hash::FxHashSet;

use super::cline::{Cline, ClineNode, InnerSeg, MissKind};
use super::parse::{CharPattern, MatchAnchorKind, MatchSpec, WordPat};

/// Outcome of matching one candidate word against `(lpre, lsuf)` under `specs`.
#[derive(Clone, Debug)]
pub(crate) struct CandidateMatch {
    /// Resulting candidate string after applying uppercase `M:`/`L:`/`B:` line-preservation.
    pub matched_word: Vec<u8>,
    /// Structured `Cline` describing matched anchors and unmatched wildcard gaps.
    pub cline: Cline,
}

struct MatchCtx<'a> {
    line: &'a [u8],
    word: &'a [u8],
    specs: &'a [MatchSpec],
    allow_tail: bool,
    failed: FxHashSet<(usize, usize)>,
}

/// Attempts to match `(lpre, lsuf)` against `word` under `specs`.
///
/// Returns `Some(CandidateMatch)` on success, or `None` if `word` does not match.
#[must_use]
pub(crate) fn match_candidate(
    lpre: &[u8],
    lsuf: &[u8],
    word: &[u8],
    specs: &[MatchSpec],
) -> Option<CandidateMatch> {
    let has_end_wildcard = specs.iter().any(|s| {
        s.kind == MatchAnchorKind::Right
            && s.ranchor.is_empty()
            && s.lpat.is_empty()
            && matches!(s.wpat, WordPat::Star | WordPat::DoubleStar)
    });

    if lsuf.is_empty() {
        let mut nodes = Vec::new();
        let mut ctx = MatchCtx {
            line: lpre,
            word,
            specs,
            allow_tail: true,
            failed: FxHashSet::default(),
        };
        if ctx.dfs_match(0, 0, &mut nodes) {
            return Some(finalize_match(nodes));
        }
        return None;
    }

    // Complete-in-word: try matching `lpre + lsuf` continuously first (so right-anchored
    // rules like `r:|/=*` or `r:|.=**` at the `lpre`/`lsuf` seam split anchors naturally).
    let mut combined = Vec::with_capacity(lpre.len() + lsuf.len());
    combined.extend_from_slice(lpre);
    combined.extend_from_slice(lsuf);
    let mut nodes = Vec::new();
    let mut ctx = MatchCtx {
        line: &combined,
        word,
        specs,
        allow_tail: true,
        failed: FxHashSet::default(),
    };
    if ctx.dfs_match(0, 0, &mut nodes) {
        return Some(finalize_match(nodes));
    }

    // Fallback: match `lpre` on prefix, bridge an unmatched cursor gap `word[split..mid]`,
    // then match `lsuf` on `word[mid..]`.
    for split in 0..=word.len() {
        let mut pre_nodes = Vec::new();
        let mut pre_ctx = MatchCtx {
            line: lpre,
            word: &word[..split],
            specs,
            allow_tail: false,
            failed: FxHashSet::default(),
        };
        if !pre_ctx.dfs_match(0, 0, &mut pre_nodes) {
            continue;
        }
        for mid in split..=word.len() {
            let mut suf_nodes = Vec::new();
            let mut suf_ctx = MatchCtx {
                line: lsuf,
                word: &word[mid..],
                specs,
                allow_tail: has_end_wildcard,
                failed: FxHashSet::default(),
            };
            if suf_ctx.dfs_match(0, 0, &mut suf_nodes) {
                if pre_nodes.last().is_some_and(|n| {
                    n.anchor.is_empty() && n.inner.iter().all(|s| s.gap.is_empty())
                }) {
                    pre_nodes.pop();
                }
                if let Some(first_suf) = suf_nodes.first_mut() {
                    let mut prefix_gap = word[split..mid].to_vec();
                    if let Some(seg0) = first_suf.inner.first_mut() {
                        prefix_gap.extend_from_slice(&seg0.gap);
                        seg0.gap = prefix_gap;
                    }
                } else {
                    pre_nodes.push(ClineNode::plain_gap(
                        word[split..mid].to_vec(),
                        Vec::new(),
                        Vec::new(),
                    ));
                }
                pre_nodes.extend(suf_nodes);
                return Some(finalize_match(pre_nodes));
            }
        }
    }

    None
}

fn finalize_match(nodes: Vec<ClineNode>) -> CandidateMatch {
    let mut matched_word = Vec::new();
    for n in &nodes {
        for seg in &n.inner {
            matched_word.extend_from_slice(&seg.gap);
            matched_word.extend_from_slice(&seg.anchor);
        }
        matched_word.extend_from_slice(&n.anchor);
    }
    CandidateMatch {
        matched_word,
        cline: Cline {
            nodes,
            collapsed_empty: false,
        },
    }
}

impl MatchCtx<'_> {
    fn dfs_match(&mut self, li: usize, wi: usize, out: &mut Vec<ClineNode>) -> bool {
        if self.failed.contains(&(li, wi)) {
            return false;
        }

        if li == self.line.len() {
            if self.allow_tail || wi == self.word.len() {
                out.push(ClineNode::plain_gap(
                    self.word[wi..].to_vec(),
                    Vec::new(),
                    Vec::new(),
                ));
                return true;
            }
            self.failed.insert((li, wi));
            return false;
        }

        // 1. Try literal byte match (zero-skip preference).
        if wi < self.word.len() && self.line[li] == self.word[wi] {
            let save = out.len();
            out.push(ClineNode::plain_gap(
                Vec::new(),
                vec![self.word[wi]],
                vec![self.line[li]],
            ));
            if self.dfs_match(li + 1, wi + 1, out) {
                return true;
            }
            out.truncate(save);
        }

        // 2. Try each match specification rule.
        for spec in self.specs {
            if self.try_spec(spec, li, wi, out) {
                return true;
            }
        }

        self.failed.insert((li, wi));
        false
    }

    fn try_spec(
        &mut self,
        spec: &MatchSpec,
        li: usize,
        wi: usize,
        out: &mut Vec<ClineNode>,
    ) -> bool {
        match spec.kind {
            MatchAnchorKind::Mid => self.try_atom_rule(spec, li, wi, out),
            MatchAnchorKind::Begin => {
                if wi != 0 {
                    return false;
                }
                self.try_atom_rule(spec, li, wi, out)
            }
            MatchAnchorKind::End => {
                if let WordPat::Atoms(ref watoms) = spec.wpat
                    && wi + watoms.len() != self.word.len()
                {
                    return false;
                }
                self.try_atom_rule(spec, li, wi, out)
            }
            MatchAnchorKind::Left => self.try_left_rule(spec, li, wi, out),
            MatchAnchorKind::Right => self.try_right_rule(spec, li, wi, out),
        }
    }

    fn try_atom_rule(
        &mut self,
        spec: &MatchSpec,
        li: usize,
        wi: usize,
        out: &mut Vec<ClineNode>,
    ) -> bool {
        let WordPat::Atoms(ref watoms) = spec.wpat else {
            return false;
        };
        let llen = spec.lpat.len();
        let wlen = watoms.len();
        if llen == 0 && wlen == 0 {
            return false;
        }
        if li + llen > self.line.len() || wi + wlen > self.word.len() {
            return false;
        }
        if !matches_atom_pair(
            &spec.lpat,
            &self.line[li..li + llen],
            watoms,
            &self.word[wi..wi + wlen],
        ) {
            return false;
        }

        let save = out.len();
        let anchor = if spec.preserve_line {
            self.line[li..li + llen].to_vec()
        } else {
            self.word[wi..wi + wlen].to_vec()
        };
        let mut node = ClineNode::plain_gap(Vec::new(), anchor, self.line[li..li + llen].to_vec());
        node.from_equiv = !spec.preserve_line;
        out.push(node);

        if self.dfs_match(li + llen, wi + wlen, out) {
            return true;
        }
        out.truncate(save);
        false
    }

    fn try_left_rule(
        &mut self,
        spec: &MatchSpec,
        li: usize,
        wi: usize,
        out: &mut Vec<ClineNode>,
    ) -> bool {
        match spec.wpat {
            WordPat::Atoms(_) => {
                if spec.lanchor.is_empty() {
                    if li != 0 || wi != 0 {
                        return false;
                    }
                } else if !ends_with_pattern(&self.word[..wi], &spec.lanchor) {
                    return false;
                }
                self.try_atom_rule(spec, li, wi, out)
            }
            WordPat::Star | WordPat::DoubleStar => {
                let is_double = spec.wpat == WordPat::DoubleStar;
                if spec.lanchor.is_empty() && spec.lpat.is_empty() {
                    if li != 0 || wi != 0 {
                        return false;
                    }
                    for k in 1..=self.word.len() {
                        let save = out.len();
                        if self.dfs_after_left_skip(li, 0, k, out) {
                            return true;
                        }
                        out.truncate(save);
                    }
                    return false;
                }
                if !spec.lanchor.is_empty() && !ends_with_pattern(&self.word[..wi], &spec.lanchor) {
                    return false;
                }
                for k in (wi + 1)..=self.word.len() {
                    if !is_double
                        && !spec.lanchor.is_empty()
                        && matches_prefix_pattern(&self.word[k - 1..], &spec.lanchor)
                    {
                        break;
                    }
                    if spec.double_anchor
                        && !spec.ranchor.is_empty()
                        && !matches_prefix_pattern(&self.word[k..], &spec.ranchor)
                    {
                        continue;
                    }
                    let save = out.len();
                    if self.dfs_after_left_skip(li, wi, k, out) {
                        return true;
                    }
                    out.truncate(save);
                }
                false
            }
        }
    }

    fn dfs_after_left_skip(
        &mut self,
        li: usize,
        gap_start: usize,
        k: usize,
        out: &mut Vec<ClineNode>,
    ) -> bool {
        let mut sub = Vec::new();
        if !self.dfs_match(li, k, &mut sub) {
            return false;
        }
        let gap = self.word[gap_start..k].to_vec();
        if let Some(first) = sub.first_mut() {
            let mut combined = gap;
            if let Some(seg0) = first.inner.first_mut() {
                combined.extend_from_slice(&seg0.gap);
                seg0.gap = combined;
            }
        } else {
            sub.push(ClineNode::plain_gap(gap, Vec::new(), Vec::new()));
        }
        out.extend(sub);
        true
    }

    fn try_right_rule(
        &mut self,
        spec: &MatchSpec,
        li: usize,
        wi: usize,
        out: &mut Vec<ClineNode>,
    ) -> bool {
        let is_double = match spec.wpat {
            WordPat::Star => false,
            WordPat::DoubleStar => true,
            WordPat::Atoms(_) => {
                if !spec.ranchor.is_empty()
                    && !matches_prefix_pattern(&self.line[li + spec.lpat.len()..], &spec.ranchor)
                {
                    return false;
                }
                return self.try_atom_rule(spec, li, wi, out);
            }
        };

        if spec.ranchor.is_empty() || !spec.lpat.is_empty() {
            return false;
        }

        let rlen = spec.ranchor.len();
        if li + rlen > self.line.len() || !matches_prefix_pattern(&self.line[li..], &spec.ranchor) {
            return false;
        }

        let lanchor_ok_at_wi =
            spec.lanchor.is_empty() || ends_with_pattern(&self.word[..wi], &spec.lanchor);

        let max_k = self.word.len().saturating_sub(rlen);
        for k in wi..=max_k {
            let anchor_at_k = matches_prefix_pattern(&self.word[k..], &spec.ranchor);
            if anchor_at_k {
                let lanchor_ok = lanchor_ok_at_wi
                    || (k > wi && ends_with_pattern(&self.word[..k], &spec.lanchor));
                if lanchor_ok
                    && word_matches_line_anchor(
                        &self.word[k..k + rlen],
                        &self.line[li..li + rlen],
                        self.specs,
                    )
                {
                    let save = out.len();
                    let gap = &self.word[wi..k];
                    let inner = if is_double {
                        split_gap_on_anchors(gap, &spec.ranchor)
                    } else {
                        vec![InnerSeg {
                            gap: gap.to_vec(),
                            miss: MissKind::None,
                            anchor: Vec::new(),
                        }]
                    };
                    out.push(ClineNode::with_inner(
                        inner,
                        self.word[k..k + rlen].to_vec(),
                        self.line[li..li + rlen].to_vec(),
                    ));
                    if self.dfs_match(li + rlen, k + rlen, out) {
                        return true;
                    }
                    out.truncate(save);
                }
                if !is_double {
                    break;
                }
            }
        }

        false
    }
}

/// Splits a `**` wildcard gap at every internal occurrence of `ranchor` so `join_clines`
/// can align common internal anchors (e.g. `a.b` vs `c.d` -> `.`, `5foo1` vs `5bar` -> `5`,
/// `Foo` vs `LikeT` -> conflicting `F` vs `L`).
fn split_gap_on_anchors(gap: &[u8], ranchor: &[CharPattern]) -> Vec<InnerSeg> {
    let rlen = ranchor.len();
    if rlen == 0 || gap.is_empty() {
        return vec![InnerSeg {
            gap: gap.to_vec(),
            miss: MissKind::None,
            anchor: Vec::new(),
        }];
    }
    let mut segs = Vec::new();
    let mut cur = Vec::new();
    let mut i = 0usize;
    while i < gap.len() {
        if i + rlen <= gap.len() && matches_prefix_pattern(&gap[i..], ranchor) {
            segs.push(InnerSeg {
                gap: std::mem::take(&mut cur),
                miss: MissKind::None,
                anchor: gap[i..i + rlen].to_vec(),
            });
            i += rlen;
        } else {
            cur.push(gap[i]);
            i += 1;
        }
    }
    segs.push(InnerSeg {
        gap: cur,
        miss: MissKind::None,
        anchor: Vec::new(),
    });
    segs
}

fn word_matches_line_anchor(w: &[u8], l: &[u8], specs: &[MatchSpec]) -> bool {
    if w == l {
        return true;
    }
    if w.len() == 1 && l.len() == 1 {
        for sp in specs {
            if sp.kind == MatchAnchorKind::Mid
                && sp.lpat.len() == 1
                && let WordPat::Atoms(ref wa) = sp.wpat
                && wa.len() == 1
                && matches_atom_pair(&sp.lpat, l, wa, w)
            {
                return true;
            }
        }
    }
    false
}

fn matches_atom_pair(
    lpat: &[CharPattern],
    lbytes: &[u8],
    wpat: &[CharPattern],
    wbytes: &[u8],
) -> bool {
    for (p, &b) in lpat.iter().zip(lbytes) {
        if !p.matches(b) {
            return false;
        }
    }
    for (p, &b) in wpat.iter().zip(wbytes) {
        if !p.matches(b) {
            return false;
        }
    }
    for ((lp, &lb), (wp, &wb)) in lpat.iter().zip(lbytes).zip(wpat.iter().zip(wbytes)) {
        if let (Some(li), Some(wi)) = (lp.equiv_index(lb), wp.equiv_index(wb))
            && li != wi
        {
            return false;
        }
    }
    true
}

fn matches_prefix_pattern(bytes: &[u8], pats: &[CharPattern]) -> bool {
    if bytes.len() < pats.len() {
        return false;
    }
    pats.iter().zip(bytes).all(|(p, &b)| p.matches(b))
}

fn ends_with_pattern(bytes: &[u8], pats: &[CharPattern]) -> bool {
    if bytes.len() < pats.len() {
        return false;
    }
    let start = bytes.len() - pats.len();
    pats.iter().zip(&bytes[start..]).all(|(p, &b)| p.matches(b))
}
