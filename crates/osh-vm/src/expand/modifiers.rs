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
        ZshModifier::Lower => Ok(val.map_strings(to_lower_bytes)),
        ZshModifier::Upper => Ok(val.map_strings(to_upper_bytes)),
        ZshModifier::Quote => Ok(val.map_strings(|s| zsh_quote_backslash(s.as_bytes()))),
        ZshModifier::Unquote => Ok(val.map_strings(|s| zsh_unquote(s.as_bytes()))),
        ZshModifier::Absolute => {
            let cwd = ctx
                .world
                .getcwd()
                .map(|c| c.as_bytes().to_vec())
                .unwrap_or_else(|_| b"/".to_vec());
            Ok(val.map_strings(|s| make_absolute(&cwd, s.as_bytes())))
        }
        ZshModifier::Realpath => {
            let cwd = ctx
                .world
                .getcwd()
                .map(|c| c.as_bytes().to_vec())
                .unwrap_or_else(|_| b"/".to_vec());
            Ok(val.map_strings(|s| make_realpath(&cwd, s.as_bytes())))
        }
        ZshModifier::Physical => {
            let cwd = ctx
                .world
                .getcwd()
                .map(|c| c.as_bytes().to_vec())
                .unwrap_or_else(|_| b"/".to_vec());
            Ok(val.map_strings(|s| make_physical_realpath(&cwd, s.as_bytes())))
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
        ZshModifier::Substitute {
            pattern,
            replacement,
            global,
        } => {
            let pat_bytes = expand_word_scalar(ctx, unit, *pattern)?;
            let rep_bytes = expand_word_scalar(ctx, unit, *replacement)?;
            if ctx.state.extra_option("histsubstpattern", false) {
                let pat = compile_pattern_bytes(pat_bytes.as_bytes(), PatternOpts::default());
                let mode = if *global {
                    ReplaceMode::All
                } else {
                    ReplaceMode::First
                };
                Ok(val.map_strings(|s| pat.replace(s.as_bytes(), rep_bytes.as_bytes(), mode)))
            } else {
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

pub(crate) fn natural_cmp(a: &[u8], b: &[u8]) -> Ordering {
    natural_cmp_inner(a, b, false)
}

pub(crate) fn natural_cmp_ci(a: &[u8], b: &[u8]) -> Ordering {
    natural_cmp_inner(a, b, true)
}

fn natural_cmp_inner(a: &[u8], b: &[u8], ci: bool) -> Ordering {
    let mut ia = 0;
    let mut ib = 0;
    while ia < a.len() && ib < b.len() {
        if a[ia].is_ascii_digit() && b[ib].is_ascii_digit() {
            let sa = ia;
            while ia < a.len() && a[ia].is_ascii_digit() {
                ia += 1;
            }
            let sb = ib;
            while ib < b.len() && b[ib].is_ascii_digit() {
                ib += 1;
            }
            let na = std::str::from_utf8(&a[sa..ia])
                .ok()
                .and_then(|s| s.parse::<u128>().ok())
                .unwrap_or(0);
            let nb = std::str::from_utf8(&b[sb..ib])
                .ok()
                .and_then(|s| s.parse::<u128>().ok())
                .unwrap_or(0);
            let ord = na.cmp(&nb);
            if ord != Ordering::Equal {
                return ord;
            }
        } else {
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
    }
    a.len().cmp(&b.len())
}

/// Zsh `(q)` / `:q` backslash quoting.
pub(crate) fn zsh_quote_backslash(input: &[u8]) -> SmallBytes {
    if input.is_empty() {
        return SmallBytes::from_slice(b"''");
    }
    let mut out = Vec::with_capacity(input.len() + 8);
    for &b in input {
        if matches!(
            b,
            b' ' | b'\t'
                | b'\n'
                | b'\\'
                | b'\''
                | b'"'
                | b'$'
                | b'`'
                | b'*'
                | b'?'
                | b'['
                | b']'
                | b'('
                | b')'
                | b'{'
                | b'}'
                | b'|'
                | b'&'
                | b';'
                | b'<'
                | b'>'
                | b'#'
                | b'~'
                | b'!'
        ) {
            out.push(b'\\');
        }
        out.push(b);
    }
    SmallBytes::from(out)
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

/// Zsh `(q+)` minimal readable quoting: unquoted if safe, `$'...'` for control bytes, else `'...'`.
pub(crate) fn zsh_quote_plus(input: &[u8]) -> SmallBytes {
    if input.is_empty() {
        return SmallBytes::from("''");
    }
    let has_ctrl = input.iter().any(|&b| b < 0x20 || b == 0x7f);
    if has_ctrl {
        let mut out = Vec::with_capacity(input.len() + 6);
        out.extend_from_slice(b"$'");
        for &b in input {
            match b {
                0x07 => out.extend_from_slice(b"\\a"),
                0x08 => out.extend_from_slice(b"\\b"),
                0x1b => out.extend_from_slice(b"\\e"),
                0x0c => out.extend_from_slice(b"\\f"),
                b'\n' => out.extend_from_slice(b"\\n"),
                b'\r' => out.extend_from_slice(b"\\r"),
                b'\t' => out.extend_from_slice(b"\\t"),
                0x0b => out.extend_from_slice(b"\\v"),
                b'\\' => out.extend_from_slice(b"\\\\"),
                b'\'' => out.extend_from_slice(b"\\'"),
                0..=0x1f | 0x7f => {
                    out.extend_from_slice(format!("\\x{b:02x}").as_bytes());
                }
                _ => out.push(b),
            }
        }
        out.push(b'\'');
        return SmallBytes::from(out);
    }
    let all_safe = input.iter().all(|&b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'_' | b'-' | b'.' | b'/' | b':' | b'@' | b',' | b'+' | b'%'
            )
    });
    if all_safe {
        SmallBytes::from_slice(input)
    } else {
        zsh_quote_single(input)
    }
}

/// Zsh `(#)` flag: converts an integer codepoint string into its UTF-8 character.
pub(crate) fn zsh_codepoint_to_utf8(input: &[u8]) -> SmallBytes {
    let Some(val) = crate::arith::parse::parse_zsh_number(input) else {
        return SmallBytes::empty();
    };
    let n = val.to_int();
    if let Ok(code) = u32::try_from(n)
        && let Some(ch) = char::from_u32(code)
    {
        let mut buf = [0u8; 4];
        return SmallBytes::from_slice(ch.encode_utf8(&mut buf).as_bytes());
    }
    SmallBytes::empty()
}

/// Zsh `(l:w::s1::s2:)` / `(r:w::s1::s2:)` left/right padding and truncation.
pub(crate) fn apply_zsh_pad(s: SmallBytes, raw: &[u8]) -> SmallBytes {
    let is_left = raw[0] == b'l';
    let mut pos = 1usize;
    let Some(&delim) = raw.get(pos) else {
        return s;
    };
    let width_bytes = read_pad_delim_arg(raw, &mut pos);
    let width = crate::arith::parse::parse_zsh_number(width_bytes)
        .map_or(0, |v| v.to_int().max(0) as usize);
    let pad_bytes = if raw.get(pos) == Some(&delim) {
        read_pad_delim_arg(raw, &mut pos)
    } else {
        b" "
    };
    let once_bytes = if raw.get(pos) == Some(&delim) {
        read_pad_delim_arg(raw, &mut pos)
    } else {
        b""
    };
    let pad_str = if pad_bytes.is_empty() {
        " "
    } else {
        std::str::from_utf8(pad_bytes).unwrap_or(" ")
    };
    let once_str = std::str::from_utf8(once_bytes).unwrap_or("");
    let text = match s.as_str() {
        Ok(t) => t,
        Err(_) => return s,
    };
    let chars: Vec<char> = text.chars().collect();
    if chars.len() == width {
        return s;
    }
    if chars.len() > width {
        let sliced: String = if is_left {
            chars[chars.len() - width..].iter().collect()
        } else {
            chars[..width].iter().collect()
        };
        return SmallBytes::from(sliced);
    }
    let need = width - chars.len();
    let once_chars: Vec<char> = once_str.chars().collect();
    let pad_chars: Vec<char> = pad_str.chars().collect();
    let mut out = String::with_capacity(width);
    if is_left {
        let once_take = once_chars.len().min(need);
        let fill_need = need - once_take;
        if fill_need > 0 && !pad_chars.is_empty() {
            let plen = pad_chars.len();
            let start = (plen - (fill_need % plen)) % plen;
            for k in 0..fill_need {
                out.push(pad_chars[(start + k) % plen]);
            }
        }
        for &ch in &once_chars[once_chars.len() - once_take..] {
            out.push(ch);
        }
        out.push_str(text);
    } else {
        out.push_str(text);
        let once_take = once_chars.len().min(need);
        for &ch in &once_chars[..once_take] {
            out.push(ch);
        }
        let fill_need = need - once_take;
        if fill_need > 0 && !pad_chars.is_empty() {
            let plen = pad_chars.len();
            for k in 0..fill_need {
                out.push(pad_chars[k % plen]);
            }
        }
    }
    SmallBytes::from(out)
}

fn read_pad_delim_arg<'a>(raw: &'a [u8], pos: &mut usize) -> &'a [u8] {
    let Some(&open) = raw.get(*pos) else {
        return b"";
    };
    *pos += 1;
    let close = match open {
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
    let arg = &raw[start..*pos];
    if *pos < raw.len() && raw[*pos] == close {
        *pos += 1;
    }
    arg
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
