//! Filesystem pathname globbing via [`OsWorld`] with `**` globstar and Zsh glob qualifiers.

mod qualifiers;

use std::collections::BTreeSet;
use std::io;

use osh_core::{NulFreeBytes, SmallBytes};
use osh_hir::ZshGlobQualifier;
use osh_sys::{OsWorld, SysError};

use crate::compiled::{Pattern, PatternOpts, compile_pattern_bytes};
use qualifiers::{EffectiveQualifiers, apply_slice, sort_and_dedup, strip_inline_qualifiers};

/// Options controlling filesystem pathname expansion in [`expand_pathname_glob`].
#[derive(Clone, Eq, PartialEq, Default, Debug)]
pub struct GlobFsOpts {
    /// Include entries starting with `.` without requiring an explicit leading `.` in the pattern.
    pub dotglob: bool,
    /// Enable `**` (and `***`) recursive directory traversal.
    pub globstar: bool,
    /// Perform ASCII case-insensitive filename matching.
    pub nocase: bool,
    /// Enable Zsh `EXTENDED_GLOB` syntax inside path segments.
    pub extended_glob: bool,
    /// Enable Ksh / Bash `extglob` syntax inside path segments.
    pub ksh_glob: bool,
    /// Zsh glob qualifiers applied to matched paths (merged with any inline trailing `(...)`).
    pub qualifiers: Vec<ZshGlobQualifier>,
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
    if pattern.contains(&0) {
        return Err(SysError::from_io(
            io::Error::from(io::ErrorKind::InvalidInput),
            "glob",
        ));
    }

    let (core_pattern, inline_quals) = strip_inline_qualifiers(pattern, opts.ksh_glob);
    let qual = EffectiveQualifiers::from_opts_and_inline(&opts, &inline_quals);

    if core_pattern.is_empty() {
        return finish_empty(qual.nullglob);
    }

    let is_abs = core_pattern.starts_with(b"/");
    let trailing_slash = core_pattern.len() > 1 && core_pattern.ends_with(b"/");
    let pat_opts = PatternOpts {
        extended_glob: opts.extended_glob,
        ksh_glob: opts.ksh_glob,
        nocase: opts.nocase,
    };

    let segments = split_path_segments(core_pattern, opts.globstar, pat_opts);
    let ctx = WalkCtx {
        trailing_slash,
        qual,
    };

    let mut raw_matches: Vec<SmallBytes> = Vec::new();
    let root_prefix = if is_abs { b"/".to_vec() } else { Vec::new() };

    if segments.is_empty() {
        try_emit_candidate(
            world,
            b"/",
            CandidateOrigin::DirectPath,
            &ctx,
            &mut raw_matches,
        );
    } else {
        walk_segments(world, &root_prefix, &segments, 0, &ctx, &mut raw_matches);
    }

    if raw_matches.is_empty() {
        return finish_empty(ctx.qual.nullglob);
    }

    let sorted = sort_and_dedup(world, raw_matches, ctx.qual.sort);
    let final_matches = apply_slice(sorted, ctx.qual.slice);

    if final_matches.is_empty() {
        return finish_empty(ctx.qual.nullglob);
    }
    Ok(final_matches)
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

fn split_path_segments(core: &[u8], globstar: bool, pat_opts: PatternOpts) -> Vec<PathSeg> {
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
        let compiled = compile_pattern_bytes(raw, pat_opts);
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

fn walk_segments(
    world: &dyn OsWorld,
    prefix: &[u8],
    segments: &[PathSeg],
    seg_idx: usize,
    ctx: &WalkCtx,
    out: &mut Vec<SmallBytes>,
) {
    let is_last = seg_idx + 1 == segments.len();
    match &segments[seg_idx] {
        PathSeg::Dot => {
            let next = join_path(prefix, b".");
            if is_last {
                try_emit_candidate(world, &next, CandidateOrigin::DirectPath, ctx, out);
            } else {
                walk_segments(world, &next, segments, seg_idx + 1, ctx, out);
            }
        }
        PathSeg::DotDot => {
            let next = join_path(prefix, b"..");
            if is_last {
                try_emit_candidate(world, &next, CandidateOrigin::DirectPath, ctx, out);
            } else {
                walk_segments(world, &next, segments, seg_idx + 1, ctx, out);
            }
        }
        PathSeg::Literal(name) => {
            let next = join_path(prefix, name);
            if is_last {
                try_emit_candidate(world, &next, CandidateOrigin::DirectPath, ctx, out);
            } else if is_traversable_dir(world, &next) {
                walk_segments(world, &next, segments, seg_idx + 1, ctx, out);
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
                let name = entry.name.as_bytes();
                if name.starts_with(b".") && !ctx.qual.dotglob && !explicit_dot {
                    continue;
                }
                if !compiled.is_match(name) {
                    continue;
                }
                let child = join_path(prefix, name);
                if is_last {
                    try_emit_candidate(world, &child, CandidateOrigin::FromReadDir, ctx, out);
                } else if entry.is_dir || is_traversable_dir(world, &child) {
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
    walk_segments(world, prefix, segments, seg_idx + 1, ctx, out);

    let Ok(entries) = read_dir_at(world, prefix) else {
        return;
    };
    for entry in entries {
        let name = entry.name.as_bytes();
        if name.starts_with(b".") && !ctx.qual.dotglob {
            continue;
        }
        let child = join_path(prefix, name);
        let descend = if follow_symlinks {
            entry.is_dir || is_traversable_dir(world, &child)
        } else {
            entry.is_dir
        };
        if descend && visited.insert(child.clone()) {
            walk_globstar_mid(
                world,
                &child,
                segments,
                seg_idx,
                follow_symlinks,
                ctx,
                visited,
                out,
            );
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
    let Ok(entries) = read_dir_at(world, prefix) else {
        return;
    };
    for entry in entries {
        let name = entry.name.as_bytes();
        if name.starts_with(b".") && !ctx.qual.dotglob {
            continue;
        }
        let child = join_path(prefix, name);
        try_emit_candidate(world, &child, CandidateOrigin::FromReadDir, ctx, out);
        let descend = if follow_symlinks {
            entry.is_dir || is_traversable_dir(world, &child)
        } else {
            entry.is_dir
        };
        if descend && visited.insert(child.clone()) {
            walk_globstar_trailing(world, &child, follow_symlinks, ctx, visited, out);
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
    ctx: &WalkCtx,
    out: &mut Vec<SmallBytes>,
) {
    let needs_stat =
        ctx.trailing_slash || ctx.qual.needs_lstat() || origin == CandidateOrigin::DirectPath;
    if needs_stat {
        let Ok(nfb) = NulFreeBytes::new(path) else {
            return;
        };
        if ctx.trailing_slash {
            let Ok(meta) = world.stat(&nfb) else {
                return;
            };
            if !meta.is_dir {
                return;
            }
        }
        if ctx.qual.needs_lstat() {
            let Ok(meta) = world.lstat(&nfb) else {
                return;
            };
            if ctx.qual.plain_file && !meta.is_file {
                return;
            }
            if ctx.qual.directory && !meta.is_dir {
                return;
            }
            if ctx.qual.symlink && !meta.is_symlink {
                return;
            }
            if ctx.qual.executable && !(meta.is_file && (meta.mode & 0o111) != 0) {
                return;
            }
        } else if origin == CandidateOrigin::DirectPath
            && !ctx.trailing_slash
            && world.lstat(&nfb).is_err()
        {
            return;
        }
    }

    if ctx.trailing_slash && !path.ends_with(b"/") {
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
