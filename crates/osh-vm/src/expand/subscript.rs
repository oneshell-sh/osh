//! Zsh subscript pattern flags (`[(i)pat]`, `[(I)pat]`, `[(r)pat]`, `[(R)pat]`,
//! `[(k)pat]`, `[(K)pat]`, and `e` exact match).

use osh_core::{ArrayBase, SmallBytes};
use osh_hir::{HirUnit, WordId, ZshParamFlag};
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::expand::zsh_flags::{ConsumedZshFlags, ParamVal};
use crate::expand::{expand_word_pattern, expand_word_scalar};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
enum SubFlagMode {
    /// `[(i)pat]`: first matching key (assoc) or index (array).
    FirstKey,
    /// `[(I)pat]`: all matching keys (assoc) or last matching index (array).
    AllKey,
    /// `[(r)pat]`: first matching value (assoc) or element (array).
    FirstVal,
    /// `[(R)pat]`: all matching values (assoc) or last matching element (array).
    AllVal,
    /// `[(k)pat]`: treat keys as patterns, return first matching value.
    FirstKeyPat,
    /// `[(K)pat]`: treat keys as patterns, return all matching values.
    AllKeyPat,
}

#[derive(Copy, Clone, Debug)]
struct ParsedSubFlags {
    mode: SubFlagMode,
    exact: bool,
}

/// Attempts to interpret a `Subscript::Key(word_id)` as a Zsh subscript flag expression
/// such as `[(R)loaded]`, `[(I)zle-*]`, `[(i)foo*]`, `[(r)bar]`, `[(k)abc]`, or `[(K)abc]`.
///
/// Returns `Ok(Some(result))` when subscript pattern flags matched, or `Ok(None)` when the
/// key should be treated as an ordinary subscript lookup.
pub(super) fn try_apply_pattern_subscript<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    val: &ParamVal,
    word_id: WordId,
    wants_keys: bool,
    wants_values: bool,
) -> Result<Option<ParamVal>, VmError> {
    let pat_word = expand_word_pattern(ctx, unit, word_id)?;
    let pat_bytes = pat_word.as_bytes();
    let Some((flags, pat_rest)) = parse_subscript_flag_prefix(pat_bytes) else {
        return Ok(None);
    };

    let scalar_word = expand_word_scalar(ctx, unit, word_id)?;
    let scalar_rest = strip_flag_prefix_scalar(scalar_word.as_bytes()).unwrap_or(pat_rest);

    let opts = PatternOpts {
        extended_glob: ctx.state.syntax.extended_glob,
        ksh_glob: ctx.state.syntax.ksh_glob,
        nocase: ctx.state.policy.glob_nocase,
    };
    let base = ctx.state.policy.array_base;

    let result = match val {
        ParamVal::Unset => ParamVal::Unset,
        ParamVal::Assoc(pairs) => apply_assoc_pattern_sub(
            pairs,
            flags,
            pat_rest,
            scalar_rest,
            opts,
            wants_keys,
            wants_values,
        ),
        ParamVal::Array(elems) => {
            apply_array_pattern_sub(elems, flags, pat_rest, scalar_rest, opts, base)
        }
        ParamVal::Scalar(s) => {
            let elems = [s.clone()];
            apply_array_pattern_sub(&elems, flags, pat_rest, scalar_rest, opts, base)
        }
    };
    Ok(Some(result))
}

fn apply_assoc_pattern_sub(
    pairs: &[(SmallBytes, SmallBytes)],
    flags: ParsedSubFlags,
    pat_rest: &[u8],
    scalar_rest: &[u8],
    opts: PatternOpts,
    wants_keys: bool,
    wants_values: bool,
) -> ParamVal {
    let compiled = (!flags.exact
        && !matches!(
            flags.mode,
            SubFlagMode::FirstKeyPat | SubFlagMode::AllKeyPat
        ))
    .then(|| compile_pattern_bytes(pat_rest, opts));
    let matches = |haystack: &[u8]| -> bool {
        if flags.exact {
            haystack == scalar_rest
        } else {
            compiled.as_ref().is_some_and(|pat| pat.is_match(haystack))
        }
    };

    match flags.mode {
        SubFlagMode::AllVal => {
            let matched: Vec<(SmallBytes, SmallBytes)> = pairs
                .iter()
                .filter(|(_, v)| matches(v.as_bytes()))
                .cloned()
                .collect();
            ParamVal::Assoc(matched)
        }
        SubFlagMode::FirstVal => {
            pairs
                .iter()
                .find(|(_, v)| matches(v.as_bytes()))
                .map_or(ParamVal::Unset, |(k, v)| {
                    if wants_keys && !wants_values {
                        ParamVal::Scalar(k.clone())
                    } else {
                        ParamVal::Scalar(v.clone())
                    }
                })
        }
        SubFlagMode::AllKey => {
            let matched: Vec<(SmallBytes, SmallBytes)> = pairs
                .iter()
                .filter(|(k, _)| matches(k.as_bytes()))
                .cloned()
                .collect();
            if wants_keys || wants_values {
                ParamVal::Assoc(matched)
            } else {
                ParamVal::Array(matched.into_iter().map(|(k, _)| k).collect())
            }
        }
        SubFlagMode::FirstKey => {
            pairs
                .iter()
                .find(|(k, _)| matches(k.as_bytes()))
                .map_or(ParamVal::Unset, |(k, v)| {
                    if wants_values && !wants_keys {
                        ParamVal::Scalar(v.clone())
                    } else {
                        ParamVal::Scalar(k.clone())
                    }
                })
        }
        SubFlagMode::AllKeyPat => {
            let matched: Vec<(SmallBytes, SmallBytes)> = pairs
                .iter()
                .filter(|(k, _)| {
                    if flags.exact {
                        k.as_bytes() == scalar_rest
                    } else {
                        compile_pattern_bytes(k.as_bytes(), opts).is_match(scalar_rest)
                    }
                })
                .cloned()
                .collect();
            ParamVal::Assoc(matched)
        }
        SubFlagMode::FirstKeyPat => pairs
            .iter()
            .find(|(k, _)| {
                if flags.exact {
                    k.as_bytes() == scalar_rest
                } else {
                    compile_pattern_bytes(k.as_bytes(), opts).is_match(scalar_rest)
                }
            })
            .map_or(ParamVal::Unset, |(k, v)| {
                if wants_keys && !wants_values {
                    ParamVal::Scalar(k.clone())
                } else {
                    ParamVal::Scalar(v.clone())
                }
            }),
    }
}

fn apply_array_pattern_sub(
    elems: &[SmallBytes],
    flags: ParsedSubFlags,
    pat_rest: &[u8],
    scalar_rest: &[u8],
    opts: PatternOpts,
    base: ArrayBase,
) -> ParamVal {
    let compiled = (!flags.exact
        && !matches!(
            flags.mode,
            SubFlagMode::FirstKeyPat | SubFlagMode::AllKeyPat
        ))
    .then(|| compile_pattern_bytes(pat_rest, opts));
    let matches = |haystack: &[u8]| -> bool {
        if flags.exact {
            haystack == scalar_rest
        } else {
            compiled.as_ref().is_some_and(|pat| pat.is_match(haystack))
        }
    };
    let offset = usize::from(base == ArrayBase::OneBased);

    match flags.mode {
        SubFlagMode::FirstKey => {
            let idx = elems
                .iter()
                .position(|e| matches(e.as_bytes()))
                .map_or(elems.len() + offset, |pos| pos + offset);
            ParamVal::Scalar(SmallBytes::from(idx.to_string()))
        }
        SubFlagMode::AllKey => {
            let idx: isize = elems
                .iter()
                .rposition(|e| matches(e.as_bytes()))
                .map_or(if base == ArrayBase::OneBased { 0 } else { -1 }, |pos| {
                    (pos + offset) as isize
                });
            ParamVal::Scalar(SmallBytes::from(idx.to_string()))
        }
        SubFlagMode::FirstVal => elems
            .iter()
            .find(|e| matches(e.as_bytes()))
            .map_or(ParamVal::Unset, |e| ParamVal::Scalar(e.clone())),
        SubFlagMode::AllVal => elems
            .iter()
            .rev()
            .find(|e| matches(e.as_bytes()))
            .map_or(ParamVal::Unset, |e| ParamVal::Scalar(e.clone())),
        SubFlagMode::FirstKeyPat => elems
            .iter()
            .find(|e| {
                if flags.exact {
                    e.as_bytes() == scalar_rest
                } else {
                    compile_pattern_bytes(e.as_bytes(), opts).is_match(scalar_rest)
                }
            })
            .map_or(ParamVal::Unset, |e| ParamVal::Scalar(e.clone())),
        SubFlagMode::AllKeyPat => {
            let matched: Vec<SmallBytes> = elems
                .iter()
                .filter(|e| {
                    if flags.exact {
                        e.as_bytes() == scalar_rest
                    } else {
                        compile_pattern_bytes(e.as_bytes(), opts).is_match(scalar_rest)
                    }
                })
                .cloned()
                .collect();
            ParamVal::Array(matched)
        }
    }
}

fn parse_subscript_flag_prefix(raw: &[u8]) -> Option<(ParsedSubFlags, &[u8])> {
    let close = find_sub_flag_close(raw)?;
    let flag_bytes = &raw[1..close];
    let mut mode: Option<SubFlagMode> = None;
    let mut exact = false;
    let mut i = 0usize;
    while i < flag_bytes.len() {
        let b = flag_bytes[i];
        i += 1;
        match b {
            b'i' => mode = Some(SubFlagMode::FirstKey),
            b'I' => mode = Some(SubFlagMode::AllKey),
            b'r' => mode = Some(SubFlagMode::FirstVal),
            b'R' => mode = Some(SubFlagMode::AllVal),
            b'k' => mode = Some(SubFlagMode::FirstKeyPat),
            b'K' => mode = Some(SubFlagMode::AllKeyPat),
            b'e' => exact = true,
            b'b' | b'n' | b's' => {
                // Skip delimited argument such as `b:2:` or `b.1.`.
                skip_delim_arg(flag_bytes, &mut i);
            }
            _ => {}
        }
    }
    let mode = mode?;
    Some((ParsedSubFlags { mode, exact }, &raw[close + 1..]))
}

fn strip_flag_prefix_scalar(raw: &[u8]) -> Option<&[u8]> {
    let close = find_sub_flag_close(raw)?;
    Some(&raw[close + 1..])
}

fn find_sub_flag_close(raw: &[u8]) -> Option<usize> {
    if raw.first() != Some(&b'(') {
        return None;
    }
    let mut i = 1usize;
    while i < raw.len() {
        let b = raw[i];
        if b == b')' {
            return Some(i);
        }
        i += 1;
        if matches!(b, b'b' | b'n' | b's') {
            skip_delim_arg(raw, &mut i);
        }
    }
    None
}

fn skip_delim_arg(raw: &[u8], pos: &mut usize) {
    let Some(&delim) = raw.get(*pos) else {
        return;
    };
    *pos += 1;
    let close = match delim {
        b'(' => b')',
        b'[' => b']',
        b'{' => b'}',
        b'<' => b'>',
        c => c,
    };
    while *pos < raw.len() && raw[*pos] != close {
        if raw[*pos] == b'\\' && *pos + 1 < raw.len() {
            *pos += 2;
        } else {
            *pos += 1;
        }
    }
    if *pos < raw.len() && raw[*pos] == close {
        *pos += 1;
    }
}

pub(super) fn param_val_len(val: &ParamVal) -> usize {
    match val {
        ParamVal::Unset => 0,
        ParamVal::Scalar(s) => match s.as_str() {
            Ok(t) => t.chars().count(),
            Err(_) => s.len(),
        },
        ParamVal::Array(v) => v.len(),
        ParamVal::Assoc(p) => p.len(),
    }
}

pub(super) fn apply_array_filter<W: OsWorld, B: BuiltinDispatcher<W>>(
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
    );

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
        Ok(ParamVal::Scalar(SmallBytes::from(
            param_val_len(&filtered).to_string(),
        )))
    } else {
        Ok(filtered)
    }
}
