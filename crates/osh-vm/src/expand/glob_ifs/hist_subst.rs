//! `HIST_SUBST_PATTERN` glob-qualifier `:s/.../.../` extraction and execution.

use osh_core::SmallBytes;
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::expand::Segment;
use crate::expand::glob_ifs::escape_pattern_bytes;
use crate::expand::modifiers::parse_hist_subst_anchors;
use crate::expand::param::backref::{has_backref_or_match_flag, replace_slice_with_backrefs};
use crate::expand::zsh_flags::eval_e_string;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Parsed `:s` / `:gs` / `:fs` substitution modifier extracted from a trailing glob qualifier.
pub(super) struct GlobSubstMod {
    pub(super) pat: Vec<u8>,
    pub(super) rep: Vec<u8>,
    pub(super) global: bool,
    pub(super) repeat: bool,
}

/// If `field` ends with a glob qualifier containing `:s`/`gs`/`fs` modifiers under
/// `HIST_SUBST_PATTERN`, returns `(stripped_pat_buf, extracted_mods)` where `stripped_pat_buf`
/// is ready for `expand_pathname_glob_with_eval`.
pub(super) fn split_hist_subst_glob_qualifiers(
    field: &[Segment],
    ext_glob: bool,
    bare_qual: bool,
) -> Option<(Vec<u8>, Vec<GlobSubstMod>)> {
    if !ext_glob && !bare_qual {
        return None;
    }
    let last_nonempty = field.iter().rev().find(|s| !s.bytes.is_empty())?;
    if !last_nonempty.glob_eligible || !last_nonempty.bytes.as_bytes().ends_with(b")") {
        return None;
    }

    // Build parallel raw bytes and per-byte `glob_eligible` flags so quoted segments inside
    // `:s/.../'rep'/` keep their raw bytes intact while base pattern segments still get escaped.
    let total_len: usize = field.iter().map(|s| s.bytes.len()).sum();
    let mut raw = Vec::with_capacity(total_len);
    let mut eligible = Vec::with_capacity(total_len);
    for seg in field {
        raw.extend_from_slice(seg.bytes.as_bytes());
        eligible.resize(raw.len(), seg.glob_eligible);
    }

    let (open_pos, body_start) = find_trailing_qual_open(&raw, &eligible, ext_glob, bare_qual)?;
    let body = &raw[body_start..raw.len() - 1];
    let colon_rel = find_subst_mod_start(body)?;
    let mods = parse_subst_mods(&body[colon_rel..])?;
    if mods.is_empty() {
        return None;
    }

    let mut pat_buf = Vec::with_capacity(open_pos + colon_rel + 4);
    for (idx, &b) in raw[..open_pos].iter().enumerate() {
        if eligible[idx] {
            pat_buf.push(b);
        } else {
            escape_pattern_bytes(&[b], &mut pat_buf);
        }
    }
    if colon_rel > 0 {
        pat_buf.extend_from_slice(&raw[open_pos..body_start + colon_rel]);
        pat_buf.push(b')');
    }
    Some((pat_buf, mods))
}

/// Applies extracted `:s` / `:gs` / `:fs` pattern substitutions to glob matches and re-sorts.
pub(super) fn apply_hist_subst_glob_mods<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    mut matches: Vec<SmallBytes>,
    mods: &[GlobSubstMod],
) -> Result<Vec<SmallBytes>, VmError> {
    let ext_glob = ctx.state.syntax.extended_glob;
    for m in mods {
        let (eff_pat, mode) = parse_hist_subst_anchors(&m.pat, m.global);
        let (has_b, has_m) = if ext_glob {
            has_backref_or_match_flag(eff_pat)
        } else {
            (false, false)
        };
        let compiled = (!has_b && !has_m).then(|| {
            compile_pattern_bytes(
                eff_pat,
                PatternOpts {
                    extended_glob: ext_glob,
                    ..PatternOpts::default()
                },
            )
        });
        for item in &mut matches {
            let max_iters = if m.repeat { 10_000 } else { 1 };
            for _ in 0..max_iters {
                let next = if has_b || has_m {
                    replace_slice_with_backrefs(ctx, item.clone(), eff_pat, mode, false, |c| {
                        eval_e_string(c, SmallBytes::from_slice(&m.rep))
                    })?
                } else if let Some(ref pat) = compiled {
                    pat.replace(item.as_bytes(), &m.rep, mode)
                } else {
                    item.clone()
                };
                if next == *item {
                    break;
                }
                *item = next;
            }
        }
    }
    matches.sort();
    Ok(matches)
}

fn find_trailing_qual_open(
    raw: &[u8],
    eligible: &[bool],
    ext_glob: bool,
    bare_qual: bool,
) -> Option<(usize, usize)> {
    let end = raw.len().checked_sub(1)?;
    if raw[end] != b')' || !eligible[end] {
        return None;
    }
    let mut depth = 0usize;
    let mut i = end;
    loop {
        if eligible[i] {
            if raw[i] == b')' {
                depth += 1;
            } else if raw[i] == b'(' {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    if ext_glob && raw[i..].starts_with(b"(#q") {
                        return Some((i, i + 3));
                    }
                    if bare_qual {
                        return Some((i, i + 1));
                    }
                    return None;
                }
            }
        }
        if i == 0 {
            return None;
        }
        i -= 1;
    }
}

fn find_subst_mod_start(body: &[u8]) -> Option<usize> {
    let mut i = 0usize;
    while i < body.len() {
        if body[i] == b':' && parse_subst_mods(&body[i..]).is_some() {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn parse_subst_mods(slice: &[u8]) -> Option<Vec<GlobSubstMod>> {
    let mut pos = 0usize;
    let mut out = Vec::new();
    while pos < slice.len() {
        if slice[pos] != b':' {
            return None;
        }
        pos += 1;
        let mut repeat = false;
        let mut global = false;
        loop {
            match slice.get(pos).copied() {
                Some(b'f') => {
                    repeat = true;
                    pos += 1;
                }
                Some(b'g') => {
                    global = true;
                    pos += 1;
                }
                Some(b's') => {
                    pos += 1;
                    break;
                }
                _ => return None,
            }
        }
        let delim = *slice.get(pos)?;
        pos += 1;
        let pat = scan_delimited(slice, &mut pos, delim)?;
        let rep = scan_delimited(slice, &mut pos, delim)?;
        out.push(GlobSubstMod {
            pat,
            rep,
            global,
            repeat,
        });
    }
    Some(out)
}

fn scan_delimited(slice: &[u8], pos: &mut usize, delim: u8) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    while *pos < slice.len() {
        let b = slice[*pos];
        if b == b'\\' && *pos + 1 < slice.len() && slice[*pos + 1] == delim {
            out.push(delim);
            *pos += 2;
            continue;
        }
        if b == delim {
            *pos += 1;
            return Some(out);
        }
        out.push(b);
        *pos += 1;
    }
    Some(out)
}
