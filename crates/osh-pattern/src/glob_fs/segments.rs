//! Splits a path pattern into the components that the directory walk follows.

use crate::compiled::{
    Pattern, PatternCompileFlags, PatternEnv, PatternOpts, compile_pattern_bytes_full,
};

/// Where `**` searches directories recursively. Elsewhere it is the same as `*`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum Recursion {
    Off,
    /// In `**/`, as in Zsh.
    BeforeSlash,
    /// In `**/`, and `**name` means `**/*name`, as in Zsh with `GLOB_STAR_SHORT`.
    Prefix,
    /// Wherever it is a whole component, as in Bash with `globstar`.
    Component,
}

/// One component of a path pattern.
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

/// Splits `**`, or `***` to follow symbolic links, from the start of `raw`.
fn split_stars(raw: &[u8]) -> Option<(bool, &[u8])> {
    match raw {
        [b'*', b'*', b'*', rest @ ..] => Some((true, rest)),
        [b'*', b'*', rest @ ..] => Some((false, rest)),
        _ => None,
    }
}

/// Splits `raw` into whether it follows symbolic links and the pattern that names must match in
/// the directories it finds. `None` if it does not search recursively.
fn split_recursive(
    raw: &[u8],
    before_slash: bool,
    recursion: Recursion,
) -> Option<(bool, Option<&[u8]>)> {
    let (follow_symlinks, rest) = split_stars(raw)?;
    match recursion {
        Recursion::Off => None,
        Recursion::BeforeSlash if !before_slash => None,
        _ if rest.is_empty() => Some((follow_symlinks, None)),
        // The last `*` also starts the pattern of the name.
        Recursion::Prefix => Some((follow_symlinks, Some(&raw[raw.len() - rest.len() - 1..]))),
        Recursion::BeforeSlash | Recursion::Component => None,
    }
}

fn has_odd_trailing_backslash(raw: &[u8]) -> bool {
    raw.iter().rev().take_while(|&&b| b == b'\\').count() % 2 == 1
}

pub(super) fn split_path_segments(
    core: &[u8],
    recursion: Recursion,
    pat_opts: PatternOpts,
    multibyte: bool,
    bash_mode: bool,
    dotglob: bool,
    range_collate: Option<&[u8]>,
) -> (Vec<PathSeg>, bool) {
    let mut segs: Vec<PathSeg> = Vec::new();
    let mut collapsed_globstar = false;
    let mut components = core.split(|&b| b == b'/').peekable();
    while let Some(mut raw) = components.next() {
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
        if let Some((follow, name)) = split_recursive(raw, components.peek().is_some(), recursion) {
            if let Some(PathSeg::GlobStar { follow_symlinks }) = segs.last_mut() {
                *follow_symlinks |= follow;
                collapsed_globstar = true;
            } else {
                segs.push(PathSeg::GlobStar {
                    follow_symlinks: follow,
                });
            }
            let Some(name) = name else { continue };
            raw = name;
        }
        let env = PatternEnv {
            collate_locale: range_collate,
            ..PatternEnv::default()
        };
        let mut compiled =
            compile_pattern_bytes_full(raw, pat_opts, env, PatternCompileFlags::default())
                .with_multibyte(multibyte);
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
