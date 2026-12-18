//! Pattern-bounded range slices (`$s[(r)p1,(R)p2]`, `${a[(rb:N:)p,-1]}`) and counted array pattern search.

use osh_core::{ArrayBase, SmallBytes};
use osh_hir::{HirUnit, WordId, WordPart, ZshParamFlag};
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_sys::OsWorld;

use crate::arith::coerce_scalar_to_arith;
use crate::error::VmError;
use crate::expand::locale::utf8_char_boundaries;
use crate::expand::param::slice_ops::{StrIndexing, active_str_indexing};
use crate::expand::subscript::scalar::{
    append_subscript_pattern_part, find_scalar_pattern_span, is_bad_pattern, resolve_begin_forward,
    resolve_begin_reverse, resolve_slice_end_inclusive, resolve_slice_start,
};
use crate::expand::subscript::{ParsedSubFlags, SubFlagMode, parse_subscript_flag_prefix};
use crate::expand::zsh_flags::{ConsumedZshFlags, ParamVal};
use crate::expand::{append_fragment_scalar, expand_part, expand_word_pattern};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Splits `parts` at the first top-level unquoted `,` (respecting `(...)`, `[...]`, `{...}`),
/// returning `(lhs_parts, rhs_parts)` BEFORE parameter expansion so commas inside `$x` never split.
pub(super) fn split_parts_at_top_level_comma(
    parts: &[WordPart],
) -> Option<(Vec<WordPart>, Vec<WordPart>)> {
    let mut depth = 0usize;
    for (idx, part) in parts.iter().enumerate() {
        let WordPart::Literal {
            bytes,
            quoted: false,
        } = part
        else {
            continue;
        };
        let raw = bytes.as_bytes();
        let mut i = 0usize;
        while i < raw.len() {
            match raw[i] {
                b'\\' => i += 2,
                b'(' | b'[' | b'{' => {
                    depth += 1;
                    i += 1;
                }
                b')' | b']' | b'}' => {
                    depth = depth.saturating_sub(1);
                    i += 1;
                }
                b',' if depth == 0 => {
                    let mut lhs = parts[..idx].to_vec();
                    if i > 0 {
                        lhs.push(WordPart::Literal {
                            bytes: bytes.slice(..i),
                            quoted: false,
                        });
                    }
                    let mut rhs = Vec::new();
                    if i + 1 < raw.len() {
                        rhs.push(WordPart::Literal {
                            bytes: bytes.slice(i + 1..),
                            quoted: false,
                        });
                    }
                    rhs.extend_from_slice(&parts[idx + 1..]);
                    return Some((lhs, rhs));
                }
                _ => i += 1,
            }
        }
    }
    None
}

struct ExpandedRangeEndpoint {
    flags: Option<ParsedSubFlags>,
    pat: Vec<u8>,
    scalar: Vec<u8>,
}

fn expand_range_endpoint_parts<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    parts: &[WordPart],
) -> Result<ExpandedRangeEndpoint, VmError> {
    if let Some(WordPart::Literal {
        bytes: first_bytes,
        quoted: false,
    }) = parts.first()
        && first_bytes.as_bytes().starts_with(b"(")
        && let Some((flags, tail)) = parse_subscript_flag_prefix(first_bytes.as_bytes())
    {
        let mut scalar_buf = tail.to_vec();
        let mut qualifiers = Vec::new();
        for part in &parts[1..] {
            let frag = expand_part(ctx, unit, part, true, &mut qualifiers)?;
            append_fragment_scalar(&frag, Some(b' '), &mut scalar_buf);
        }
        let pat_buf = if flags.exact || flags.mode.is_none() {
            scalar_buf.clone()
        } else {
            let mut pb = tail.to_vec();
            let mut pquals = Vec::new();
            for part in &parts[1..] {
                append_subscript_pattern_part(ctx, unit, part, &mut pb, &mut pquals)?;
            }
            pb
        };
        return Ok(ExpandedRangeEndpoint {
            flags: Some(flags),
            pat: pat_buf,
            scalar: scalar_buf,
        });
    }
    let mut scalar_buf = Vec::new();
    let mut qualifiers = Vec::new();
    for part in parts {
        let frag = expand_part(ctx, unit, part, true, &mut qualifiers)?;
        append_fragment_scalar(&frag, Some(b' '), &mut scalar_buf);
    }
    Ok(ExpandedRangeEndpoint {
        flags: None,
        pat: scalar_buf.clone(),
        scalar: scalar_buf,
    })
}

fn eval_sub_begin_count<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    flags: &ParsedSubFlags,
) -> Result<(Option<i64>, usize), VmError> {
    let begin = match &flags.begin_expr {
        Some(expr) => Some(coerce_scalar_to_arith(ctx, expr.as_bytes(), 0)?.to_int()),
        None => None,
    };
    let count = match &flags.count_expr {
        Some(expr) => {
            let n = coerce_scalar_to_arith(ctx, expr.as_bytes(), 0)?.to_int();
            if n <= 1 { 1 } else { n as usize }
        }
        None => 1,
    };
    Ok((begin, count))
}

/// Evaluates a pattern-bounded range slice `[lhs,rhs]` on a scalar or array where at least one
/// endpoint carries pattern subscript flags (`(r)`, `(R)`, `(i)`, `(I)` with optional `b:`/`n:`/`e`).
pub(super) fn try_apply_pattern_range_parts<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    val: &ParamVal,
    lhs_parts: &[WordPart],
    rhs_parts: &[WordPart],
    opts: PatternOpts,
    base: ArrayBase,
) -> Result<Option<ParamVal>, VmError> {
    let ExpandedRangeEndpoint {
        flags: lhs_flags_opt,
        pat: lhs_pat,
        scalar: lhs_scalar,
    } = expand_range_endpoint_parts(ctx, unit, lhs_parts)?;
    let ExpandedRangeEndpoint {
        flags: rhs_flags_opt,
        pat: rhs_pat,
        scalar: rhs_scalar,
    } = expand_range_endpoint_parts(ctx, unit, rhs_parts)?;
    let lhs_has_mode = lhs_flags_opt.as_ref().is_some_and(ParsedSubFlags::has_mode);
    let rhs_has_mode = rhs_flags_opt.as_ref().is_some_and(ParsedSubFlags::has_mode);
    if !lhs_has_mode && !rhs_has_mode {
        return Ok(None);
    }
    let indexing = active_str_indexing(ctx);
    match val {
        ParamVal::Scalar(s) => {
            let bytes = s.as_bytes();
            let bounds: Vec<usize> = if indexing.is_utf8() {
                utf8_char_boundaries(bytes)
            } else {
                (0..=bytes.len()).collect()
            };
            let char_len = bounds.len() - 1;
            let start_ci = if let Some(flags) = lhs_flags_opt.as_ref().filter(|f| f.has_mode()) {
                let (begin, count) = eval_sub_begin_count(ctx, flags)?;
                let forward = matches!(
                    flags.mode,
                    Some(SubFlagMode::FirstKey | SubFlagMode::FirstVal | SubFlagMode::FirstKeyPat)
                );
                match find_scalar_pattern_span(
                    bytes,
                    forward,
                    flags.exact,
                    &lhs_pat,
                    &lhs_scalar,
                    opts,
                    begin,
                    count,
                    base,
                    indexing,
                ) {
                    Some((pos, _)) => pos,
                    None => {
                        if forward {
                            char_len
                        } else {
                            0
                        }
                    }
                }
            } else {
                let idx = coerce_scalar_to_arith(ctx, &lhs_scalar, 0)?.to_int();
                resolve_slice_start(idx, char_len, base)
            };
            let end_ci = if let Some(flags) = rhs_flags_opt.as_ref().filter(|f| f.has_mode()) {
                let (begin, count) = eval_sub_begin_count(ctx, flags)?;
                let forward = matches!(
                    flags.mode,
                    Some(SubFlagMode::FirstKey | SubFlagMode::FirstVal | SubFlagMode::FirstKeyPat)
                );
                match find_scalar_pattern_span(
                    bytes,
                    forward,
                    flags.exact,
                    &rhs_pat,
                    &rhs_scalar,
                    opts,
                    begin,
                    count,
                    base,
                    indexing,
                ) {
                    Some((_, end)) => end,
                    None => {
                        if forward {
                            char_len
                        } else {
                            0
                        }
                    }
                }
            } else {
                let idx = coerce_scalar_to_arith(ctx, &rhs_scalar, 0)?.to_int();
                resolve_slice_end_inclusive(idx, char_len, base)
            };
            if start_ci < end_ci && end_ci <= char_len {
                Ok(Some(ParamVal::Scalar(
                    s.slice(bounds[start_ci]..bounds[end_ci]),
                )))
            } else {
                Ok(Some(ParamVal::Scalar(SmallBytes::empty())))
            }
        }
        ParamVal::Array(elems) => {
            let len = elems.len();
            let start_i = if let Some(flags) = lhs_flags_opt.as_ref().filter(|f| f.has_mode()) {
                let (begin, count) = eval_sub_begin_count(ctx, flags)?;
                let forward = matches!(
                    flags.mode,
                    Some(SubFlagMode::FirstKey | SubFlagMode::FirstVal | SubFlagMode::FirstKeyPat)
                );
                match find_array_pattern_pos(
                    elems,
                    forward,
                    flags.exact,
                    &lhs_pat,
                    &lhs_scalar,
                    opts,
                    begin,
                    count,
                    base,
                    indexing,
                ) {
                    Some(pos) => pos,
                    None => {
                        if forward {
                            len
                        } else {
                            0
                        }
                    }
                }
            } else {
                let idx = coerce_scalar_to_arith(ctx, &lhs_scalar, 0)?.to_int();
                resolve_slice_start(idx, len, base)
            };
            let end_i = if let Some(flags) = rhs_flags_opt.as_ref().filter(|f| f.has_mode()) {
                let (begin, count) = eval_sub_begin_count(ctx, flags)?;
                let forward = matches!(
                    flags.mode,
                    Some(SubFlagMode::FirstKey | SubFlagMode::FirstVal | SubFlagMode::FirstKeyPat)
                );
                match find_array_pattern_pos(
                    elems,
                    forward,
                    flags.exact,
                    &rhs_pat,
                    &rhs_scalar,
                    opts,
                    begin,
                    count,
                    base,
                    indexing,
                ) {
                    Some(pos) => pos + 1,
                    None => {
                        if forward {
                            len
                        } else {
                            0
                        }
                    }
                }
            } else {
                let idx = coerce_scalar_to_arith(ctx, &rhs_scalar, 0)?.to_int();
                resolve_slice_end_inclusive(idx, len, base)
            };
            if start_i < end_i && end_i <= len {
                Ok(Some(ParamVal::Array(elems[start_i..end_i].to_vec())))
            } else {
                Ok(Some(ParamVal::Array(Vec::new())))
            }
        }
        _ => Ok(None),
    }
}

/// Finds the 0-based matching element index in `elems` honoring `b:N:` and `n:N:` count.
#[expect(
    clippy::too_many_arguments,
    reason = "array pattern search threads direction, exactness, pattern/scalar slices, options, begin, count, base, and indexing"
)]
pub(super) fn find_array_pattern_pos(
    elems: &[SmallBytes],
    forward: bool,
    exact: bool,
    pat_rest: &[u8],
    scalar_rest: &[u8],
    opts: PatternOpts,
    begin: Option<i64>,
    count: usize,
    base: ArrayBase,
    indexing: StrIndexing,
) -> Option<usize> {
    let bad_pat = !exact && is_bad_pattern(pat_rest);
    let compiled = (!exact && !bad_pat)
        .then(|| compile_pattern_bytes(pat_rest, opts).with_multibyte(indexing.is_utf8()));
    let matches = |haystack: &[u8]| -> bool {
        if exact {
            haystack == scalar_rest
        } else if bad_pat {
            false
        } else {
            compiled.as_ref().is_some_and(|pat| pat.is_match(haystack))
        }
    };
    let target = count.max(1);
    let mut seen = 0usize;
    if forward {
        let start = resolve_begin_forward(begin, elems.len(), base)?;
        for (rel, elem) in elems[start..].iter().enumerate() {
            if matches(elem.as_bytes()) {
                seen += 1;
                if seen == target {
                    return Some(start + rel);
                }
            }
        }
        None
    } else {
        let end = resolve_begin_reverse(begin, elems.len(), base)?;
        for pos in (0..=end).rev() {
            if matches(elems[pos].as_bytes()) {
                seen += 1;
                if seen == target {
                    return Some(pos);
                }
            }
        }
        None
    }
}

pub(crate) fn param_val_len(val: &ParamVal, indexing: StrIndexing) -> usize {
    match val {
        ParamVal::Unset => 0,
        ParamVal::Scalar(s) => {
            if indexing.is_utf8() {
                s.as_str().map_or_else(|_| s.len(), |t| t.chars().count())
            } else {
                s.len()
            }
        }
        ParamVal::Array(v) => v.len(),
        ParamVal::Assoc(p) => p.len(),
    }
}

pub(crate) fn apply_array_filter<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    mut val: ParamVal,
    pattern: WordId,
    zsh_flags: &[ZshParamFlag],
    consumed: &mut ConsumedZshFlags,
) -> Result<ParamVal, VmError> {
    let keep_matching = zsh_flags
        .iter()
        .any(|f| matches!(f, ZshParamFlag::Raw(r) if r.as_bytes() == b"M"));
    let count_result = zsh_flags
        .iter()
        .any(|f| matches!(f, ZshParamFlag::Raw(r) if r.as_bytes() == b"#"));
    let wants_keys = zsh_flags.iter().any(|f| matches!(f, ZshParamFlag::Keys));
    if wants_keys && let ParamVal::Assoc(pairs) = val {
        val = ParamVal::Array(pairs.into_iter().map(|(k, _)| k).collect());
        consumed.keys = true;
    }

    let pat_bytes = expand_word_pattern(ctx, unit, pattern)?;
    let pat = compile_pattern_bytes(
        pat_bytes.as_bytes(),
        PatternOpts {
            extended_glob: ctx.state.syntax.extended_glob,
            ksh_glob: ctx.state.syntax.ksh_glob,
            nocase: ctx.state.policy.glob_nocase,
        },
    )
    .with_multibyte(active_str_indexing(ctx).is_utf8());

    let filtered = match val {
        ParamVal::Unset => ParamVal::Unset,
        ParamVal::Scalar(s) => {
            if pat.is_match(s.as_bytes()) == keep_matching {
                ParamVal::Scalar(s)
            } else {
                ParamVal::Scalar(SmallBytes::empty())
            }
        }
        ParamVal::Array(elems) => ParamVal::Array(
            elems
                .into_iter()
                .filter(|e| pat.is_match(e.as_bytes()) == keep_matching)
                .collect(),
        ),
        ParamVal::Assoc(pairs) => ParamVal::Assoc(
            pairs
                .into_iter()
                .filter(|(_, v)| pat.is_match(v.as_bytes()) == keep_matching)
                .collect(),
        ),
    };

    if count_result {
        consumed.hash_count = true;
        let indexing = active_str_indexing(ctx);
        Ok(ParamVal::Scalar(SmallBytes::from(
            param_val_len(&filtered, indexing).to_string(),
        )))
    } else {
        Ok(filtered)
    }
}
