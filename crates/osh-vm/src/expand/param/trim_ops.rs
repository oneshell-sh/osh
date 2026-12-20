//! Prefix/suffix trim (`#`/`##`/`%`/`%%`) and pattern replacement (`/`/`//`) parameter operators,
//! including `(S)`, `(I:expr:)`, `(M)`, `(B)`, `(E)`, `(N)`, `(#b)`, and `(#m)` handling.

use osh_core::SmallBytes;
use osh_hir::{HirUnit, ReplaceMode, TrimSide, WordId, ZshFlags};
use osh_pattern::{CompiledPattern, PatternOpts, compile_pattern_bytes};
use osh_sys::OsWorld;

use crate::arith::eval_arith;
use crate::error::VmError;
use crate::expand::expand_word_scalar;
use crate::expand::param::backref::{
    has_backref_or_match_flag, record_trim_captures, replace_with_backrefs,
};
use crate::expand::param::ops::try_literal_trim_pattern;
use crate::expand::param::slice_ops::active_str_indexing;
use crate::expand::zsh_flags::{ParamVal, join_with_bytes};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Evaluates `${var#pat}`, `${var##pat}`, `${var%pat}` and `${var%%pat}`.
pub(super) fn apply_trim_op<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    val: ParamVal,
    side: TrimSide,
    longest: bool,
    pattern: WordId,
    flags: &ZshFlags,
) -> Result<ParamVal, VmError> {
    let report = flags.report;
    let keep_matching = report.matched;
    let nth = eval_match_index(ctx, unit, flags)?;
    let special_trim = flags.substring
        || report.rest
        || report.begin
        || report.end
        || report.length
        || nth.is_some();
    let ext_glob = ctx.state.core.options.get(osh_core::OptId::ExtendedGlob) || flags.extended_glob;
    if !special_trim
        && !ctx.state.core.options.glob_nocase()
        && let Some(lit) = try_literal_trim_pattern(
            unit,
            pattern,
            ext_glob,
            ctx.state.core.options.get(osh_core::OptId::KshGlob),
        )
    {
        return Ok(val.map_strings(|s| {
            let trimmed = match side {
                TrimSide::Prefix => s.strip_prefix_bytes(lit),
                TrimSide::Suffix => s.strip_suffix_bytes(lit),
            };
            if keep_matching {
                if trimmed.is_some() {
                    SmallBytes::from_slice(lit)
                } else {
                    SmallBytes::empty()
                }
            } else {
                trimmed.unwrap_or(s)
            }
        }));
    }
    let pat_bytes = crate::expand::bash_ops::expand_bash_trim_pattern(ctx, unit, pattern)?;
    let indexing = active_str_indexing(ctx);
    let utf8_pat = indexing.is_utf8() && std::str::from_utf8(pat_bytes.as_bytes()).is_ok();
    let (set_b, set_m) = if ext_glob {
        has_backref_or_match_flag(pat_bytes.as_bytes())
    } else {
        (false, false)
    };
    let pat = compile_pattern_bytes(
        pat_bytes.as_bytes(),
        PatternOpts {
            extended_glob: ext_glob,
            ..PatternOpts::of(
                &ctx.state.syntax_view(),
                ctx.state.core.options.glob_nocase(),
            )
        },
    )
    .with_multibyte(utf8_pat);
    if special_trim || set_b || set_m {
        return apply_substring_trim_op(
            ctx,
            val,
            &pat,
            pat_bytes.as_bytes(),
            side,
            longest,
            flags,
            nth.unwrap_or(1),
            indexing,
            ctx.state.core.options.glob_nocase(),
            set_b,
            set_m,
        );
    }
    Ok(val.map_strings(|s| {
        let trimmed = match side {
            TrimSide::Prefix => pat.trim_prefix(&s, longest),
            TrimSide::Suffix => pat.trim_suffix(&s, longest),
        };
        if keep_matching {
            match side {
                TrimSide::Prefix => s.slice(0..s.len() - trimmed.len()),
                TrimSide::Suffix => s.slice(trimmed.len()..s.len()),
            }
        } else {
            trimmed
        }
    }))
}

/// `(I:expr:)`: which match to use, counting from one.
fn eval_match_index<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    flags: &ZshFlags,
) -> Result<Option<usize>, VmError> {
    let Some(expr) = flags.match_index else {
        return Ok(None);
    };
    let index = eval_arith(ctx, unit, expr)?.to_int();
    Ok(Some(usize::try_from(index).unwrap_or(1).max(1)))
}

/// Evaluates `${var/pat/rep}`, `${var//pat/rep}`, `${var/#pat/rep}`, and `${var/%pat/rep}`.
pub(super) fn apply_replace_op<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    val: ParamVal,
    mode: ReplaceMode,
    pattern: WordId,
    replacement: WordId,
    flags: &ZshFlags,
) -> Result<ParamVal, VmError> {
    let ext_glob = ctx.state.core.options.get(osh_core::OptId::ExtendedGlob) || flags.extended_glob;
    let is_bash = ctx.state.core.options.dialect == osh_core::DialectId::Bash;
    let nocase = ctx.state.core.options.glob_nocase() || (is_bash && ctx.state.bash_nocasematch());
    let literal_pat = (!nocase && !flags.substring && flags.match_index.is_none())
        .then(|| {
            try_literal_trim_pattern(
                unit,
                pattern,
                ext_glob,
                ctx.state.core.options.get(osh_core::OptId::KshGlob),
            )
        })
        .flatten()
        .filter(|lit| !lit.is_empty() && !lit.starts_with(b"#") && !lit.starts_with(b"%"));
    if let Some(lit) = literal_pat {
        let patsub_amp = is_bash
            && ctx
                .state
                .get_bash_shopt("patsub_replacement")
                .unwrap_or(true);
        if !patsub_amp {
            let rep_bytes = expand_bash_replace_scalar(ctx, unit, replacement)?;
            return Ok(apply_literal_replace(val, lit, rep_bytes.as_bytes(), mode));
        }
        let tmpl = build_bash_replace_template(ctx, unit, replacement)?;
        if !tmpl.iter().any(|c| matches!(c, BashRepChunk::Match)) {
            let rep: Vec<u8> = tmpl
                .into_iter()
                .flat_map(|c| match c {
                    BashRepChunk::Literal(b) => b,
                    BashRepChunk::Match => Vec::new(),
                })
                .collect();
            return Ok(apply_literal_replace(val, lit, &rep, mode));
        }
        let pat = compile_pattern_bytes(
            lit,
            PatternOpts {
                extended_glob: ext_glob,
                ..PatternOpts::of(&ctx.state.syntax_view(), nocase)
            },
        )
        .with_multibyte(active_str_indexing(ctx).is_utf8());
        return Ok(val.map_strings(|s| {
            pat.replace_with(s.as_bytes(), mode, |matched, out| {
                emit_bash_replace_template(&tmpl, matched, out);
            })
        }));
    }
    let raw_pat_bytes = crate::expand::bash_ops::expand_bash_trim_pattern(ctx, unit, pattern)?;
    let (eff_mode, pat_slice) = if ctx.state.core.options.dialect == osh_core::DialectId::Zsh {
        crate::expand::bash_ops::normalize_replace_anchors(mode, raw_pat_bytes.as_bytes())
    } else {
        (mode, raw_pat_bytes.as_bytes())
    };
    if is_bash && pat_slice.is_empty() && matches!(eff_mode, ReplaceMode::First | ReplaceMode::All)
    {
        return Ok(val);
    }
    let (has_b, has_m) = if ext_glob {
        has_backref_or_match_flag(pat_slice)
    } else {
        (false, false)
    };
    if has_b || has_m {
        return replace_with_backrefs(ctx, unit, val, pat_slice, replacement, eff_mode, nocase);
    }
    let patsub_amp = is_bash
        && ctx
            .state
            .get_bash_shopt("patsub_replacement")
            .unwrap_or(true);
    let rep_template = if patsub_amp {
        Some(build_bash_replace_template(ctx, unit, replacement)?)
    } else {
        None
    };
    let rep_bytes = if rep_template.is_some() {
        SmallBytes::empty()
    } else {
        expand_bash_replace_scalar(ctx, unit, replacement)?
    };
    let pat = compile_pattern_bytes(
        pat_slice,
        PatternOpts {
            extended_glob: ext_glob,
            ..PatternOpts::of(&ctx.state.syntax_view(), nocase)
        },
    )
    .with_multibyte(active_str_indexing(ctx).is_utf8());
    if let Some(ref tmpl) = rep_template {
        return Ok(val.map_strings(|s| {
            pat.replace_with(s.as_bytes(), eff_mode, |matched, out| {
                emit_bash_replace_template(tmpl, matched, out);
            })
        }));
    }
    if matches!(eff_mode, ReplaceMode::Whole)
        && rep_bytes.is_empty()
        && let ParamVal::Array(elems) = val
    {
        return Ok(ParamVal::Array(
            elems
                .into_iter()
                .filter(|s| !pat.is_match(s.as_bytes()))
                .collect(),
        ));
    }
    if eff_mode == ReplaceMode::First
        && let Some(nth) = eval_match_index(ctx, unit, flags)?
        && nth > 1
    {
        let mut seen = 0;
        return Ok(val.map_strings(|s| {
            seen = 0;
            pat.replace_with(s.as_bytes(), ReplaceMode::All, |matched, out| {
                seen += 1;
                out.extend_from_slice(if seen == nth {
                    rep_bytes.as_bytes()
                } else {
                    matched
                });
            })
        }));
    }
    if flags.substring {
        return Ok(val.map_strings(|s| {
            replace_shortest(s.as_bytes(), &pat, rep_bytes.as_bytes(), eff_mode)
        }));
    }
    Ok(val.map_strings(|s| pat.replace(s.as_bytes(), rep_bytes.as_bytes(), eff_mode)))
}

fn apply_literal_replace(val: ParamVal, needle: &[u8], rep: &[u8], mode: ReplaceMode) -> ParamVal {
    if matches!(mode, ReplaceMode::Whole)
        && rep.is_empty()
        && let ParamVal::Array(elems) = val
    {
        return ParamVal::Array(
            elems
                .into_iter()
                .filter(|s| s.as_bytes() != needle)
                .collect(),
        );
    }
    val.map_strings(|s| replace_literal_bytes(&s, needle, rep, mode))
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.len() == 1 {
        let target = needle[0];
        haystack.iter().position(|&b| b == target)
    } else {
        haystack.windows(needle.len()).position(|w| w == needle)
    }
}

fn replace_literal_bytes(
    src: &SmallBytes,
    needle: &[u8],
    rep: &[u8],
    mode: ReplaceMode,
) -> SmallBytes {
    let haystack = src.as_bytes();
    match mode {
        ReplaceMode::Prefix => match haystack.strip_prefix(needle) {
            Some(rest) => {
                let mut out = Vec::with_capacity(rep.len() + rest.len());
                out.extend_from_slice(rep);
                out.extend_from_slice(rest);
                SmallBytes::from(out)
            }
            None => src.clone(),
        },
        ReplaceMode::Suffix => match haystack.strip_suffix(needle) {
            Some(prefix) => {
                let mut out = Vec::with_capacity(prefix.len() + rep.len());
                out.extend_from_slice(prefix);
                out.extend_from_slice(rep);
                SmallBytes::from(out)
            }
            None => src.clone(),
        },
        ReplaceMode::Whole => {
            if haystack == needle {
                SmallBytes::from_slice(rep)
            } else {
                src.clone()
            }
        }
        ReplaceMode::First => match find_subslice(haystack, needle) {
            Some(pos) => {
                let mut out = Vec::with_capacity(haystack.len() - needle.len() + rep.len());
                out.extend_from_slice(&haystack[..pos]);
                out.extend_from_slice(rep);
                out.extend_from_slice(&haystack[pos + needle.len()..]);
                SmallBytes::from(out)
            }
            None => src.clone(),
        },
        ReplaceMode::All => {
            let Some(first) = find_subslice(haystack, needle) else {
                return src.clone();
            };
            let mut out = Vec::with_capacity(haystack.len());
            let mut cursor = 0usize;
            let mut pos = first;
            loop {
                out.extend_from_slice(&haystack[cursor..pos]);
                out.extend_from_slice(rep);
                cursor = pos + needle.len();
                match find_subslice(&haystack[cursor..], needle) {
                    Some(rel) => pos = cursor + rel,
                    None => {
                        out.extend_from_slice(&haystack[cursor..]);
                        break;
                    }
                }
            }
            SmallBytes::from(out)
        }
    }
}

enum BashRepChunk {
    Literal(Vec<u8>),
    Match,
}

fn push_bash_rep_unescaped(raw: &[u8], out: &mut Vec<BashRepChunk>) {
    let mut buf = Vec::new();
    let mut i = 0usize;
    while i < raw.len() {
        if raw[i] == b'\\' && i + 1 < raw.len() && matches!(raw[i + 1], b'&' | b'\\') {
            buf.push(raw[i + 1]);
            i += 2;
        } else if raw[i] == b'&' {
            if !buf.is_empty() {
                out.push(BashRepChunk::Literal(std::mem::take(&mut buf)));
            }
            out.push(BashRepChunk::Match);
            i += 1;
        } else {
            buf.push(raw[i]);
            i += 1;
        }
    }
    if !buf.is_empty() {
        out.push(BashRepChunk::Literal(buf));
    }
}

fn expand_bash_replace_tilde<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    lit: &[u8],
) -> Option<Vec<u8>> {
    if ctx.state.core.options.dialect != osh_core::DialectId::Bash || !lit.starts_with(b"~") {
        return None;
    }
    if lit.iter().position(|&b| b == b'/').unwrap_or(lit.len()) == 1 {
        let core = &ctx.state.core;
        let home = core
            .interner
            .lookup(b"HOME")
            .and_then(|s| core.scopes.get(s))
            .and_then(|slot| slot.value.as_ref())
            .map(|v| v.to_scalar_bytes(b' '))?;
        let mut out = home.as_bytes().to_vec();
        out.extend_from_slice(&lit[1..]);
        return Some(out);
    }
    None
}

fn expand_bash_replace_scalar<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    word_id: WordId,
) -> Result<SmallBytes, VmError> {
    if ctx.state.core.options.dialect == osh_core::DialectId::Bash
        && let Some((w, _)) = unit.word(word_id)
        && let [
            osh_hir::WordPart::Literal {
                bytes,
                quoted: false,
            },
        ] = w.parts.as_slice()
        && let Some(expanded) = expand_bash_replace_tilde(ctx, bytes.as_bytes())
    {
        return Ok(SmallBytes::from(expanded));
    }
    expand_word_scalar(ctx, unit, word_id)
}

fn build_bash_replace_template<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    word_id: WordId,
) -> Result<Vec<BashRepChunk>, VmError> {
    let word = unit
        .word(word_id)
        .ok_or_else(|| VmError::Runtime(format!("invalid word handle {word_id}")))?
        .0
        .clone();
    let mut chunks = Vec::new();
    let mut quals = Vec::new();
    for (idx, part) in word.parts.iter().enumerate() {
        match part {
            osh_hir::WordPart::Literal { bytes, quoted } => {
                if *quoted {
                    chunks.push(BashRepChunk::Literal(bytes.as_bytes().to_vec()));
                } else if idx == 0
                    && let Some(expanded) = expand_bash_replace_tilde(ctx, bytes.as_bytes())
                {
                    push_bash_rep_unescaped(&expanded, &mut chunks);
                } else {
                    push_bash_rep_unescaped(bytes.as_bytes(), &mut chunks);
                }
            }
            osh_hir::WordPart::DoubleQuoted(inner) => {
                let mut buf = Vec::new();
                for p in inner {
                    let frag = crate::expand::expand_part(ctx, unit, p, true, &mut quals)?;
                    crate::expand::append_fragment_scalar(&frag, b" ", &mut buf);
                }
                chunks.push(BashRepChunk::Literal(buf));
            }
            other => {
                let frag = crate::expand::expand_part(ctx, unit, other, false, &mut quals)?;
                let mut buf = Vec::new();
                crate::expand::append_fragment_scalar(&frag, b" ", &mut buf);
                push_bash_rep_unescaped(&buf, &mut chunks);
            }
        }
    }
    Ok(chunks)
}

fn emit_bash_replace_template(tmpl: &[BashRepChunk], matched: &[u8], out: &mut Vec<u8>) {
    for chunk in tmpl {
        match chunk {
            BashRepChunk::Literal(bytes) => out.extend_from_slice(bytes),
            BashRepChunk::Match => out.extend_from_slice(matched),
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "substring trim op threads pattern, raw pattern bytes, trim direction, flags, indexing, and capture flags"
)]
fn apply_substring_trim_op<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    val: ParamVal,
    pat: &CompiledPattern,
    pat_bytes: &[u8],
    side: TrimSide,
    longest: bool,
    flags: &ZshFlags,
    nth: usize,
    indexing: crate::expand::locale::StrIndexing,
    nocase: bool,
    set_b: bool,
    set_m: bool,
) -> Result<ParamVal, VmError> {
    let report = flags.report;
    let reports_position = report.begin || report.end || report.length;
    let utf8 = indexing.is_utf8();

    let effective = if reports_position && matches!(val, ParamVal::Unset) {
        ParamVal::Scalar(SmallBytes::empty())
    } else {
        val
    };

    let mut trim_one = |s: SmallBytes| -> Result<SmallBytes, VmError> {
        let bytes = s.as_bytes();
        let found = find_trim_span(bytes, pat, side, longest, flags.substring, nth, utf8);
        if let Some((a, b)) = found
            && (set_b || set_m)
        {
            record_trim_captures(ctx, bytes, a, b, pat_bytes, nocase, set_b, set_m)?;
        }
        let (start, end) = match found {
            Some(span) => span,
            None if matches!(side, TrimSide::Prefix) => (0, 0),
            None => (bytes.len(), bytes.len()),
        };
        let rest = || {
            let mut out = bytes[..start].to_vec();
            out.extend_from_slice(&bytes[end..]);
            SmallBytes::from(out)
        };
        let count = |slice: &[u8]| {
            if utf8 {
                crate::expand::locale::utf8_char_count(slice)
            } else {
                slice.len()
            }
        };
        let mut parts = Vec::new();
        if report.matched {
            parts.push(SmallBytes::from_slice(&bytes[start..end]));
        }
        if report.rest {
            parts.push(rest());
        }
        if reports_position {
            let (begin, length) = match found {
                Some(_) => (count(&bytes[..start]) + 1, count(&bytes[start..end])),
                None if matches!(side, TrimSide::Prefix) => (count(bytes) + 1, 0),
                None => (0, 0),
            };
            let reported = [
                (report.begin, begin),
                (report.end, begin + length),
                (report.length, length),
            ];
            parts.extend(
                reported
                    .into_iter()
                    .filter(|(wanted, _)| *wanted)
                    .map(|(_, n)| SmallBytes::from(n.to_string())),
            );
        }
        Ok(if parts.is_empty() {
            rest()
        } else {
            join_with_bytes(&parts, b" ")
        })
    };

    effective.try_map_strings(&mut trim_one)
}

fn find_trim_span(
    bytes: &[u8],
    pat: &CompiledPattern,
    side: TrimSide,
    longest: bool,
    substring: bool,
    nth: usize,
    utf8: bool,
) -> Option<(usize, usize)> {
    let pos_vec: Vec<usize> = if utf8 {
        crate::expand::locale::utf8_char_boundaries(bytes)
    } else {
        (0..=bytes.len()).collect()
    };
    let n = bytes.len();
    let target = nth.max(1);
    if !substring {
        return match side {
            TrimSide::Prefix => {
                if longest {
                    pos_vec
                        .iter()
                        .copied()
                        .rev()
                        .filter(|&e| pat.is_match(&bytes[..e]))
                        .nth(target - 1)
                        .map(|e| (0, e))
                } else {
                    pos_vec
                        .iter()
                        .copied()
                        .filter(|&e| pat.is_match(&bytes[..e]))
                        .nth(target - 1)
                        .map(|e| (0, e))
                }
            }
            TrimSide::Suffix => {
                if longest {
                    pos_vec
                        .iter()
                        .copied()
                        .filter(|&s| pat.is_match(&bytes[s..]))
                        .nth(target - 1)
                        .map(|s| (s, n))
                } else {
                    pos_vec
                        .iter()
                        .copied()
                        .rev()
                        .filter(|&s| pat.is_match(&bytes[s..]))
                        .nth(target - 1)
                        .map(|s| (s, n))
                }
            }
        };
    }
    let starts: Vec<usize> = match side {
        TrimSide::Prefix => pos_vec.clone(),
        TrimSide::Suffix => pos_vec.iter().copied().rev().collect(),
    };
    let mut seen = 0usize;
    let mut min_start = 0usize;
    let mut max_end = n;
    for start in starts {
        if matches!(side, TrimSide::Prefix) && start < min_start {
            continue;
        }
        if matches!(side, TrimSide::Suffix) && start > max_end {
            continue;
        }
        let end_opt = if longest {
            pos_vec
                .iter()
                .copied()
                .rev()
                .take_while(|&e| e >= start)
                .find(|&e| {
                    (!matches!(side, TrimSide::Suffix) || e <= max_end)
                        && pat.is_match(&bytes[start..e])
                })
        } else {
            pos_vec
                .iter()
                .copied()
                .skip_while(|&e| e < start)
                .find(|&e| {
                    (!matches!(side, TrimSide::Suffix) || e <= max_end)
                        && pat.is_match(&bytes[start..e])
                })
        };
        if let Some(end) = end_opt {
            seen += 1;
            if seen == target {
                return Some((start, end));
            }
            if matches!(side, TrimSide::Prefix) {
                min_start = if end > start { end } else { start + 1 };
            } else {
                max_end = start;
            }
        }
    }
    None
}

/// Shortest-match replacement for `${(S)var/pat/rep}` and `${(S)var//pat/rep}`.
fn replace_shortest(
    bytes: &[u8],
    pat: &CompiledPattern,
    rep: &[u8],
    mode: ReplaceMode,
) -> SmallBytes {
    let n = bytes.len();
    match mode {
        ReplaceMode::Prefix => {
            if let Some(end) = (0..=n).find(|&e| pat.is_match(&bytes[..e])) {
                let mut out = Vec::with_capacity(rep.len() + n - end);
                out.extend_from_slice(rep);
                out.extend_from_slice(&bytes[end..]);
                return SmallBytes::from(out);
            }
            SmallBytes::from_slice(bytes)
        }
        ReplaceMode::Suffix => {
            if let Some(start) = (0..=n).rev().find(|&s| pat.is_match(&bytes[s..])) {
                let mut out = Vec::with_capacity(start + rep.len());
                out.extend_from_slice(&bytes[..start]);
                out.extend_from_slice(rep);
                return SmallBytes::from(out);
            }
            SmallBytes::from_slice(bytes)
        }
        ReplaceMode::Whole => {
            if pat.is_match(bytes) {
                SmallBytes::from_slice(rep)
            } else {
                SmallBytes::from_slice(bytes)
            }
        }
        ReplaceMode::First => {
            for start in 0..=n {
                if let Some(end) = (start..=n).find(|&e| pat.is_match(&bytes[start..e])) {
                    let mut out = Vec::with_capacity(start + rep.len() + (n - end));
                    out.extend_from_slice(&bytes[..start]);
                    out.extend_from_slice(rep);
                    out.extend_from_slice(&bytes[end..]);
                    return SmallBytes::from(out);
                }
            }
            SmallBytes::from_slice(bytes)
        }
        ReplaceMode::All => {
            let mut out = Vec::with_capacity(n);
            let mut pos = 0usize;
            while pos <= n {
                if let Some(end) = (pos..=n).find(|&e| pat.is_match(&bytes[pos..e])) {
                    out.extend_from_slice(rep);
                    if end == pos {
                        if pos < n {
                            out.push(bytes[pos]);
                        }
                        pos += 1;
                    } else {
                        pos = end;
                    }
                } else if pos < n {
                    out.push(bytes[pos]);
                    pos += 1;
                } else {
                    break;
                }
            }
            SmallBytes::from(out)
        }
    }
}
