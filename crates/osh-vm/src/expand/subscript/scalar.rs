//! Scalar pattern subscript matching (`$str[(i)pat]`, `[(I)pat]`, `[(r)pat]`, `[(R)pat]`),
//! pattern-bounded range slices (`$str[(r)p1,(R)p2]`), and index/slice helpers.

use osh_core::{ArrayBase, SmallBytes};
use osh_hir::{HirUnit, WordPart, ZshGlobQualifier};
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_sys::OsWorld;

use crate::arith::coerce_scalar_to_arith;
use crate::error::VmError;
use crate::expand::glob_ifs::escape_pattern_bytes;
use crate::expand::param::slice_ops::StrIndexing;
use crate::expand::subscript::{ParsedSubFlags, SubFlagMode, parse_subscript_flag_prefix};
use crate::expand::zsh_flags::ParamVal;
use crate::expand::{append_fragment_pattern, append_fragment_scalar, expand_part};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Finds `(match_start, match_end)` in byte offsets for a scalar pattern subscript.
///
/// For `forward == true` (`(i)`/`(r)`): searches left-to-right starting at `start_pos`, returning
/// the first matching span (longest match at that start position, or exact substring match).
/// For `forward == false` (`(I)`/`(R)`): searches right-to-left starting at `start_pos`, returning
/// the last matching span.
#[expect(
    clippy::too_many_arguments,
    reason = "scalar pattern lookup threads direction, exactness, pattern/scalar slices, options, begin index, and array base"
)]
pub(super) fn find_scalar_pattern_span(
    bytes: &[u8],
    forward: bool,
    exact: bool,
    pat_rest: &[u8],
    scalar_rest: &[u8],
    opts: PatternOpts,
    begin: Option<i64>,
    base: ArrayBase,
) -> Option<(usize, usize)> {
    let n = bytes.len();
    if exact {
        if scalar_rest.is_empty() {
            return None;
        }
        if forward {
            let start_min = resolve_begin_forward(begin, n, base)?;
            let rel = bytes[start_min..]
                .windows(scalar_rest.len())
                .position(|w| w == scalar_rest)?;
            let s = start_min + rel;
            return Some((s, s + scalar_rest.len()));
        }
        let max_start = resolve_begin_reverse(begin, n, base)?;
        if max_start + 1 < scalar_rest.len() {
            return None;
        }
        let upper = (max_start + 1).min(n);
        let rel = bytes[..upper]
            .windows(scalar_rest.len())
            .rposition(|w| w == scalar_rest)?;
        return Some((rel, rel + scalar_rest.len()));
    }

    if is_bad_pattern(pat_rest) {
        return None;
    }
    let compiled = compile_pattern_bytes(pat_rest, opts);
    if forward {
        let start_min = resolve_begin_forward(begin, n, base)?;
        for s in start_min..=n {
            if let Some(e) = (s..=n).rev().find(|&e| compiled.is_match(&bytes[s..e])) {
                return Some((s, e));
            }
        }
        None
    } else {
        let max_start = resolve_begin_reverse(begin, n, base)?;
        for s in (0..=max_start.min(n)).rev() {
            if let Some(e) = (s..=n).rev().find(|&e| compiled.is_match(&bytes[s..e])) {
                return Some((s, e));
            }
        }
        None
    }
}

/// Evaluates a single-pattern subscript `[(i)/(I)/(r)/(R)pat]` on a scalar string.
#[expect(
    clippy::too_many_arguments,
    reason = "scalar pattern subscript takes mode, exact flag, pattern/scalar slices, options, begin index, and base"
)]
pub(super) fn apply_scalar_pattern_sub(
    s: &SmallBytes,
    mode: SubFlagMode,
    exact: bool,
    pat_rest: &[u8],
    scalar_rest: &[u8],
    opts: PatternOpts,
    begin: Option<i64>,
    base: ArrayBase,
) -> ParamVal {
    let bytes = s.as_bytes();
    let n = bytes.len();
    let offset = usize::from(base == ArrayBase::OneBased);
    let forward = matches!(
        mode,
        SubFlagMode::FirstKey | SubFlagMode::FirstVal | SubFlagMode::FirstKeyPat
    );
    let span = find_scalar_pattern_span(
        bytes,
        forward,
        exact,
        pat_rest,
        scalar_rest,
        opts,
        begin,
        base,
    );

    match mode {
        SubFlagMode::FirstKey => {
            let idx = span.map_or(n + offset, |(pos, _)| pos + offset);
            ParamVal::Scalar(SmallBytes::from(idx.to_string()))
        }
        SubFlagMode::AllKey => {
            let idx: isize = span.map_or(
                if base == ArrayBase::OneBased { 0 } else { -1 },
                |(pos, _)| (pos + offset) as isize,
            );
            ParamVal::Scalar(SmallBytes::from(idx.to_string()))
        }
        SubFlagMode::FirstVal | SubFlagMode::AllVal | SubFlagMode::FirstKeyPat => match span {
            Some((pos, _)) if pos < n => ParamVal::Scalar(s.slice(pos..pos + 1)),
            _ => ParamVal::Scalar(SmallBytes::empty()),
        },
        SubFlagMode::AllKeyPat => match span {
            Some((pos, _)) if pos < n => ParamVal::Scalar(s.slice(pos..pos + 1)),
            _ => ParamVal::Scalar(SmallBytes::empty()),
        },
    }
}

/// Resolves the 0-based inclusive start index for forward `(b:N:)` search.
/// Returns `None` if the start index is beyond the end of the slice.
pub(super) fn resolve_begin_forward(
    begin: Option<i64>,
    len: usize,
    base: ArrayBase,
) -> Option<usize> {
    let Some(b) = begin else {
        return Some(0);
    };
    let pos = if b < 0 {
        let dist = b.unsigned_abs() as usize;
        len.saturating_sub(dist)
    } else {
        match base {
            ArrayBase::ZeroBased => b as usize,
            ArrayBase::OneBased => (b.saturating_sub(1)) as usize,
        }
    };
    (pos < len).then_some(pos)
}

/// Resolves the 0-based inclusive upper-bound index for reverse `(b:N:)` search.
/// Returns `None` if the bound is before index 0.
pub(super) fn resolve_begin_reverse(
    begin: Option<i64>,
    len: usize,
    base: ArrayBase,
) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let Some(b) = begin else {
        return Some(len - 1);
    };
    if b < 0 {
        let dist = b.unsigned_abs() as usize;
        len.checked_sub(dist)
    } else {
        let pos = match base {
            ArrayBase::ZeroBased => b as usize,
            ArrayBase::OneBased => {
                if b == 0 {
                    return None;
                }
                (b - 1) as usize
            }
        };
        Some(pos.min(len - 1))
    }
}

/// Returns `true` when `pat` contains an unclosed `[` bracket expression (bad pattern in Zsh).
pub(super) fn is_bad_pattern(pat: &[u8]) -> bool {
    let mut i = 0usize;
    while i < pat.len() {
        if pat[i] == b'\\' {
            i += 2;
            continue;
        }
        if pat[i] == b'[' {
            let mut j = i + 1;
            if j < pat.len() && matches!(pat[j], b'^' | b'!') {
                j += 1;
            }
            if j < pat.len() && pat[j] == b']' {
                j += 1;
            }
            let mut closed = false;
            while j < pat.len() {
                if pat[j] == b'[' && pat.get(j + 1) == Some(&b':') {
                    if let Some(rel) = pat[j + 2..].windows(2).position(|w| w == b":]") {
                        j += 2 + rel + 2;
                        continue;
                    }
                    return true;
                }
                if pat[j] == b']' {
                    closed = true;
                    i = j + 1;
                    break;
                }
                j += 1;
            }
            if !closed {
                return true;
            }
            continue;
        }
        i += 1;
    }
    false
}

pub(super) fn append_subscript_pattern_part<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    part: &WordPart,
    out: &mut Vec<u8>,
    quals: &mut Vec<ZshGlobQualifier>,
) -> Result<(), VmError> {
    match part {
        WordPart::Param(_) | WordPart::CmdSubst { .. } | WordPart::Arith(_) => {
            let frag = expand_part(ctx, unit, part, false, quals)?;
            append_fragment_scalar(&frag, Some(b' '), out);
        }
        WordPart::Literal {
            bytes,
            quoted: true,
        } => {
            escape_pattern_bytes(bytes.as_bytes(), out);
        }
        WordPart::DoubleQuoted(_) => {
            let frag = expand_part(ctx, unit, part, false, quals)?;
            let mut raw = Vec::new();
            append_fragment_scalar(&frag, Some(b' '), &mut raw);
            escape_pattern_bytes(&raw, out);
        }
        other => {
            let frag = expand_part(ctx, unit, other, false, quals)?;
            append_fragment_pattern(&frag, out);
        }
    }
    Ok(())
}

pub(super) fn find_top_level_comma(bytes: &[u8]) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'(' | b'[' | b'{' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' | b'}' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b',' if depth == 0 => return Some(i),
            _ => i += 1,
        }
    }
    None
}

#[expect(
    clippy::too_many_arguments,
    reason = "pattern range slice evaluates both endpoints against val with pattern options and base"
)]
pub(super) fn try_apply_pattern_range_slice<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    val: &ParamVal,
    lhs_flags: &ParsedSubFlags,
    pat_rest: &[u8],
    scalar_rest: &[u8],
    comma: usize,
    opts: PatternOpts,
    base: ArrayBase,
) -> Result<Option<ParamVal>, VmError> {
    let ParamVal::Scalar(s) = val else {
        return Ok(None);
    };
    let lhs_pat = &pat_rest[..comma.min(pat_rest.len())];
    let lhs_scalar = &scalar_rest[..comma];
    let rhs_raw = &scalar_rest[comma + 1..];
    let Some((rhs_flags, rhs_tail)) = parse_subscript_flag_prefix(rhs_raw) else {
        return Ok(None);
    };
    let Some(rhs_mode) = rhs_flags.mode else {
        return Ok(None);
    };
    let lhs_begin = match &lhs_flags.begin_expr {
        Some(expr) => Some(coerce_scalar_to_arith(ctx, expr.as_bytes(), 0)?.to_int()),
        None => None,
    };
    let rhs_begin = match &rhs_flags.begin_expr {
        Some(expr) => Some(coerce_scalar_to_arith(ctx, expr.as_bytes(), 0)?.to_int()),
        None => None,
    };
    let lhs_forward = matches!(
        lhs_flags.mode,
        Some(SubFlagMode::FirstKey | SubFlagMode::FirstVal | SubFlagMode::FirstKeyPat)
    );
    let rhs_forward = matches!(
        rhs_mode,
        SubFlagMode::FirstKey | SubFlagMode::FirstVal | SubFlagMode::FirstKeyPat
    );
    let lhs_span = find_scalar_pattern_span(
        s.as_bytes(),
        lhs_forward,
        lhs_flags.exact,
        lhs_pat,
        lhs_scalar,
        opts,
        lhs_begin,
        base,
    );
    let rhs_span = find_scalar_pattern_span(
        s.as_bytes(),
        rhs_forward,
        rhs_flags.exact,
        rhs_tail,
        rhs_tail,
        opts,
        rhs_begin,
        base,
    );
    let (Some((start, _)), Some((_, end))) = (lhs_span, rhs_span) else {
        return Ok(Some(ParamVal::Scalar(SmallBytes::empty())));
    };
    if start < end && end <= s.len() {
        Ok(Some(ParamVal::Scalar(s.slice(start..end))))
    } else {
        Ok(Some(ParamVal::Scalar(SmallBytes::empty())))
    }
}

pub(crate) fn index_param_val(
    val: ParamVal,
    idx: i64,
    base: ArrayBase,
    indexing: StrIndexing,
) -> ParamVal {
    match val {
        ParamVal::Unset => ParamVal::Unset,
        ParamVal::Scalar(s) => {
            if indexing.is_utf8()
                && let Ok(text) = s.as_str()
            {
                let offsets: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
                let Some(pos) = resolve_pos(idx, offsets.len(), base) else {
                    return ParamVal::Unset;
                };
                let b_start = offsets[pos];
                let b_end = offsets.get(pos + 1).copied().unwrap_or(text.len());
                return ParamVal::Scalar(s.slice(b_start..b_end));
            }
            resolve_pos(idx, s.len(), base)
                .and_then(|pos| s.try_slice(pos..pos + 1))
                .map_or(ParamVal::Unset, ParamVal::Scalar)
        }
        ParamVal::Array(v) => resolve_pos(idx, v.len(), base)
            .and_then(|pos| v.get(pos).cloned())
            .map_or(ParamVal::Unset, ParamVal::Scalar),
        ParamVal::Assoc(pairs) => {
            let key = SmallBytes::from(idx.to_string());
            pairs
                .into_iter()
                .find(|(k, _)| *k == key)
                .map_or(ParamVal::Unset, |(_, v)| ParamVal::Scalar(v))
        }
    }
}

pub(crate) fn resolve_pos(idx: i64, len: usize, base: ArrayBase) -> Option<usize> {
    if len == 0 {
        return None;
    }
    if idx < 0 {
        let dist = usize::try_from(idx.unsigned_abs()).ok()?;
        len.checked_sub(dist)
    } else {
        let pos = match base {
            ArrayBase::ZeroBased => usize::try_from(idx).ok()?,
            ArrayBase::OneBased => {
                if idx == 0 {
                    return None;
                }
                usize::try_from(idx - 1).ok()?
            }
        };
        (pos < len).then_some(pos)
    }
}

pub(crate) fn slice_param_val(
    val: ParamVal,
    start: i64,
    end: Option<i64>,
    base: ArrayBase,
    indexing: StrIndexing,
) -> ParamVal {
    match val {
        ParamVal::Unset => ParamVal::Unset,
        ParamVal::Scalar(s) => {
            if indexing.is_utf8()
                && let Ok(text) = s.as_str()
            {
                let offsets: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
                let len = offsets.len();
                if len == 0 {
                    return ParamVal::Scalar(SmallBytes::empty());
                }
                let sp = resolve_slice_start(start, len, base);
                let ep = match end {
                    Some(e) => resolve_slice_end_inclusive(e, len, base),
                    None => len,
                };
                if sp < ep && ep <= len {
                    let b_start = offsets[sp];
                    let b_end = if ep >= len { text.len() } else { offsets[ep] };
                    return ParamVal::Scalar(s.slice(b_start..b_end));
                }
                return ParamVal::Scalar(SmallBytes::empty());
            }
            let len = s.len();
            if len == 0 {
                return ParamVal::Scalar(SmallBytes::empty());
            }
            let sp = resolve_slice_start(start, len, base);
            let ep = match end {
                Some(e) => resolve_slice_end_inclusive(e, len, base),
                None => len,
            };
            if sp < ep && ep <= len {
                ParamVal::Scalar(s.slice(sp..ep))
            } else {
                ParamVal::Scalar(SmallBytes::empty())
            }
        }
        ParamVal::Array(v) => {
            let len = v.len();
            if len == 0 {
                return ParamVal::Array(Vec::new());
            }
            let sp = resolve_slice_start(start, len, base);
            let ep = match end {
                Some(e) => resolve_slice_end_inclusive(e, len, base),
                None => len,
            };
            if sp < ep && ep <= len {
                ParamVal::Array(v[sp..ep].to_vec())
            } else {
                ParamVal::Array(Vec::new())
            }
        }
        ParamVal::Assoc(_) => ParamVal::Array(Vec::new()),
    }
}

fn resolve_slice_start(idx: i64, len: usize, base: ArrayBase) -> usize {
    if idx < 0 {
        let dist = usize::try_from(idx.unsigned_abs()).unwrap_or(len);
        len.saturating_sub(dist)
    } else {
        match base {
            ArrayBase::ZeroBased => usize::try_from(idx).unwrap_or(len).min(len),
            ArrayBase::OneBased => usize::try_from(idx.saturating_sub(1)).unwrap_or(0).min(len),
        }
    }
}

fn resolve_slice_end_inclusive(idx: i64, len: usize, base: ArrayBase) -> usize {
    if idx < 0 {
        let dist = usize::try_from(idx.unsigned_abs()).unwrap_or(len + 1);
        len.saturating_add(1).saturating_sub(dist).min(len)
    } else {
        match base {
            ArrayBase::ZeroBased => usize::try_from(idx.saturating_add(1))
                .unwrap_or(len)
                .min(len),
            ArrayBase::OneBased => usize::try_from(idx).unwrap_or(0).min(len),
        }
    }
}

pub(super) fn split_scalar_sub_words<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    input: &[u8],
    flags: &ParsedSubFlags,
) -> Vec<SmallBytes> {
    if let Some(raw_sep) = &flags.sep {
        let sep_sb = if flags.print_escapes {
            crate::expand::param::quote_ops::zsh_decode_g_flag(raw_sep.as_bytes(), b"g::")
        } else {
            raw_sep.clone()
        };
        let sep = sep_sb.as_bytes();
        if sep.is_empty() {
            return if input.is_empty() {
                Vec::new()
            } else {
                vec![SmallBytes::from_slice(input)]
            };
        }
        let mut out = Vec::new();
        let mut start = 0usize;
        while start <= input.len() {
            if let Some(rel) = input[start..].windows(sep.len()).position(|w| w == sep) {
                if rel > 0 {
                    out.push(SmallBytes::from_slice(&input[start..start + rel]));
                }
                start += rel + sep.len();
            } else {
                if start < input.len() {
                    out.push(SmallBytes::from_slice(&input[start..]));
                }
                break;
            }
        }
        return out;
    }
    let ifs = crate::expand::glob_ifs::read_ifs(ctx);
    let ifs_bytes = ifs.as_bytes();
    if ifs_bytes.is_empty() {
        return if input.is_empty() {
            Vec::new()
        } else {
            vec![SmallBytes::from_slice(input)]
        };
    }
    input
        .split(|b| ifs_bytes.contains(b))
        .filter(|piece| !piece.is_empty())
        .map(SmallBytes::from_slice)
        .collect()
}
