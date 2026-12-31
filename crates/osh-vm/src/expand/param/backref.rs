//! Backreference (`(#b)`) and full-match (`(#m)`) capture support for `${var/pat/rep}` and
//! `${var#pat}` / `${var%pat}` backed directly by `osh-pattern` capture spans.

use osh_core::SmallBytes;
use osh_hir::{AssignScope, HirUnit, ReplaceMode, WordId};
use osh_pattern::{MatchCaptures, PatternOpts, compile_pattern_bytes};
use osh_state::Value;
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::expand::expand_word_scalar;
use crate::expand::locale::{active_str_indexing, utf8_char_count};
use crate::expand::zsh_flags::ParamVal;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

pub(crate) use osh_pattern::has_backref_or_match_flag;

#[inline]
fn byte_offset_to_pos_1based(haystack: &[u8], byte_off: usize, utf8: bool) -> usize {
    let clamped = byte_off.min(haystack.len());
    if utf8 {
        utf8_char_count(&haystack[..clamped]) + 1
    } else {
        clamped + 1
    }
}

fn write_match_vars<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    full_haystack: &[u8],
    offset_base: usize,
    caps: &MatchCaptures,
    set_b: bool,
    set_m: bool,
    utf8: bool,
) -> Result<(), VmError> {
    let policy = ctx.state.core.options;
    if set_m {
        let (ws, we) = caps.whole;
        let s_byte = offset_base + ws;
        let e_byte = offset_base + we;
        let start_1 = byte_offset_to_pos_1based(full_haystack, s_byte, utf8);
        let end_1 = byte_offset_to_pos_1based(full_haystack, e_byte, utf8).saturating_sub(1);
        let matched = full_haystack.get(s_byte..e_byte).unwrap_or_default();
        let sym_m = ctx.state.intern_str("MATCH");
        let sym_mb = ctx.state.intern_str("MBEGIN");
        let sym_me = ctx.state.intern_str("MEND");
        ctx.state.core.scopes.set_var(
            sym_m,
            Value::Scalar(SmallBytes::from_slice(matched)),
            AssignScope::Default,
            &policy,
        )?;
        ctx.state.core.scopes.set_var(
            sym_mb,
            Value::Scalar(SmallBytes::from(start_1.to_string())),
            AssignScope::Default,
            &policy,
        )?;
        ctx.state.core.scopes.set_var(
            sym_me,
            Value::Scalar(SmallBytes::from(end_1.to_string())),
            AssignScope::Default,
            &policy,
        )?;
    }
    if set_b {
        let mut match_arr = Vec::with_capacity(caps.groups.len());
        let mut mbegin_arr = Vec::with_capacity(caps.groups.len());
        let mut mend_arr = Vec::with_capacity(caps.groups.len());
        for group in &caps.groups {
            if let Some((gs, ge)) = *group {
                let s_byte = offset_base + gs;
                let e_byte = offset_base + ge;
                let start_1 = byte_offset_to_pos_1based(full_haystack, s_byte, utf8);
                let end_1 =
                    byte_offset_to_pos_1based(full_haystack, e_byte, utf8).saturating_sub(1);
                let slice = full_haystack.get(s_byte..e_byte).unwrap_or_default();
                match_arr.push(SmallBytes::from_slice(slice));
                mbegin_arr.push(SmallBytes::from(start_1.to_string()));
                mend_arr.push(SmallBytes::from(end_1.to_string()));
            } else {
                match_arr.push(SmallBytes::empty());
                mbegin_arr.push(SmallBytes::from("-1"));
                mend_arr.push(SmallBytes::from("-1"));
            }
        }
        let sym_match = ctx.state.intern_str("match");
        let sym_mbegin = ctx.state.intern_str("mbegin");
        let sym_mend = ctx.state.intern_str("mend");
        ctx.state.core.scopes.set_var(
            sym_match,
            Value::DenseArray(match_arr),
            AssignScope::Default,
            &policy,
        )?;
        ctx.state.core.scopes.set_var(
            sym_mbegin,
            Value::DenseArray(mbegin_arr),
            AssignScope::Default,
            &policy,
        )?;
        ctx.state.core.scopes.set_var(
            sym_mend,
            Value::DenseArray(mend_arr),
            AssignScope::Default,
            &policy,
        )?;
    }
    Ok(())
}

/// Populates `match`/`mbegin`/`mend` and/or `MATCH`/`MBEGIN`/`MEND` for a trim span
/// `full_haystack[span_start..span_end]` matched by `pat_bytes`.
#[expect(
    clippy::too_many_arguments,
    reason = "trim capture update passes haystack, matched span, pattern bytes, nocase, and (#b)/(#m) flags"
)]
pub(crate) fn record_trim_captures<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    full_haystack: &[u8],
    span_start: usize,
    span_end: usize,
    pat_bytes: &[u8],
    nocase: bool,
    set_b: bool,
    set_m: bool,
) -> Result<(), VmError> {
    let utf8 = active_str_indexing(ctx).is_utf8();
    let pat = compile_pattern_bytes(
        pat_bytes,
        PatternOpts {
            extended_glob: true,
            ..PatternOpts::of(&ctx.state.syntax_view(), nocase)
        },
    )
    .with_multibyte(utf8);
    if let Some(caps) = pat.captures_whole(&full_haystack[span_start..span_end]) {
        write_match_vars(ctx, full_haystack, span_start, &caps, set_b, set_m, utf8)?;
    }
    Ok(())
}

/// Evaluates a single string replacement with `(#b)`/`(#m)` captures using a custom
/// per-match replacement evaluator (used by glob qualifier `:s/.../` under `HIST_SUBST_PATTERN`).
pub(crate) fn replace_slice_with_backrefs<W, B, F>(
    ctx: &mut ExecCtx<'_, W, B>,
    input: SmallBytes,
    pat_bytes: &[u8],
    mode: ReplaceMode,
    nocase: bool,
    mut expand_rep: F,
) -> Result<SmallBytes, VmError>
where
    W: OsWorld,
    B: BuiltinDispatcher<W>,
    F: FnMut(&mut ExecCtx<'_, W, B>) -> Result<SmallBytes, VmError>,
{
    let (set_b, set_m) = has_backref_or_match_flag(pat_bytes);
    let utf8 = active_str_indexing(ctx).is_utf8();
    let pat = compile_pattern_bytes(
        pat_bytes,
        PatternOpts {
            extended_glob: true,
            ..PatternOpts::of(&ctx.state.syntax_view(), nocase)
        },
    )
    .with_multibyte(utf8);
    replace_one_with_captures(ctx, &pat, input, mode, set_b, set_m, utf8, &mut expand_rep)
}

/// Evaluates `${var/(#b)pat/rep}` and `${var/(#m)pat/rep}` directly through `osh-pattern`,
/// populating `match`/`mbegin`/`mend` and `MATCH`/`MBEGIN`/`MEND`, and expanding `replacement`
/// per match.
pub(crate) fn replace_with_backrefs<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    val: ParamVal,
    pat_bytes: &[u8],
    replacement: WordId,
    mode: ReplaceMode,
    nocase: bool,
) -> Result<ParamVal, VmError> {
    let (set_b, set_m) = has_backref_or_match_flag(pat_bytes);
    let utf8 = active_str_indexing(ctx).is_utf8();
    let pat = compile_pattern_bytes(
        pat_bytes,
        PatternOpts {
            extended_glob: true,
            ..PatternOpts::of(&ctx.state.syntax_view(), nocase)
        },
    )
    .with_multibyte(utf8);
    let mut replace_one = |s: SmallBytes| {
        replace_one_with_captures(ctx, &pat, s, mode, set_b, set_m, utf8, |c| {
            expand_word_scalar(c, unit, replacement)
        })
    };

    match val {
        ParamVal::Unset => Ok(ParamVal::Unset),
        ParamVal::Scalar(s) => Ok(ParamVal::Scalar(replace_one(s)?)),
        ParamVal::Array(elems) => {
            let mut out = Vec::with_capacity(elems.len());
            for e in elems {
                out.push(replace_one(e)?);
            }
            Ok(ParamVal::Array(out))
        }
        ParamVal::Assoc(pairs) => {
            let mut out = Vec::with_capacity(pairs.len());
            for (k, v) in pairs {
                out.push((k, replace_one(v)?));
            }
            Ok(ParamVal::Assoc(out))
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared capture-replacement loop threads ctx, pattern, input, mode, (#b)/(#m) flags, utf8, and callback"
)]
fn replace_one_with_captures<W, B, F>(
    ctx: &mut ExecCtx<'_, W, B>,
    pat: &osh_pattern::Pattern,
    input: SmallBytes,
    mode: ReplaceMode,
    set_b: bool,
    set_m: bool,
    utf8: bool,
    mut expand_rep: F,
) -> Result<SmallBytes, VmError>
where
    W: OsWorld,
    B: BuiltinDispatcher<W>,
    F: FnMut(&mut ExecCtx<'_, W, B>) -> Result<SmallBytes, VmError>,
{
    let hay = input.as_bytes();
    let mut out = Vec::with_capacity(hay.len());
    let mut last = 0usize;
    let mut pos = 0usize;
    while pos <= hay.len() {
        let Some(caps) = pat.captures_at(hay, pos, mode) else {
            break;
        };
        let (ws, we) = caps.whole;
        out.extend_from_slice(&hay[last..ws]);
        write_match_vars(ctx, hay, 0, &caps, set_b, set_m, utf8)?;
        let rep = expand_rep(ctx)?;
        out.extend_from_slice(rep.as_bytes());
        last = we;
        if !matches!(mode, ReplaceMode::All) {
            break;
        }
        if we > ws {
            if we >= hay.len() {
                break;
            }
            pos = we;
        } else if we < hay.len() {
            let step = if utf8 {
                crate::expand::locale::decode_first_utf8_char(&hay[we..]).map_or(1, char::len_utf8)
            } else {
                1
            };
            out.extend_from_slice(&hay[we..we + step]);
            last = we + step;
            pos = last;
        } else {
            break;
        }
    }
    out.extend_from_slice(&hay[last..]);
    Ok(SmallBytes::from(out))
}
