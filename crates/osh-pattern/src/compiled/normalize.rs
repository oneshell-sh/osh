//! AST normalization, fast-path classification, and linear-program extraction for [`GlobNode`].

use osh_core::SmallBytes;

use super::{GlobNode, GlobProgram, LinearAtom, Pattern};

fn can_fast_path(bytes: &[u8], nocase: bool) -> bool {
    !nocase || !bytes.iter().any(u8::is_ascii_alphabetic)
}

pub(super) fn classify_node(root: GlobNode, nocase: bool, capture_count: u16) -> Pattern {
    if capture_count == 0 {
        match &root {
            GlobNode::Literal(lit) if can_fast_path(lit.as_bytes(), nocase) => {
                return Pattern::Literal(lit.clone());
            }
            GlobNode::Star => {
                return Pattern::PrefixWildcard {
                    suffix: SmallBytes::empty(),
                };
            }
            GlobNode::Seq(nodes) => match nodes.as_slice() {
                [] => return Pattern::Literal(SmallBytes::empty()),
                [GlobNode::Star, GlobNode::Literal(suffix)]
                    if can_fast_path(suffix.as_bytes(), nocase) =>
                {
                    return Pattern::PrefixWildcard {
                        suffix: suffix.clone(),
                    };
                }
                [GlobNode::Literal(prefix), GlobNode::Star]
                    if can_fast_path(prefix.as_bytes(), nocase) =>
                {
                    return Pattern::SuffixWildcard {
                        prefix: prefix.clone(),
                    };
                }
                [GlobNode::Star, GlobNode::Literal(mid), GlobNode::Star]
                    if can_fast_path(mid.as_bytes(), nocase) =>
                {
                    return Pattern::Contains(mid.clone());
                }
                _ => {}
            },
            _ => {}
        }
    }
    Pattern::Glob(std::sync::Arc::new(GlobProgram::from_node_with_captures(
        root,
        nocase,
        capture_count,
    )))
}

fn push_normalized_seq_item(node: GlobNode, lit_buf: &mut Vec<u8>, flat: &mut Vec<GlobNode>) {
    match node {
        GlobNode::Literal(b) => lit_buf.extend_from_slice(b.as_bytes()),
        GlobNode::Seq(inner) => {
            for sub in inner {
                push_normalized_seq_item(sub, lit_buf, flat);
            }
        }
        GlobNode::Star => {
            if !lit_buf.is_empty() {
                flat.push(GlobNode::Literal(SmallBytes::from_slice(lit_buf)));
                lit_buf.clear();
            }
            if !matches!(flat.last(), Some(GlobNode::Star)) {
                flat.push(GlobNode::Star);
            }
        }
        GlobNode::LiteralCase { bytes, mode } => {
            if !lit_buf.is_empty() {
                flat.push(GlobNode::Literal(SmallBytes::from_slice(lit_buf)));
                lit_buf.clear();
            }
            if let Some(GlobNode::LiteralCase {
                bytes: prev,
                mode: prev_mode,
            }) = flat.last_mut()
                && *prev_mode == mode
            {
                let mut merged = Vec::with_capacity(prev.len() + bytes.len());
                merged.extend_from_slice(prev.as_bytes());
                merged.extend_from_slice(bytes.as_bytes());
                *prev = SmallBytes::from(merged);
            } else {
                flat.push(GlobNode::LiteralCase { bytes, mode });
            }
        }
        other => {
            if !lit_buf.is_empty() {
                flat.push(GlobNode::Literal(SmallBytes::from_slice(lit_buf)));
                lit_buf.clear();
            }
            flat.push(other);
        }
    }
}

pub(super) fn normalize_node(node: GlobNode) -> GlobNode {
    match node {
        GlobNode::Seq(nodes) => {
            let mut flat = Vec::with_capacity(nodes.len());
            let mut lit_buf = Vec::new();
            for raw in nodes {
                push_normalized_seq_item(normalize_node(raw), &mut lit_buf, &mut flat);
            }
            if !lit_buf.is_empty() {
                flat.push(GlobNode::Literal(SmallBytes::from_slice(&lit_buf)));
            }
            match flat.len() {
                0 => GlobNode::Literal(SmallBytes::empty()),
                1 => flat.pop().expect("len == 1"),
                _ => GlobNode::Seq(flat),
            }
        }
        GlobNode::Alt(branches) => {
            let mut normalized: Vec<GlobNode> = branches.into_iter().map(normalize_node).collect();
            if normalized.len() == 1 {
                normalized.pop().expect("len == 1")
            } else {
                GlobNode::Alt(normalized)
            }
        }
        GlobNode::Capture { slot, inner } => GlobNode::Capture {
            slot,
            inner: Box::new(normalize_node(*inner)),
        },
        GlobNode::Repeat { inner, min, max } => GlobNode::Repeat {
            inner: Box::new(normalize_node(*inner)),
            min,
            max,
        },
        GlobNode::Negate(inner) => GlobNode::Negate(Box::new(normalize_node(*inner))),
        GlobNode::Exclude { include, excludes } => GlobNode::Exclude {
            include: Box::new(normalize_node(*include)),
            excludes: excludes.into_iter().map(normalize_node).collect(),
        },
        GlobNode::Approx { max_errors, inner } => GlobNode::Approx {
            max_errors,
            inner: Box::new(normalize_node(*inner)),
        },
        other => other,
    }
}

pub(super) fn extract_linear(root: &GlobNode) -> Option<Vec<LinearAtom>> {
    let mut out = Vec::new();
    collect_linear(root, &mut out)?;
    Some(out)
}

fn collect_linear(node: &GlobNode, out: &mut Vec<LinearAtom>) -> Option<()> {
    match node {
        GlobNode::Literal(b) => {
            out.extend(b.as_bytes().iter().copied().map(LinearAtom::Byte));
            Some(())
        }
        GlobNode::AnyByte => {
            out.push(LinearAtom::AnyByte);
            Some(())
        }
        GlobNode::CharClass(set) => {
            out.push(LinearAtom::Class(*set));
            Some(())
        }
        GlobNode::Star => {
            if !matches!(out.last(), Some(LinearAtom::Star)) {
                out.push(LinearAtom::Star);
            }
            Some(())
        }
        GlobNode::Seq(nodes) => {
            for n in nodes {
                collect_linear(n, out)?;
            }
            Some(())
        }
        GlobNode::Alt(_)
        | GlobNode::Capture { .. }
        | GlobNode::LiteralCase { .. }
        | GlobNode::UnicodeClass(_)
        | GlobNode::Repeat { .. }
        | GlobNode::Negate(_)
        | GlobNode::Exclude { .. }
        | GlobNode::Approx { .. }
        | GlobNode::NumericRange { .. }
        | GlobNode::StartAnchor
        | GlobNode::EndAnchor
        | GlobNode::NeverMatch => None,
    }
}
