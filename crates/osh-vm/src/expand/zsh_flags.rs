//! Zsh parameter expansion flags `${(...)var}` and value transformation helpers.

mod eval_flag;
mod zsh_split;

use osh_core::SmallBytes;
use osh_hir::ZshParamFlag;
use osh_state::{Value, VarFlags};
use osh_sys::OsWorld;
use rustc_hash::FxHashSet;

use crate::error::VmError;
use crate::expand::Segment;
use crate::expand::modifiers::{
    natural_cmp, natural_cmp_ci, natural_cmp_signed, zsh_quote_backslash, zsh_quote_double,
    zsh_quote_pattern, zsh_quote_plus, zsh_quote_single, zsh_unquote,
};
use crate::expand::param::ops::has_raw_flag;
use crate::expand::param::quote_ops::{
    apply_pad_flags, apply_zsh_codepoint_flag, zsh_decode_g_flag, zsh_quote_ansi_c,
    zsh_quote_minus, zsh_unquote_strict, zsh_visible_bytes,
};
use crate::expand::param::slice_ops::{StrIndexing, active_str_indexing, join_with_ifs};
use crate::expand::prompt::expand_prompt_with_host;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use eval_flag::{eval_e_string, eval_zsh_e_flag};
use zsh_split::{ZCommentMode, ZSplitOpts, zsh_split_words};

/// Tracks Zsh flags already applied during operator evaluation to avoid double-application.
#[derive(Copy, Clone, Default, Debug)]
pub(crate) struct ConsumedZshFlags {
    pub(crate) keys: bool,
    pub(crate) word_count: bool,
    pub(crate) char_count: bool,
    pub(crate) hash_count: bool,
    pub(crate) joined: bool,
}

/// Intermediate parameter expansion value preserving scalar vs array shape.
#[derive(Clone, Eq, PartialEq, Debug)]
pub(crate) enum ParamVal {
    Unset,
    Scalar(SmallBytes),
    Array(Vec<SmallBytes>),
    Assoc(Vec<(SmallBytes, SmallBytes)>),
}

impl ParamVal {
    pub(crate) fn into_elements(self) -> Vec<SmallBytes> {
        match self {
            Self::Unset => Vec::new(),
            Self::Scalar(s) => vec![s],
            Self::Array(v) => v,
            Self::Assoc(pairs) => pairs.into_iter().map(|(_, v)| v).collect(),
        }
    }

    pub(crate) fn to_scalar(&self, sep: &[u8]) -> SmallBytes {
        match self {
            Self::Unset => SmallBytes::empty(),
            Self::Scalar(s) => s.clone(),
            Self::Array(v) => join_with_bytes(v, sep),
            Self::Assoc(pairs) => {
                let vals: Vec<SmallBytes> = pairs.iter().map(|(_, v)| v.clone()).collect();
                join_with_bytes(&vals, sep)
            }
        }
    }

    pub(crate) fn map_strings(self, mut f: impl FnMut(SmallBytes) -> SmallBytes) -> Self {
        match self {
            Self::Unset => Self::Unset,
            Self::Scalar(s) => Self::Scalar(f(s)),
            Self::Array(v) => Self::Array(v.into_iter().map(f).collect()),
            Self::Assoc(pairs) => Self::Assoc(pairs.into_iter().map(|(k, v)| (k, f(v))).collect()),
        }
    }
}

/// Result of applying Zsh parameter flags, optionally preserving per-segment glob attributes
/// produced by `(~j:sep:)` (where only the flag-inserted separator is glob-active).
pub(crate) struct ZshFlagsOutcome {
    pub(crate) val: ParamVal,
    pub(crate) mixed_glob_segments: Option<Vec<Segment>>,
}

/// Quoting and expansion attributes passed into [`apply_zsh_flags`].
#[derive(Copy, Clone, Debug)]
pub(crate) struct ZshFlagContext {
    pub(crate) in_double_quotes: bool,
    pub(crate) base_glob_eligible: bool,
    pub(crate) base_split_eligible: bool,
}

/// Applies Zsh parameter flags `${(f)(u)(o)(U)(%)(e)...}` following Zsh expansion rule order
/// (Rule 7 Forced Joining before Rule 8 Forced Splitting).
pub(crate) fn apply_zsh_flags<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    mut val: ParamVal,
    flags: &[ZshParamFlag],
    raw_type_info: Option<(&Value, VarFlags, bool)>,
    consumed: ConsumedZshFlags,
    flag_ctx: ZshFlagContext,
) -> Result<ZshFlagsOutcome, VmError> {
    let ZshFlagContext {
        in_double_quotes,
        base_glob_eligible,
        base_split_eligible,
    } = flag_ctx;
    let has_keys_flag = !consumed.keys && flags.iter().any(|f| matches!(f, ZshParamFlag::Keys));
    let has_values_flag = flags.iter().any(|f| matches!(f, ZshParamFlag::Values));
    let mut assoc_kv_handled = false;

    if matches!(val, ParamVal::Assoc(_)) && (has_keys_flag || has_values_flag) {
        val = extract_assoc_kv(val, has_keys_flag, has_values_flag);
        assoc_kv_handled = true;
    }

    let has_sort_dir = flags
        .iter()
        .any(|f| matches!(f, ZshParamFlag::SortAsc | ZshParamFlag::SortDesc));
    let sort_ci = has_raw_flag(flags, b"i");
    let sort_num = has_raw_flag(flags, b"n");
    let sort_signed = has_raw_flag(flags, b"-");
    let has_x_flag = has_raw_flag(flags, b"X");
    let has_at_flag = has_raw_flag(flags, b"@");
    let has_p_flag = has_raw_flag(flags, b"p");
    let indexing = active_str_indexing(ctx);
    let mut pad_applied = false;
    let mut mixed_glob_segments: Option<Vec<Segment>> = None;

    // Zsh Rule 7 (Forced Joining): apply `(j:sep:)` / `(F)` before Rule 8 (Forced Splitting)
    // regardless of flag order inside `(...)`. Also track `~` flag toggles for `(~j:sep:)`.
    let has_split_flag = flags.iter().any(|f| {
        matches!(
            f,
            ZshParamFlag::SplitLines
                | ZshParamFlag::SplitOn(_)
                | ZshParamFlag::SplitWords
                | ZshParamFlag::SplitWordsZ(_)
        )
    });
    let mut join_done = consumed.joined;
    let mut tilde_active = false;
    if !join_done {
        for flag in flags {
            match flag {
                ZshParamFlag::Raw(r) if r.as_bytes() == b"~" => {
                    tilde_active = !tilde_active;
                }
                ZshParamFlag::JoinWith(raw_sep) => {
                    let sep = expand_flag_sep(ctx, raw_sep, has_p_flag)?;
                    if tilde_active && !has_split_flag && !in_double_quotes && !base_glob_eligible {
                        let elems = val.clone().into_elements();
                        let mut segs = Vec::with_capacity(elems.len() * 2);
                        for (idx, elem) in elems.into_iter().enumerate() {
                            if idx > 0 {
                                segs.push(Segment {
                                    bytes: sep.clone(),
                                    quoted: false,
                                    split_eligible: base_split_eligible,
                                    glob_eligible: true,
                                });
                            }
                            segs.push(Segment {
                                bytes: elem,
                                quoted: false,
                                split_eligible: base_split_eligible,
                                glob_eligible: false,
                            });
                        }
                        mixed_glob_segments = Some(segs);
                    }
                    val = ParamVal::Scalar(val.to_scalar(sep.as_bytes()));
                    join_done = true;
                }
                ZshParamFlag::Raw(r) if r.as_bytes() == b"F" => {
                    val = ParamVal::Scalar(val.to_scalar(b"\n"));
                    join_done = true;
                }
                _ => {}
            }
        }
    }

    let keep_empty = in_double_quotes && has_at_flag;

    for flag in flags {
        val = match flag {
            ZshParamFlag::SplitLines => {
                if has_at_flag && matches!(val, ParamVal::Array(_)) {
                    let mut out = Vec::new();
                    for elem in val.into_elements() {
                        out.extend(split_on_bytes(elem.as_bytes(), b"\n", keep_empty, indexing));
                    }
                    ParamVal::Array(out)
                } else {
                    let s = val.to_scalar(b"\n");
                    ParamVal::Array(split_on_bytes(s.as_bytes(), b"\n", keep_empty, indexing))
                }
            }
            ZshParamFlag::SplitOn(raw_sep) => {
                if consumed.word_count {
                    val
                } else {
                    let sep = expand_flag_sep(ctx, raw_sep, has_p_flag)?;
                    if has_at_flag && matches!(val, ParamVal::Array(_)) {
                        let mut out = Vec::new();
                        for elem in val.into_elements() {
                            out.extend(split_on_bytes(
                                elem.as_bytes(),
                                sep.as_bytes(),
                                keep_empty,
                                indexing,
                            ));
                        }
                        ParamVal::Array(out)
                    } else {
                        let s = if matches!(val, ParamVal::Scalar(_)) {
                            val.to_scalar(b"")
                        } else {
                            join_with_ifs(ctx, &val)
                        };
                        ParamVal::Array(split_on_bytes(
                            s.as_bytes(),
                            sep.as_bytes(),
                            keep_empty,
                            indexing,
                        ))
                    }
                }
            }
            ZshParamFlag::JoinWith(_) => val,
            ZshParamFlag::SplitWords => {
                let s = val.to_scalar(b" ");
                let opts = ZSplitOpts {
                    comments: ZCommentMode::Default,
                    newline_as_ws: false,
                    csh_junkie_quotes: ctx.state.syntax.csh_junkie_quotes,
                    interactive_comments: ctx.state.syntax.interactive_comments,
                };
                ParamVal::Array(zsh_split_words(s.as_bytes(), opts))
            }
            ZshParamFlag::SplitWordsZ(raw_opts) => {
                let s = val.to_scalar(b" ");
                let mut comments = ZCommentMode::Default;
                let mut newline_as_ws = false;
                for &ch in raw_opts.as_bytes() {
                    match ch {
                        b'c' => comments = ZCommentMode::Keep,
                        b'C' => comments = ZCommentMode::Strip,
                        b'n' => newline_as_ws = true,
                        _ => {}
                    }
                }
                let opts = ZSplitOpts {
                    comments,
                    newline_as_ws,
                    csh_junkie_quotes: ctx.state.syntax.csh_junkie_quotes,
                    interactive_comments: ctx.state.syntax.interactive_comments,
                };
                ParamVal::Array(zsh_split_words(s.as_bytes(), opts))
            }
            ZshParamFlag::Keys => {
                if consumed.keys || assoc_kv_handled {
                    val
                } else {
                    match val {
                        ParamVal::Assoc(pairs) => {
                            ParamVal::Array(pairs.into_iter().map(|(k, _)| k).collect())
                        }
                        other => other,
                    }
                }
            }
            ZshParamFlag::Values => {
                if assoc_kv_handled {
                    val
                } else {
                    match val {
                        ParamVal::Assoc(pairs) => {
                            ParamVal::Array(pairs.into_iter().map(|(_, v)| v).collect())
                        }
                        other => other,
                    }
                }
            }
            ZshParamFlag::Unique => {
                let mut elems = val.into_elements();
                let mut seen = FxHashSet::default();
                elems.retain(|e| seen.insert(e.clone()));
                ParamVal::Array(elems)
            }
            ZshParamFlag::SortAsc => {
                let mut elems = val.into_elements();
                sort_zsh_elements(&mut elems, false, sort_ci, sort_num, sort_signed);
                ParamVal::Array(elems)
            }
            ZshParamFlag::SortDesc => {
                let mut elems = val.into_elements();
                sort_zsh_elements(&mut elems, true, sort_ci, sort_num, sort_signed);
                ParamVal::Array(elems)
            }
            ZshParamFlag::Upper => val.map_strings(|s| to_upper_bytes(s, indexing)),
            ZshParamFlag::Lower => val.map_strings(|s| to_lower_bytes(s, indexing)),
            ZshParamFlag::Capitalize => val.map_strings(|s| capitalize_bytes(s, indexing)),
            ZshParamFlag::Quote => {
                let equals_opt = ctx.state.hot_opt(osh_state::HotOptions::EQUALS);
                val.map_strings(|s| zsh_quote_backslash(s.as_bytes(), equals_opt, indexing))
            }
            ZshParamFlag::EvalParam => val,
            ZshParamFlag::Raw(raw) => {
                let rb = raw.as_bytes();
                if rb == b"F" && join_done {
                    val
                } else if matches!(rb.first(), Some(b'l' | b'r')) && rb.len() >= 3 {
                    if pad_applied {
                        val
                    } else {
                        pad_applied = true;
                        apply_pad_flags(val, flags, indexing)
                    }
                } else {
                    apply_raw_zsh_flag(
                        ctx,
                        val,
                        rb,
                        raw_type_info,
                        consumed,
                        has_sort_dir,
                        has_x_flag,
                        indexing,
                    )?
                }
            }
        };
    }
    Ok(ZshFlagsOutcome {
        val,
        mixed_glob_segments,
    })
}

pub(crate) fn extract_assoc_kv(val: ParamVal, keys: bool, values: bool) -> ParamVal {
    let ParamVal::Assoc(pairs) = val else {
        return val;
    };
    if keys && values {
        let mut interleaved = Vec::with_capacity(pairs.len() * 2);
        for (k, v) in pairs {
            interleaved.push(k);
            interleaved.push(v);
        }
        ParamVal::Array(interleaved)
    } else if keys {
        ParamVal::Array(pairs.into_iter().map(|(k, _)| k).collect())
    } else {
        ParamVal::Array(pairs.into_iter().map(|(_, v)| v).collect())
    }
}

/// Zsh Rule 5 (Double-Quoted Joining): joins an array/assoc into a scalar (honoring
/// `(k)`/`(v)`, `(j:sep:)`, `(F)`, or `IFS`) before Rule 7 pattern ops (`#`, `%`, `:#`, `/`, `:/`).
pub(crate) fn apply_dquote_join_before_op<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    mut val: ParamVal,
    flags: &[ZshParamFlag],
    wants_keys: bool,
    wants_values: bool,
    consumed: &mut ConsumedZshFlags,
) -> Result<ParamVal, VmError> {
    if matches!(val, ParamVal::Assoc(_)) && (wants_keys || wants_values) {
        val = extract_assoc_kv(val, wants_keys, wants_values);
        consumed.keys = true;
    }
    let has_p = has_raw_flag(flags, b"p");
    let mut custom_sep: Option<SmallBytes> = None;
    for flag in flags {
        match flag {
            ZshParamFlag::JoinWith(raw_sep) => {
                custom_sep = Some(expand_flag_sep(ctx, raw_sep, has_p)?);
            }
            ZshParamFlag::Raw(r) if r.as_bytes() == b"F" => {
                custom_sep = Some(SmallBytes::from_slice(b"\n"));
            }
            _ => {}
        }
    }
    let joined = match custom_sep {
        Some(sep) => {
            consumed.joined = true;
            val.to_scalar(sep.as_bytes())
        }
        None => join_with_ifs(ctx, &val),
    };
    Ok(ParamVal::Scalar(joined))
}

pub(crate) fn expand_flag_sep<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    raw_sep: &SmallBytes,
    has_p: bool,
) -> Result<SmallBytes, VmError> {
    if !has_p {
        return Ok(raw_sep.clone());
    }
    let expanded = eval_e_string(ctx, raw_sep.clone())?;
    Ok(zsh_decode_g_flag(expanded.as_bytes(), b"g::"))
}

fn sort_zsh_elements(elems: &mut [SmallBytes], desc: bool, ci: bool, num: bool, signed: bool) {
    elems.sort_by(|a, b| {
        let ord = if signed {
            natural_cmp_signed(a.as_bytes(), b.as_bytes(), ci)
        } else {
            match (ci, num) {
                (false, false) => a.cmp(b),
                (true, false) => a
                    .as_bytes()
                    .to_ascii_lowercase()
                    .cmp(&b.as_bytes().to_ascii_lowercase()),
                (false, true) => natural_cmp(a.as_bytes(), b.as_bytes()),
                (true, true) => natural_cmp_ci(a.as_bytes(), b.as_bytes()),
            }
        };
        if desc { ord.reverse() } else { ord }
    });
}

#[expect(
    clippy::too_many_arguments,
    reason = "raw flag dispatch needs metadata, consumed state, sort/strict flags, and locale indexing"
)]
fn apply_raw_zsh_flag<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    val: ParamVal,
    raw: &[u8],
    raw_type_info: Option<(&Value, VarFlags, bool)>,
    consumed: ConsumedZshFlags,
    has_sort_dir: bool,
    has_x_flag: bool,
    indexing: StrIndexing,
) -> Result<ParamVal, VmError> {
    match raw {
        b"F" => Ok(ParamVal::Scalar(val.to_scalar(b"\n"))),
        b"%" => Ok(val.map_strings(|s| {
            expand_prompt_with_host(s.as_bytes(), ctx.state, ctx.world, ctx.host)
        })),
        b"%%" => {
            let expanded = val.map_strings(|s| {
                expand_prompt_with_host(s.as_bytes(), ctx.state, ctx.world, ctx.host)
            });
            if ctx.state.prompt_subst {
                eval_zsh_e_flag(ctx, expanded)
            } else {
                Ok(expanded)
            }
        }
        b"e" => eval_zsh_e_flag(ctx, val),
        b"b" => Ok(val.map_strings(|s| zsh_quote_pattern(s.as_bytes()))),
        b"q+" => {
            let rc_quotes = ctx.state.syntax.rc_quotes;
            Ok(val.map_strings(|s| zsh_quote_plus(s.as_bytes(), rc_quotes, indexing)))
        }
        b"q-" => Ok(val.map_strings(|s| zsh_quote_minus(s.as_bytes(), indexing))),
        b"qq" => Ok(val.map_strings(|s| zsh_quote_single(s.as_bytes()))),
        b"qqq" => Ok(val.map_strings(|s| zsh_quote_double(s.as_bytes()))),
        b"qqqq" => Ok(val.map_strings(|s| zsh_quote_ansi_c(s.as_bytes()))),
        b"V" => Ok(val.map_strings(|s| zsh_visible_bytes(s.as_bytes()))),
        b"Q" => {
            if has_x_flag {
                match val {
                    ParamVal::Unset => Ok(ParamVal::Unset),
                    ParamVal::Scalar(s) => Ok(ParamVal::Scalar(zsh_unquote_strict(s.as_bytes())?)),
                    ParamVal::Array(v) => {
                        let mut out = Vec::with_capacity(v.len());
                        for e in v {
                            out.push(zsh_unquote_strict(e.as_bytes())?);
                        }
                        Ok(ParamVal::Array(out))
                    }
                    ParamVal::Assoc(pairs) => {
                        let mut out = Vec::with_capacity(pairs.len());
                        for (k, v) in pairs {
                            out.push((k, zsh_unquote_strict(v.as_bytes())?));
                        }
                        Ok(ParamVal::Assoc(out))
                    }
                }
            } else {
                Ok(val.map_strings(|s| zsh_unquote(s.as_bytes())))
            }
        }
        other if other.starts_with(b"g") && other.len() >= 3 => {
            Ok(val.map_strings(|s| zsh_decode_g_flag(s.as_bytes(), other)))
        }
        b"#" => {
            if consumed.hash_count {
                Ok(val)
            } else {
                apply_zsh_codepoint_flag(ctx, val, has_x_flag, indexing)
            }
        }
        b"t" => Ok(ParamVal::Scalar(describe_param_type(raw_type_info))),
        b"a" => {
            let mut elems = val.into_elements();
            elems.reverse();
            Ok(ParamVal::Array(elems))
        }
        b"i" => {
            if has_sort_dir {
                return Ok(val);
            }
            let mut elems = val.into_elements();
            sort_zsh_elements(&mut elems, false, true, false, false);
            Ok(ParamVal::Array(elems))
        }
        b"n" => {
            if has_sort_dir {
                return Ok(val);
            }
            let mut elems = val.into_elements();
            sort_zsh_elements(&mut elems, false, false, true, false);
            Ok(ParamVal::Array(elems))
        }
        b"-" => {
            if has_sort_dir {
                return Ok(val);
            }
            let mut elems = val.into_elements();
            sort_zsh_elements(&mut elems, false, false, false, true);
            Ok(ParamVal::Array(elems))
        }
        b"w" => {
            if consumed.word_count {
                return Ok(val);
            }
            let s = val.to_scalar(b" ");
            let count = count_words_bytes(s.as_bytes());
            Ok(ParamVal::Scalar(SmallBytes::from(count.to_string())))
        }
        b"c" => {
            if consumed.char_count {
                return Ok(val);
            }
            let s = val.to_scalar(b" ");
            let count = if indexing.is_utf8() {
                s.as_str().map_or_else(|_| s.len(), |t| t.chars().count())
            } else {
                s.len()
            };
            Ok(ParamVal::Scalar(SmallBytes::from(count.to_string())))
        }
        _ => Ok(val),
    }
}

pub(crate) fn count_words_bytes(bytes: &[u8]) -> usize {
    bytes
        .split(u8::is_ascii_whitespace)
        .filter(|w| !w.is_empty())
        .count()
}

pub(crate) fn join_with_bytes(items: &[SmallBytes], sep: &[u8]) -> SmallBytes {
    match items {
        [] => SmallBytes::empty(),
        [only] => only.clone(),
        many => {
            let total: usize = many.iter().map(SmallBytes::len).sum::<usize>()
                + sep.len() * many.len().saturating_sub(1);
            let mut buf = Vec::with_capacity(total);
            for (idx, item) in many.iter().enumerate() {
                if idx > 0 {
                    buf.extend_from_slice(sep);
                }
                buf.extend_from_slice(item.as_bytes());
            }
            SmallBytes::from(buf)
        }
    }
}

fn split_on_bytes(
    input: &[u8],
    sep: &[u8],
    keep_empty: bool,
    indexing: StrIndexing,
) -> Vec<SmallBytes> {
    if sep.is_empty() {
        if indexing.is_utf8()
            && let Ok(text) = std::str::from_utf8(input)
        {
            return text
                .chars()
                .map(|c| {
                    let mut buf = [0u8; 4];
                    SmallBytes::from_slice(c.encode_utf8(&mut buf).as_bytes())
                })
                .collect();
        }
        return input
            .iter()
            .map(|&b| SmallBytes::from_slice(&[b]))
            .collect();
    }
    let mut out = Vec::new();
    let mut start = 0;
    while start <= input.len() {
        if let Some(rel) = input[start..].windows(sep.len()).position(|w| w == sep) {
            let piece = &input[start..start + rel];
            if keep_empty || !piece.is_empty() {
                out.push(SmallBytes::from_slice(piece));
            }
            start += rel + sep.len();
        } else {
            let piece = &input[start..];
            if keep_empty || !piece.is_empty() {
                out.push(SmallBytes::from_slice(piece));
            }
            break;
        }
    }
    out
}

pub(crate) fn to_upper_bytes(s: SmallBytes, indexing: StrIndexing) -> SmallBytes {
    if indexing.is_utf8()
        && let Ok(text) = s.as_str()
    {
        return SmallBytes::from(text.to_uppercase());
    }
    let mut v = s.as_bytes().to_vec();
    v.make_ascii_uppercase();
    SmallBytes::from(v)
}

pub(crate) fn to_lower_bytes(s: SmallBytes, indexing: StrIndexing) -> SmallBytes {
    if indexing.is_utf8()
        && let Ok(text) = s.as_str()
    {
        return SmallBytes::from(text.to_lowercase());
    }
    let mut v = s.as_bytes().to_vec();
    v.make_ascii_lowercase();
    SmallBytes::from(v)
}

fn capitalize_bytes(s: SmallBytes, indexing: StrIndexing) -> SmallBytes {
    if indexing.is_utf8()
        && let Ok(text) = s.as_str()
    {
        let mut out = String::with_capacity(text.len());
        let mut new_word = true;
        for ch in text.chars() {
            if ch.is_alphanumeric() {
                if new_word {
                    for u in ch.to_uppercase() {
                        out.push(u);
                    }
                    new_word = false;
                } else {
                    for l in ch.to_lowercase() {
                        out.push(l);
                    }
                }
            } else {
                out.push(ch);
                new_word = true;
            }
        }
        return SmallBytes::from(out);
    }
    let mut out = Vec::with_capacity(s.len());
    let mut new_word = true;
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() {
            if new_word {
                out.push(b.to_ascii_uppercase());
                new_word = false;
            } else {
                out.push(b.to_ascii_lowercase());
            }
        } else {
            out.push(b);
            new_word = true;
        }
    }
    SmallBytes::from(out)
}

pub(crate) fn describe_param_type(info: Option<(&Value, VarFlags, bool)>) -> SmallBytes {
    let Some((val, flags, is_tied)) = info else {
        return SmallBytes::empty();
    };
    let mut parts: Vec<&str> = Vec::new();
    parts.push(match val {
        Value::Scalar(_) => "scalar",
        Value::Integer(_) => "integer",
        Value::Float(_) => "float",
        Value::DenseArray(_) => "array",
        Value::AssocArray(_) => "association",
    });
    if flags.contains(VarFlags::LOCAL) {
        parts.push("local");
    }
    if flags.contains(VarFlags::READONLY) {
        parts.push("readonly");
    }
    if is_tied {
        parts.push("tied");
    }
    if flags.contains(VarFlags::EXPORT) {
        parts.push("export");
    }
    if flags.contains(VarFlags::UNIQUE) {
        parts.push("unique");
    }
    if flags.contains(VarFlags::HIDE_SPECIAL) {
        parts.push("hide");
    }
    if flags.contains(VarFlags::HIDE) {
        parts.push("hideval");
    }
    if flags.contains(VarFlags::SPECIAL) {
        parts.push("special");
    }
    if flags.contains(VarFlags::TAGGED) {
        parts.push("tag");
    }
    SmallBytes::from(parts.join("-"))
}
