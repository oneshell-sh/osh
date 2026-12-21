//! Filesystem pathname globbing via [`OsWorld`] with `**` globstar and Zsh glob qualifiers.

mod qual_mode;
mod qualifiers;
mod segments;
mod sort;
mod walk;

use std::collections::BTreeSet;
use std::io;

use osh_core::SmallBytes;
use osh_hir::ZshGlobQualifier;
use osh_sys::{CollateLocale, OsWorld, SysError};

use crate::compiled::{Pattern, PatternOpts, compile_pattern_bytes};
use qualifiers::{
    EffectiveQualifiers, QualParseError, apply_path_modifiers, strip_inline_qualifiers,
};
use segments::split_path_segments;
use sort::{apply_slice, natural_cmp_bytes_delegate, sort_and_dedup, sort_bash_glob};
use walk::{
    CandidateOrigin, WalkCtx, trailing_globstar_slash_mode, try_emit_candidate, walk_segments,
};

pub use segments::Recursion;

pub use qualifiers::{has_inline_qualifiers, strip_inline_qualifiers_prefix};

/// Options controlling filesystem pathname expansion in [`expand_pathname_glob`].
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct GlobFsOpts {
    /// Include entries starting with `.` without requiring an explicit leading `.` in the pattern.
    pub dotglob: bool,
    /// Where `**` (and `***`, which follows symbolic links) searches directories recursively.
    pub recursion: Recursion,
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
    /// Use Bash pathname globbing semantics (`**` prefix dir emission, no cross-`**` dedup,
    /// stripped `\/` in directory components, and `FNM_PERIOD` dotfile matching).
    pub bash_mode: bool,
    /// When `bash_mode` is enabled and `globskipdots` is off, synthesize `.` and `..` entries.
    pub include_dot_entries: bool,
    /// Optional Bash `GLOBSORT` specification `(key, reverse)` (`b'N'` = nosort, `b'n'` = name,
    /// `b'L'` = size, `b'm'`/`b'a'`/`b'c'` = timestamps).
    pub bash_sort: Option<(u8, bool)>,
    /// Use `collate_locale` for bracket ranges (Bash `shopt -u globasciiranges`).
    pub locale_ranges: bool,
}

impl Default for GlobFsOpts {
    fn default() -> Self {
        Self {
            dotglob: false,
            recursion: Recursion::Off,
            pattern: PatternOpts::default(),
            numeric_glob_sort: false,
            qualifiers: Vec::new(),
            collate_locale: None,
            multibyte: false,
            bare_glob_qual: true,
            mark_dirs: false,
            bash_mode: false,
            include_dot_entries: false,
            bash_sort: None,
            locale_ranges: false,
        }
    }
}
/// Expands a pathname glob `pattern` against `world`.
///
/// Traverses directories strictly through [`osh_sys::FsOps::read_dir`], [`osh_sys::FsOps::stat`],
/// and [`osh_sys::FsOps::lstat`], supporting `*`, `?`, `[...]`, Zsh `EXTENDED_GLOB`,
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
    let mut qual = EffectiveQualifiers::from_opts_and_inline(&opts, inline_quals);
    if qual.has_time_pred() {
        qual.now_sec = world.realtime_now().0;
    }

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
    let range_collate = opts
        .locale_ranges
        .then(|| opts.collate_locale.as_ref().map(SmallBytes::as_bytes))
        .flatten();
    let (segments, collapsed_globstar) = split_path_segments(
        include_pat,
        opts.recursion,
        pat_opts,
        opts.multibyte,
        opts.bash_mode,
        qual.dotglob,
        range_collate,
    );
    let bash_trailing_globstar_slash = opts.bash_mode
        && !trailing_slash
        && trailing_globstar_slash_mode(&segments, collapsed_globstar);
    let ctx = WalkCtx {
        trailing_slash,
        mark_dirs: opts.mark_dirs,
        bash_mode: opts.bash_mode,
        include_dot_entries: opts.include_dot_entries,
        bash_trailing_globstar_slash,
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

    if !opts.bash_mode {
        let mut seen = BTreeSet::new();
        raw_matches.retain(|m| seen.insert(m.clone()));
    }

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
    if opts.bash_mode {
        return Ok(sort_bash_glob(world, raw_matches, opts.bash_sort, &collate));
    }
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
    let mut qual = EffectiveQualifiers::from_opts_and_inline(&opts, inline_quals);
    if qual.has_time_pred() {
        qual.now_sec = world.realtime_now().0;
    }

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
    let range_collate = opts
        .locale_ranges
        .then(|| opts.collate_locale.as_ref().map(SmallBytes::as_bytes))
        .flatten();
    let (segments, collapsed_globstar) = split_path_segments(
        include_pat,
        opts.recursion,
        pat_opts,
        opts.multibyte,
        opts.bash_mode,
        qual.dotglob,
        range_collate,
    );
    let bash_trailing_globstar_slash = opts.bash_mode
        && !trailing_slash
        && trailing_globstar_slash_mode(&segments, collapsed_globstar);
    let ctx = WalkCtx {
        trailing_slash,
        mark_dirs: opts.mark_dirs,
        bash_mode: opts.bash_mode,
        include_dot_entries: opts.include_dot_entries,
        bash_trailing_globstar_slash,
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

    if !opts.bash_mode {
        let mut seen = BTreeSet::new();
        raw_matches.retain(|m| seen.insert(m.clone()));
    }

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
    if opts.bash_mode {
        return Ok(sort_bash_glob(world, raw_matches, opts.bash_sort, &collate));
    }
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
                    modified.sort_by(|a, b| natural_cmp_bytes_delegate(a.as_bytes(), b.as_bytes()));
                    if reverse {
                        modified.reverse();
                    }
                } else if reverse {
                    collate.sort_by_bytes_desc(&mut modified, SmallBytes::as_bytes);
                } else {
                    collate.sort_by_bytes(&mut modified, SmallBytes::as_bytes);
                }
            }
            None => {
                if qual.numeric_sort {
                    modified.sort_by(|a, b| natural_cmp_bytes_delegate(a.as_bytes(), b.as_bytes()));
                } else {
                    collate.sort_by_bytes(&mut modified, SmallBytes::as_bytes);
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

#[cfg(test)]
mod tests;
