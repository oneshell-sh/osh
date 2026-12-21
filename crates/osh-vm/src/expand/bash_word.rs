//! Fragment combination and scalar/pattern rendering helpers for word expansion.

use osh_pattern::escape_pattern_bytes;

use crate::error::VmError;
use crate::expand::glob_ifs::{IfsSpec, split_field_by_ifs};
use crate::expand::{Segment, WordFragment};

/// Hard cap on Cartesian expansion products so expressions like `26x {a,b}` return a clean error.
pub(crate) const MAX_CARTESIAN_ITEMS: usize = 1 << 20;

/// Checks `lhs * rhs <= MAX_CARTESIAN_ITEMS` and reserves `extra` slots without aborting on OOM.
pub(crate) fn cartesian_product_checked(lhs: usize, rhs: usize) -> Result<usize, VmError> {
    lhs.checked_mul(rhs)
        .filter(|&n| n <= MAX_CARTESIAN_ITEMS)
        .ok_or_else(|| VmError::Runtime("brace expansion limit exceeded".to_owned()))
}

pub(crate) fn try_reserve_items<T>(out: &mut Vec<T>, additional: usize) -> Result<(), VmError> {
    out.try_reserve(additional)
        .map_err(|_| VmError::Runtime("brace expansion out of memory".to_owned()))
}

/// Generic fragment representation shared by Stage-A segment and deferred-brace combination.
pub(crate) enum AtomFragment<T> {
    Single(Vec<T>),
    Splice(Vec<Vec<T>>),
    Cartesian {
        items: Vec<Vec<T>>,
        empty_annihilates: bool,
    },
}

/// Combines Stage 1 fragments preserving `Splice` vs `Cartesian` semantics, enforcing
/// [`MAX_CARTESIAN_ITEMS`] and returning [`VmError`] instead of silently dropping errors.
pub(crate) fn try_combine_fragments(
    fragments: Vec<WordFragment>,
) -> Result<Vec<Vec<Segment>>, VmError> {
    let atom_frags = fragments
        .into_iter()
        .map(|f| match f {
            WordFragment::Single(s) => AtomFragment::Single(s),
            WordFragment::Splice(items) => AtomFragment::Splice(items),
            WordFragment::Cartesian {
                items,
                empty_annihilates,
            } => AtomFragment::Cartesian {
                items,
                empty_annihilates,
            },
        })
        .collect();
    try_combine_atoms(atom_frags)
}

/// Combines Stage-A fragments with Zsh splice + `RC_EXPAND_PARAM` semantics, enforcing
/// [`MAX_CARTESIAN_ITEMS`] using `checked_mul` and `try_reserve` so OOM returns [`VmError`].
pub(crate) fn try_combine_atoms<T: Clone>(
    fragments: Vec<AtomFragment<T>>,
) -> Result<Vec<Vec<T>>, VmError> {
    let mut done: Vec<Vec<T>> = Vec::new();
    let mut active: Vec<Vec<T>> = vec![Vec::new()];
    let mut had_any_content = false;
    let mut annihilated = false;

    for frag in fragments {
        match frag {
            AtomFragment::Single(segs) => {
                if !segs.is_empty() {
                    had_any_content = true;
                }
                if !annihilated {
                    if active.is_empty() {
                        if !segs.is_empty() {
                            active.push(segs);
                        }
                    } else {
                        for word in &mut active {
                            word.extend(segs.iter().cloned());
                        }
                    }
                }
            }
            AtomFragment::Splice(items) => {
                if items.is_empty() {
                    if !had_any_content
                        && done.is_empty()
                        && active.len() == 1
                        && active[0].is_empty()
                    {
                        active.clear();
                    }
                } else {
                    had_any_content = true;
                    if !annihilated {
                        if active.is_empty() {
                            active.push(items[0].clone());
                        } else {
                            for word in &mut active {
                                word.extend(items[0].iter().cloned());
                            }
                        }
                    }
                    if items.len() > 1 {
                        done.append(&mut active);
                        for extra in &items[1..items.len() - 1] {
                            done.push(extra.clone());
                        }
                        active.push(items[items.len() - 1].clone());
                        annihilated = false;
                    }
                }
            }
            AtomFragment::Cartesian {
                items,
                empty_annihilates,
            } => {
                if items.is_empty() {
                    if empty_annihilates {
                        active.clear();
                        annihilated = true;
                    }
                } else {
                    had_any_content = true;
                    if !annihilated {
                        if active.is_empty() {
                            active = items;
                        } else {
                            let total = cartesian_product_checked(active.len(), items.len())?;
                            let mut next = Vec::new();
                            try_reserve_items(&mut next, total)?;
                            for base in &active {
                                for item in &items {
                                    let mut merged = Vec::new();
                                    try_reserve_items(&mut merged, base.len() + item.len())?;
                                    merged.extend(base.iter().cloned());
                                    merged.extend(item.iter().cloned());
                                    next.push(merged);
                                }
                            }
                            active = next;
                        }
                    }
                }
            }
        }
    }

    done.extend(active);
    Ok(done)
}

pub(super) fn split_fragment_with_ifs(frag: WordFragment, ifs: &IfsSpec) -> WordFragment {
    match frag {
        WordFragment::Single(segs) => {
            if !segs.iter().any(|s| s.split_eligible) {
                return WordFragment::Single(segs);
            }
            let mut out = Vec::new();
            split_field_by_ifs(segs, ifs, &mut out);
            for field in &mut out {
                for seg in field {
                    seg.split_eligible = false;
                }
            }
            match out.len() {
                0 => WordFragment::Splice(Vec::new()),
                1 => WordFragment::Single(out.into_iter().next().unwrap_or_default()),
                _ => WordFragment::Splice(out),
            }
        }
        WordFragment::Splice(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                split_field_by_ifs(item, ifs, &mut out);
            }
            for field in &mut out {
                for seg in field {
                    seg.split_eligible = false;
                }
            }
            WordFragment::Splice(out)
        }
        WordFragment::Cartesian {
            items,
            empty_annihilates,
        } => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                split_field_by_ifs(item, ifs, &mut out);
            }
            for field in &mut out {
                for seg in field {
                    seg.split_eligible = false;
                }
            }
            WordFragment::Cartesian {
                items: out,
                empty_annihilates,
            }
        }
    }
}

pub(crate) fn append_fragment_scalar(frag: &WordFragment, sep: &[u8], buf: &mut Vec<u8>) {
    match frag {
        WordFragment::Single(segs) => {
            for s in segs {
                buf.extend_from_slice(s.bytes.as_bytes());
            }
        }
        WordFragment::Splice(items) | WordFragment::Cartesian { items, .. } => {
            for (idx, segs) in items.iter().enumerate() {
                if idx > 0 && !sep.is_empty() {
                    buf.extend_from_slice(sep);
                }
                for s in segs {
                    buf.extend_from_slice(s.bytes.as_bytes());
                }
            }
        }
    }
}

pub(super) fn append_fragment_pattern(frag: &WordFragment, buf: &mut Vec<u8>) {
    append_fragment_pattern_sep(frag, b" ", buf);
}

pub(super) fn append_fragment_pattern_sep(frag: &WordFragment, sep: &[u8], buf: &mut Vec<u8>) {
    match frag {
        WordFragment::Single(segs) => {
            for s in segs {
                emit_pattern_segment(s, buf);
            }
        }
        WordFragment::Splice(items) | WordFragment::Cartesian { items, .. } => {
            for (idx, segs) in items.iter().enumerate() {
                if idx > 0 && !sep.is_empty() {
                    buf.extend_from_slice(sep);
                }
                for s in segs {
                    emit_pattern_segment(s, buf);
                }
            }
        }
    }
}

fn emit_pattern_segment(s: &Segment, buf: &mut Vec<u8>) {
    if !s.glob_eligible {
        escape_pattern_bytes(s.bytes.as_bytes(), buf);
    } else {
        buf.extend_from_slice(s.bytes.as_bytes());
    }
}

pub(super) fn is_unquoted_bash_array_ref(parts: &[osh_hir::WordPart]) -> bool {
    let Some(osh_hir::WordPart::Literal {
        bytes: head,
        quoted: false,
    }) = parts.first()
    else {
        return false;
    };
    let Some(osh_hir::WordPart::Literal {
        bytes: tail,
        quoted: false,
    }) = parts.last()
    else {
        return false;
    };
    if !tail.as_bytes().ends_with(b"]") {
        return false;
    }
    let hb = head.as_bytes();
    let Some(open) = hb.iter().position(|&b| b == b'[') else {
        return false;
    };
    osh_core::is_valid_ident(&hb[..open])
}

pub(super) fn starts_with_assign_literal(parts: &[osh_hir::WordPart]) -> bool {
    let slice = match parts {
        [osh_hir::WordPart::DoubleQuoted(inner)] => inner.as_slice(),
        _ => parts,
    };
    match slice {
        [
            osh_hir::WordPart::Literal {
                bytes,
                quoted: false,
            },
            ..,
        ] => {
            let b = bytes.as_bytes();
            let Some(eq_pos) = b.iter().position(|&c| c == b'=') else {
                return false;
            };
            let name = b[..eq_pos].strip_suffix(b"+").unwrap_or(&b[..eq_pos]);
            osh_core::is_valid_ident(name)
        }
        [
            osh_hir::WordPart::Literal { bytes: lhs, .. },
            osh_hir::WordPart::Literal { bytes: op, .. },
            ..,
        ] if matches!(op.as_bytes(), b"=" | b"+=") => {
            let b = lhs.as_bytes();
            let name = b.strip_suffix(b"+").unwrap_or(b);
            osh_core::is_valid_ident(name)
        }
        _ => false,
    }
}

/// Returns the inner parts of a synthetic Zsh declaration-assignment word created by
/// `parse_assignment_arg` (`[DoubleQuoted([Literal(name), Literal("=" | "+=", quoted: true), ..])]`),
/// leaving user-quoted whole arguments untouched.
pub(super) fn synthetic_decl_assign_parts(
    parts: &[osh_hir::WordPart],
) -> Option<&[osh_hir::WordPart]> {
    let [osh_hir::WordPart::DoubleQuoted(inner)] = parts else {
        return None;
    };
    let [
        osh_hir::WordPart::Literal { .. },
        osh_hir::WordPart::Literal {
            bytes: op,
            quoted: true,
        },
        ..,
    ] = inner.as_slice()
    else {
        return None;
    };
    matches!(op.as_bytes(), b"=" | b"+=").then_some(inner.as_slice())
}

#[inline]
pub(super) fn was_empty_check(
    argv: &[osh_core::SmallBytes],
    was_empty: bool,
    dialect: osh_core::DialectId,
    state: &osh_state::ShellState,
) -> bool {
    if !was_empty || argv.is_empty() || state.core.options.get(osh_core::OptId::GlobAssign) {
        return false;
    }
    let cmd = argv[0].as_bytes();
    if dialect == osh_core::DialectId::Bash {
        matches!(
            cmd,
            b"export" | b"typeset" | b"local" | b"declare" | b"readonly"
        )
    } else {
        (dialect == osh_core::DialectId::Zsh || state.core.options.get(osh_core::OptId::KshTypeset))
            && crate::vm::exec::is_zsh_decl_builtin(cmd)
    }
}
