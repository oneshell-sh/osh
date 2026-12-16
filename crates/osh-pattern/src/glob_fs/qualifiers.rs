//! Zsh glob qualifier parsing, sorting, and result slicing helpers.

use std::collections::BTreeSet;

use osh_core::{NulFreeBytes, SmallBytes};
use osh_hir::ZshGlobQualifier;
use osh_sys::OsWorld;

use super::GlobFsOpts;

#[derive(Default)]
pub(super) struct EffectiveQualifiers {
    pub(super) plain_file: bool,
    pub(super) directory: bool,
    pub(super) symlink: bool,
    pub(super) executable: bool,
    pub(super) nullglob: bool,
    pub(super) dotglob: bool,
    pub(super) sort: Option<(u8, bool)>,
    pub(super) slice: Option<(i32, Option<i32>)>,
}

impl EffectiveQualifiers {
    pub(super) fn from_opts_and_inline(opts: &GlobFsOpts, inline: &[ZshGlobQualifier]) -> Self {
        let mut eff = Self {
            dotglob: opts.dotglob,
            ..Self::default()
        };
        for q in opts.qualifiers.iter().chain(inline.iter()) {
            eff.apply(q);
        }
        eff
    }

    fn apply(&mut self, q: &ZshGlobQualifier) {
        match q {
            ZshGlobQualifier::PlainFile => self.plain_file = true,
            ZshGlobQualifier::Directory => self.directory = true,
            ZshGlobQualifier::Symlink => self.symlink = true,
            ZshGlobQualifier::Executable => self.executable = true,
            ZshGlobQualifier::NullGlob => self.nullglob = true,
            ZshGlobQualifier::DotGlob => self.dotglob = true,
            ZshGlobQualifier::SortBy { key, reverse } => self.sort = Some((*key, *reverse)),
            ZshGlobQualifier::Slice { start, end } => self.slice = Some((*start, *end)),
            ZshGlobQualifier::Raw(_) => {}
        }
    }

    pub(super) const fn needs_lstat(&self) -> bool {
        self.plain_file || self.directory || self.symlink || self.executable
    }
}

pub(super) fn sort_and_dedup(
    world: &dyn OsWorld,
    mut matches: Vec<SmallBytes>,
    sort: Option<(u8, bool)>,
) -> Vec<SmallBytes> {
    match sort {
        Some((b'N', _)) => {
            let mut seen = BTreeSet::new();
            matches.retain(|m| seen.insert(m.clone()));
            matches
        }
        Some((b'L', reverse)) => {
            matches.sort();
            matches.dedup();
            matches.sort_by(|a, b| {
                let sa = path_size(world, a.as_bytes());
                let sb = path_size(world, b.as_bytes());
                let ord = sa.cmp(&sb).then_with(|| a.cmp(b));
                if reverse { ord.reverse() } else { ord }
            });
            matches
        }
        Some((_, reverse)) => {
            matches.sort();
            matches.dedup();
            if reverse {
                matches.reverse();
            }
            matches
        }
        None => {
            matches.sort();
            matches.dedup();
            matches
        }
    }
}

fn path_size(world: &dyn OsWorld, path: &[u8]) -> u64 {
    let trimmed = path.strip_suffix(b"/").unwrap_or(path);
    NulFreeBytes::new(trimmed)
        .ok()
        .and_then(|p| world.lstat(&p).ok())
        .map_or(0, |m| m.size)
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
    let resolve = |idx: i32| -> i64 {
        let v = i64::from(idx);
        if v > 0 {
            v - 1
        } else if v < 0 {
            len + v
        } else {
            0
        }
    };
    let lo = resolve(start).clamp(0, len) as usize;
    let hi = match end {
        Some(e) => (resolve(e) + 1).clamp(0, len) as usize,
        None => (lo + 1).min(matches.len()),
    };
    if lo >= hi || lo >= matches.len() {
        return Vec::new();
    }
    matches[lo..hi].to_vec()
}

/// Extracts trailing Zsh bare glob qualifiers `(...)` from `pattern` if valid.
pub(super) fn strip_inline_qualifiers(
    pattern: &[u8],
    ksh_glob: bool,
) -> (&[u8], Vec<ZshGlobQualifier>) {
    if !pattern.ends_with(b")") || is_escaped(pattern, pattern.len() - 1) {
        return (pattern, Vec::new());
    }
    let Some(open_idx) = find_matching_open_paren(pattern) else {
        return (pattern, Vec::new());
    };
    if open_idx == 0 || pattern[open_idx - 1] == b'/' {
        return (pattern, Vec::new());
    }
    if ksh_glob && matches!(pattern[open_idx - 1], b'?' | b'+' | b'@' | b'!') {
        return (pattern, Vec::new());
    }
    let inner = &pattern[open_idx + 1..pattern.len() - 1];
    if inner.is_empty() || inner.contains(&b'|') {
        return (pattern, Vec::new());
    }
    match parse_qualifier_list(inner) {
        Some(quals) => (&pattern[..open_idx], quals),
        None => (pattern, Vec::new()),
    }
}

fn is_escaped(bytes: &[u8], idx: usize) -> bool {
    let mut slashes = 0usize;
    let mut i = idx;
    while i > 0 {
        i -= 1;
        if bytes[i] == b'\\' {
            slashes += 1;
        } else {
            break;
        }
    }
    slashes % 2 == 1
}

fn find_matching_open_paren(pattern: &[u8]) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = pattern.len();
    while i > 0 {
        i -= 1;
        if is_escaped(pattern, i) {
            continue;
        }
        match pattern[i] {
            b')' => depth += 1,
            b'(' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

fn parse_qualifier_list(bytes: &[u8]) -> Option<Vec<ZshGlobQualifier>> {
    let mut quals = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'.' => {
                quals.push(ZshGlobQualifier::PlainFile);
                i += 1;
            }
            b'/' => {
                quals.push(ZshGlobQualifier::Directory);
                i += 1;
            }
            b'@' => {
                quals.push(ZshGlobQualifier::Symlink);
                i += 1;
            }
            b'*' => {
                quals.push(ZshGlobQualifier::Executable);
                i += 1;
            }
            b'N' => {
                quals.push(ZshGlobQualifier::NullGlob);
                i += 1;
            }
            b'D' => {
                quals.push(ZshGlobQualifier::DotGlob);
                i += 1;
            }
            b'o' | b'O' if i + 1 < bytes.len() => {
                let reverse = bytes[i] == b'O';
                let key = bytes[i + 1];
                if !matches!(key, b'n' | b'L' | b'N') {
                    return None;
                }
                quals.push(ZshGlobQualifier::SortBy { key, reverse });
                i += 2;
            }
            _ => return None,
        }
    }
    Some(quals)
}
