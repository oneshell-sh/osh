//! Zsh parameter expansion flags `${(...)var}` and value transformation helpers.

pub(crate) mod eval_flag;
mod sort_case;
mod zsh_split;

use osh_core::SmallBytes;
use osh_hir::{
    CaseFlag, EscapeFlag, FlagText, FlagTextSource, HirUnit, PromptFlag, QuoteFlag, ZshFlags,
};
use osh_state::ShellState;
use osh_sys::OsWorld;
use rustc_hash::FxHashSet;

use crate::error::VmError;
use crate::expand::Segment;
use crate::expand::lazy_params::resolve_named;
use crate::expand::modifiers::{
    zsh_quote_backslash, zsh_quote_backslash_keep_glob, zsh_quote_double, zsh_quote_pattern,
    zsh_quote_plus, zsh_quote_single, zsh_unquote,
};
use crate::expand::param::quote_ops::{
    apply_pad_flags, apply_zsh_codepoint_flag, zsh_decode_escapes, zsh_quote_ansi_c,
    zsh_quote_minus, zsh_unquote_strict, zsh_visible_bytes,
};
use crate::expand::param::slice_ops::{
    StrIndexing, active_str_indexing, join_with_ifs, split_param_val_by_ifs,
};
use crate::expand::prompt::{abbreviate_dir, expand_prompt_with_host};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
pub(crate) use eval_flag::eval_e_string;
use eval_flag::eval_zsh_e_flag;
use sort_case::{capitalize_bytes, sort_zsh_elements};
pub(crate) use sort_case::{describe_param_type, to_lower_bytes, to_upper_bytes};
use zsh_split::{ZSplitOpts, zsh_split_words};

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

    pub(crate) fn try_map_strings<E>(
        self,
        mut f: impl FnMut(SmallBytes) -> Result<SmallBytes, E>,
    ) -> Result<Self, E> {
        Ok(match self {
            Self::Unset => Self::Unset,
            Self::Scalar(s) => Self::Scalar(f(s)?),
            Self::Array(v) => Self::Array(v.into_iter().map(f).collect::<Result<_, _>>()?),
            Self::Assoc(pairs) => Self::Assoc(
                pairs
                    .into_iter()
                    .map(|(k, v)| Ok((k, f(v)?)))
                    .collect::<Result<_, E>>()?,
            ),
        })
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
    /// Join an array into one string before anything else (Zsh rule 5).
    pub(crate) join_first: bool,
    /// Pattern characters in the value stay active.
    pub(crate) base_glob_eligible: bool,
    /// `${=name}` or `SH_WORD_SPLIT`: split on `IFS` after joining.
    pub(crate) split_on_ifs: bool,
}

/// Applies the flags of `${(...)name}` to `val`.
///
/// Zsh fixes the order of these steps; the order of the letters in the source has no effect.
pub(crate) fn apply_zsh_flags<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    mut val: ParamVal,
    flags: &ZshFlags,
    flag_ctx: ZshFlagContext,
) -> Result<ZshFlagsOutcome, VmError> {
    let indexing = &active_str_indexing(ctx);
    if matches!(val, ParamVal::Unset) {
        val = ParamVal::Scalar(SmallBytes::empty());
    }
    if flags.char_codes {
        val = apply_zsh_codepoint_flag(ctx, val, flags.strict, indexing)?;
    }
    let mixed_glob_segments;
    (val, mixed_glob_segments) = join_elements(ctx, val, flags, flag_ctx)?;
    val = split_elements(ctx, val, flags, flag_ctx, indexing)?;
    if let Some(case) = flags.case {
        val = val.map_strings(|s| match case {
            CaseFlag::Upper => to_upper_bytes(s, indexing),
            CaseFlag::Lower => to_lower_bytes(s, indexing),
            CaseFlag::Capitalize => capitalize_bytes(s, indexing),
        });
    }
    if let Some(opts) = flags.escapes {
        val = val.map_strings(|s| zsh_decode_escapes(s.as_bytes(), opts));
    }
    if let Some(prompt) = flags.prompt {
        if prompt == PromptFlag::Full && ctx.state.core.options.prompt_subst() {
            val = eval_zsh_e_flag(ctx, val, true)?;
        }
        val = val
            .map_strings(|s| expand_prompt_with_host(s.as_bytes(), ctx.state, ctx.world, ctx.host));
    }
    if let Some(quote) = flags.quote {
        val = apply_quote_flag(ctx, val, quote, flags.strict, flag_ctx, indexing)?;
    }
    if flags.named_dirs {
        val = val.map_strings(|s| abbreviate_and_quote_dir(ctx.state, s, indexing));
    }
    if flags.visible {
        val = val.map_strings(|s| zsh_visible_bytes(s.as_bytes(), indexing));
    }
    if let Some(words) = flags.words {
        let opts = ZSplitOpts {
            comments: words.comments,
            newline_as_ws: words.newlines_as_space,
            csh_junkie_quotes: ctx.state.core.options.get(osh_core::OptId::CshJunkieQuotes),
            interactive_comments: ctx.state.syntax_view().interactive_comments,
        };
        val = ParamVal::Array(
            val.into_elements()
                .iter()
                .flat_map(|s| zsh_split_words(s.as_bytes(), opts))
                .collect(),
        );
    }
    if flags.unique {
        let mut seen = FxHashSet::default();
        let mut elems = val.into_elements();
        elems.retain(|e| seen.insert(e.clone()));
        val = ParamVal::Array(elems);
    }
    if let Some(sort) = flags.sort {
        let mut elems = val.into_elements();
        sort_zsh_elements(ctx, &mut elems, sort, indexing);
        val = ParamVal::Array(elems);
    }
    val = apply_pad_flags(ctx, val, unit, flags, indexing)?;
    if flags.eval {
        val = eval_zsh_e_flag(ctx, val, flag_ctx.in_double_quotes && !flags.keep_array)?;
    }
    Ok(ZshFlagsOutcome {
        val,
        mixed_glob_segments,
    })
}

/// Zsh rule 10: `(j:sep:)` and `(F)`, plus the implicit join that precedes splitting.
fn join_elements<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    val: ParamVal,
    flags: &ZshFlags,
    flag_ctx: ZshFlagContext,
) -> Result<(ParamVal, Option<Vec<Segment>>), VmError> {
    if !matches!(val, ParamVal::Array(_) | ParamVal::Assoc(_)) {
        return Ok((val, None));
    }
    let splits = flags.split.is_some() || flag_ctx.split_on_ifs;
    let Some(text) = &flags.join else {
        let implicit = flag_ctx.join_first || (splits && !flags.keep_array);
        return Ok((
            if implicit {
                ParamVal::Scalar(join_with_ifs(ctx, &val))
            } else {
                val
            },
            None,
        ));
    };
    let sep = eval_flag_text(ctx, text)?;
    let mixed =
        (text.pattern && !splits && !flag_ctx.in_double_quotes && !flag_ctx.base_glob_eligible)
            .then(|| {
                let mut segs = Vec::new();
                for (idx, elem) in val.clone().into_elements().into_iter().enumerate() {
                    if idx > 0 {
                        segs.push(Segment {
                            bytes: sep.clone(),
                            quoted: false,
                            split_eligible: false,
                            glob_eligible: true,
                        });
                    }
                    segs.push(Segment {
                        bytes: elem,
                        quoted: false,
                        split_eligible: false,
                        glob_eligible: false,
                    });
                }
                segs
            });
    Ok((ParamVal::Scalar(val.to_scalar(sep.as_bytes())), mixed))
}

/// Zsh rule 11: `(s:sep:)`, `(f)`, `(0)`, or splitting on `IFS`.
fn split_elements<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    val: ParamVal,
    flags: &ZshFlags,
    flag_ctx: ZshFlagContext,
    indexing: &StrIndexing,
) -> Result<ParamVal, VmError> {
    let Some(text) = &flags.split else {
        return Ok(if flag_ctx.split_on_ifs {
            split_param_val_by_ifs(ctx, val)
        } else {
            val
        });
    };
    let sep = eval_flag_text(ctx, text)?;
    let keep_empty = flag_ctx.in_double_quotes && flags.keep_array;
    Ok(ParamVal::Array(
        val.into_elements()
            .iter()
            .flat_map(|s| split_on_bytes(s.as_bytes(), sep.as_bytes(), keep_empty, indexing))
            .collect(),
    ))
}

fn apply_quote_flag<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    val: ParamVal,
    quote: QuoteFlag,
    strict: bool,
    flag_ctx: ZshFlagContext,
    indexing: &StrIndexing,
) -> Result<ParamVal, VmError> {
    let equals_opt = ctx.state.core.options.get(osh_core::OptId::Equals);
    let rc_quotes = ctx.state.core.options.get(osh_core::OptId::RcQuotes);
    Ok(match quote {
        QuoteFlag::Remove if strict => {
            return val.try_map_strings(|s| zsh_unquote_strict(s.as_bytes()));
        }
        QuoteFlag::Remove => val.map_strings(|s| zsh_unquote(s.as_bytes())),
        QuoteFlag::Backslash if flag_ctx.base_glob_eligible && !flag_ctx.in_double_quotes => {
            val.map_strings(|s| zsh_quote_backslash_keep_glob(s.as_bytes(), equals_opt, indexing))
        }
        QuoteFlag::Backslash => {
            val.map_strings(|s| zsh_quote_backslash(s.as_bytes(), equals_opt, indexing))
        }
        QuoteFlag::Single => val.map_strings(|s| zsh_quote_single(s.as_bytes())),
        QuoteFlag::Double => val.map_strings(|s| zsh_quote_double(s.as_bytes())),
        QuoteFlag::AnsiC => val.map_strings(|s| zsh_quote_ansi_c(s.as_bytes(), indexing)),
        QuoteFlag::Minimal => val.map_strings(|s| zsh_quote_minus(s.as_bytes())),
        QuoteFlag::Extended => {
            val.map_strings(|s| zsh_quote_plus(s.as_bytes(), rc_quotes, indexing))
        }
        QuoteFlag::Pattern => val.map_strings(|s| zsh_quote_pattern(s.as_bytes())),
    })
}

/// `(D)`: replaces a leading named directory by `~name` and quotes the rest.
fn abbreviate_and_quote_dir(
    state: &ShellState,
    s: SmallBytes,
    indexing: &StrIndexing,
) -> SmallBytes {
    let Some((name, rest)) = abbreviate_dir(state, s.as_bytes()) else {
        return zsh_quote_backslash(s.as_bytes(), false, indexing);
    };
    let mut out = name.as_bytes().to_vec();
    if !rest.is_empty() {
        out.extend_from_slice(zsh_quote_backslash(rest, false, indexing).as_bytes());
    }
    SmallBytes::from(out)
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

/// Zsh rule 5 (double-quoted joining): joins an array into one string before a pattern operator.
pub(crate) fn join_before_op<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    val: ParamVal,
    flags: &ZshFlags,
) -> Result<ParamVal, VmError> {
    Ok(ParamVal::Scalar(match &flags.join {
        Some(text) => val.to_scalar(eval_flag_text(ctx, text)?.as_bytes()),
        None => join_with_ifs(ctx, &val),
    }))
}

/// The value of a separator or padding argument.
pub(crate) fn eval_flag_text<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    text: &FlagText,
) -> Result<SmallBytes, VmError> {
    Ok(match &text.source {
        FlagTextSource::Literal(bytes) => bytes.clone(),
        FlagTextSource::Escaped(bytes) => {
            zsh_decode_escapes(bytes.as_bytes(), EscapeFlag::default())
        }
        FlagTextSource::Param(sym) => match resolve_named(ctx, *sym)?.val {
            ParamVal::Unset => {
                let mut name = b"$".to_vec();
                name.extend_from_slice(ctx.state.core.interner.try_resolve(*sym).unwrap_or(b""));
                SmallBytes::from(name)
            }
            val => val.to_scalar(b" "),
        },
    })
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
    indexing: &StrIndexing,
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
