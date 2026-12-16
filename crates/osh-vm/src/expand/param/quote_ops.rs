//! Zsh quoting, escaping, visibility, and padding parameter-expansion flags
//! (`(q-)`, `(qqqq)`, `(V)`, `(g:...)`, `(QX)`, `(pl...)`, simultaneous `(l...r...)`).

use osh_core::SmallBytes;
use osh_hir::ZshParamFlag;

use crate::error::VmError;
use crate::expand::modifiers::{apply_zsh_pad, zsh_quote_single};
use crate::expand::param::ops::has_raw_flag;
use crate::expand::zsh_flags::ParamVal;

/// Zsh `(qqqq)` `$'...'` quoting (including empty string -> `$''`).
pub(crate) fn zsh_quote_ansi_c(input: &[u8]) -> SmallBytes {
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
            0..=0x1f | 0x7f => out.extend_from_slice(format!("\\x{b:02x}").as_bytes()),
            _ => out.push(b),
        }
    }
    out.push(b'\'');
    SmallBytes::from(out)
}

/// Zsh `(q-)` minimal single quoting (`foo` -> `foo`, `''` -> `''`, `no-it's-not` -> `no-it\'s-not`).
pub(crate) fn zsh_quote_minus(input: &[u8]) -> SmallBytes {
    if input.is_empty() {
        return SmallBytes::from_slice(b"''");
    }
    let has_ctrl = input.iter().any(|&b| b < 0x20 || b == 0x7f);
    if has_ctrl {
        return zsh_quote_ansi_c(input);
    }
    let is_safe = |b: u8| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'_' | b'-' | b'.' | b'/' | b':' | b'@' | b',' | b'+' | b'%'
            )
    };
    if input.iter().all(|&b| is_safe(b)) {
        return SmallBytes::from_slice(input);
    }
    if input.iter().all(|&b| is_safe(b) || b == b'\'') {
        let mut out = Vec::with_capacity(input.len() + 4);
        for &b in input {
            if b == b'\'' {
                out.push(b'\\');
            }
            out.push(b);
        }
        return SmallBytes::from(out);
    }
    zsh_quote_single(input)
}

/// Zsh `(V)` visible representation of control characters (`0x00` -> `^@`, `0x7f` -> `^?`).
pub(crate) fn zsh_visible_bytes(input: &[u8]) -> SmallBytes {
    let mut out = Vec::with_capacity(input.len() + 8);
    for &b in input {
        match b {
            0x00 => out.extend_from_slice(b"^@"),
            0x01..=0x1f => {
                out.push(b'^');
                out.push(b + 0x40);
            }
            0x7f => out.extend_from_slice(b"^?"),
            0x80..=0x9f => {
                out.extend_from_slice(b"\\M-^");
                out.push((b - 0x80) + 0x40);
            }
            0xff => out.extend_from_slice(b"\\M-^?"),
            _ => out.push(b),
        }
    }
    SmallBytes::from(out)
}

/// Zsh `(QX)` strict unquoting returning `Err` on unmatched quotes.
pub(crate) fn zsh_unquote_strict(input: &[u8]) -> Result<SmallBytes, VmError> {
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
    if in_single {
        return Err(VmError::Runtime("unmatched '".to_owned()));
    }
    if in_double {
        return Err(VmError::Runtime("unmatched \"".to_owned()));
    }
    Ok(SmallBytes::from(out))
}

/// Zsh `(g:opts:)` print/echo/bindkey escape sequence processor.
pub(crate) fn zsh_decode_g_flag(input: &[u8], raw_flag: &[u8]) -> SmallBytes {
    let opts = if raw_flag.len() >= 3 {
        &raw_flag[2..raw_flag.len().saturating_sub(1)]
    } else {
        b""
    };
    let octal_no_zero = opts.contains(&b'o');
    let caret_ctrl = opts.contains(&b'c');
    let escape_ctrl = opts.contains(&b'e') || opts.contains(&b'c');
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        if caret_ctrl && input[i] == b'^' && i + 1 < input.len() {
            let c = input[i + 1];
            out.push(if c == b'?' { 0x7f } else { c & 0x1f });
            i += 2;
            continue;
        }
        if input[i] == b'\\' && i + 1 < input.len() {
            i += 1;
            match input[i] {
                b'a' => {
                    out.push(7);
                    i += 1;
                }
                b'b' => {
                    out.push(8);
                    i += 1;
                }
                b'e' | b'E' => {
                    out.push(27);
                    i += 1;
                }
                b'f' => {
                    out.push(12);
                    i += 1;
                }
                b'n' => {
                    out.push(10);
                    i += 1;
                }
                b'r' => {
                    out.push(13);
                    i += 1;
                }
                b't' => {
                    out.push(9);
                    i += 1;
                }
                b'v' => {
                    out.push(11);
                    i += 1;
                }
                b'\\' => {
                    out.push(b'\\');
                    i += 1;
                }
                b'C' if escape_ctrl && input.get(i + 1) == Some(&b'-') && i + 2 < input.len() => {
                    i += 2;
                    let sub = zsh_decode_g_flag(&input[i..], raw_flag);
                    if let Some(&first) = sub.as_bytes().first() {
                        out.push(if first == b'?' { 0x7f } else { first & 0x1f });
                        out.extend_from_slice(&sub.as_bytes()[1..]);
                    }
                    return SmallBytes::from(out);
                }
                b'x' => {
                    i += 1;
                    let mut val = 0u32;
                    let mut n = 0;
                    while n < 2 && i < input.len() {
                        if let Some(d) = (input[i] as char).to_digit(16) {
                            val = (val << 4) | d;
                            i += 1;
                            n += 1;
                        } else {
                            break;
                        }
                    }
                    out.push(val as u8);
                }
                b'u' | b'U' => {
                    let max_digits = if input[i] == b'u' { 4 } else { 8 };
                    i += 1;
                    let mut val = 0u32;
                    let mut n = 0;
                    while n < max_digits && i < input.len() {
                        if let Some(d) = (input[i] as char).to_digit(16) {
                            val = (val << 4) | d;
                            i += 1;
                            n += 1;
                        } else {
                            break;
                        }
                    }
                    if let Some(ch) = char::from_u32(val) {
                        let mut buf = [0u8; 4];
                        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                    }
                }
                b'0'..=b'7' if octal_no_zero || input[i] == b'0' => {
                    if !octal_no_zero && input[i] == b'0' {
                        i += 1;
                    }
                    let mut val = 0u32;
                    let mut n = 0;
                    while n < 3 && i < input.len() && matches!(input[i], b'0'..=b'7') {
                        val = (val << 3) | u32::from(input[i] - b'0');
                        i += 1;
                        n += 1;
                    }
                    out.push((val & 0xff) as u8);
                }
                other => {
                    out.push(b'\\');
                    out.push(other);
                    i += 1;
                }
            }
        } else {
            out.push(input[i]);
            i += 1;
        }
    }
    SmallBytes::from(out)
}

/// Applies Zsh `(l:w::s1::s2:)` / `(r:w::s1::s2:)` including `(p)` escape expansion and simultaneous `l`+`r`.
pub(crate) fn apply_pad_flags(val: ParamVal, flags: &[ZshParamFlag]) -> ParamVal {
    let has_p = has_raw_flag(flags, b"p");
    let left_raw = flags.iter().find_map(|f| match f {
        ZshParamFlag::Raw(r) if r.as_bytes().starts_with(b"l") && r.len() >= 3 => {
            Some(r.as_bytes())
        }
        _ => None,
    });
    let right_raw = flags.iter().find_map(|f| match f {
        ZshParamFlag::Raw(r) if r.as_bytes().starts_with(b"r") && r.len() >= 3 => {
            Some(r.as_bytes())
        }
        _ => None,
    });
    let effective = match val {
        ParamVal::Unset => ParamVal::Scalar(SmallBytes::empty()),
        other => other,
    };
    let decode_pad = |raw: &[u8]| -> Vec<u8> {
        if !has_p {
            return raw.to_vec();
        }
        let mut out = Vec::with_capacity(raw.len());
        out.push(raw[0]);
        let decoded = zsh_decode_g_flag(&raw[1..], b"g::");
        out.extend_from_slice(decoded.as_bytes());
        out
    };
    match (left_raw, right_raw) {
        (Some(lr), Some(rr)) => {
            let l_dec = decode_pad(lr);
            let r_dec = decode_pad(rr);
            effective.map_strings(|s| {
                let left_part = apply_zsh_pad(SmallBytes::empty(), &l_dec);
                let right_part = apply_zsh_pad(SmallBytes::empty(), &r_dec);
                let mut combined = Vec::with_capacity(left_part.len() + s.len() + right_part.len());
                combined.extend_from_slice(left_part.as_bytes());
                combined.extend_from_slice(s.as_bytes());
                combined.extend_from_slice(right_part.as_bytes());
                SmallBytes::from(combined)
            })
        }
        (Some(lr), None) => {
            let l_dec = decode_pad(lr);
            effective.map_strings(|s| apply_zsh_pad(s, &l_dec))
        }
        (None, Some(rr)) => {
            let r_dec = decode_pad(rr);
            effective.map_strings(|s| apply_zsh_pad(s, &r_dec))
        }
        (None, None) => effective,
    }
}
