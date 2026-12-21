//! Sorting, deduplication, and result slicing for pathname globbing (`Zsh` and `Bash GLOBSORT`).

use std::collections::BTreeSet;

use osh_core::{NulFreeBytes, SmallBytes};
use osh_sys::{CollateLocale, FileMeta, OsWorld};

use super::qual_mode::natural_cmp_bytes;

fn lstat_trimmed(world: &dyn OsWorld, path: &[u8]) -> Option<FileMeta> {
    let trimmed = path.strip_suffix(b"/").unwrap_or(path);
    NulFreeBytes::new(trimmed)
        .ok()
        .and_then(|p| world.lstat(&p).ok())
}

pub(super) fn sort_and_dedup(
    world: &dyn OsWorld,
    mut matches: Vec<SmallBytes>,
    sort: Option<(u8, bool)>,
    collate: &CollateLocale,
) -> Vec<SmallBytes> {
    if matches!(sort, Some((b'N', _))) {
        let mut seen = BTreeSet::new();
        matches.retain(|m| seen.insert(m.clone()));
        return matches;
    }
    matches.sort_by(|a, b| collate.cmp_bytes(a.as_bytes(), b.as_bytes()));
    matches.dedup();
    match sort {
        Some((b'L', reverse)) => {
            matches.sort_by(|a, b| {
                let sa = lstat_trimmed(world, a.as_bytes()).map_or(0, |m| m.size);
                let sb = lstat_trimmed(world, b.as_bytes()).map_or(0, |m| m.size);
                let ord = sa
                    .cmp(&sb)
                    .then_with(|| collate.cmp_bytes(a.as_bytes(), b.as_bytes()));
                if reverse { ord.reverse() } else { ord }
            });
            matches
        }
        Some((key @ (b'm' | b'a' | b'c'), reverse)) => {
            let mut keyed: Vec<_> = matches
                .into_iter()
                .map(|m| {
                    let t = lstat_trimmed(world, m.as_bytes()).map_or((0, 0), |meta| match key {
                        b'a' => (meta.atime_sec, meta.atime_nsec),
                        b'c' => (meta.ctime_sec, 0),
                        _ => (meta.mtime_sec, meta.mtime_nsec),
                    });
                    (m, t)
                })
                .collect();
            keyed.sort_by(|(a, ta), (b, tb)| {
                let ord = if reverse { ta.cmp(tb) } else { tb.cmp(ta) };
                ord.then_with(|| collate.cmp_bytes(a.as_bytes(), b.as_bytes()))
            });
            keyed.into_iter().map(|(m, _)| m).collect()
        }
        Some((_, true)) => {
            matches.reverse();
            matches
        }
        _ => matches,
    }
}

pub(super) fn sort_bash_glob(
    world: &dyn OsWorld,
    mut matches: Vec<SmallBytes>,
    sort: Option<(u8, bool)>,
    collate: &CollateLocale,
) -> Vec<SmallBytes> {
    if matches!(sort, Some((b'N', _))) {
        return matches;
    }
    match sort {
        Some((b'u', reverse)) => {
            matches.sort_by(|a, b| {
                let ord = cmp_bash_numeric(a.as_bytes(), b.as_bytes(), collate);
                if reverse { ord.reverse() } else { ord }
            });
            matches
        }
        Some((b'L', reverse)) => {
            let mut keyed: Vec<_> = matches
                .into_iter()
                .map(|m| {
                    let s = lstat_trimmed(world, m.as_bytes()).map_or(0, |meta| meta.size);
                    (m, s)
                })
                .collect();
            keyed.sort_by(|(a, sa), (b, sb)| {
                let ord = sa
                    .cmp(sb)
                    .then_with(|| collate.cmp_bytes(a.as_bytes(), b.as_bytes()));
                if reverse { ord.reverse() } else { ord }
            });
            keyed.into_iter().map(|(m, _)| m).collect()
        }
        Some((b'b', reverse)) => {
            let mut keyed: Vec<_> = matches
                .into_iter()
                .map(|m| {
                    let b = lstat_trimmed(world, m.as_bytes())
                        .map_or(0, |meta| meta.size.div_ceil(512));
                    (m, b)
                })
                .collect();
            keyed.sort_by(|(a, ba), (b, bb)| {
                let ord = ba
                    .cmp(bb)
                    .then_with(|| collate.cmp_bytes(a.as_bytes(), b.as_bytes()));
                if reverse { ord.reverse() } else { ord }
            });
            keyed.into_iter().map(|(m, _)| m).collect()
        }
        Some((key @ (b'm' | b'a' | b'c'), reverse)) => {
            let mut keyed: Vec<_> = matches
                .into_iter()
                .map(|m| {
                    let t = lstat_trimmed(world, m.as_bytes()).map_or((0, 0), |meta| match key {
                        b'a' => (meta.atime_sec, meta.atime_nsec),
                        b'c' => (meta.ctime_sec, 0),
                        _ => (meta.mtime_sec, meta.mtime_nsec),
                    });
                    (m, t)
                })
                .collect();
            keyed.sort_by(|(a, ta), (b, tb)| {
                let ord = ta
                    .cmp(tb)
                    .then_with(|| collate.cmp_bytes(a.as_bytes(), b.as_bytes()));
                if reverse { ord.reverse() } else { ord }
            });
            keyed.into_iter().map(|(m, _)| m).collect()
        }
        Some((_, true)) => {
            matches.sort_by(|a, b| collate.cmp_bytes(a.as_bytes(), b.as_bytes()).reverse());
            matches
        }
        _ => {
            matches.sort_by(|a, b| collate.cmp_bytes(a.as_bytes(), b.as_bytes()));
            matches
        }
    }
}

fn strip_leading_zeros(bytes: &[u8]) -> &[u8] {
    let idx = bytes.iter().position(|&b| b != b'0').unwrap_or(bytes.len());
    &bytes[idx..]
}

fn cmp_bash_numeric(a: &[u8], b: &[u8], collate: &CollateLocale) -> std::cmp::Ordering {
    let a_num = !a.is_empty() && a.iter().all(u8::is_ascii_digit);
    let b_num = !b.is_empty() && b.iter().all(u8::is_ascii_digit);
    match (a_num, b_num) {
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        (true, true) => {
            let sa = strip_leading_zeros(a);
            let sb = strip_leading_zeros(b);
            sa.len()
                .cmp(&sb.len())
                .then_with(|| sa.cmp(sb))
                .then_with(|| collate.cmp_bytes(a, b))
        }
        (false, false) => collate.cmp_bytes(a, b),
    }
}

pub(super) fn natural_cmp_bytes_delegate(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
    natural_cmp_bytes(a, b)
}

pub(super) fn apply_slice(
    matches: Vec<SmallBytes>,
    slice: Option<(i32, Option<i32>)>,
) -> Vec<SmallBytes> {
    let Some((start, end)) = slice else {
        return matches;
    };
    let len = matches.len() as i64;
    if len == 0 {
        return matches;
    }
    let resolve = |idx: i32| match i64::from(idx) {
        v if v > 0 => v - 1,
        v if v < 0 => len + v,
        _ => 0,
    };
    let lo = resolve(start).clamp(0, len) as usize;
    let hi = match end {
        Some(e) => (resolve(e) + 1).clamp(0, len) as usize,
        None => (lo + 1).min(matches.len()),
    };
    if lo >= hi || lo >= matches.len() {
        Vec::new()
    } else {
        matches[lo..hi].to_vec()
    }
}
