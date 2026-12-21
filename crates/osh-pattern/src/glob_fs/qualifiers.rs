//! Zsh glob qualifier parsing, predicate evaluation, sorting, and result slicing helpers.

use std::cmp::Ordering;

use osh_core::{NulFreeBytes, SmallBytes};
use osh_hir::ZshGlobQualifier;
use osh_sys::{DirEntryKind, FileMeta, OsWorld};

use super::GlobFsOpts;
pub(super) use super::qual_mode::{GlobPathMod, apply_path_modifiers};
use super::qual_mode::{
    ModeClause, eval_mode_clauses, parse_delimited_arg, parse_f_qualifier_arg, parse_glob_modifier,
    unescape_glob_arg,
};

#[derive(Copy, Clone, Debug)]
enum TimeField {
    Atime,
    Mtime,
    Ctime,
}

#[derive(Clone, Debug)]
enum QualTest {
    PlainFile,
    Directory,
    FullDir,
    Symlink,
    Fifo,
    Socket,
    BlockDev,
    CharDev,
    DeviceFile,
    Executable,
    ModeBit(u32),
    ModeSpec(Vec<ModeClause>),
    Uid(u32),
    Gid(u32),
    EffectiveUid,
    EffectiveGid,
    Size(u64, Ordering, u64),
    Time(TimeField, i64, Ordering, i64),
    Links(Ordering, u64),
    Dev(u64),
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
    pub(super) now_sec: i64,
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

    pub(super) fn has_time_pred(&self) -> bool {
        self.branches
            .iter()
            .any(|b| b.iter().any(|p| matches!(p.test, QualTest::Time { .. })))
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
                meta.is_some_and(|m| {
                    eval_qual_test(world, nfb, &m, &pred.test, self.now_sec) ^ pred.negate
                })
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
        QualTest::Fifo
        | QualTest::Socket
        | QualTest::BlockDev
        | QualTest::CharDev
        | QualTest::DeviceFile => match kind {
            DirEntryKind::File | DirEntryKind::Dir => Some(false),
            DirEntryKind::Symlink if !pred.follow_symlinks => Some(false),
            _ => None,
        },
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
    now_sec: i64,
) -> bool {
    const S_IFMT: u32 = 0o170_000;
    const S_IFIFO: u32 = 0o010_000;
    const S_IFCHR: u32 = 0o020_000;
    const S_IFBLK: u32 = 0o060_000;
    const S_IFSOCK: u32 = 0o140_000;

    match test {
        QualTest::PlainFile => meta.is_file,
        QualTest::Directory => meta.is_dir,
        QualTest::FullDir => {
            meta.is_dir && world.read_dir(nfb).is_ok_and(|entries| !entries.is_empty())
        }
        QualTest::Symlink => meta.is_symlink,
        QualTest::Fifo => (meta.mode & S_IFMT) == S_IFIFO,
        QualTest::Socket => (meta.mode & S_IFMT) == S_IFSOCK,
        QualTest::BlockDev => (meta.mode & S_IFMT) == S_IFBLK,
        QualTest::CharDev => (meta.mode & S_IFMT) == S_IFCHR,
        QualTest::DeviceFile => matches!(meta.mode & S_IFMT, S_IFBLK | S_IFCHR),
        QualTest::Executable => meta.is_file && (meta.mode & 0o111) != 0,
        QualTest::ModeBit(bit) => (meta.mode & *bit) != 0,
        QualTest::ModeSpec(clauses) => eval_mode_clauses(meta.mode, clauses),
        QualTest::Uid(uid) => meta.uid == *uid,
        QualTest::Gid(gid) => meta.gid == *gid,
        QualTest::EffectiveUid => meta.uid == world.euid(),
        QualTest::EffectiveGid => meta.gid == world.egid(),
        QualTest::Size(unit, ord, val) => meta.size.div_ceil(*unit).cmp(val) == *ord,
        QualTest::Time(field, unit_sec, ord, val) => {
            let file_sec = match field {
                TimeField::Atime => meta.atime_sec,
                TimeField::Mtime => meta.mtime_sec,
                TimeField::Ctime => meta.ctime_sec,
            };
            now_sec
                .saturating_sub(file_sec)
                .div_euclid(*unit_sec)
                .cmp(val)
                == *ord
        }
        QualTest::Links(ord, val) => meta.nlink.cmp(val) == *ord,
        QualTest::Dev(dev) => meta.dev == *dev,
        QualTest::AlwaysFalse => false,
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
                    b'p' => QualTest::Fifo,
                    b'=' => QualTest::Socket,
                    b'U' => QualTest::EffectiveUid,
                    _ => QualTest::EffectiveGid,
                };
                push_pred(&mut current, test);
                i += 1;
            }
            b'%' => {
                let test = match bytes.get(i + 1) {
                    Some(b'b') => {
                        i += 2;
                        QualTest::BlockDev
                    }
                    Some(b'c') => {
                        i += 2;
                        QualTest::CharDev
                    }
                    _ => {
                        i += 1;
                        QualTest::DeviceFile
                    }
                };
                push_pred(&mut current, test);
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
            b'L' | b'a' | b'm' | b'c' | b'l' | b'd' => {
                let Some(test) = parse_numeric_qual(b, bytes, &mut i) else {
                    return bad_or_none(explicit_q);
                };
                push_pred(&mut current, test);
            }
            b'e' => {
                i += 1;
                let Some(arg) = parse_delimited_arg(bytes, &mut i) else {
                    return bad_or_none(explicit_q);
                };
                out.eval_cmds.push(unescape_glob_arg(arg));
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
                    return bad_or_none(explicit_q);
                }
                out.eval_cmds.push(bytes[start..i].to_vec());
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

fn bad_or_none(explicit_q: bool) -> Result<Option<ParsedInlineQualifiers>, QualParseError> {
    if explicit_q {
        Err(QualParseError::BadQual)
    } else {
        Ok(None)
    }
}

fn parse_numeric_qual(kind: u8, bytes: &[u8], pos: &mut usize) -> Option<QualTest> {
    *pos += 1;
    let opt = bytes.get(*pos).copied();
    match kind {
        b'L' => {
            let unit = match opt {
                Some(b'k' | b'K') => Some(1024),
                Some(b'm' | b'M') => Some(1024 * 1024),
                Some(b'p' | b'P') => Some(512),
                _ => None,
            };
            *pos += usize::from(unit.is_some());
            let (ord, val) = parse_cmp_u64(bytes, pos)?;
            Some(QualTest::Size(unit.unwrap_or(1), ord, val))
        }
        b'a' | b'm' | b'c' => {
            let field = match kind {
                b'a' => TimeField::Atime,
                b'm' => TimeField::Mtime,
                _ => TimeField::Ctime,
            };
            let unit = match opt {
                Some(b'M') => Some(30 * 86_400),
                Some(b'w') => Some(7 * 86_400),
                Some(b'h') => Some(3_600),
                Some(b'm') => Some(60),
                Some(b's') => Some(1),
                _ => None,
            };
            *pos += usize::from(unit.is_some());
            let (ord, val) = parse_cmp_u64(bytes, pos)?;
            Some(QualTest::Time(
                field,
                unit.unwrap_or(86_400),
                ord,
                i64::try_from(val).ok()?,
            ))
        }
        b'l' => {
            let (ord, val) = parse_cmp_u64(bytes, pos)?;
            Some(QualTest::Links(ord, val))
        }
        _ => Some(QualTest::Dev(parse_u64(bytes, pos)?)),
    }
}

fn parse_u64(bytes: &[u8], pos: &mut usize) -> Option<u64> {
    let start = *pos;
    while bytes.get(*pos).is_some_and(u8::is_ascii_digit) {
        *pos += 1;
    }
    (*pos > start)
        .then(|| std::str::from_utf8(&bytes[start..*pos]).ok()?.parse().ok())
        .flatten()
}

fn parse_cmp_u64(bytes: &[u8], pos: &mut usize) -> Option<(Ordering, u64)> {
    let ord = match bytes.get(*pos) {
        Some(b'+') => Ordering::Greater,
        Some(b'-') => Ordering::Less,
        _ => Ordering::Equal,
    };
    *pos += usize::from(ord != Ordering::Equal);
    Some((ord, parse_u64(bytes, pos)?))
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
