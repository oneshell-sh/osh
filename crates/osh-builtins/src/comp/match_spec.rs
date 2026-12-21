//! Zsh programmable completion match-specification engine (`compadd -M`).
//!
//! Parses Zsh `-M` match control specs (`m`/`M`/`l`/`L`/`r`/`R`/`b`/`B`/`e`/`E`),
//! aligns `(PREFIX, SUFFIX)` against candidate strings, preserves line text for
//! uppercase specs, and joins per-match `Cline` structures to compute
//! `$compstate[unambiguous]`, `$compstate[unambiguous_cursor]`, and
//! `$compstate[insert_positions]`.

mod cline;
mod matcher;
mod parse;

pub(crate) use cline::{Cline, join_clines, render_cline};
pub(crate) use matcher::match_candidate;
pub(crate) use parse::{MatchSpec, MatchSpecError, MatchSpecList, parse_match_specs};

use osh_core::SmallBytes;

/// Joins all raw `-M` spec strings with spaces and parses them into a [`MatchSpecList`].
pub(crate) fn parse_match_spec_list(
    raw_specs: &[SmallBytes],
) -> Result<MatchSpecList, MatchSpecError> {
    if raw_specs.is_empty() {
        return Ok(MatchSpecList::default());
    }
    let mut joined = Vec::new();
    for (idx, sp) in raw_specs.iter().enumerate() {
        if idx > 0 {
            joined.push(b' ');
        }
        joined.extend_from_slice(sp.as_bytes());
    }
    parse_match_specs(&joined)
}

/// Folds per-match `Cline`s and computes `(unambiguous, cursor_byte, insert_positions)`
/// shifted by `(word_start, base_prefix)` for `$compstate`.
#[must_use]
pub(crate) fn summarize_clines(
    clines: &[Cline],
    specs: &[MatchSpec],
    word_start: usize,
    base_prefix: &[u8],
) -> Option<(SmallBytes, usize, SmallBytes)> {
    let first = clines.first()?.clone();
    let joined = clines[1..]
        .iter()
        .fold(first, |acc, c| join_clines(&acc, c, specs));
    let rendered = render_cline(&joined);

    let mut unambig = Vec::with_capacity(base_prefix.len() + rendered.unambiguous.len());
    unambig.extend_from_slice(base_prefix);
    unambig.extend_from_slice(&rendered.unambiguous);

    let cursor_byte = base_prefix.len() + rendered.cursor_offset;

    let base_chars = String::from_utf8_lossy(base_prefix).chars().count();
    let mut pos_parts = Vec::with_capacity(rendered.insert_offsets.len());
    for off in rendered.insert_offsets {
        let clamped = off.min(rendered.unambiguous.len());
        let rel_chars = String::from_utf8_lossy(&rendered.unambiguous[..clamped])
            .chars()
            .count();
        pos_parts.push((word_start + base_chars + rel_chars).to_string());
    }
    let insert_positions = SmallBytes::from(pos_parts.join(":"));
    Some((SmallBytes::from(unambig), cursor_byte, insert_positions))
}
