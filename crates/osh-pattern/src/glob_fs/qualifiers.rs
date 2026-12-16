//! Zsh glob qualifier parsing, predicate evaluation, sorting, and result slicing helpers.

use std::collections::BTreeSet;

use osh_core::{NulFreeBytes, SmallBytes};
use osh_hir::ZshGlobQualifier;
use osh_sys::{FileMeta, OsWorld};

use super::GlobFsOpts;
pub(super) use super::qual_mode::{GlobPathMod, apply_path_modifiers};
use super::qual_mode::{
    ModeClause, eval_mode_clauses, natural_cmp_bytes, parse_delimited_arg, parse_f_qualifier_arg,
    parse_glob_modifier, unescape_glob_arg,
};

#[derive(Clone, Debug)]
enum QualTest {
    PlainFile,
    Directory,
    FullDir,
    Symlink,
    Executable,
    ModeBit(u32),
    ModeSpec(Vec<ModeClause>),
    Uid(u32),
    Gid(u32),
    EffectiveUid,
    EffectiveGid,
    AlwaysTrue,
    AlwaysFalse,
}

#[derive(Clone, Debug)]
struct QualPred {
    follow_symlinks: bool,
    negate: bool,
    test: QualTest,
}

#[derive(Default, Debug)]
pub(super) struct ParsedInlineQualifiers {
    branches: Vec<Vec<QualPred>>,
    nullglob: bool,
    dotglob: bool,
    numeric_sort: Option<bool>,
    sort: Option<(u8, bool)>,
    slice: Option<(i32, Option<i32>)>,
    modifiers: Vec<GlobPathMod>,
    prepends: Vec<SmallBytes>,
    limit: Option<usize>,
    eval_cmds: Vec<Vec<u8>>,
}

#[derive(Default)]
pub(super) struct EffectiveQualifiers {
    branches: Vec<Vec<QualPred>>,
    pub(super) nullglob: bool,
    pub(super) dotglob: bool,
    pub(super) numeric_sort: bool,
    pub(super) sort: Option<(u8, bool)>,
    pub(super) slice: Option<(i32, Option<i32>)>,
    pub(super) modifiers: Vec<GlobPathMod>,
    pub(super) prepends: Vec<SmallBytes>,
    pub(super) limit: Option<usize>,
    pub(super) eval_cmds: Vec<Vec<u8>>,
}

impl EffectiveQualifiers {
    pub(super) fn from_opts_and_inline(
        opts: &GlobFsOpts,
        inline: Option<ParsedInlineQualifiers>,
    ) -> Self {
        let mut eff = Self {
            dotglob: opts.dotglob,
            numeric_sort: opts.numeric_glob_sort,
            ..Self::default()
        };
        let mut opt_branch = Vec::new();
        for q in &opts.qualifiers {
            eff.apply_hir(q, &mut opt_branch);
        }
        if !opt_branch.is_empty() {
            eff.branches.push(opt_branch);
        }
        if let Some(parsed) = inline {
            eff.nullglob |= parsed.nullglob;
            eff.dotglob |= parsed.dotglob;
            if let Some(ns) = parsed.numeric_sort {
                eff.numeric_sort = ns;
            }
            if parsed.sort.is_some() {
                eff.sort = parsed.sort;
            }
            if parsed.slice.is_some() {
                eff.slice = parsed.slice;
            }
            eff.modifiers.extend(parsed.modifiers);
            eff.prepends.extend(parsed.prepends);
            eff.limit = parsed.limit;
            eff.eval_cmds.extend(parsed.eval_cmds);
            eff.branches.extend(parsed.branches);
        }
        eff
    }

    fn apply_hir(&mut self, q: &ZshGlobQualifier, branch: &mut Vec<QualPred>) {
        match q {
            ZshGlobQualifier::PlainFile => branch.push(QualPred {
                follow_symlinks: false,
                negate: false,
                test: QualTest::PlainFile,
            }),
            ZshGlobQualifier::Directory => branch.push(QualPred {
                follow_symlinks: false,
                negate: false,
                test: QualTest::Directory,
            }),
            ZshGlobQualifier::Symlink => branch.push(QualPred {
                follow_symlinks: false,
                negate: false,
                test: QualTest::Symlink,
            }),
            ZshGlobQualifier::Executable => branch.push(QualPred {
                follow_symlinks: false,
                negate: false,
                test: QualTest::Executable,
            }),
            ZshGlobQualifier::NullGlob => self.nullglob = true,
            ZshGlobQualifier::DotGlob => self.dotglob = true,
            ZshGlobQualifier::SortBy { key, reverse } => self.sort = Some((*key, *reverse)),
            ZshGlobQualifier::Slice { start, end } => self.slice = Some((*start, *end)),
            ZshGlobQualifier::Raw(_) => {}
        }
    }

    pub(super) const fn needs_stat(&self) -> bool {
        !self.branches.is_empty()
    }

    pub(super) fn matches_path(&self, world: &dyn OsWorld, nfb: &NulFreeBytes) -> bool {
        if self.branches.is_empty() {
            return true;
        }
        let mut lstat_cache: Option<Option<FileMeta>> = None;
        let mut stat_cache: Option<Option<FileMeta>> = None;

        for branch in &self.branches {
            let mut branch_ok = true;
            for pred in branch {
                let meta_opt = if pred.follow_symlinks {
                    *stat_cache.get_or_insert_with(|| world.stat(nfb).ok())
                } else {
                    *lstat_cache.get_or_insert_with(|| world.lstat(nfb).ok())
                };
                let Some(meta) = meta_opt else {
                    branch_ok = false;
                    break;
                };
                let raw = eval_qual_test(world, nfb, &meta, &pred.test);
                let ok = if pred.negate { !raw } else { raw };
                if !ok {
                    branch_ok = false;
                    break;
                }
            }
            if branch_ok {
                return true;
            }
        }
        false
    }
}

fn eval_qual_test(
    world: &dyn OsWorld,
    nfb: &NulFreeBytes,
    meta: &FileMeta,
    test: &QualTest,
) -> bool {
    match test {
        QualTest::PlainFile => meta.is_file,
        QualTest::Directory => meta.is_dir,
        QualTest::FullDir => {
            meta.is_dir && world.read_dir(nfb).is_ok_and(|entries| !entries.is_empty())
        }
        QualTest::Symlink => meta.is_symlink,
        QualTest::Executable => meta.is_file && (meta.mode & 0o111) != 0,
        QualTest::ModeBit(bit) => (meta.mode & *bit) != 0,
        QualTest::ModeSpec(clauses) => eval_mode_clauses(meta.mode, clauses),
        QualTest::Uid(uid) => meta.uid == *uid,
        QualTest::Gid(gid) => meta.gid == *gid,
        QualTest::EffectiveUid => meta.uid == world.euid(),
        QualTest::EffectiveGid => meta.gid == world.egid(),
        QualTest::AlwaysTrue => true,
        QualTest::AlwaysFalse => false,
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
        Some((key @ (b'm' | b'a' | b'c'), reverse)) => {
            matches.sort();
            matches.dedup();
            let mut keyed: Vec<(SmallBytes, (i64, i64))> = matches
                .into_iter()
                .map(|m| {
                    let t = path_time(world, m.as_bytes(), key);
                    (m, t)
                })
                .collect();
            keyed.sort_by(|(a, ta), (b, tb)| {
                let ord = if reverse { ta.cmp(tb) } else { tb.cmp(ta) };
                ord.then_with(|| a.cmp(b))
            });
            keyed.into_iter().map(|(m, _)| m).collect()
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

pub(super) fn natural_cmp_bytes_delegate(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
    natural_cmp_bytes(a, b)
}

fn path_size(world: &dyn OsWorld, path: &[u8]) -> u64 {
    let trimmed = path.strip_suffix(b"/").unwrap_or(path);
    NulFreeBytes::new(trimmed)
        .ok()
        .and_then(|p| world.lstat(&p).ok())
        .map_or(0, |m| m.size)
}

fn path_time(world: &dyn OsWorld, path: &[u8], key: u8) -> (i64, i64) {
    let trimmed = path.strip_suffix(b"/").unwrap_or(path);
    NulFreeBytes::new(trimmed)
        .ok()
        .and_then(|p| world.lstat(&p).ok())
        .map_or((0, 0), |m| match key {
            b'a' => (m.atime_sec, 0),
            b'c' => (m.ctime_sec, 0),
            _ => (m.mtime_sec, m.mtime_nsec),
        })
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

/// Returns `true` when `pattern` ends with a valid unescaped Zsh bare glob qualifier list `(...)`.
#[must_use]
pub fn has_inline_qualifiers(pattern: &[u8], ksh_glob: bool) -> bool {
    matches!(strip_inline_qualifiers(pattern, ksh_glob), Ok((_, Some(_))))
}

/// Extracts trailing Zsh bare glob qualifiers `(...)` from `pattern` if valid.
/// Returns `Err(())` for a syntactically invalid qualifier requiring an argument (e.g., `*(Y)`).
pub(super) fn strip_inline_qualifiers(
    pattern: &[u8],
    ksh_glob: bool,
) -> Result<(&[u8], Option<ParsedInlineQualifiers>), ()> {
    if !pattern.ends_with(b")") || is_escaped(pattern, pattern.len() - 1) {
        return Ok((pattern, None));
    }
    let Some(open_idx) = find_matching_open_paren(pattern) else {
        return Ok((pattern, None));
    };
    if open_idx > 0 && ksh_glob && matches!(pattern[open_idx - 1], b'?' | b'+' | b'@' | b'!') {
        return Ok((pattern, None));
    }
    let inner = &pattern[open_idx + 1..pattern.len() - 1];
    if inner.is_empty() {
        return Ok((pattern, None));
    }
    match parse_qualifier_list(inner)? {
        Some(quals) => Ok((&pattern[..open_idx], Some(quals))),
        None => Ok((pattern, None)),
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

fn parse_qualifier_list(bytes: &[u8]) -> Result<Option<ParsedInlineQualifiers>, ()> {
    let bytes = bytes.strip_prefix(b"#q").unwrap_or(bytes);
    if bytes.is_empty() {
        return Ok(None);
    }
    let mut out = ParsedInlineQualifiers::default();
    let mut current: Vec<QualPred> = Vec::new();
    let mut follow_symlinks = false;
    let mut negate = false;
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b',' => {
                if !current.is_empty() {
                    out.branches.push(std::mem::take(&mut current));
                }
                follow_symlinks = false;
                negate = false;
                i += 1;
            }
            b'^' => {
                negate = !negate;
                i += 1;
            }
            b'-' => {
                follow_symlinks = !follow_symlinks;
                i += 1;
            }
            b'N' => {
                out.nullglob = true;
                i += 1;
            }
            b'D' => {
                out.dotglob = true;
                i += 1;
            }
            b'n' => {
                out.numeric_sort = Some(!negate);
                i += 1;
            }
            b'M' | b'T' | b'C' | b'q' => i += 1,
            b'P' => {
                i += 1;
                let Some(arg) = parse_delimited_arg(bytes, &mut i) else {
                    return Ok(None);
                };
                out.prepends.push(SmallBytes::from(unescape_glob_arg(arg)));
            }
            b'Y' => {
                i += 1;
                if negate {
                    out.limit = None;
                    while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                        i += 1;
                    }
                } else {
                    let start = i;
                    while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                        i += 1;
                    }
                    if i == start {
                        return Err(());
                    }
                    let n = std::str::from_utf8(&bytes[start..i])
                        .ok()
                        .and_then(|s| s.parse::<usize>().ok())
                        .ok_or(())?;
                    out.limit = Some(n);
                }
            }
            b'F' => {
                current.push(QualPred {
                    follow_symlinks,
                    negate,
                    test: QualTest::FullDir,
                });
                i += 1;
            }
            b'.' => {
                current.push(QualPred {
                    follow_symlinks,
                    negate,
                    test: QualTest::PlainFile,
                });
                i += 1;
            }
            b'/' => {
                current.push(QualPred {
                    follow_symlinks,
                    negate,
                    test: QualTest::Directory,
                });
                i += 1;
            }
            b'@' => {
                current.push(QualPred {
                    follow_symlinks,
                    negate,
                    test: QualTest::Symlink,
                });
                i += 1;
            }
            b'*' => {
                current.push(QualPred {
                    follow_symlinks,
                    negate,
                    test: QualTest::Executable,
                });
                i += 1;
            }
            b'p' | b'=' => {
                current.push(QualPred {
                    follow_symlinks,
                    negate,
                    test: QualTest::AlwaysTrue,
                });
                i += 1;
            }
            b'%' => {
                i += 1;
                if matches!(bytes.get(i), Some(b'b' | b'c')) {
                    i += 1;
                }
                current.push(QualPred {
                    follow_symlinks,
                    negate,
                    test: QualTest::AlwaysTrue,
                });
            }
            b'r' | b'w' | b'x' | b'A' | b'I' | b'E' | b'R' | b'W' | b'X' | b's' | b'S' | b't' => {
                let bit = match b {
                    b'r' => 0o400,
                    b'w' => 0o200,
                    b'x' => 0o100,
                    b'A' => 0o040,
                    b'I' => 0o020,
                    b'E' => 0o010,
                    b'R' => 0o004,
                    b'W' => 0o002,
                    b'X' => 0o001,
                    b's' => 0o4000,
                    b'S' => 0o2000,
                    _ => 0o1000,
                };
                current.push(QualPred {
                    follow_symlinks,
                    negate,
                    test: QualTest::ModeBit(bit),
                });
                i += 1;
            }
            b'U' => {
                current.push(QualPred {
                    follow_symlinks,
                    negate,
                    test: QualTest::EffectiveUid,
                });
                i += 1;
            }
            b'G' => {
                current.push(QualPred {
                    follow_symlinks,
                    negate,
                    test: QualTest::EffectiveGid,
                });
                i += 1;
            }
            b'u' | b'g' => {
                let is_uid = b == b'u';
                i += 1;
                let Some(test) = parse_uid_gid_arg(bytes, &mut i, is_uid) else {
                    return Ok(None);
                };
                current.push(QualPred {
                    follow_symlinks,
                    negate,
                    test,
                });
            }
            b'f' => {
                i += 1;
                let Some(clauses) = parse_f_qualifier_arg(bytes, &mut i) else {
                    return Ok(None);
                };
                current.push(QualPred {
                    follow_symlinks,
                    negate,
                    test: QualTest::ModeSpec(clauses),
                });
            }
            b'o' | b'O' => {
                let reverse = b == b'O';
                let Some(&key) = bytes.get(i + 1) else {
                    return Ok(None);
                };
                i += 2;
                if key == b'e' {
                    if parse_delimited_arg(bytes, &mut i).is_none() {
                        return Ok(None);
                    }
                } else if key == b'+' {
                    while i < bytes.len() && !matches!(bytes[i], b',' | b')') {
                        i += 1;
                    }
                } else if !matches!(key, b'n' | b'L' | b'l' | b'a' | b'm' | b'c' | b'd' | b'N') {
                    return Ok(None);
                }
                out.sort = Some((key, reverse));
            }
            b'[' => {
                let Some(rel) = bytes[i + 1..].iter().position(|&c| c == b']') else {
                    return Ok(None);
                };
                let Ok(body) = std::str::from_utf8(&bytes[i + 1..i + 1 + rel]) else {
                    return Ok(None);
                };
                if let Some((a, b_str)) = body.split_once(',') {
                    let (Ok(start), Ok(end)) = (a.parse::<i32>(), b_str.parse::<i32>()) else {
                        return Ok(None);
                    };
                    out.slice = Some((start, Some(end)));
                } else {
                    let Ok(start) = body.parse::<i32>() else {
                        return Ok(None);
                    };
                    out.slice = Some((start, None));
                }
                i += rel + 2;
            }
            b'L' | b'a' | b'm' | b'c' | b'l' => {
                i += 1;
                if (b == b'L'
                    && matches!(bytes.get(i), Some(b'k' | b'm' | b'p' | b'K' | b'M' | b'P')))
                    || (matches!(b, b'a' | b'm' | b'c')
                        && matches!(bytes.get(i), Some(b'M' | b'w' | b'h' | b'm' | b's')))
                {
                    i += 1;
                }
                if matches!(bytes.get(i), Some(b'+' | b'-')) {
                    i += 1;
                }
                let start = i;
                while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                    i += 1;
                }
                if i == start {
                    return Ok(None);
                }
                current.push(QualPred {
                    follow_symlinks,
                    negate,
                    test: QualTest::AlwaysTrue,
                });
            }
            b'e' => {
                i += 1;
                let Some(arg) = parse_delimited_arg(bytes, &mut i) else {
                    return Ok(None);
                };
                out.eval_cmds.push(unescape_glob_arg(arg));
            }
            b'd' => {
                i += 1;
                if parse_delimited_arg(bytes, &mut i).is_none() {
                    return Ok(None);
                }
                current.push(QualPred {
                    follow_symlinks,
                    negate,
                    test: QualTest::AlwaysTrue,
                });
            }
            b'+' => {
                i += 1;
                let start = i;
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'-'))
                {
                    i += 1;
                }
                if i == start {
                    return Ok(None);
                }
                current.push(QualPred {
                    follow_symlinks,
                    negate,
                    test: QualTest::AlwaysTrue,
                });
            }
            b':' => {
                i += 1;
                let Some(gmod) = parse_glob_modifier(bytes, &mut i) else {
                    return Ok(None);
                };
                out.modifiers.push(gmod);
            }
            _ => return Ok(None),
        }
    }

    if !current.is_empty() {
        out.branches.push(current);
    }
    Ok(Some(out))
}

fn parse_uid_gid_arg(bytes: &[u8], pos: &mut usize, is_uid: bool) -> Option<QualTest> {
    let first = *bytes.get(*pos)?;
    if first.is_ascii_digit() {
        let start = *pos;
        while bytes.get(*pos).is_some_and(u8::is_ascii_digit) {
            *pos += 1;
        }
        let id = std::str::from_utf8(&bytes[start..*pos])
            .ok()?
            .parse::<u32>()
            .ok()?;
        return Some(if is_uid {
            QualTest::Uid(id)
        } else {
            QualTest::Gid(id)
        });
    }
    let arg = parse_delimited_arg(bytes, pos)?;
    if let Ok(id) = std::str::from_utf8(arg).ok().unwrap_or("").parse::<u32>() {
        return Some(if is_uid {
            QualTest::Uid(id)
        } else {
            QualTest::Gid(id)
        });
    }
    if arg == b"root" {
        return Some(if is_uid {
            QualTest::Uid(0)
        } else {
            QualTest::Gid(0)
        });
    }
    Some(QualTest::AlwaysFalse)
}
