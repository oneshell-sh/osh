//! Zsh glob qualifier parsing, predicate evaluation, sorting, and result slicing helpers.

use std::collections::BTreeSet;

use osh_core::{NulFreeBytes, SmallBytes};
use osh_hir::ZshGlobQualifier;
use osh_sys::{CollateLocale, DirEntryKind, FileMeta, OsWorld};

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
            match q {
                ZshGlobQualifier::PlainFile => {
                    opt_branch.push(QualPred::plain(QualTest::PlainFile))
                }
                ZshGlobQualifier::Directory => {
                    opt_branch.push(QualPred::plain(QualTest::Directory))
                }
                ZshGlobQualifier::Symlink => opt_branch.push(QualPred::plain(QualTest::Symlink)),
                ZshGlobQualifier::Executable => {
                    opt_branch.push(QualPred::plain(QualTest::Executable));
                }
                ZshGlobQualifier::NullGlob => eff.nullglob = true,
                ZshGlobQualifier::DotGlob => eff.dotglob = true,
                ZshGlobQualifier::SortBy { key, reverse } => eff.sort = Some((*key, *reverse)),
                ZshGlobQualifier::Slice { start, end } => eff.slice = Some((*start, *end)),
                ZshGlobQualifier::Raw(_) => {}
            }
        }
        if !opt_branch.is_empty() {
            eff.branches.push(opt_branch);
        }
        if let Some(p) = inline {
            eff.nullglob |= p.nullglob;
            eff.dotglob |= p.dotglob;
            if let Some(ns) = p.numeric_sort {
                eff.numeric_sort = ns;
            }
            eff.sort = p.sort.or(eff.sort);
            eff.slice = p.slice.or(eff.slice);
            eff.modifiers.extend(p.modifiers);
            eff.prepends.extend(p.prepends);
            eff.limit = p.limit;
            eff.eval_cmds.extend(p.eval_cmds);
            eff.branches.extend(p.branches);
        }
        eff
    }

    pub(super) const fn needs_stat(&self) -> bool {
        !self.branches.is_empty()
    }

    pub(super) fn matches_path(
        &self,
        world: &dyn OsWorld,
        nfb: &NulFreeBytes,
        entry_kind: Option<DirEntryKind>,
    ) -> bool {
        if self.branches.is_empty() {
            return true;
        }
        let (mut lstat_cache, mut stat_cache) = (None, None);
        self.branches.iter().any(|branch| {
            branch.iter().all(|pred| {
                if let Some(kind) = entry_kind
                    && let Some(hit) = fast_eval_from_kind(kind, pred)
                {
                    return hit ^ pred.negate;
                }
                let meta = if pred.follow_symlinks {
                    *stat_cache.get_or_insert_with(|| world.stat(nfb).ok())
                } else {
                    *lstat_cache.get_or_insert_with(|| world.lstat(nfb).ok())
                };
                meta.is_some_and(|m| eval_qual_test(world, nfb, &m, &pred.test) ^ pred.negate)
            })
        })
    }
}

fn fast_eval_from_kind(kind: DirEntryKind, pred: &QualPred) -> Option<bool> {
    match pred.test {
        QualTest::PlainFile => match kind {
            DirEntryKind::File => Some(true),
            DirEntryKind::Dir | DirEntryKind::Other => Some(false),
            DirEntryKind::Symlink if !pred.follow_symlinks => Some(false),
            _ => None,
        },
        QualTest::Directory => match kind {
            DirEntryKind::Dir => Some(true),
            DirEntryKind::File | DirEntryKind::Other => Some(false),
            DirEntryKind::Symlink if !pred.follow_symlinks => Some(false),
            _ => None,
        },
        QualTest::Symlink if !pred.follow_symlinks => match kind {
            DirEntryKind::Symlink => Some(true),
            DirEntryKind::File | DirEntryKind::Dir | DirEntryKind::Other => Some(false),
            DirEntryKind::Unknown => None,
        },
        QualTest::AlwaysTrue => Some(true),
        QualTest::AlwaysFalse => Some(false),
        _ => None,
    }
}

impl QualPred {
    const fn plain(test: QualTest) -> Self {
        Self {
            follow_symlinks: false,
            negate: false,
            test,
        }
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
                        b'a' => (meta.atime_sec, 0),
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

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(super) enum QualParseError {
    BadQual,
    UnknownAttr(u8),
}

/// Returns `true` when `pattern` ends with a valid unescaped Zsh bare glob qualifier list `(...)`
/// or an explicit `(#q...)` qualifier list (even if malformed, so the qualifier error surfaces).
#[must_use]
pub fn has_inline_qualifiers(pattern: &[u8], ksh_glob: bool, bare_glob_qual: bool) -> bool {
    matches!(
        strip_inline_qualifiers(pattern, ksh_glob, bare_glob_qual),
        Ok((_, Some(_))) | Err(_)
    )
}

/// Returns `pattern` with any trailing inline qualifier list (`(...)` or `(#q...)`) removed.
///
/// Used before bracket-balance checks so delimiters inside `(#qe[...])` are not misdiagnosed
/// as unclosed character classes.
#[must_use]
pub fn strip_inline_qualifiers_prefix(
    pattern: &[u8],
    ksh_glob: bool,
    bare_glob_qual: bool,
) -> &[u8] {
    match strip_inline_qualifiers(pattern, ksh_glob, bare_glob_qual) {
        Ok((core, Some(_))) => core,
        Ok((core, None)) => core,
        Err(_) => {
            if let Some(open_idx) = find_matching_open_paren(pattern)
                && pattern[open_idx + 1..].starts_with(b"#q")
            {
                return &pattern[..open_idx];
            }
            pattern
        }
    }
}

/// Extracts trailing Zsh bare glob qualifiers `(...)` (when `bare_glob_qual` is enabled)
/// or explicit `(#q...)` qualifiers from `pattern` if valid.
pub(super) fn strip_inline_qualifiers(
    pattern: &[u8],
    ksh_glob: bool,
    bare_glob_qual: bool,
) -> Result<(&[u8], Option<ParsedInlineQualifiers>), QualParseError> {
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
    if !bare_glob_qual && !inner.starts_with(b"#q") {
        return Ok((pattern, None));
    }
    Ok(match parse_qualifier_list(inner)? {
        Some(quals) => (&pattern[..open_idx], Some(quals)),
        None => (pattern, None),
    })
}

fn is_escaped(bytes: &[u8], idx: usize) -> bool {
    bytes[..idx]
        .iter()
        .rev()
        .take_while(|&&b| b == b'\\')
        .count()
        % 2
        == 1
}

fn find_matching_open_paren(pattern: &[u8]) -> Option<usize> {
    let mut depth = 0usize;
    for i in (0..pattern.len()).rev() {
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

fn parse_qualifier_list(bytes: &[u8]) -> Result<Option<ParsedInlineQualifiers>, QualParseError> {
    let explicit_q = bytes.starts_with(b"#q");
    let bytes = bytes.strip_prefix(b"#q").unwrap_or(bytes);
    if bytes.is_empty() {
        return Ok(None);
    }
    let mut out = ParsedInlineQualifiers::default();
    let mut current: Vec<QualPred> = Vec::new();
    let (mut follow_symlinks, mut negate, mut i) = (false, false, 0usize);

    while i < bytes.len() {
        let b = bytes[i];
        let push_pred = |cur: &mut Vec<QualPred>, test| {
            cur.push(QualPred {
                follow_symlinks,
                negate,
                test,
            });
        };
        match b {
            b',' => {
                if !current.is_empty() {
                    out.branches.push(std::mem::take(&mut current));
                }
                (follow_symlinks, negate) = (false, false);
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
                let start = i;
                while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                    i += 1;
                }
                if negate {
                    out.limit = None;
                } else {
                    if i == start {
                        return Err(QualParseError::BadQual);
                    }
                    let n = std::str::from_utf8(&bytes[start..i])
                        .ok()
                        .and_then(|s| s.parse::<usize>().ok())
                        .ok_or(QualParseError::BadQual)?;
                    out.limit = Some(n);
                }
            }
            b'F' | b'.' | b'/' | b'@' | b'*' | b'p' | b'=' | b'U' | b'G' => {
                let test = match b {
                    b'F' => QualTest::FullDir,
                    b'.' => QualTest::PlainFile,
                    b'/' => QualTest::Directory,
                    b'@' => QualTest::Symlink,
                    b'*' => QualTest::Executable,
                    b'U' => QualTest::EffectiveUid,
                    b'G' => QualTest::EffectiveGid,
                    _ => QualTest::AlwaysTrue,
                };
                push_pred(&mut current, test);
                i += 1;
            }
            b'%' => {
                i += 1 + usize::from(matches!(bytes.get(i + 1), Some(b'b' | b'c')));
                push_pred(&mut current, QualTest::AlwaysTrue);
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
                push_pred(&mut current, QualTest::ModeBit(bit));
                i += 1;
            }
            b'u' | b'g' => {
                i += 1;
                let Some(test) = parse_uid_gid_arg(bytes, &mut i, b == b'u') else {
                    return Ok(None);
                };
                push_pred(&mut current, test);
            }
            b'f' => {
                i += 1;
                let Some(clauses) = parse_f_qualifier_arg(bytes, &mut i) else {
                    return Ok(None);
                };
                push_pred(&mut current, QualTest::ModeSpec(clauses));
            }
            b'o' | b'O' => {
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
                out.sort = Some((key, b == b'O'));
            }
            b'[' => {
                let Some(rel) = bytes[i + 1..].iter().position(|&c| c == b']') else {
                    return Ok(None);
                };
                let Ok(body) = std::str::from_utf8(&bytes[i + 1..i + 1 + rel]) else {
                    return Ok(None);
                };
                out.slice = if let Some((a, b_str)) = body.split_once(',') {
                    let (Ok(s), Ok(e)) = (a.parse::<i32>(), b_str.parse::<i32>()) else {
                        return Ok(None);
                    };
                    Some((s, Some(e)))
                } else {
                    let Ok(s) = body.parse::<i32>() else {
                        return Ok(None);
                    };
                    Some((s, None))
                };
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
                push_pred(&mut current, QualTest::AlwaysTrue);
            }
            b'e' => {
                i += 1;
                let Some(arg) = parse_delimited_arg(bytes, &mut i) else {
                    return if explicit_q {
                        Err(QualParseError::BadQual)
                    } else {
                        Ok(None)
                    };
                };
                out.eval_cmds.push(unescape_glob_arg(arg));
            }
            b'd' => {
                i += 1;
                if parse_delimited_arg(bytes, &mut i).is_none() {
                    return Ok(None);
                }
                push_pred(&mut current, QualTest::AlwaysTrue);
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
                push_pred(&mut current, QualTest::AlwaysTrue);
            }
            b':' => {
                i += 1;
                let Some(gmod) = parse_glob_modifier(bytes, &mut i) else {
                    return Ok(None);
                };
                out.modifiers.push(gmod);
            }
            other => {
                if explicit_q {
                    let attr = if other == b'\\' {
                        bytes.get(i + 1).copied().unwrap_or(b'\\')
                    } else {
                        other
                    };
                    return Err(QualParseError::UnknownAttr(attr));
                }
                return Ok(None);
            }
        }
    }

    if !current.is_empty() {
        out.branches.push(current);
    }
    Ok(Some(out))
}

fn parse_uid_gid_arg(bytes: &[u8], pos: &mut usize, is_uid: bool) -> Option<QualTest> {
    let make = |id| {
        if is_uid {
            QualTest::Uid(id)
        } else {
            QualTest::Gid(id)
        }
    };
    if bytes.get(*pos)?.is_ascii_digit() {
        let start = *pos;
        while bytes.get(*pos).is_some_and(u8::is_ascii_digit) {
            *pos += 1;
        }
        return Some(make(
            std::str::from_utf8(&bytes[start..*pos])
                .ok()?
                .parse()
                .ok()?,
        ));
    }
    let arg = parse_delimited_arg(bytes, pos)?;
    if let Ok(id) = std::str::from_utf8(arg).ok().unwrap_or("").parse::<u32>() {
        Some(make(id))
    } else if arg == b"root" {
        Some(make(0))
    } else {
        Some(QualTest::AlwaysFalse)
    }
}

#[cfg(test)]
mod tests {
    use super::{QualParseError, strip_inline_qualifiers, strip_inline_qualifiers_prefix};

    #[test]
    fn eval_qualifier_handles_quoted_and_unquoted_delimiters() {
        // Quoted delimiter `\*` terminates on escaped `\*` (Row 8 Col 2 of D02glob #73).
        let (core, q) = strip_inline_qualifiers(br"[a](#qe\*reply=\( $s \)\*)", false, true)
            .expect("valid quoted delim");
        assert_eq!(core, b"[a]");
        assert_eq!(q.expect("quals").eval_cmds, vec![b"reply=( $s )".to_vec()]);

        // Unquoted `*` skips escaped `\\\*` (Row 7 Col 3 of D02glob #73).
        let (core, q) = strip_inline_qualifiers(br"[a](#qe*reply=( \\\* )*)", false, true)
            .expect("valid unquoted delim");
        assert_eq!(core, b"[a]");
        assert_eq!(q.expect("quals").eval_cmds, vec![br"reply=( \* )".to_vec()]);

        // Quoted `\*` hitting inner `\*` leaves `' '` as unknown file attribute (Row 7 Col 2).
        let err = strip_inline_qualifiers(br"[a](#qe\*reply=\( \\\*  \)\*)", false, true)
            .expect_err("expected unknown attr");
        assert_eq!(err, QualParseError::UnknownAttr(b' '));

        // Unquoted `(` hitting inner `)` leaves `)` as unknown file attribute (Row 6 Col 3).
        let err = strip_inline_qualifiers(br"[a](#qe(reply=( \\\* )))", false, true)
            .expect_err("expected unknown attr");
        assert_eq!(err, QualParseError::UnknownAttr(b')'));

        // Bracket delimiter inside `(#qe[...])` is stripped before bad-pattern bracket check.
        assert_eq!(
            strip_inline_qualifiers_prefix(br"[a](#qe[reply=\( \\\*  \)])", false, true),
            b"[a]"
        );
    }
}
