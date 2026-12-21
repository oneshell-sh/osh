//! Structural compile-time anchors (length bounds, literal prefixes/suffixes, and
//! boundary byte sets) derived from [`GlobNode`] to prune non-matching spans in O(1).

use osh_core::SmallBytes;

use super::{ByteSet, GlobNode};

/// Sound structural bounds for every byte slice matched by a [`GlobNode`].
///
/// Every predicate here is a necessary condition for a match (never rejects a valid match).
#[derive(Clone, Eq, PartialEq, Debug)]
pub(crate) struct PatternAnchors {
    pub(crate) min_len: usize,
    pub(crate) max_len: Option<usize>,
    pub(crate) leading_lit: SmallBytes,
    pub(crate) trailing_lit: SmallBytes,
    pub(crate) first_bytes: Option<ByteSet>,
    pub(crate) last_bytes: Option<ByteSet>,
}

impl PatternAnchors {
    pub(crate) fn from_node(root: &GlobNode, nocase: bool, multibyte: bool) -> Self {
        let (min_len, max_len) = node_bounds(root, multibyte);
        let leading_lit = SmallBytes::from(leading_literal(root));
        let trailing_lit = SmallBytes::from(trailing_literal(root));
        let first_bytes = if min_len >= 1 {
            possible_first_bytes(root, nocase).filter(|bs| !bs.is_full())
        } else {
            None
        };
        let last_bytes = if min_len >= 1 {
            possible_last_bytes(root, nocase).filter(|bs| !bs.is_full())
        } else {
            None
        };
        Self {
            min_len,
            max_len,
            leading_lit,
            trailing_lit,
            first_bytes,
            last_bytes,
        }
    }

    /// Fast O(1) necessary-condition check before running the glob engine.
    #[inline]
    pub(crate) fn quick_check(&self, text: &[u8], nocase: bool) -> bool {
        if text.len() < self.min_len {
            return false;
        }
        if let Some(max) = self.max_len
            && text.len() > max
        {
            return false;
        }
        if !self.leading_lit.is_empty()
            && !starts_with_bytes(text, self.leading_lit.as_bytes(), nocase)
        {
            return false;
        }
        if !self.trailing_lit.is_empty()
            && !ends_with_bytes(text, self.trailing_lit.as_bytes(), nocase)
        {
            return false;
        }
        if let Some(bs) = &self.first_bytes
            && !bs.contains(text[0])
        {
            return false;
        }
        if let Some(bs) = &self.last_bytes
            && !bs.contains(text[text.len() - 1])
        {
            return false;
        }
        true
    }
}

#[inline]
pub(crate) fn starts_with_bytes(text: &[u8], prefix: &[u8], nocase: bool) -> bool {
    if text.len() < prefix.len() {
        return false;
    }
    if nocase {
        text[..prefix.len()].eq_ignore_ascii_case(prefix)
    } else {
        text[..prefix.len()] == *prefix
    }
}

#[inline]
pub(crate) fn ends_with_bytes(text: &[u8], suffix: &[u8], nocase: bool) -> bool {
    if text.len() < suffix.len() {
        return false;
    }
    let tail = &text[text.len() - suffix.len()..];
    if nocase {
        tail.eq_ignore_ascii_case(suffix)
    } else {
        tail == suffix
    }
}

pub(crate) fn node_bounds(node: &GlobNode, multibyte: bool) -> (usize, Option<usize>) {
    match node {
        GlobNode::Literal(b) | GlobNode::LiteralCase { bytes: b, .. } => (b.len(), Some(b.len())),
        GlobNode::AnyByte | GlobNode::UnicodeClass(_) => (1, Some(if multibyte { 4 } else { 1 })),
        GlobNode::CharClass(_) => (1, Some(1)),
        GlobNode::Star | GlobNode::Negate(_) | GlobNode::Approx { .. } | GlobNode::NeverMatch => {
            (0, None)
        }
        GlobNode::StartAnchor | GlobNode::EndAnchor => (0, Some(0)),
        GlobNode::NumericRange { .. } => (1, None),
        GlobNode::Seq(nodes) => {
            let mut min = 0usize;
            let mut max = Some(0usize);
            for n in nodes {
                let (nmin, nmax) = node_bounds(n, multibyte);
                min = min.saturating_add(nmin);
                max = max.zip(nmax).and_then(|(a, b)| a.checked_add(b));
            }
            (min, max)
        }
        GlobNode::Alt(branches) => {
            let Some((first, rest)) = branches.split_first() else {
                return (0, None);
            };
            let (mut min, mut max) = node_bounds(first, multibyte);
            for b in rest {
                let (bmin, bmax) = node_bounds(b, multibyte);
                min = min.min(bmin);
                max = max.zip(bmax).map(|(a, c)| a.max(c));
            }
            (min, max)
        }
        GlobNode::Repeat {
            inner,
            min: rmin,
            max: rmax,
        } => {
            let (imin, imax) = node_bounds(inner, multibyte);
            let min = imin.saturating_mul(usize::from(*rmin));
            let max = match (imax, *rmax) {
                (Some(0), _) | (_, Some(0)) => Some(0),
                (Some(im), Some(rm)) => im.checked_mul(usize::from(rm)),
                _ => None,
            };
            (min, max)
        }
        GlobNode::Capture { inner, .. } | GlobNode::Exclude { include: inner, .. } => {
            node_bounds(inner, multibyte)
        }
    }
}

fn leading_literal(node: &GlobNode) -> Vec<u8> {
    match node {
        GlobNode::Literal(b) => b.as_bytes().to_vec(),
        GlobNode::Seq(nodes) => {
            let mut out = Vec::new();
            for n in nodes {
                if node_bounds(n, false).1 == Some(0) {
                    continue;
                }
                if let GlobNode::Literal(b) = n {
                    out.extend_from_slice(b.as_bytes());
                } else {
                    out.extend_from_slice(&leading_literal(n));
                    break;
                }
            }
            out
        }
        GlobNode::Alt(branches) => {
            let Some((first, rest)) = branches.split_first() else {
                return Vec::new();
            };
            let mut common = leading_literal(first);
            for b in rest {
                if common.is_empty() {
                    break;
                }
                let bl = leading_literal(b);
                let keep = common
                    .iter()
                    .zip(bl.iter())
                    .take_while(|(a, c)| a == c)
                    .count();
                common.truncate(keep);
            }
            common
        }
        GlobNode::Repeat { inner, min, .. } if *min >= 1 => leading_literal(inner),
        GlobNode::Capture { inner, .. } | GlobNode::Exclude { include: inner, .. } => {
            leading_literal(inner)
        }
        GlobNode::AnyByte
        | GlobNode::LiteralCase { .. }
        | GlobNode::CharClass(_)
        | GlobNode::UnicodeClass(_)
        | GlobNode::Star
        | GlobNode::Repeat { .. }
        | GlobNode::Negate(_)
        | GlobNode::Approx { .. }
        | GlobNode::NumericRange { .. }
        | GlobNode::StartAnchor
        | GlobNode::EndAnchor
        | GlobNode::NeverMatch => Vec::new(),
    }
}

fn trailing_literal(node: &GlobNode) -> Vec<u8> {
    match node {
        GlobNode::Literal(b) => b.as_bytes().to_vec(),
        GlobNode::Seq(nodes) => {
            let mut chunks: Vec<Vec<u8>> = Vec::new();
            for n in nodes.iter().rev() {
                if node_bounds(n, false).1 == Some(0) {
                    continue;
                }
                if let GlobNode::Literal(b) = n {
                    chunks.push(b.as_bytes().to_vec());
                } else {
                    let sub = trailing_literal(n);
                    if !sub.is_empty() {
                        chunks.push(sub);
                    }
                    break;
                }
            }
            let total: usize = chunks.iter().map(Vec::len).sum();
            let mut out = Vec::with_capacity(total);
            for chunk in chunks.into_iter().rev() {
                out.extend_from_slice(&chunk);
            }
            out
        }
        GlobNode::Alt(branches) => {
            let Some((first, rest)) = branches.split_first() else {
                return Vec::new();
            };
            let mut common = trailing_literal(first);
            for b in rest {
                if common.is_empty() {
                    break;
                }
                let bt = trailing_literal(b);
                let keep = common
                    .iter()
                    .rev()
                    .zip(bt.iter().rev())
                    .take_while(|(a, c)| a == c)
                    .count();
                let drop_len = common.len() - keep;
                common.drain(..drop_len);
            }
            common
        }
        GlobNode::Repeat { inner, min, .. } if *min >= 1 => trailing_literal(inner),
        GlobNode::Capture { inner, .. } | GlobNode::Exclude { include: inner, .. } => {
            trailing_literal(inner)
        }
        GlobNode::AnyByte
        | GlobNode::LiteralCase { .. }
        | GlobNode::CharClass(_)
        | GlobNode::UnicodeClass(_)
        | GlobNode::Star
        | GlobNode::Repeat { .. }
        | GlobNode::Negate(_)
        | GlobNode::Approx { .. }
        | GlobNode::NumericRange { .. }
        | GlobNode::StartAnchor
        | GlobNode::EndAnchor
        | GlobNode::NeverMatch => Vec::new(),
    }
}

fn possible_first_bytes(node: &GlobNode, nocase: bool) -> Option<ByteSet> {
    match node {
        GlobNode::Literal(b) => match b.as_bytes().first() {
            Some(&byte) => Some(ByteSet::singleton(byte, nocase)),
            None => Some(ByteSet::empty()),
        },
        GlobNode::AnyByte
        | GlobNode::LiteralCase { .. }
        | GlobNode::UnicodeClass(_)
        | GlobNode::Star
        | GlobNode::Negate(_)
        | GlobNode::Approx { .. }
        | GlobNode::NeverMatch => None,
        GlobNode::CharClass(set) => Some(*set),
        GlobNode::NumericRange { .. } => Some(ByteSet::ascii_digits()),
        GlobNode::StartAnchor | GlobNode::EndAnchor => Some(ByteSet::empty()),
        GlobNode::Capture { inner, .. } | GlobNode::Exclude { include: inner, .. } => {
            possible_first_bytes(inner, nocase)
        }
        GlobNode::Repeat { inner, max, .. } => {
            if *max == Some(0) {
                Some(ByteSet::empty())
            } else {
                possible_first_bytes(inner, nocase)
            }
        }
        GlobNode::Alt(branches) => {
            let mut acc = ByteSet::empty();
            for b in branches {
                acc.union_with(&possible_first_bytes(b, nocase)?);
            }
            Some(acc)
        }
        GlobNode::Seq(nodes) => {
            let mut acc = ByteSet::empty();
            for n in nodes {
                acc.union_with(&possible_first_bytes(n, nocase)?);
                if node_bounds(n, false).0 > 0 {
                    break;
                }
            }
            Some(acc)
        }
    }
}

fn possible_last_bytes(node: &GlobNode, nocase: bool) -> Option<ByteSet> {
    match node {
        GlobNode::Literal(b) => match b.as_bytes().last() {
            Some(&byte) => Some(ByteSet::singleton(byte, nocase)),
            None => Some(ByteSet::empty()),
        },
        GlobNode::AnyByte
        | GlobNode::LiteralCase { .. }
        | GlobNode::UnicodeClass(_)
        | GlobNode::Star
        | GlobNode::Negate(_)
        | GlobNode::Approx { .. }
        | GlobNode::NeverMatch => None,
        GlobNode::CharClass(set) => Some(*set),
        GlobNode::NumericRange { .. } => Some(ByteSet::ascii_digits()),
        GlobNode::StartAnchor | GlobNode::EndAnchor => Some(ByteSet::empty()),
        GlobNode::Capture { inner, .. } | GlobNode::Exclude { include: inner, .. } => {
            possible_last_bytes(inner, nocase)
        }
        GlobNode::Repeat { inner, max, .. } => {
            if *max == Some(0) {
                Some(ByteSet::empty())
            } else {
                possible_last_bytes(inner, nocase)
            }
        }
        GlobNode::Alt(branches) => {
            let mut acc = ByteSet::empty();
            for b in branches {
                acc.union_with(&possible_last_bytes(b, nocase)?);
            }
            Some(acc)
        }
        GlobNode::Seq(nodes) => {
            let mut acc = ByteSet::empty();
            for n in nodes.iter().rev() {
                acc.union_with(&possible_last_bytes(n, nocase)?);
                if node_bounds(n, false).0 > 0 {
                    break;
                }
            }
            Some(acc)
        }
    }
}
