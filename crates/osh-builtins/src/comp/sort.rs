//! Group sorting, deduplication, and `-o[spec]` parsing for `compadd`.

use std::cmp::Ordering;

use osh_core::SmallBytes;
use osh_state::comp_state::{CompDedupMode, CompGroup, CompSortOrder};

/// Finalizes group ordering, sorting, and deduplication on all groups in `groups`.
pub(crate) fn finalize_comp_groups(groups: &mut [CompGroup], group_order: &[SmallBytes]) {
    for g in groups.iter_mut() {
        finalize_single_group(g);
    }
    if !group_order.is_empty() {
        groups.sort_by_key(|g| {
            group_order
                .iter()
                .position(|name| name == &g.name)
                .unwrap_or(usize::MAX)
        });
    }
}

fn finalize_single_group(g: &mut CompGroup) {
    if g.matches.is_empty() {
        return;
    }

    match g.sort_order {
        CompSortOrder::Unsorted => {}
        CompSortOrder::Lex => {
            g.matches
                .sort_by(|a, b| cmp_zsh_lex(a.sort_key().as_bytes(), b.sort_key().as_bytes()));
        }
        CompSortOrder::LexRev => {
            g.matches
                .sort_by(|a, b| cmp_zsh_lex(b.sort_key().as_bytes(), a.sort_key().as_bytes()));
        }
        CompSortOrder::Numeric => {
            g.matches
                .sort_by(|a, b| cmp_zsh_numeric(a.sort_key().as_bytes(), b.sort_key().as_bytes()));
        }
        CompSortOrder::NumericRev => {
            g.matches
                .sort_by(|a, b| cmp_zsh_numeric(b.sort_key().as_bytes(), a.sort_key().as_bytes()));
        }
    }

    if g.sorted {
        match g.dedup_mode {
            CompDedupMode::None => {}
            CompDedupMode::Consecutive => {
                g.matches.dedup_by(|a, b| {
                    a.text == b.text && a.pre == b.pre && a.suf == b.suf && a.disp == b.disp
                });
            }
            CompDedupMode::All => {
                let mut seen: Vec<(SmallBytes, SmallBytes, SmallBytes, Option<SmallBytes>)> =
                    Vec::with_capacity(g.matches.len());
                g.matches.retain(|m| {
                    let key = (m.text.clone(), m.pre.clone(), m.suf.clone(), m.disp.clone());
                    if seen.contains(&key) {
                        false
                    } else {
                        seen.push(key);
                        true
                    }
                });
            }
        }
    } else if g.dedup_mode != CompDedupMode::None || g.matches.iter().any(|m| m.disp.is_none()) {
        // Zsh `-V` nosort dedup: matches without explicit `-d` display strings hide duplicate
        // display text in the list while remaining selectable in menu completion.
        let mut seen_plain: Vec<SmallBytes> = Vec::new();
        for m in &mut g.matches {
            if m.disp.is_none() {
                let disp_key = m.display_text();
                if seen_plain.contains(&disp_key) {
                    m.hidden = true;
                } else {
                    seen_plain.push(disp_key);
                }
            }
        }
    }
}

/// Zsh `compadd` lexicographical comparison ignoring unescaped backslashes.
fn cmp_zsh_lex(a: &[u8], b: &[u8]) -> Ordering {
    let strip_bs = |s: &[u8]| -> Vec<u8> {
        let mut out = Vec::with_capacity(s.len());
        let mut i = 0;
        while i < s.len() {
            if s[i] == b'\\' && i + 1 < s.len() {
                out.push(s[i + 1]);
                i += 2;
            } else {
                out.push(s[i]);
                i += 1;
            }
        }
        out
    };
    strip_bs(a).cmp(&strip_bs(b)).then_with(|| a.cmp(b))
}

/// Zsh natural numeric comparison (`r1.2 < r1.10`, `r1.10 < r2.3`).
fn cmp_zsh_numeric(a: &[u8], b: &[u8]) -> Ordering {
    let (mut ia, mut ib) = (0usize, 0usize);
    while ia < a.len() && ib < b.len() {
        if a[ia].is_ascii_digit() && b[ib].is_ascii_digit() {
            let sa = ia;
            while ia < a.len() && a[ia].is_ascii_digit() {
                ia += 1;
            }
            let sb = ib;
            while ib < b.len() && b[ib].is_ascii_digit() {
                ib += 1;
            }
            let na = &a[sa..ia];
            let nb = &b[sb..ib];
            let ta = na
                .iter()
                .position(|&c| c != b'0')
                .map_or(&na[na.len() - 1..], |p| &na[p..]);
            let tb = nb
                .iter()
                .position(|&c| c != b'0')
                .map_or(&nb[nb.len() - 1..], |p| &nb[p..]);
            let ord = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
            if ord != Ordering::Equal {
                return ord;
            }
        } else {
            let ord = a[ia].cmp(&b[ib]);
            if ord != Ordering::Equal {
                return ord;
            }
            ia += 1;
            ib += 1;
        }
    }
    a.len().cmp(&b.len())
}

/// Merges one or more `-o[spec]` flags into `(sort_order_override, sort_by_match, explicit_sort)`.
pub(crate) fn parse_sort_specs(specs: &[SmallBytes]) -> (Option<CompSortOrder>, bool, bool) {
    if specs.is_empty() {
        return (None, false, false);
    }
    let mut numeric = false;
    let mut reverse = false;
    let mut nosort = false;
    let mut by_match = false;
    let mut saw_order = false;
    for raw in specs {
        let s = String::from_utf8_lossy(raw.as_bytes());
        if s.is_empty() {
            by_match = true;
            saw_order = true;
            continue;
        }
        for tok in s.split(',') {
            match tok.trim() {
                "num" | "numeric" => {
                    numeric = true;
                    saw_order = true;
                }
                "rev" | "reverse" => {
                    reverse = true;
                    saw_order = true;
                }
                "nosort" | "false" | "no" | "off" => {
                    nosort = true;
                    saw_order = true;
                }
                "match" => by_match = true,
                "all" | "order" | "size" => saw_order = true,
                _ => {}
            }
        }
    }
    let order = if nosort {
        Some(CompSortOrder::Unsorted)
    } else if numeric && reverse {
        Some(CompSortOrder::NumericRev)
    } else if numeric {
        Some(CompSortOrder::Numeric)
    } else if reverse {
        Some(CompSortOrder::LexRev)
    } else if saw_order {
        Some(CompSortOrder::Lex)
    } else {
        None
    };
    (order, by_match, true)
}
