//! Zsh subscript pattern flags (`[(i)pat]`, `[(I)pat]`, `[(r)pat]`, `[(R)pat]`,
//! `[(k)pat]`, `[(K)pat]`, `b:N:` begin index, and `e` exact match).

mod scalar;

use osh_core::{ArrayBase, SmallBytes};
use osh_hir::{HirUnit, WordId, WordPart, ZshParamFlag};
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_sys::OsWorld;

use crate::arith::coerce_scalar_to_arith;
use crate::error::VmError;
use crate::expand::param::slice_ops::{StrIndexing, active_str_indexing};
pub(crate) use crate::expand::subscript::scalar::{index_param_val, resolve_pos, slice_param_val};
use crate::expand::zsh_flags::{ConsumedZshFlags, ParamVal};
use crate::expand::{append_fragment_scalar, expand_part, expand_word_pattern, expand_word_scalar};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(super) enum SubFlagMode {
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

#[derive(Clone, Debug)]
pub(super) struct ParsedSubFlags {
    pub(super) mode: Option<SubFlagMode>,
    pub(super) exact: bool,
    pub(super) begin_expr: Option<SmallBytes>,
    pub(super) word_split: bool,
    pub(super) print_escapes: bool,
    pub(super) sep: Option<SmallBytes>,
}

impl ParsedSubFlags {
    #[inline]
    pub(super) const fn has_mode(&self) -> bool {
        self.mode.is_some()
    }
}

/// Strips a leading exact-only Zsh subscript flag prefix (such as `(e)`) from a raw key slice.
#[must_use]
pub(crate) fn strip_exact_subscript_flag_bytes(raw: &[u8]) -> &[u8] {
    match parse_subscript_flag_prefix(raw) {
        Some((flags, rest)) if flags.mode.is_none() => rest,
        _ => raw,
    }
}

/// Expands a subscript word, separating any leading unquoted Zsh subscript flags `(...)` from
/// the scalar key payload.
///
/// Only an unquoted leading literal starting with `(` can introduce subscript flags, so a
/// variable expansion `$k` whose value happens to start with `(e)` is treated literally.
pub(super) fn expand_subscript_key_word<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    word_id: WordId,
) -> Result<(Option<ParsedSubFlags>, SmallBytes), VmError> {
    let word = &unit
        .word(word_id)
        .ok_or_else(|| VmError::Runtime(format!("invalid word handle {word_id}")))?
        .0;

    if let Some(WordPart::Literal {
        bytes,
        quoted: false,
    }) = word.parts.first()
        && bytes.as_bytes().starts_with(b"(")
    {
        if let Some((flags, tail)) = parse_subscript_flag_prefix(bytes.as_bytes()) {
            let mut buf = tail.to_vec();
            let mut qualifiers = Vec::new();
            for part in &word.parts[1..] {
                let frag = expand_part(ctx, unit, part, true, &mut qualifiers)?;
                append_fragment_scalar(&frag, Some(b' '), &mut buf);
            }
            return Ok((Some(flags), SmallBytes::from(buf)));
        }
        if !bytes.as_bytes().contains(&b')') {
            let full = expand_word_scalar(ctx, unit, word_id)?;
            if let Some((flags, rest)) = parse_subscript_flag_prefix(full.as_bytes()) {
                return Ok((Some(flags), SmallBytes::from_slice(rest)));
            }
            return Ok((None, full));
        }
    }

    Ok((None, expand_word_scalar(ctx, unit, word_id)?))
}

/// Expands an associative-array subscript word into its literal lookup/assignment key,
/// stripping exact-only subscript flags such as `(e)`.
pub(crate) fn expand_assoc_key_word<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    word_id: WordId,
) -> Result<SmallBytes, VmError> {
    let (flags, key) = expand_subscript_key_word(ctx, unit, word_id)?;
    if flags.as_ref().is_none_or(|f| f.mode.is_none()) {
        Ok(key)
    } else {
        expand_word_scalar(ctx, unit, word_id)
    }
}

/// Attempts to interpret a `Subscript::Key(word_id)` as a Zsh subscript flag expression
/// such as `[(R)loaded]`, `[(I)zle-*]`, `[(i)foo*]`, `[(r)bar]`, `[(k)abc]`, `[(K)abc]`,
/// or `[(e)key]`.
///
/// Returns `Ok(Some(result))` when subscript flags matched, or `Ok(None)` when the
/// key should be treated as an ordinary subscript lookup.
pub(super) fn try_apply_pattern_subscript<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    val: &ParamVal,
    word_id: WordId,
    wants_keys: bool,
    wants_values: bool,
) -> Result<Option<ParamVal>, VmError> {
    let word = &unit
        .word(word_id)
        .ok_or_else(|| VmError::Runtime(format!("invalid word handle {word_id}")))?
        .0;

    let Some(WordPart::Literal {
        bytes: first_bytes,
        quoted: false,
    }) = word.parts.first()
    else {
        return Ok(None);
    };
    if !first_bytes.as_bytes().starts_with(b"(") {
        return Ok(None);
    }

    let (flags, pat_rest_owned, scalar_rest_owned) =
        if let Some((flags, tail)) = parse_subscript_flag_prefix(first_bytes.as_bytes()) {
            let mut scalar_buf = tail.to_vec();
            let mut qualifiers = Vec::new();
            for part in &word.parts[1..] {
                let frag = expand_part(ctx, unit, part, true, &mut qualifiers)?;
                append_fragment_scalar(&frag, Some(b' '), &mut scalar_buf);
            }
            let pat_buf = if flags.exact || flags.mode.is_none() {
                scalar_buf.clone()
            } else {
                let mut pb = tail.to_vec();
                let mut pquals = Vec::new();
                for part in &word.parts[1..] {
                    scalar::append_subscript_pattern_part(ctx, unit, part, &mut pb, &mut pquals)?;
                }
                pb
            };
            (flags, pat_buf, scalar_buf)
        } else {
            let pat_word = expand_word_pattern(ctx, unit, word_id)?;
            let Some((flags, pat_rest)) = parse_subscript_flag_prefix(pat_word.as_bytes()) else {
                return Ok(None);
            };
            let scalar_word = expand_word_scalar(ctx, unit, word_id)?;
            let scalar_rest = strip_flag_prefix_scalar(scalar_word.as_bytes()).unwrap_or(pat_rest);
            (flags, pat_rest.to_vec(), scalar_rest.to_vec())
        };

    // Zsh `(w)` / `(s:sep:)` / `(p)` scalar word-splitting subscript (`${s[(pws:\0:)1]}`).
    if flags.word_split
        && let ParamVal::Scalar(s) = val
    {
        let words = scalar::split_scalar_sub_words(ctx, s.as_bytes(), &flags);
        let base = ctx.state.policy.array_base;
        if let Some(mode) = flags.mode {
            let opts = PatternOpts {
                extended_glob: ctx.state.syntax.extended_glob,
                ksh_glob: ctx.state.syntax.ksh_glob,
                nocase: ctx.state.policy.glob_nocase,
            };
            let begin = match &flags.begin_expr {
                Some(expr) => Some(coerce_scalar_to_arith(ctx, expr.as_bytes(), 0)?.to_int()),
                None => None,
            };
            return Ok(Some(apply_array_pattern_sub(
                &words,
                mode,
                flags.exact,
                &pat_rest_owned,
                &scalar_rest_owned,
                opts,
                begin,
                base,
            )));
        }
        if scalar::find_top_level_comma(&scalar_rest_owned).is_none() {
            let idx = coerce_scalar_to_arith(ctx, &scalar_rest_owned, 0)?.to_int();
            return Ok(Some(index_param_val(
                ParamVal::Array(words),
                idx,
                base,
                active_str_indexing(ctx),
            )));
        }
    }

    // Check for pattern-bounded range slice like `$string[(r)b?r,(R)b?r]`.
    if !matches!(val, ParamVal::Assoc(_))
        && let Some(comma) = scalar::find_top_level_comma(&scalar_rest_owned)
        && flags.mode.is_some()
    {
        let opts = PatternOpts {
            extended_glob: ctx.state.syntax.extended_glob,
            ksh_glob: ctx.state.syntax.ksh_glob,
            nocase: ctx.state.policy.glob_nocase,
        };
        let base = ctx.state.policy.array_base;
        if let Some(sliced) = scalar::try_apply_pattern_range_slice(
            ctx,
            val,
            &flags,
            &pat_rest_owned,
            &scalar_rest_owned,
            comma,
            opts,
            base,
        )? {
            return Ok(Some(sliced));
        }
    }

    let Some(mode) = flags.mode else {
        return Ok(match val {
            ParamVal::Unset => Some(ParamVal::Unset),
            ParamVal::Assoc(pairs) => {
                let hit = pairs
                    .iter()
                    .find(|(k, _)| k.as_bytes() == scalar_rest_owned.as_slice())
                    .map_or(ParamVal::Unset, |(k, v)| {
                        if wants_keys && !wants_values {
                            ParamVal::Scalar(k.clone())
                        } else {
                            ParamVal::Scalar(v.clone())
                        }
                    });
                Some(hit)
            }
            ParamVal::Array(_) | ParamVal::Scalar(_) => None,
        });
    };

    let opts = PatternOpts {
        extended_glob: ctx.state.syntax.extended_glob,
        ksh_glob: ctx.state.syntax.ksh_glob,
        nocase: ctx.state.policy.glob_nocase,
    };
    let base = ctx.state.policy.array_base;

    let begin = match &flags.begin_expr {
        Some(expr) => Some(coerce_scalar_to_arith(ctx, expr.as_bytes(), 0)?.to_int()),
        None => None,
    };

    let result = match val {
        ParamVal::Unset => ParamVal::Unset,
        ParamVal::Assoc(pairs) => apply_assoc_pattern_sub(
            pairs,
            mode,
            flags.exact,
            &pat_rest_owned,
            &scalar_rest_owned,
            opts,
            wants_keys,
            wants_values,
        ),
        ParamVal::Array(elems) => apply_array_pattern_sub(
            elems,
            mode,
            flags.exact,
            &pat_rest_owned,
            &scalar_rest_owned,
            opts,
            begin,
            base,
        ),
        ParamVal::Scalar(s) => scalar::apply_scalar_pattern_sub(
            s,
            mode,
            flags.exact,
            &pat_rest_owned,
            &scalar_rest_owned,
            opts,
            begin,
            base,
        ),
    };
    Ok(Some(result))
}

#[expect(
    clippy::too_many_arguments,
    reason = "assoc pattern matching keeps pattern, scalar, options, and flag projection explicit"
)]
fn apply_assoc_pattern_sub(
    pairs: &[(SmallBytes, SmallBytes)],
    mode: SubFlagMode,
    exact: bool,
    pat_rest: &[u8],
    scalar_rest: &[u8],
    opts: PatternOpts,
    wants_keys: bool,
    wants_values: bool,
) -> ParamVal {
    let bad_pat = !exact
        && !matches!(mode, SubFlagMode::FirstKeyPat | SubFlagMode::AllKeyPat)
        && scalar::is_bad_pattern(pat_rest);
    let compiled =
        (!exact && !bad_pat && !matches!(mode, SubFlagMode::FirstKeyPat | SubFlagMode::AllKeyPat))
            .then(|| compile_pattern_bytes(pat_rest, opts));
    let matches = |haystack: &[u8]| -> bool {
        if exact {
            haystack == scalar_rest
        } else if bad_pat {
            false
        } else {
            compiled.as_ref().is_some_and(|pat| pat.is_match(haystack))
        }
    };

    match mode {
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
                    if wants_keys && wants_values {
                        ParamVal::Assoc(vec![(k.clone(), v.clone())])
                    } else if wants_keys {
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
                    if wants_keys && wants_values {
                        ParamVal::Assoc(vec![(k.clone(), v.clone())])
                    } else if wants_values {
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
                    if exact {
                        k.as_bytes() == scalar_rest
                    } else if scalar::is_bad_pattern(k.as_bytes()) {
                        false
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
                if exact {
                    k.as_bytes() == scalar_rest
                } else if scalar::is_bad_pattern(k.as_bytes()) {
                    false
                } else {
                    compile_pattern_bytes(k.as_bytes(), opts).is_match(scalar_rest)
                }
            })
            .map_or(ParamVal::Unset, |(k, v)| {
                if wants_keys && wants_values {
                    ParamVal::Assoc(vec![(k.clone(), v.clone())])
                } else if wants_keys {
                    ParamVal::Scalar(k.clone())
                } else {
                    ParamVal::Scalar(v.clone())
                }
            }),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "array pattern subscript carries mode, exact flag, pattern/scalar slices, options, begin index, and base"
)]
fn apply_array_pattern_sub(
    elems: &[SmallBytes],
    mode: SubFlagMode,
    exact: bool,
    pat_rest: &[u8],
    scalar_rest: &[u8],
    opts: PatternOpts,
    begin: Option<i64>,
    base: ArrayBase,
) -> ParamVal {
    let bad_pat = !exact
        && !matches!(mode, SubFlagMode::FirstKeyPat | SubFlagMode::AllKeyPat)
        && scalar::is_bad_pattern(pat_rest);
    let compiled =
        (!exact && !bad_pat && !matches!(mode, SubFlagMode::FirstKeyPat | SubFlagMode::AllKeyPat))
            .then(|| compile_pattern_bytes(pat_rest, opts));
    let matches = |haystack: &[u8]| -> bool {
        if exact {
            haystack == scalar_rest
        } else if bad_pat {
            false
        } else {
            compiled.as_ref().is_some_and(|pat| pat.is_match(haystack))
        }
    };
    let offset = usize::from(base == ArrayBase::OneBased);

    match mode {
        SubFlagMode::FirstKey => {
            let found = scalar::resolve_begin_forward(begin, elems.len(), base).and_then(|start| {
                elems[start..]
                    .iter()
                    .position(|e| matches(e.as_bytes()))
                    .map(|rel| start + rel)
            });
            let idx = found.map_or(elems.len() + offset, |pos| pos + offset);
            ParamVal::Scalar(SmallBytes::from(idx.to_string()))
        }
        SubFlagMode::AllKey => {
            let found = scalar::resolve_begin_reverse(begin, elems.len(), base)
                .and_then(|end| elems[..=end].iter().rposition(|e| matches(e.as_bytes())));
            let idx: isize = found
                .map_or(if base == ArrayBase::OneBased { 0 } else { -1 }, |pos| {
                    (pos + offset) as isize
                });
            ParamVal::Scalar(SmallBytes::from(idx.to_string()))
        }
        SubFlagMode::FirstVal => scalar::resolve_begin_forward(begin, elems.len(), base)
            .and_then(|start| elems[start..].iter().find(|e| matches(e.as_bytes())))
            .map_or(ParamVal::Unset, |e| ParamVal::Scalar(e.clone())),
        SubFlagMode::AllVal => scalar::resolve_begin_reverse(begin, elems.len(), base)
            .and_then(|end| elems[..=end].iter().rev().find(|e| matches(e.as_bytes())))
            .map_or(ParamVal::Unset, |e| ParamVal::Scalar(e.clone())),
        SubFlagMode::FirstKeyPat => elems
            .iter()
            .find(|e| {
                if exact {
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
                    if exact {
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

pub(super) fn parse_subscript_flag_prefix(raw: &[u8]) -> Option<(ParsedSubFlags, &[u8])> {
    let close = find_sub_flag_close(raw)?;
    let flag_bytes = &raw[1..close];
    if flag_bytes.is_empty() {
        return None;
    }
    let mut mode: Option<SubFlagMode> = None;
    let mut exact = false;
    let mut begin_expr: Option<SmallBytes> = None;
    let mut word_split = false;
    let mut print_escapes = false;
    let mut sep: Option<SmallBytes> = None;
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
            b'w' => word_split = true,
            b'p' => print_escapes = true,
            b'f' => {}
            b'b' => {
                let arg = read_delim_arg(flag_bytes, &mut i)?;
                begin_expr = Some(SmallBytes::from_slice(arg));
            }
            b's' => {
                let arg = read_delim_arg(flag_bytes, &mut i)?;
                sep = Some(SmallBytes::from_slice(arg));
            }
            b'n' => {
                if !skip_delim_arg(flag_bytes, &mut i) {
                    return None;
                }
            }
            _ => return None,
        }
    }
    Some((
        ParsedSubFlags {
            mode,
            exact,
            begin_expr,
            word_split,
            print_escapes,
            sep,
        },
        &raw[close + 1..],
    ))
}

fn read_delim_arg<'a>(raw: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    let &delim = raw.get(*pos)?;
    *pos += 1;
    let close = match delim {
        b'(' => b')',
        b'[' => b']',
        b'{' => b'}',
        b'<' => b'>',
        c => c,
    };
    let start = *pos;
    while *pos < raw.len() && raw[*pos] != close {
        if raw[*pos] == b'\\' && *pos + 1 < raw.len() {
            *pos += 2;
        } else {
            *pos += 1;
        }
    }
    if *pos < raw.len() && raw[*pos] == close {
        let arg = &raw[start..*pos];
        *pos += 1;
        Some(arg)
    } else {
        None
    }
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
        if matches!(b, b'b' | b'n' | b's') && !skip_delim_arg(raw, &mut i) {
            return None;
        }
    }
    None
}

fn skip_delim_arg(raw: &[u8], pos: &mut usize) -> bool {
    let Some(&delim) = raw.get(*pos) else {
        return false;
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
        true
    } else {
        false
    }
}

pub(super) fn param_val_len(val: &ParamVal, indexing: StrIndexing) -> usize {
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
