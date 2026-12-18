//! Backreference (`(#b)`) and full-match (`(#m)`) capture support for `${var/pat/rep}` and
//! `${var#pat}` / `${var%pat}` via glob-to-regex capture translation.

use osh_core::SmallBytes;
use osh_hir::{AssignScope, HirUnit, ReplaceMode, WordId};
use osh_state::Value;
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::expand::expand_word_scalar;
use crate::expand::locale::{active_str_indexing, utf8_char_count};
use crate::expand::zsh_flags::ParamVal;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Scans unescaped `(#...)` glob flag groups outside `[...]` and returns `(has_b, has_m)`.
pub(crate) fn has_backref_or_match_flag(pat: &[u8]) -> (bool, bool) {
    let mut has_b = false;
    let mut has_m = false;
    let mut in_bracket = false;
    let mut i = 0usize;
    while i < pat.len() {
        if pat[i] == b'\\' {
            i = (i + 2).min(pat.len());
            continue;
        }
        if in_bracket {
            if pat[i..].starts_with(b"[:")
                && let Some(rel) = pat[i + 2..].windows(2).position(|w| w == b":]")
            {
                i += 2 + rel + 2;
                continue;
            }
            if pat[i] == b']' {
                in_bracket = false;
            }
            i += 1;
            continue;
        }
        if pat[i] == b'[' {
            in_bracket = true;
            i += 1;
            if pat.get(i) == Some(&b'^') || pat.get(i) == Some(&b'!') {
                i += 1;
            }
            if pat.get(i) == Some(&b']') {
                i += 1;
            }
            continue;
        }
        if pat[i..].starts_with(b"(#")
            && let Some(rel) = pat[i + 2..].iter().position(|&c| c == b')')
        {
            let body = &pat[i + 2..i + 2 + rel];
            if body.first() != Some(&b'q') {
                if body.contains(&b'b') {
                    has_b = true;
                }
                if body.contains(&b'm') {
                    has_m = true;
                }
            }
            i += 2 + rel + 1;
            continue;
        }
        i += 1;
    }
    (has_b, has_m)
}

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
    caps: &regex::bytes::Captures<'_>,
    set_b: bool,
    set_m: bool,
    utf8: bool,
) -> Result<(), VmError> {
    let policy = ctx.state.policy.clone();
    if set_m && let Some(m0) = caps.get(0) {
        let s_byte = offset_base + m0.start();
        let e_byte = offset_base + m0.end();
        let start_1 = byte_offset_to_pos_1based(full_haystack, s_byte, utf8);
        let end_1 = byte_offset_to_pos_1based(full_haystack, e_byte, utf8).saturating_sub(1);
        let sym_m = ctx.state.intern_str("MATCH");
        let sym_mb = ctx.state.intern_str("MBEGIN");
        let sym_me = ctx.state.intern_str("MEND");
        ctx.state.scopes.set_var(
            sym_m,
            Value::Scalar(SmallBytes::from_slice(m0.as_bytes())),
            AssignScope::Default,
            &policy,
        )?;
        ctx.state.scopes.set_var(
            sym_mb,
            Value::Scalar(SmallBytes::from(start_1.to_string())),
            AssignScope::Default,
            &policy,
        )?;
        ctx.state.scopes.set_var(
            sym_me,
            Value::Scalar(SmallBytes::from(end_1.to_string())),
            AssignScope::Default,
            &policy,
        )?;
    }
    if set_b {
        let mut match_arr = Vec::with_capacity(caps.len().saturating_sub(1));
        let mut mbegin_arr = Vec::with_capacity(caps.len().saturating_sub(1));
        let mut mend_arr = Vec::with_capacity(caps.len().saturating_sub(1));
        for i in 1..caps.len() {
            if let Some(m) = caps.get(i) {
                let s_byte = offset_base + m.start();
                let e_byte = offset_base + m.end();
                let start_1 = byte_offset_to_pos_1based(full_haystack, s_byte, utf8);
                let end_1 =
                    byte_offset_to_pos_1based(full_haystack, e_byte, utf8).saturating_sub(1);
                match_arr.push(SmallBytes::from_slice(m.as_bytes()));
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
        ctx.state.scopes.set_var(
            sym_match,
            Value::DenseArray(match_arr),
            AssignScope::Default,
            &policy,
        )?;
        ctx.state.scopes.set_var(
            sym_mbegin,
            Value::DenseArray(mbegin_arr),
            AssignScope::Default,
            &policy,
        )?;
        ctx.state.scopes.set_var(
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
    let re_str = glob_to_capture_regex_opts(pat_bytes, ReplaceMode::Whole, utf8);
    let Ok(re) = regex::bytes::RegexBuilder::new(&re_str)
        .case_insensitive(nocase)
        .dot_matches_new_line(true)
        .unicode(false)
        .build()
    else {
        return Ok(());
    };
    if let Some(caps) = re.captures(&full_haystack[span_start..span_end]) {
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
    let re_str = glob_to_capture_regex_opts(pat_bytes, mode, utf8);
    let Ok(re) = regex::bytes::RegexBuilder::new(&re_str)
        .case_insensitive(nocase)
        .dot_matches_new_line(true)
        .unicode(false)
        .build()
    else {
        return Ok(input);
    };
    let hay = input.as_bytes();
    let mut out = Vec::with_capacity(hay.len());
    let mut last = 0usize;
    let mut pos = 0usize;
    while pos <= hay.len() {
        let Some(caps) = re.captures_at(hay, pos) else {
            break;
        };
        let Some(m0) = caps.get(0) else {
            break;
        };
        out.extend_from_slice(&hay[last..m0.start()]);
        write_match_vars(ctx, hay, 0, &caps, set_b, set_m, utf8)?;
        let rep = expand_rep(ctx)?;
        out.extend_from_slice(rep.as_bytes());
        last = m0.end();
        if !matches!(mode, ReplaceMode::All) {
            break;
        }
        if m0.end() > m0.start() {
            if m0.end() >= hay.len() {
                break;
            }
            pos = m0.end();
        } else if m0.end() < hay.len() {
            let step = if utf8 {
                crate::expand::locale::decode_first_utf8_char(&hay[m0.end()..])
                    .map_or(1, char::len_utf8)
            } else {
                1
            };
            out.extend_from_slice(&hay[m0.end()..m0.end() + step]);
            last = m0.end() + step;
            pos = last;
        } else {
            break;
        }
    }
    out.extend_from_slice(&hay[last..]);
    Ok(SmallBytes::from(out))
}

/// Evaluates `${var/(#b)pat/rep}` and `${var/(#m)pat/rep}` by translating the glob pattern to a
/// byte regex with captures, populating `match`/`mbegin`/`mend` and `MATCH`/`MBEGIN`/`MEND`,
/// and expanding `replacement` per match.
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
    let re_str = glob_to_capture_regex_opts(pat_bytes, mode, utf8);
    let Ok(re) = regex::bytes::RegexBuilder::new(&re_str)
        .case_insensitive(nocase)
        .dot_matches_new_line(true)
        .unicode(false)
        .build()
    else {
        return Ok(val);
    };
    let mut replace_one = |s: SmallBytes| -> Result<SmallBytes, VmError> {
        let hay = s.as_bytes();
        let mut out = Vec::with_capacity(hay.len());
        let mut last = 0usize;
        let mut pos = 0usize;
        while pos <= hay.len() {
            let Some(caps) = re.captures_at(hay, pos) else {
                break;
            };
            let Some(m0) = caps.get(0) else {
                break;
            };
            out.extend_from_slice(&hay[last..m0.start()]);
            write_match_vars(ctx, hay, 0, &caps, set_b, set_m, utf8)?;
            let rep = expand_word_scalar(ctx, unit, replacement)?;
            out.extend_from_slice(rep.as_bytes());
            last = m0.end();
            if !matches!(mode, ReplaceMode::All) {
                break;
            }
            if m0.end() > m0.start() {
                if m0.end() >= hay.len() {
                    break;
                }
                pos = m0.end();
            } else if m0.end() < hay.len() {
                let step = if utf8 {
                    crate::expand::locale::decode_first_utf8_char(&hay[m0.end()..])
                        .map_or(1, char::len_utf8)
                } else {
                    1
                };
                out.extend_from_slice(&hay[m0.end()..m0.end() + step]);
                last = m0.end() + step;
                pos = last;
            } else {
                break;
            }
        }
        out.extend_from_slice(&hay[last..]);
        Ok(SmallBytes::from(out))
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

pub(crate) fn glob_to_capture_regex(pat: &[u8], mode: ReplaceMode) -> String {
    glob_to_capture_regex_opts(pat, mode, false)
}

pub(crate) fn glob_to_capture_regex_opts(pat: &[u8], mode: ReplaceMode, multibyte: bool) -> String {
    let mut out = String::with_capacity(pat.len() * 2 + 4);
    if matches!(mode, ReplaceMode::Prefix | ReplaceMode::Whole) {
        out.push_str("\\A");
    }
    let mut i = 0usize;
    let mut in_bracket = false;
    let mut capture_groups = false;
    while i < pat.len() {
        if !in_bracket
            && pat[i..].starts_with(b"(#")
            && let Some(rel) = pat[i + 2..].iter().position(|&c| c == b')')
        {
            let body = &pat[i + 2..i + 2 + rel];
            if body.first() != Some(&b'q') {
                for &fb in body {
                    match fb {
                        b's' => out.push_str("\\A"),
                        b'e' => out.push_str("\\z"),
                        b'i' => out.push_str("(?i)"),
                        b'I' => out.push_str("(?-i)"),
                        b'b' => capture_groups = true,
                        b'B' => capture_groups = false,
                        _ => {}
                    }
                }
            }
            i += 2 + rel + 1;
            continue;
        }
        let b = pat[i];
        if b == b'\\' && i + 1 < pat.len() {
            let next = pat[i + 1];
            push_regex_literal_byte(&mut out, next);
            i += 2;
            continue;
        }
        if in_bracket {
            if pat[i..].starts_with(b"[:")
                && let Some(rel) = pat[i + 2..].windows(2).position(|w| w == b":]")
            {
                let class_len = 2 + rel + 2;
                for &cb in &pat[i..i + class_len] {
                    out.push(cb as char);
                }
                i += class_len;
                continue;
            }
            if b == b']' {
                in_bracket = false;
                out.push(']');
            } else if matches!(b, b'[' | b'&' | b'~') {
                out.push('\\');
                out.push(b as char);
            } else if !(0x20..0x80).contains(&b) {
                push_hex_byte(&mut out, b);
            } else {
                out.push(b as char);
            }
            i += 1;
            continue;
        }
        match b {
            b'[' => {
                in_bracket = true;
                out.push('[');
                if pat.get(i + 1) == Some(&b'!') || pat.get(i + 1) == Some(&b'^') {
                    out.push('^');
                    i += 2;
                    if pat.get(i) == Some(&b']') {
                        out.push_str("\\]");
                        i += 1;
                    }
                    continue;
                }
                if pat.get(i + 1) == Some(&b']') {
                    out.push_str("\\]");
                    i += 2;
                    continue;
                }
            }
            b'*' => out.push_str(".*"),
            b'?' => {
                if multibyte {
                    out.push_str(
                        "(?:[\\x00-\\x7f]|[\\xc2-\\xdf][\\x80-\\xbf]|[\\xe0-\\xef][\\x80-\\xbf]{2}|[\\xf0-\\xf4][\\x80-\\xbf]{3}|.)",
                    );
                } else {
                    out.push('.');
                }
            }
            b'(' => {
                if capture_groups {
                    out.push('(');
                } else {
                    out.push_str("(?:");
                }
            }
            b')' | b'|' => out.push(b as char),
            b'#' => {
                if pat.get(i + 1) == Some(&b'#') {
                    out.push('+');
                    i += 2;
                    continue;
                }
                out.push('*');
            }
            _ => push_regex_literal_byte(&mut out, b),
        }
        i += 1;
    }
    if matches!(mode, ReplaceMode::Suffix | ReplaceMode::Whole) {
        out.push_str("\\z");
    }
    out
}

fn push_hex_byte(out: &mut String, b: u8) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.push_str("\\x");
    out.push(HEX[(b >> 4) as usize] as char);
    out.push(HEX[(b & 0x0f) as usize] as char);
}

fn push_regex_literal_byte(out: &mut String, b: u8) {
    if !(0x20..0x80).contains(&b) {
        push_hex_byte(out, b);
    } else {
        let ch = b as char;
        if matches!(
            ch,
            '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
}
