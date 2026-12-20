//! Filesystem pathname globbing via [`OsWorld`] with `**` globstar and Zsh glob qualifiers.

mod qual_mode;
mod qualifiers;

use std::collections::{BTreeSet, VecDeque};
use std::io;

use osh_core::{NulFreeBytes, SmallBytes};
use osh_hir::ZshGlobQualifier;
use osh_sys::{CollateLocale, DirEntryKind, OsWorld, SysError};

use crate::compiled::{Pattern, PatternOpts, compile_pattern_bytes};
use qualifiers::{
    EffectiveQualifiers, QualParseError, apply_path_modifiers, apply_slice, sort_and_dedup,
    strip_inline_qualifiers,
};

pub use qualifiers::{has_inline_qualifiers, strip_inline_qualifiers_prefix};

/// Options controlling filesystem pathname expansion in [`expand_pathname_glob`].
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct GlobFsOpts {
    /// Include entries starting with `.` without requiring an explicit leading `.` in the pattern.
    pub dotglob: bool,
    /// Enable `**` (and `***`) recursive directory traversal.
    pub globstar: bool,
    /// The syntax of the segments of the path.
    pub pattern: PatternOpts,
    /// Sort matching filenames numerically on embedded digit runs (`NUMERIC_GLOB_SORT` / `(n)`).
    pub numeric_glob_sort: bool,
    /// Zsh glob qualifiers applied to matched paths (merged with any inline trailing `(...)`).
    pub qualifiers: Vec<ZshGlobQualifier>,
    /// Optional `LC_COLLATE` locale name for filename sorting (`None` uses `"C"` byte order).
    pub collate_locale: Option<SmallBytes>,
    /// Enable UTF-8 multibyte character semantics for `?`, `[...]`, and `*` boundaries.
    pub multibyte: bool,
    /// Honor trailing bare Zsh glob qualifiers `(...)` (`BARE_GLOB_QUAL`, on by default in Zsh).
    pub bare_glob_qual: bool,
    /// Append a trailing `/` to directory names resulting from filename generation (`MARK_DIRS`).
    pub mark_dirs: bool,
}

impl Default for GlobFsOpts {
    fn default() -> Self {
        Self {
            dotglob: false,
            globstar: false,
            pattern: PatternOpts::default(),
            numeric_glob_sort: false,
            qualifiers: Vec::new(),
            collate_locale: None,
            multibyte: false,
            bare_glob_qual: true,
            mark_dirs: false,
        }
    }
}

enum PathSeg {
    Dot,
    DotDot,
    Literal(Vec<u8>),
    GlobStar {
        follow_symlinks: bool,
    },
    Pattern {
        compiled: Pattern,
        explicit_dot: bool,
    },
}

struct WalkCtx {
    trailing_slash: bool,
    mark_dirs: bool,
    qual: EffectiveQualifiers,
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum CandidateOrigin {
    FromReadDir,
    DirectPath,
}

/// Expands a pathname glob `pattern` against `world`.
///
/// Traverses directories strictly through [`OsWorld::read_dir`], [`OsWorld::stat`],
/// and [`OsWorld::lstat`], supporting `*`, `?`, `[...]`, Zsh `EXTENDED_GLOB`,
/// Ksh `extglob`, `**` recursive globbing, dotfile suppression, lexicographical
/// sorting, and Zsh glob qualifiers (`(.)`, `(/)`, `(@)`, `(*)`, `(N)`, `(D)`).
///
/// # Errors
///
/// - Returns `EINVAL` (`InvalidInput`) if `pattern` contains an interior NUL byte.
/// - Returns `ENOENT` (context `"nomatch"`) if zero paths match and neither
///   [`ZshGlobQualifier::NullGlob`] nor inline `(N)` is active.
pub fn expand_pathname_glob(
    world: &dyn OsWorld,
    pattern: &[u8],
    opts: GlobFsOpts,
) -> Result<Vec<SmallBytes>, SysError> {
    expand_pathname_glob_inner(world, pattern, opts, |_, p| Ok(Some(vec![p.clone()])))
}

/// Expands a pathname glob `pattern` against `world`, invoking `eval_qual` for any `e:cmd:` qualifiers.
pub fn expand_pathname_glob_with_eval<W: OsWorld, F>(
    world: &mut W,
    pattern: &[u8],
    opts: GlobFsOpts,
    mut eval_qual: F,
) -> Result<Vec<SmallBytes>, SysError>
where
    F: FnMut(&mut W, &[u8], &SmallBytes) -> Result<Option<Vec<SmallBytes>>, SysError>,
{
    if pattern.contains(&0) {
        return Err(SysError::from_io(
            io::Error::from(io::ErrorKind::InvalidInput),
            "glob",
        ));
    }

    let (core_pattern, inline_quals) =
        strip_inline_qualifiers(pattern, opts.pattern.ksh_glob, opts.bare_glob_qual)
            .map_err(qual_err_to_sys)?;
    let qual = EffectiveQualifiers::from_opts_and_inline(&opts, inline_quals);

    if core_pattern.is_empty() {
        return finish_empty(qual.nullglob);
    }

    let pat_opts = opts.pattern;

    let (include_pat, exclude_pats) = if opts.pattern.extended_glob {
        split_top_level_excludes(core_pattern)
    } else {
        (core_pattern, Vec::new())
    };
    let compiled_excludes: Vec<Pattern> = exclude_pats
        .iter()
        .map(|exc| compile_pattern_bytes(exc, pat_opts).with_multibyte(opts.multibyte))
        .collect();

    let is_abs = include_pat.starts_with(b"/");
    let trailing_slash = include_pat.len() > 1 && include_pat.ends_with(b"/");
    let segments = split_path_segments(include_pat, opts.globstar, pat_opts, opts.multibyte);
    let ctx = WalkCtx {
        trailing_slash,
        mark_dirs: opts.mark_dirs,
        qual,
    };

    let mut raw_matches: Vec<SmallBytes> = Vec::new();
    let root_prefix = if is_abs { b"/".to_vec() } else { Vec::new() };

    if segments.is_empty() {
        try_emit_candidate(
            world,
            b"/",
            CandidateOrigin::DirectPath,
            None,
            &ctx,
            &mut raw_matches,
        );
    } else {
        walk_segments(world, &root_prefix, &segments, 0, &ctx, &mut raw_matches);
    }

    if !compiled_excludes.is_empty() {
        raw_matches.retain(|m| !compiled_excludes.iter().any(|p| p.is_match(m.as_bytes())));
    }

    if raw_matches.is_empty() {
        return finish_empty(ctx.qual.nullglob);
    }

    let mut seen = BTreeSet::new();
    raw_matches.retain(|m| seen.insert(m.clone()));

    if !ctx.qual.eval_cmds.is_empty() {
        let mut current = raw_matches;
        for cmd in &ctx.qual.eval_cmds {
            let mut next = Vec::with_capacity(current.len());
            for cand in current {
                if let Some(replacements) = eval_qual(world, cmd, &cand)? {
                    next.extend(replacements);
                }
            }
            current = next;
        }
        raw_matches = current;
        if raw_matches.is_empty() {
            return finish_empty(ctx.qual.nullglob);
        }
    }

    let collate = CollateLocale::new(opts.collate_locale.as_ref().map(SmallBytes::as_bytes));
    finish_glob_matches(world, raw_matches, &ctx.qual, &collate)
}

fn qual_err_to_sys(err: QualParseError) -> SysError {
    match err {
        QualParseError::BadQual => {
            SysError::from_io(io::Error::from(io::ErrorKind::InvalidInput), "bad_qual")
        }
        QualParseError::UnknownAttr(ch) => SysError::new(i32::from(ch), "bad_qual_attr"),
    }
}

fn expand_pathname_glob_inner<F>(
    world: &dyn OsWorld,
    pattern: &[u8],
    opts: GlobFsOpts,
    mut eval_qual: F,
) -> Result<Vec<SmallBytes>, SysError>
where
    F: FnMut(&[u8], &SmallBytes) -> Result<Option<Vec<SmallBytes>>, SysError>,
{
    if pattern.contains(&0) {
        return Err(SysError::from_io(
            io::Error::from(io::ErrorKind::InvalidInput),
            "glob",
        ));
    }

    let (core_pattern, inline_quals) =
        strip_inline_qualifiers(pattern, opts.pattern.ksh_glob, opts.bare_glob_qual)
            .map_err(qual_err_to_sys)?;
    let qual = EffectiveQualifiers::from_opts_and_inline(&opts, inline_quals);

    if core_pattern.is_empty() {
        return finish_empty(qual.nullglob);
    }

    let pat_opts = opts.pattern;

    let (include_pat, exclude_pats) = if opts.pattern.extended_glob {
        split_top_level_excludes(core_pattern)
    } else {
        (core_pattern, Vec::new())
    };
    let compiled_excludes: Vec<Pattern> = exclude_pats
        .iter()
        .map(|exc| compile_pattern_bytes(exc, pat_opts).with_multibyte(opts.multibyte))
        .collect();

    let is_abs = include_pat.starts_with(b"/");
    let trailing_slash = include_pat.len() > 1 && include_pat.ends_with(b"/");
    let segments = split_path_segments(include_pat, opts.globstar, pat_opts, opts.multibyte);
    let ctx = WalkCtx {
        trailing_slash,
        mark_dirs: opts.mark_dirs,
        qual,
    };

    let mut raw_matches: Vec<SmallBytes> = Vec::new();
    let root_prefix = if is_abs { b"/".to_vec() } else { Vec::new() };

    if segments.is_empty() {
        try_emit_candidate(
            world,
            b"/",
            CandidateOrigin::DirectPath,
            None,
            &ctx,
            &mut raw_matches,
        );
    } else {
        walk_segments(world, &root_prefix, &segments, 0, &ctx, &mut raw_matches);
    }

    if !compiled_excludes.is_empty() {
        raw_matches.retain(|m| !compiled_excludes.iter().any(|p| p.is_match(m.as_bytes())));
    }

    if raw_matches.is_empty() {
        return finish_empty(ctx.qual.nullglob);
    }

    let mut seen = BTreeSet::new();
    raw_matches.retain(|m| seen.insert(m.clone()));

    if !ctx.qual.eval_cmds.is_empty() {
        let mut current = raw_matches;
        for cmd in &ctx.qual.eval_cmds {
            let mut next = Vec::with_capacity(current.len());
            for cand in current {
                if let Some(replacements) = eval_qual(cmd, &cand)? {
                    next.extend(replacements);
                }
            }
            current = next;
        }
        raw_matches = current;
        if raw_matches.is_empty() {
            return finish_empty(ctx.qual.nullglob);
        }
    }

    let collate = CollateLocale::new(opts.collate_locale.as_ref().map(SmallBytes::as_bytes));
    finish_glob_matches(world, raw_matches, &ctx.qual, &collate)
}

fn finish_glob_matches(
    world: &dyn OsWorld,
    raw_matches: Vec<SmallBytes>,
    qual: &EffectiveQualifiers,
    collate: &CollateLocale,
) -> Result<Vec<SmallBytes>, SysError> {
    let stat_sort = matches!(qual.sort, Some((b'L' | b'm' | b'a' | b'c', _)));
    let mut final_matches = if stat_sort {
        let sorted = sort_and_dedup(world, raw_matches, qual.sort, collate);
        let sliced = apply_slice(sorted, qual.slice);
        apply_path_modifiers(sliced, &qual.modifiers)
    } else {
        let mut modified = apply_path_modifiers(raw_matches, &qual.modifiers);
        match qual.sort {
            Some((b'N', _)) => {}
            Some((_, reverse)) => {
                if qual.numeric_sort {
                    modified.sort_by(|a, b| {
                        qualifiers::natural_cmp_bytes_delegate(a.as_bytes(), b.as_bytes())
                    });
                } else {
                    modified.sort_by(|a, b| collate.cmp_bytes(a.as_bytes(), b.as_bytes()));
                }
                if reverse {
                    modified.reverse();
                }
            }
            None => {
                if qual.numeric_sort {
                    modified.sort_by(|a, b| {
                        qualifiers::natural_cmp_bytes_delegate(a.as_bytes(), b.as_bytes())
                    });
                } else {
                    modified.sort_by(|a, b| collate.cmp_bytes(a.as_bytes(), b.as_bytes()));
                }
            }
        }
        apply_slice(modified, qual.slice)
    };

    if !qual.prepends.is_empty() {
        let mut expanded = Vec::with_capacity(final_matches.len() * (qual.prepends.len() + 1));
        for m in final_matches {
            for p in &qual.prepends {
                expanded.push(p.clone());
            }
            expanded.push(m);
        }
        final_matches = expanded;
    }

    if final_matches.is_empty() {
        return finish_empty(qual.nullglob);
    }
    Ok(final_matches)
}

fn split_top_level_excludes(pattern: &[u8]) -> (&[u8], Vec<&[u8]>) {
    let mut paren_depth = 0usize;
    let mut in_bracket = false;
    let mut splits: Vec<usize> = Vec::new();
    let mut i = 0usize;
    while i < pattern.len() {
        let b = pattern[i];
        if b == b'\\' {
            i = (i + 2).min(pattern.len());
            continue;
        }
        if in_bracket {
            if b == b']' {
                in_bracket = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'[' => in_bracket = true,
            b'(' => paren_depth += 1,
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b'~' if paren_depth == 0 && i > 0 && i + 1 < pattern.len() => {
                splits.push(i);
            }
            _ => {}
        }
        i += 1;
    }
    if splits.is_empty() {
        return (pattern, Vec::new());
    }
    let include = &pattern[..splits[0]];
    let mut excludes = Vec::with_capacity(splits.len());
    for w in splits.windows(2) {
        excludes.push(&pattern[w[0] + 1..w[1]]);
    }
    excludes.push(&pattern[*splits.last().expect("non-empty") + 1..]);
    (include, excludes)
}

fn finish_empty(nullglob: bool) -> Result<Vec<SmallBytes>, SysError> {
    if nullglob {
        Ok(Vec::new())
    } else {
        Err(SysError::from_io(
            io::Error::from(io::ErrorKind::NotFound),
            "nomatch",
        ))
    }
}

fn split_path_segments(
    core: &[u8],
    globstar: bool,
    pat_opts: PatternOpts,
    multibyte: bool,
) -> Vec<PathSeg> {
    let mut segs: Vec<PathSeg> = Vec::new();
    for raw in core.split(|&b| b == b'/') {
        if raw.is_empty() {
            continue;
        }
        if raw == b"." {
            segs.push(PathSeg::Dot);
            continue;
        }
        if raw == b".." {
            segs.push(PathSeg::DotDot);
            continue;
        }
        if globstar && (raw == b"**" || raw == b"***") {
            let follow = raw == b"***";
            if let Some(PathSeg::GlobStar { follow_symlinks }) = segs.last_mut() {
                *follow_symlinks |= follow;
            } else {
                segs.push(PathSeg::GlobStar {
                    follow_symlinks: follow,
                });
            }
            continue;
        }
        let compiled = compile_pattern_bytes(raw, pat_opts).with_multibyte(multibyte);
        if !pat_opts.nocase
            && let Pattern::Literal(lit) = compiled
        {
            segs.push(PathSeg::Literal(lit.as_bytes().to_vec()));
        } else {
            segs.push(PathSeg::Pattern {
                compiled,
                explicit_dot: matches!(raw, [b'.', ..] | [b'\\', b'.', ..]),
            });
        }
    }
    segs
}

fn limit_reached(ctx: &WalkCtx, out: &[SmallBytes]) -> bool {
    ctx.qual.limit.is_some_and(|lim| out.len() >= lim)
}

fn walk_segments(
    world: &dyn OsWorld,
    prefix: &[u8],
    segments: &[PathSeg],
    seg_idx: usize,
    ctx: &WalkCtx,
    out: &mut Vec<SmallBytes>,
) {
    if limit_reached(ctx, out) {
        return;
    }
    let is_last = seg_idx + 1 == segments.len();
    match &segments[seg_idx] {
        PathSeg::Dot => {
            let next = join_path(prefix, b".");
            if is_last {
                try_emit_candidate(world, &next, CandidateOrigin::DirectPath, None, ctx, out);
            } else {
                walk_segments(world, &next, segments, seg_idx + 1, ctx, out);
            }
        }
        PathSeg::DotDot => {
            let next = join_path(prefix, b"..");
            if is_last {
                try_emit_candidate(world, &next, CandidateOrigin::DirectPath, None, ctx, out);
            } else {
                walk_segments(world, &next, segments, seg_idx + 1, ctx, out);
            }
        }
        PathSeg::Literal(_) => {
            let mut next = prefix.to_vec();
            let mut idx = seg_idx;
            while idx < segments.len()
                && let PathSeg::Literal(name) = &segments[idx]
            {
                next = join_path(&next, name);
                idx += 1;
            }
            if idx == segments.len() {
                try_emit_candidate(world, &next, CandidateOrigin::DirectPath, None, ctx, out);
            } else if matches!(segments[idx], PathSeg::Pattern { .. })
                || is_traversable_dir(world, &next)
            {
                walk_segments(world, &next, segments, idx, ctx, out);
            }
        }
        PathSeg::GlobStar { follow_symlinks } => {
            let mut visited = BTreeSet::new();
            if is_last {
                walk_globstar_trailing(world, prefix, *follow_symlinks, ctx, &mut visited, out);
            } else {
                walk_globstar_mid(
                    world,
                    prefix,
                    segments,
                    seg_idx,
                    *follow_symlinks,
                    ctx,
                    &mut visited,
                    out,
                );
            }
        }
        PathSeg::Pattern {
            compiled,
            explicit_dot,
        } => {
            let Ok(entries) = read_dir_at(world, prefix) else {
                return;
            };
            for entry in entries {
                if limit_reached(ctx, out) {
                    return;
                }
                let name = entry.name.as_bytes();
                if name.starts_with(b".") && !ctx.qual.dotglob && !explicit_dot {
                    continue;
                }
                if !compiled.is_match(name) {
                    continue;
                }
                let child = join_path(prefix, name);
                if is_last {
                    try_emit_candidate(
                        world,
                        &child,
                        CandidateOrigin::FromReadDir,
                        Some(entry.kind),
                        ctx,
                        out,
                    );
                } else if entry.kind == DirEntryKind::Dir
                    || (matches!(entry.kind, DirEntryKind::Symlink | DirEntryKind::Unknown)
                        && is_traversable_dir(world, &child))
                {
                    walk_segments(world, &child, segments, seg_idx + 1, ctx, out);
                }
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "recursive globstar state keeps explicit borrows without heap-allocating a wrapper"
)]
fn walk_globstar_mid(
    world: &dyn OsWorld,
    prefix: &[u8],
    segments: &[PathSeg],
    seg_idx: usize,
    follow_symlinks: bool,
    ctx: &WalkCtx,
    visited: &mut BTreeSet<Vec<u8>>,
    out: &mut Vec<SmallBytes>,
) {
    let mut queue = VecDeque::new();
    queue.push_back(prefix.to_vec());
    while let Some(dir) = queue.pop_front() {
        if limit_reached(ctx, out) {
            return;
        }
        walk_segments(world, &dir, segments, seg_idx + 1, ctx, out);
        if limit_reached(ctx, out) {
            return;
        }
        let Ok(entries) = read_dir_at(world, &dir) else {
            continue;
        };
        for entry in entries {
            let name = entry.name.as_bytes();
            if name.starts_with(b".") && !ctx.qual.dotglob {
                continue;
            }
            let child = join_path(&dir, name);
            let descend = match entry.kind {
                DirEntryKind::Dir => true,
                DirEntryKind::Symlink | DirEntryKind::Unknown if follow_symlinks => {
                    is_traversable_dir(world, &child)
                }
                _ => false,
            };
            if descend && visited.insert(child.clone()) {
                queue.push_back(child);
            }
        }
    }
}

fn walk_globstar_trailing(
    world: &dyn OsWorld,
    prefix: &[u8],
    follow_symlinks: bool,
    ctx: &WalkCtx,
    visited: &mut BTreeSet<Vec<u8>>,
    out: &mut Vec<SmallBytes>,
) {
    if ctx.trailing_slash && !prefix.is_empty() {
        try_emit_candidate(world, prefix, CandidateOrigin::DirectPath, None, ctx, out);
    }
    let mut queue = VecDeque::new();
    queue.push_back(prefix.to_vec());
    while let Some(dir) = queue.pop_front() {
        if limit_reached(ctx, out) {
            return;
        }
        let Ok(entries) = read_dir_at(world, &dir) else {
            continue;
        };
        for entry in entries {
            if limit_reached(ctx, out) {
                return;
            }
            let name = entry.name.as_bytes();
            if name.starts_with(b".") && !ctx.qual.dotglob {
                continue;
            }
            let child = join_path(&dir, name);
            try_emit_candidate(
                world,
                &child,
                CandidateOrigin::FromReadDir,
                Some(entry.kind),
                ctx,
                out,
            );
            let descend = match entry.kind {
                DirEntryKind::Dir => true,
                DirEntryKind::Symlink | DirEntryKind::Unknown if follow_symlinks => {
                    is_traversable_dir(world, &child)
                }
                _ => false,
            };
            if descend && visited.insert(child.clone()) {
                queue.push_back(child);
            }
        }
    }
}

fn read_dir_at(world: &dyn OsWorld, prefix: &[u8]) -> Result<Vec<osh_sys::DirEntry>, SysError> {
    let query = if prefix.is_empty() { b"." } else { prefix };
    let nfb = NulFreeBytes::new(query)
        .map_err(|_| SysError::from_io(io::Error::from(io::ErrorKind::InvalidInput), "opendir"))?;
    world.read_dir(&nfb)
}

fn is_traversable_dir(world: &dyn OsWorld, path: &[u8]) -> bool {
    let Ok(nfb) = NulFreeBytes::new(path) else {
        return false;
    };
    world.stat(&nfb).is_ok_and(|m| m.is_dir)
}

fn try_emit_candidate(
    world: &dyn OsWorld,
    path: &[u8],
    origin: CandidateOrigin,
    entry_kind: Option<DirEntryKind>,
    ctx: &WalkCtx,
    out: &mut Vec<SmallBytes>,
) {
    let mut append_slash = ctx.trailing_slash;
    let need_slash_stat = if ctx.trailing_slash {
        match entry_kind {
            Some(DirEntryKind::Dir) => false,
            Some(DirEntryKind::File | DirEntryKind::Other) => return,
            _ => true,
        }
    } else {
        false
    };
    let need_mark_stat = if ctx.mark_dirs && !append_slash && !path.ends_with(b"/") {
        match entry_kind {
            Some(DirEntryKind::Dir) => {
                append_slash = true;
                false
            }
            Some(DirEntryKind::File | DirEntryKind::Symlink | DirEntryKind::Other) => false,
            _ => true,
        }
    } else {
        false
    };
    let need_direct_check = origin == CandidateOrigin::DirectPath && !ctx.trailing_slash;
    if need_slash_stat || need_mark_stat || ctx.qual.needs_stat() || need_direct_check {
        let Ok(nfb) = NulFreeBytes::new(path) else {
            return;
        };
        if need_slash_stat && !world.stat(&nfb).is_ok_and(|m| m.is_dir) {
            return;
        }
        if ctx.qual.needs_stat() {
            if !ctx.qual.matches_path(world, &nfb, entry_kind) {
                return;
            }
        } else if need_direct_check && world.lstat(&nfb).is_err() {
            return;
        }
        if need_mark_stat && world.lstat(&nfb).is_ok_and(|m| m.is_dir) {
            append_slash = true;
        }
    }

    if append_slash && !path.ends_with(b"/") {
        let mut with_slash = Vec::with_capacity(path.len() + 1);
        with_slash.extend_from_slice(path);
        with_slash.push(b'/');
        out.push(SmallBytes::from(with_slash));
    } else {
        out.push(SmallBytes::from_slice(path));
    }
}

fn join_path(prefix: &[u8], name: &[u8]) -> Vec<u8> {
    if prefix.is_empty() {
        return name.to_vec();
    }
    let mut out = Vec::with_capacity(prefix.len() + 1 + name.len());
    out.extend_from_slice(prefix);
    if !prefix.ends_with(b"/") {
        out.push(b'/');
    }
    out.extend_from_slice(name);
    out
}

#[cfg(test)]
mod tests;
