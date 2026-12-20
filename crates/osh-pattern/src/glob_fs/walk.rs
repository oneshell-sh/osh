//! Directory walking, segment matching, and `**` globstar traversal for [`super::expand_pathname_glob`].

use std::collections::{BTreeSet, VecDeque};
use std::io;

use osh_core::{NulFreeBytes, SmallBytes};
use osh_sys::{DirEntryKind, OsWorld, SysError};

use super::qualifiers::EffectiveQualifiers;
use crate::compiled::{Pattern, PatternOpts, compile_pattern_bytes};

pub(super) enum PathSeg {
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

pub(super) struct WalkCtx {
    pub(super) trailing_slash: bool,
    pub(super) mark_dirs: bool,
    pub(super) bash_mode: bool,
    pub(super) include_dot_entries: bool,
    pub(super) bash_trailing_globstar_slash: bool,
    pub(super) qual: EffectiveQualifiers,
}

#[derive(Copy, Clone, Eq, PartialEq)]
pub(super) enum CandidateOrigin {
    FromReadDir,
    DirectPath,
}

pub(super) fn trailing_globstar_slash_mode(segments: &[PathSeg], collapsed_globstar: bool) -> bool {
    !collapsed_globstar
        && segments.len() >= 2
        && matches!(segments.last(), Some(PathSeg::GlobStar { .. }))
        && segments[..segments.len() - 1]
            .iter()
            .all(|s| matches!(s, PathSeg::Dot | PathSeg::DotDot | PathSeg::Literal(_)))
}

fn has_odd_trailing_backslash(raw: &[u8]) -> bool {
    raw.iter().rev().take_while(|&&b| b == b'\\').count() % 2 == 1
}

pub(super) fn split_path_segments(
    core: &[u8],
    globstar: bool,
    pat_opts: PatternOpts,
    multibyte: bool,
    bash_mode: bool,
    dotglob: bool,
) -> (Vec<PathSeg>, bool) {
    let mut segs: Vec<PathSeg> = Vec::new();
    let mut collapsed_globstar = false;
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
                collapsed_globstar = true;
            } else {
                segs.push(PathSeg::GlobStar {
                    follow_symlinks: follow,
                });
            }
            continue;
        }
        let mut compiled = compile_pattern_bytes(raw, pat_opts).with_multibyte(multibyte);
        if bash_mode && !dotglob {
            compiled = compiled.with_period(true);
        }
        if !pat_opts.nocase
            && let Pattern::Literal(lit) = compiled
        {
            let mut bytes = lit.as_bytes().to_vec();
            if bash_mode && has_odd_trailing_backslash(raw) && bytes.last() == Some(&b'\\') {
                bytes.pop();
            }
            segs.push(PathSeg::Literal(bytes));
        } else {
            segs.push(PathSeg::Pattern {
                compiled,
                explicit_dot: matches!(raw, [b'.', ..] | [b'\\', b'.', ..]),
            });
        }
    }
    (segs, collapsed_globstar)
}

fn limit_reached(ctx: &WalkCtx, out: &[SmallBytes]) -> bool {
    ctx.qual.limit.is_some_and(|lim| out.len() >= lim)
}

pub(super) fn walk_segments(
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
            if ctx.include_dot_entries {
                let dot_pat = compiled.clone().with_period(true);
                for dot_name in [b".".as_slice(), b".."] {
                    if limit_reached(ctx, out) {
                        return;
                    }
                    if !dot_pat.is_match(dot_name) {
                        continue;
                    }
                    let child = join_path(prefix, dot_name);
                    if is_last {
                        try_emit_candidate(
                            world,
                            &child,
                            CandidateOrigin::FromReadDir,
                            Some(DirEntryKind::Dir),
                            ctx,
                            out,
                        );
                    } else {
                        walk_segments(world, &child, segments, seg_idx + 1, ctx, out);
                    }
                }
            }
            for entry in entries {
                if limit_reached(ctx, out) {
                    return;
                }
                let name = entry.name.as_bytes();
                if !ctx.bash_mode && name.starts_with(b".") && !ctx.qual.dotglob && !explicit_dot {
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
    if !prefix.is_empty() && (ctx.trailing_slash || ctx.bash_mode) {
        if ctx.bash_trailing_globstar_slash && is_traversable_dir(world, prefix) {
            if prefix.ends_with(b"/") {
                out.push(SmallBytes::from_slice(prefix));
            } else {
                let mut with_slash = Vec::with_capacity(prefix.len() + 1);
                with_slash.extend_from_slice(prefix);
                with_slash.push(b'/');
                out.push(SmallBytes::from(with_slash));
            }
        } else if !ctx.bash_mode || is_traversable_dir(world, prefix) {
            try_emit_candidate(world, prefix, CandidateOrigin::DirectPath, None, ctx, out);
        }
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

pub(super) fn try_emit_candidate(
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
