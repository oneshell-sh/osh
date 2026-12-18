//! Prefix/suffix trim (`#`/`##`/`%`/`%%`) and pattern replacement (`/`/`//`) parameter operators,
//! including `(S)`, `(I:expr:)`, `(M)`, `(B)`, `(E)`, `(N)`, `(#b)`, and `(#m)` handling.

use osh_core::SmallBytes;
use osh_hir::{HirUnit, ReplaceMode, TrimSide, WordId, ZshParamFlag};
use osh_pattern::{CompiledPattern, PatternOpts, compile_pattern_bytes};
use osh_sys::OsWorld;

use crate::arith::coerce_scalar_to_arith;
use crate::error::VmError;
use crate::expand::param::backref::{
    has_backref_or_match_flag, record_trim_captures, replace_with_backrefs,
};
use crate::expand::param::ops::{has_raw_flag, try_literal_trim_pattern};
use crate::expand::param::slice_ops::{active_str_indexing, normalize_replace_anchors};
use crate::expand::subscript::apply_array_filter;
use crate::expand::zsh_flags::{ConsumedZshFlags, ParamVal, join_with_bytes};
use crate::expand::{expand_word_pattern, expand_word_scalar};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Extracts the inner arithmetic expression from a Zsh `(I:expr:)` flag, if present.
pub(crate) fn extract_index_flag_expr(flags: &[ZshParamFlag]) -> Option<&[u8]> {
    flags.iter().find_map(|f| match f {
        ZshParamFlag::Raw(r) => {
            let b = r.as_bytes();
            if b.first() != Some(&b'I') || b.len() < 3 {
                return None;
            }
            let close = match b[1] {
                b'(' => b')',
                b'[' => b']',
                b'{' => b'}',
                b'<' => b'>',
                c => c,
            };
            if b.last() == Some(&close) {
                Some(&b[2..b.len() - 1])
            } else {
                None
            }
        }
        _ => None,
    })
}

/// Evaluates `${var#pat}`, `${var##pat}`, `${var%pat}`, `${var%%pat}`, and `${arr:#pat}`.
#[expect(
    clippy::too_many_arguments,
    reason = "trim operator threads unit, value, direction, longest, pattern, flags, and consumed state"
)]
pub(super) fn apply_trim_op<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    val: ParamVal,
    side: TrimSide,
    longest: bool,
    pattern: WordId,
    zsh_flags: &[ZshParamFlag],
    consumed: &mut ConsumedZshFlags,
) -> Result<ParamVal, VmError> {
    let is_array_filter = matches!(side, TrimSide::Prefix)
        && zsh_flags
            .iter()
            .any(|f| matches!(f, ZshParamFlag::Raw(r) if r.as_bytes() == b":#"));
    if is_array_filter {
        return apply_array_filter(ctx, unit, val, pattern, zsh_flags, consumed);
    }
    let keep_matching = has_raw_flag(zsh_flags, b"M");
    let special_trim = has_raw_flag(zsh_flags, b"S")
        || has_raw_flag(zsh_flags, b"B")
        || has_raw_flag(zsh_flags, b"E")
        || has_raw_flag(zsh_flags, b"N")
        || extract_index_flag_expr(zsh_flags).is_some();
    let ext_glob = ctx.state.syntax.extended_glob || has_raw_flag(zsh_flags, b"*");
    if !special_trim
        && !ctx.state.policy.glob_nocase
        && let Some(lit) =
            try_literal_trim_pattern(unit, pattern, ext_glob, ctx.state.syntax.ksh_glob)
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
    let pat_bytes = expand_word_pattern(ctx, unit, pattern)?;
    let indexing = active_str_indexing(ctx);
    let (set_b, set_m) = if ext_glob {
        has_backref_or_match_flag(pat_bytes.as_bytes())
    } else {
        (false, false)
    };
    let pat = compile_pattern_bytes(
        pat_bytes.as_bytes(),
        PatternOpts {
            extended_glob: ext_glob,
            ksh_glob: ctx.state.syntax.ksh_glob,
            nocase: ctx.state.policy.glob_nocase,
        },
    )
    .with_multibyte(indexing.is_utf8());
    if special_trim || set_b || set_m {
        return apply_substring_trim_op(
            ctx,
            val,
            &pat,
            pat_bytes.as_bytes(),
            side,
            longest,
            zsh_flags,
            indexing,
            ctx.state.policy.glob_nocase,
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

/// Evaluates `${var/pat/rep}`, `${var//pat/rep}`, `${var/#pat/rep}`, and `${var/%pat/rep}`.
pub(super) fn apply_replace_op<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    val: ParamVal,
    mode: ReplaceMode,
    pattern: WordId,
    replacement: WordId,
    zsh_flags: &[ZshParamFlag],
) -> Result<ParamVal, VmError> {
    let ext_glob = ctx.state.syntax.extended_glob || has_raw_flag(zsh_flags, b"*");
    let raw_pat_bytes = expand_word_pattern(ctx, unit, pattern)?;
    let (eff_mode, pat_slice) = normalize_replace_anchors(mode, raw_pat_bytes.as_bytes());
    let (has_b, has_m) = if ext_glob {
        has_backref_or_match_flag(pat_slice)
    } else {
        (false, false)
    };
    if has_b || has_m {
        return replace_with_backrefs(
            ctx,
            unit,
            val,
            pat_slice,
            replacement,
            eff_mode,
            ctx.state.policy.glob_nocase,
        );
    }
    let patsub_amp = ctx.state.policy.dialect == osh_core::DialectId::Bash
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
        expand_word_scalar(ctx, unit, replacement)?
    };
    let pat = compile_pattern_bytes(
        pat_slice,
        PatternOpts {
            extended_glob: ext_glob,
            ksh_glob: ctx.state.syntax.ksh_glob,
            nocase: ctx.state.policy.glob_nocase,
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
    if has_raw_flag(zsh_flags, b"S") {
        return Ok(val.map_strings(|s| {
            replace_shortest(s.as_bytes(), &pat, rep_bytes.as_bytes(), eff_mode)
        }));
    }
    Ok(val.map_strings(|s| pat.replace(s.as_bytes(), rep_bytes.as_bytes(), eff_mode)))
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
    for part in &word.parts {
        match part {
            osh_hir::WordPart::Literal { bytes, quoted } => {
                if *quoted {
                    chunks.push(BashRepChunk::Literal(bytes.as_bytes().to_vec()));
                } else {
                    push_bash_rep_unescaped(bytes.as_bytes(), &mut chunks);
                }
            }
            osh_hir::WordPart::DoubleQuoted(inner) => {
                let mut buf = Vec::new();
                for p in inner {
                    let frag = crate::expand::expand_part(ctx, unit, p, true, &mut quals)?;
                    crate::expand::append_fragment_scalar(&frag, Some(b' '), &mut buf);
                }
                chunks.push(BashRepChunk::Literal(buf));
            }
            other => {
                let frag = crate::expand::expand_part(ctx, unit, other, false, &mut quals)?;
                let mut buf = Vec::new();
                crate::expand::append_fragment_scalar(&frag, Some(b' '), &mut buf);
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
    zsh_flags: &[ZshParamFlag],
    indexing: crate::expand::locale::StrIndexing,
    nocase: bool,
    set_b: bool,
    set_m: bool,
) -> Result<ParamVal, VmError> {
    let (flag_b, flag_e, flag_n) = (
        has_raw_flag(zsh_flags, b"B"),
        has_raw_flag(zsh_flags, b"E"),
        has_raw_flag(zsh_flags, b"N"),
    );
    let (flag_m, flag_s) = (has_raw_flag(zsh_flags, b"M"), has_raw_flag(zsh_flags, b"S"));
    let nth = match extract_index_flag_expr(zsh_flags) {
        Some(expr) => {
            let v = coerce_scalar_to_arith(ctx, expr, 0)?.to_int();
            if v <= 1 { 1 } else { v as usize }
        }
        None => 1,
    };
    let is_meta_report = flag_b || flag_e || flag_n;
    let utf8 = indexing.is_utf8();

    let effective = if is_meta_report && matches!(val, ParamVal::Unset) {
        ParamVal::Scalar(SmallBytes::empty())
    } else {
        val
    };

    let mut trim_one = |s: SmallBytes| -> Result<SmallBytes, VmError> {
        let bytes = s.as_bytes();
        let found = find_trim_span(bytes, pat, side, longest, flag_s, nth, utf8);
        if let Some((a, b)) = found
            && (set_b || set_m)
        {
            record_trim_captures(ctx, bytes, a, b, pat_bytes, nocase, set_b, set_m)?;
        }
        if is_meta_report {
            let Some((start_b, end_b)) = found else {
                let mut parts = Vec::new();
                let miss_len = if utf8 {
                    crate::expand::locale::utf8_char_count(bytes)
                } else {
                    bytes.len()
                };
                let miss_pos = if matches!(side, TrimSide::Prefix) {
                    (miss_len + 1).to_string()
                } else {
                    "0".to_owned()
                };
                if flag_b {
                    parts.push(SmallBytes::from(miss_pos.clone()));
                }
                if flag_e {
                    parts.push(SmallBytes::from(miss_pos));
                }
                if flag_n {
                    parts.push(SmallBytes::from("0"));
                }
                return Ok(join_with_bytes(&parts, b" "));
            };
            let (sc, ec) = if utf8 {
                let s_c = crate::expand::locale::utf8_char_count(&bytes[..start_b]);
                let m_c = crate::expand::locale::utf8_char_count(&bytes[start_b..end_b]);
                (s_c, s_c + m_c)
            } else {
                (start_b, end_b)
            };
            let mut parts = Vec::new();
            if flag_b {
                parts.push(SmallBytes::from((sc + 1).to_string()));
            }
            if flag_e {
                parts.push(SmallBytes::from((ec + 1).to_string()));
            }
            if flag_n {
                parts.push(SmallBytes::from((ec - sc).to_string()));
            }
            return Ok(join_with_bytes(&parts, b" "));
        }
        Ok(match found {
            Some((a, b)) if flag_m => SmallBytes::from_slice(&bytes[a..b]),
            Some((a, b)) => {
                let mut out = Vec::with_capacity(bytes.len() - (b - a));
                out.extend_from_slice(&bytes[..a]);
                out.extend_from_slice(&bytes[b..]);
                SmallBytes::from(out)
            }
            None if flag_m => SmallBytes::empty(),
            None => s,
        })
    };

    match effective {
        ParamVal::Unset => Ok(ParamVal::Unset),
        ParamVal::Scalar(s) => Ok(ParamVal::Scalar(trim_one(s)?)),
        ParamVal::Array(elems) => {
            let mut out = Vec::with_capacity(elems.len());
            for e in elems {
                out.push(trim_one(e)?);
            }
            Ok(ParamVal::Array(out))
        }
        ParamVal::Assoc(pairs) => {
            let mut out = Vec::with_capacity(pairs.len());
            for (k, v) in pairs {
                out.push((k, trim_one(v)?));
            }
            Ok(ParamVal::Assoc(out))
        }
    }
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
