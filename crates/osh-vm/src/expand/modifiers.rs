//! Zsh history-style trailing parameter modifiers (`:h`, `:t`, `:r`, `:e`, `:l`, `:u`, `:q`, `:Q`, `:s/.../.../`).

use std::cmp::Ordering;

use osh_core::SmallBytes;
use osh_hir::{HirUnit, ReplaceMode, ZshModifier};
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::expand::expand_word_scalar;
use crate::expand::modifiers_path::{
    make_absolute, make_physical_realpath, make_realpath, path_ext, path_head, path_head_n,
    path_root, path_tail, path_tail_n,
};
use crate::expand::param::slice_ops::{StrIndexing, active_str_indexing};
use crate::expand::zsh_flags::{ParamVal, to_lower_bytes, to_upper_bytes};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Applies Zsh history-style trailing modifiers in order.
pub(crate) fn apply_zsh_modifiers<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    mut val: ParamVal,
    modifiers: &[ZshModifier],
) -> Result<ParamVal, VmError> {
    for modifier in modifiers {
        val = apply_single_modifier(ctx, unit, val, modifier)?;
    }
    Ok(val)
}

fn apply_single_modifier<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    val: ParamVal,
    modifier: &ZshModifier,
) -> Result<ParamVal, VmError> {
    match modifier {
        ZshModifier::Head => Ok(val.map_strings(path_head)),
        ZshModifier::HeadCount(n) => Ok(val.map_strings(|s| path_head_n(s, *n))),
        ZshModifier::Tail => Ok(val.map_strings(path_tail)),
        ZshModifier::TailCount(n) => Ok(val.map_strings(|s| path_tail_n(s, *n))),
        ZshModifier::Root => Ok(val.map_strings(path_root)),
        ZshModifier::Extension => Ok(val.map_strings(path_ext)),
        ZshModifier::Lower => {
            let indexing = active_str_indexing(ctx);
            Ok(val.map_strings(|s| to_lower_bytes(s, indexing)))
        }
        ZshModifier::Upper => {
            let indexing = active_str_indexing(ctx);
            Ok(val.map_strings(|s| to_upper_bytes(s, indexing)))
        }
        ZshModifier::Quote => {
            let equals_opt = ctx.state.hot_opt(osh_state::HotOptions::EQUALS);
            let indexing = active_str_indexing(ctx);
            Ok(val.map_strings(|s| {
                if s.is_empty() {
                    s
                } else {
                    zsh_quote_backslash(s.as_bytes(), equals_opt, indexing)
                }
            }))
        }
        ZshModifier::Unquote => Ok(val.map_strings(|s| zsh_unquote(s.as_bytes()))),
        ZshModifier::Absolute | ZshModifier::Realpath | ZshModifier::Physical => {
            let cwd = ctx
                .world
                .getcwd()
                .map(|c| c.as_bytes().to_vec())
                .unwrap_or_else(|_| b"/".to_vec());
            let f = match modifier {
                ZshModifier::Absolute => make_absolute,
                ZshModifier::Realpath => make_realpath,
                _ => make_physical_realpath,
            };
            Ok(val.map_strings(|s| f(&cwd, s.as_bytes())))
        }
        ZshModifier::Repeat { max, inner } => {
            let mut cur = val;
            let limit = max.unwrap_or(10_000);
            for _ in 0..limit {
                let next = apply_single_modifier(ctx, unit, cur.clone(), inner)?;
                if max.is_none() && next == cur {
                    return Ok(next);
                }
                cur = next;
            }
            Ok(cur)
        }
        ZshModifier::WordApply { sep, inner } => {
            apply_word_modifier(ctx, unit, val, sep.as_ref(), inner)
        }
        ZshModifier::Substitute {
            pattern,
            replacement,
            global,
        } => {
            let pat_bytes = expand_word_scalar(ctx, unit, *pattern)?;
            if ctx.state.hot_opt(osh_state::HotOptions::HIST_SUBST_PATTERN) {
                let (eff_pat, mode) = parse_hist_subst_anchors(pat_bytes.as_bytes(), *global);
                let ext_glob = ctx.state.syntax.extended_glob;
                if ext_glob {
                    let (has_b, has_m) =
                        crate::expand::param::backref::has_backref_or_match_flag(eff_pat);
                    if has_b || has_m {
                        return crate::expand::param::backref::replace_with_backrefs(
                            ctx,
                            unit,
                            val,
                            eff_pat,
                            *replacement,
                            mode,
                            false,
                        );
                    }
                }
                let rep_bytes = expand_word_scalar(ctx, unit, *replacement)?;
                let pat = compile_pattern_bytes(
                    eff_pat,
                    PatternOpts {
                        extended_glob: ext_glob,
                        ..PatternOpts::default()
                    },
                );
                Ok(val.map_strings(|s| pat.replace(s.as_bytes(), rep_bytes.as_bytes(), mode)))
            } else {
                let rep_bytes = expand_word_scalar(ctx, unit, *replacement)?;
                Ok(val.map_strings(|s| {
                    subst_literal_bytes(
                        s.as_bytes(),
                        pat_bytes.as_bytes(),
                        rep_bytes.as_bytes(),
                        *global,
                    )
                }))
            }
        }
    }
}

/// Strips leading `#%`, `#`, or `%` anchors from a `HIST_SUBST_PATTERN` `:s` pattern.
pub(crate) fn parse_hist_subst_anchors(pat: &[u8], global: bool) -> (&[u8], ReplaceMode) {
    if let Some(rest) = pat.strip_prefix(b"#%") {
        (rest, ReplaceMode::Whole)
    } else if let Some(rest) = pat.strip_prefix(b"#") {
        (rest, ReplaceMode::Prefix)
    } else if let Some(rest) = pat.strip_prefix(b"%") {
        (rest, ReplaceMode::Suffix)
    } else if global {
        (pat, ReplaceMode::All)
    } else {
        (pat, ReplaceMode::First)
    }
}

pub(crate) fn natural_cmp(a: &[u8], b: &[u8]) -> Ordering {
    natural_cmp_inner(a, b, false, false)
}

pub(crate) fn natural_cmp_ci(a: &[u8], b: &[u8]) -> Ordering {
    natural_cmp_inner(a, b, true, false)
}

pub(crate) fn natural_cmp_signed(a: &[u8], b: &[u8], ci: bool) -> Ordering {
    natural_cmp_inner(a, b, ci, true)
}

fn parse_signed_run(s: &[u8], i: &mut usize, signed: bool) -> Option<i128> {
    let start = *i;
    let neg = signed && s.get(*i) == Some(&b'-') && s.get(*i + 1).is_some_and(u8::is_ascii_digit);
    if neg {
        *i += 1;
    }
    let digits_start = *i;
    while *i < s.len() && s[*i].is_ascii_digit() {
        *i += 1;
    }
    if *i == digits_start {
        *i = start;
        return None;
    }
    let mag = std::str::from_utf8(&s[digits_start..*i])
        .ok()
        .and_then(|t| t.parse::<i128>().ok())
        .unwrap_or(0);
    Some(if neg { -mag } else { mag })
}

fn natural_cmp_inner(a: &[u8], b: &[u8], ci: bool, signed: bool) -> Ordering {
    let mut ia = 0;
    let mut ib = 0;
    while ia < a.len() && ib < b.len() {
        let a_is_num = a[ia].is_ascii_digit()
            || (signed && a[ia] == b'-' && a.get(ia + 1).is_some_and(u8::is_ascii_digit));
        let b_is_num = b[ib].is_ascii_digit()
            || (signed && b[ib] == b'-' && b.get(ib + 1).is_some_and(u8::is_ascii_digit));
        if a_is_num
            && b_is_num
            && let (Some(na), Some(nb)) = (
                parse_signed_run(a, &mut ia, signed),
                parse_signed_run(b, &mut ib, signed),
            )
        {
            let ord = na.cmp(&nb);
            if ord != Ordering::Equal {
                return ord;
            }
            continue;
        }
        let ca = if ci {
            a[ia].to_ascii_lowercase()
        } else {
            a[ia]
        };
        let cb = if ci {
            b[ib].to_ascii_lowercase()
        } else {
            b[ib]
        };
        let ord = ca.cmp(&cb);
        if ord != Ordering::Equal {
            return ord;
        }
        ia += 1;
        ib += 1;
    }
    a.len().cmp(&b.len())
}

/// Zsh `(b)` pattern-only quoting: escapes glob metacharacters so `${~${(b)var}}` matches literally.
pub(crate) fn zsh_quote_pattern(input: &[u8]) -> SmallBytes {
    let mut out = Vec::with_capacity(input.len() + 8);
    for &b in input {
        if b"\\*?[]()|^~#<>".contains(&b) {
            out.push(b'\\');
        }
        out.push(b);
    }
    SmallBytes::from(out)
}

/// Zsh `(q)` / `:q` backslash quoting with `$'...'` for control/unprintable/invalid bytes.
pub(crate) fn zsh_quote_backslash(
    input: &[u8],
    equals_opt: bool,
    indexing: StrIndexing,
) -> SmallBytes {
    zsh_quote_backslash_inner(input, equals_opt, indexing, false)
}

/// Zsh `(q)` quoting for unquoted fallback words where glob metacharacters (`*`, `?`, `[`, `]`)
/// remain tokenized across `(q)` (`workers/54909`).
pub(crate) fn zsh_quote_backslash_keep_glob(
    input: &[u8],
    equals_opt: bool,
    indexing: StrIndexing,
) -> SmallBytes {
    zsh_quote_backslash_inner(input, equals_opt, indexing, true)
}

fn zsh_quote_backslash_inner(
    input: &[u8],
    equals_opt: bool,
    indexing: StrIndexing,
    keep_glob: bool,
) -> SmallBytes {
    if input.is_empty() {
        return SmallBytes::from_slice(b"''");
    }
    let mut out = Vec::with_capacity(input.len() + 8);
    let mut i = 0usize;
    while i < input.len() {
        let b = input[i];
        if i == 0 && b == b'=' && equals_opt && input.len() > 1 {
            out.extend_from_slice(b"\\=");
            i += 1;
        } else if b < 0x20 || b == 0x7f {
            emit_dollar_quote_byte(b, &mut out);
            i += 1;
        } else if b >= 0x80 {
            if indexing.is_utf8()
                && let Some(ch) = decode_valid_utf8_at(input, i)
            {
                let clen = ch.len_utf8();
                if ch.is_control() {
                    for &cb in &input[i..i + clen] {
                        emit_dollar_quote_byte(cb, &mut out);
                    }
                } else {
                    out.extend_from_slice(&input[i..i + clen]);
                }
                i += clen;
            } else {
                emit_dollar_quote_byte(b, &mut out);
                i += 1;
            }
        } else {
            let needs_escape = if keep_glob {
                b" \\'\"$`(){}|&;<>#~!".contains(&b)
            } else {
                b" \\'\"$`*?[](){}|&;<>#~!".contains(&b)
            };
            if needs_escape {
                out.push(b'\\');
            }
            out.push(b);
            i += 1;
        }
    }
    SmallBytes::from(out)
}

fn common_ctrl_escape(b: u8) -> Option<&'static [u8]> {
    Some(match b {
        0x07 => b"\\a",
        0x08 => b"\\b",
        0x09 => b"\\t",
        0x0a => b"\\n",
        0x0b => b"\\v",
        0x0c => b"\\f",
        0x0d => b"\\r",
        0x1b => b"\\e",
        _ => return None,
    })
}

fn emit_dollar_quote_byte(b: u8, out: &mut Vec<u8>) {
    out.extend_from_slice(b"$'");
    if let Some(esc) = common_ctrl_escape(b) {
        out.extend_from_slice(esc);
    } else {
        out.extend_from_slice(format!("\\{b:03o}").as_bytes());
    }
    out.push(b'\'');
}

pub(crate) fn decode_valid_utf8_at(bytes: &[u8], pos: usize) -> Option<char> {
    let rest = &bytes[pos..];
    match std::str::from_utf8(rest) {
        Ok(s) => s.chars().next(),
        Err(e) if e.valid_up_to() > 0 => std::str::from_utf8(&rest[..e.valid_up_to()])
            .ok()
            .and_then(|s| s.chars().next()),
        Err(_) => None,
    }
}

pub(crate) fn zsh_quote_single(input: &[u8]) -> SmallBytes {
    let mut out = Vec::with_capacity(input.len() + 2);
    out.push(b'\'');
    for &b in input {
        if b == b'\'' {
            out.extend_from_slice(b"'\\''");
        } else {
            out.push(b);
        }
    }
    out.push(b'\'');
    SmallBytes::from(out)
}

pub(crate) fn zsh_quote_double(input: &[u8]) -> SmallBytes {
    let mut out = Vec::with_capacity(input.len() + 2);
    out.push(b'"');
    for &b in input {
        if matches!(b, b'"' | b'\\' | b'$' | b'`') {
            out.push(b'\\');
        }
        out.push(b);
    }
    out.push(b'"');
    SmallBytes::from(out)
}

pub(crate) fn zsh_unquote(input: &[u8]) -> SmallBytes {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;
    while i < input.len() {
        let b = input[i];
        if in_single {
            if b == b'\'' {
                in_single = false;
            } else {
                out.push(b);
            }
            i += 1;
        } else if in_double {
            if b == b'"' {
                in_double = false;
                i += 1;
            } else if b == b'\\' && i + 1 < input.len() {
                out.push(input[i + 1]);
                i += 2;
            } else {
                out.push(b);
                i += 1;
            }
        } else if b == b'\'' {
            in_single = true;
            i += 1;
        } else if b == b'"' {
            in_double = true;
            i += 1;
        } else if b == b'\\' && i + 1 < input.len() {
            out.push(input[i + 1]);
            i += 2;
        } else {
            out.push(b);
            i += 1;
        }
    }
    SmallBytes::from(out)
}

/// Zsh `(q+)` minimal readable quoting: unquoted if safe, `$'...'` for unprintable bytes, else `'...'`.
pub(crate) fn zsh_quote_plus(input: &[u8], rc_quotes: bool, indexing: StrIndexing) -> SmallBytes {
    if input.is_empty() {
        return SmallBytes::from("''");
    }
    let needs_dollar = needs_dollar_quote(input, indexing);
    if needs_dollar {
        let mut out = Vec::with_capacity(input.len() + 6);
        out.extend_from_slice(b"$'");
        let mut i = 0usize;
        while i < input.len() {
            let b = input[i];
            if b >= 0x80
                && indexing.is_utf8()
                && let Some(ch) = decode_valid_utf8_at(input, i)
                && !ch.is_control()
            {
                let clen = ch.len_utf8();
                out.extend_from_slice(&input[i..i + clen]);
                i += clen;
                continue;
            }
            emit_zsh_nicechar(b, &mut out);
            i += 1;
        }
        out.push(b'\'');
        return SmallBytes::from(out);
    }
    if is_safe_unquoted_run(input, indexing) {
        return SmallBytes::from_slice(input);
    }
    if rc_quotes {
        let mut out = Vec::with_capacity(input.len() + 4);
        out.push(b'\'');
        for &b in input {
            if b == b'\'' {
                out.extend_from_slice(b"''");
            } else {
                out.push(b);
            }
        }
        out.push(b'\'');
        return SmallBytes::from(out);
    }
    // Single-quote with minimal `\'` at boundaries (no leading/trailing empty `''`).
    let mut out = Vec::with_capacity(input.len() + 4);
    let mut in_sq = false;
    for &b in input {
        if b == b'\'' {
            if in_sq {
                out.push(b'\'');
                in_sq = false;
            }
            out.extend_from_slice(b"\\'");
        } else {
            if !in_sq {
                out.push(b'\'');
                in_sq = true;
            }
            out.push(b);
        }
    }
    if in_sq {
        out.push(b'\'');
    }
    SmallBytes::from(out)
}

pub(crate) fn is_safe_unquoted_run(input: &[u8], indexing: StrIndexing) -> bool {
    if input.first() == Some(&b'=') {
        return false;
    }
    let mut i = 0usize;
    while i < input.len() {
        let b = input[i];
        if b < 0x80 {
            if !(b.is_ascii_alphanumeric() || b"_-./:@,+%".contains(&b)) {
                return false;
            }
            i += 1;
        } else if indexing.is_utf8()
            && let Some(ch) = decode_valid_utf8_at(input, i)
            && !ch.is_control()
            && !ch.is_whitespace()
        {
            i += ch.len_utf8();
        } else {
            return false;
        }
    }
    true
}

fn needs_dollar_quote(input: &[u8], indexing: StrIndexing) -> bool {
    let mut i = 0usize;
    while i < input.len() {
        let b = input[i];
        if b < 0x20 || b == 0x7f {
            return true;
        }
        if b >= 0x80 {
            if indexing.is_utf8()
                && let Some(ch) = decode_valid_utf8_at(input, i)
                && !ch.is_control()
            {
                i += ch.len_utf8();
                continue;
            }
            return true;
        }
        i += 1;
    }
    false
}

fn emit_zsh_nicechar(b: u8, out: &mut Vec<u8>) {
    if let Some(esc) = common_ctrl_escape(b) {
        out.extend_from_slice(esc);
        return;
    }
    match b {
        b'\\' => out.extend_from_slice(b"\\\\"),
        b'\'' => out.extend_from_slice(b"\\'"),
        0x00..=0x1f => {
            out.extend_from_slice(b"\\C-");
            out.push(b + 0x40);
        }
        0x7f => out.extend_from_slice(b"\\C-?"),
        0x80..=0xff => {
            let lo = b & 0x7f;
            if lo < 0x20 {
                out.extend_from_slice(b"\\M-\\C-");
                out.push(lo + 0x40);
            } else if lo == 0x7f {
                out.extend_from_slice(b"\\M-\\C-?");
            } else {
                out.extend_from_slice(b"\\M-");
                out.push(lo);
            }
        }
        _ => out.push(b),
    }
}

/// Applies Zsh `:w<mod>` / `:W<delim><sep><delim><mod>` per-word to each scalar element,
/// preserving exact separator runs unmodified between transformed words.
fn apply_word_modifier<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    val: ParamVal,
    sep: Option<&SmallBytes>,
    inner: &ZshModifier,
) -> Result<ParamVal, VmError> {
    let mut transform = |s: SmallBytes| -> Result<SmallBytes, VmError> {
        let bytes = s.as_bytes();
        if bytes.is_empty() {
            return Ok(s);
        }
        let mut emit_word = |out: &mut Vec<u8>, slice: &[u8]| -> Result<(), VmError> {
            let w = SmallBytes::from_slice(slice);
            let res = apply_single_modifier(ctx, unit, ParamVal::Scalar(w), inner)?;
            out.extend_from_slice(res.to_scalar(b" ").as_bytes());
            Ok(())
        };
        let mut out = Vec::with_capacity(bytes.len());
        match sep {
            None => {
                let mut i = 0;
                while i < bytes.len() {
                    let is_ws = bytes[i].is_ascii_whitespace();
                    let start = i;
                    while i < bytes.len() && bytes[i].is_ascii_whitespace() == is_ws {
                        i += 1;
                    }
                    if is_ws {
                        out.extend_from_slice(&bytes[start..i]);
                    } else {
                        emit_word(&mut out, &bytes[start..i])?;
                    }
                }
            }
            Some(sep_sb) if sep_sb.is_empty() => {
                return Ok(
                    apply_single_modifier(ctx, unit, ParamVal::Scalar(s), inner)?.to_scalar(b" "),
                );
            }
            Some(sep_sb) => {
                let pat = sep_sb.as_bytes();
                let mut i = 0;
                while i < bytes.len() {
                    if let Some(rel) = bytes[i..].windows(pat.len()).position(|w| w == pat) {
                        if rel > 0 {
                            emit_word(&mut out, &bytes[i..i + rel])?;
                        }
                        out.extend_from_slice(pat);
                        i += rel + pat.len();
                    } else {
                        emit_word(&mut out, &bytes[i..])?;
                        break;
                    }
                }
            }
        }
        Ok(SmallBytes::from(out))
    };

    match val {
        ParamVal::Unset => Ok(ParamVal::Unset),
        ParamVal::Scalar(s) => Ok(ParamVal::Scalar(transform(s)?)),
        ParamVal::Array(elems) => Ok(ParamVal::Array(
            elems
                .into_iter()
                .map(&mut transform)
                .collect::<Result<Vec<_>, _>>()?,
        )),
        ParamVal::Assoc(pairs) => Ok(ParamVal::Assoc(
            pairs
                .into_iter()
                .map(|(k, v)| Ok((k, transform(v)?)))
                .collect::<Result<Vec<_>, VmError>>()?,
        )),
    }
}

fn subst_literal_bytes(haystack: &[u8], pat: &[u8], rep: &[u8], global: bool) -> SmallBytes {
    if pat.is_empty() {
        return SmallBytes::from_slice(haystack);
    }
    let mut out = Vec::with_capacity(haystack.len());
    let mut i = 0usize;
    let mut replaced = false;
    while i < haystack.len() {
        if (!replaced || global) && haystack[i..].starts_with(pat) {
            append_subst_rhs(&mut out, rep, pat);
            i += pat.len();
            replaced = true;
        } else {
            out.push(haystack[i]);
            i += 1;
        }
    }
    SmallBytes::from(out)
}

fn append_subst_rhs(out: &mut Vec<u8>, rep: &[u8], matched: &[u8]) {
    let mut i = 0usize;
    while i < rep.len() {
        if rep[i] == b'\\' && i + 1 < rep.len() {
            match rep[i + 1] {
                b'&' => {
                    out.push(b'&');
                    i += 2;
                }
                b'\\' => {
                    out.push(b'\\');
                    i += 2;
                }
                _ => {
                    out.push(b'\\');
                    i += 1;
                }
            }
        } else if rep[i] == b'&' {
            out.extend_from_slice(matched);
            i += 1;
        } else {
            out.push(rep[i]);
            i += 1;
        }
    }
}

pub(super) fn apply_case_mod(s: SmallBytes, mode: osh_hir::CaseMode) -> SmallBytes {
    let mut bytes = s.as_bytes().to_vec();
    match mode {
        osh_hir::CaseMode::UpperFirst => {
            if let Some(first) = bytes.first_mut() {
                first.make_ascii_uppercase();
            }
        }
        osh_hir::CaseMode::UpperAll => bytes.make_ascii_uppercase(),
        osh_hir::CaseMode::LowerFirst => {
            if let Some(first) = bytes.first_mut() {
                first.make_ascii_lowercase();
            }
        }
        osh_hir::CaseMode::LowerAll => bytes.make_ascii_lowercase(),
        osh_hir::CaseMode::ToggleFirst => {
            if let Some(first) = bytes.first_mut() {
                toggle_ascii_case(first);
            }
        }
        osh_hir::CaseMode::ToggleAll => {
            for b in &mut bytes {
                toggle_ascii_case(b);
            }
        }
    }
    SmallBytes::from(bytes)
}

fn toggle_ascii_case(b: &mut u8) {
    if b.is_ascii_lowercase() {
        b.make_ascii_uppercase();
    } else if b.is_ascii_uppercase() {
        b.make_ascii_lowercase();
    }
}
