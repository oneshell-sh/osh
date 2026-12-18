//! Zsh quoting, escaping, visibility, and padding parameter-expansion flags
//! (`(q-)`, `(qqqq)`, `(V)`, `(g:...)`, `(QX)`, `(pl...)`, simultaneous `(l...r...)`).

use osh_core::SmallBytes;
use osh_hir::ZshParamFlag;
use osh_sys::OsWorld;

use crate::arith::coerce_scalar_to_arith;
use crate::error::VmError;
use crate::expand::modifiers::zsh_quote_plus;
use crate::expand::param::ops::has_raw_flag;
use crate::expand::param::slice_ops::StrIndexing;
use crate::expand::zsh_flags::ParamVal;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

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

/// Zsh `(q-)` minimal single quoting: splits on `'` (emitting `\'`), leaving safe runs unquoted
/// and single-quoting runs containing shell metacharacters.
pub(crate) fn zsh_quote_minus(input: &[u8], indexing: StrIndexing) -> SmallBytes {
    if input.is_empty() {
        return SmallBytes::from_slice(b"''");
    }
    let has_ctrl = input.iter().any(|&b| b < 0x20 || b == 0x7f);
    if has_ctrl {
        return zsh_quote_plus(input, false, indexing);
    }
    let mut out = Vec::with_capacity(input.len() + 8);
    let mut first_seg = true;
    for seg in input.split(|&b| b == b'\'') {
        if !first_seg {
            out.extend_from_slice(b"\\'");
        }
        first_seg = false;
        if seg.is_empty() {
            continue;
        }
        let seg_safe = crate::expand::modifiers::is_safe_unquoted_run(seg, indexing);
        if seg_safe {
            out.extend_from_slice(seg);
        } else {
            out.push(b'\'');
            out.extend_from_slice(seg);
            out.push(b'\'');
        }
    }
    SmallBytes::from(out)
}

/// Zsh `(V)` visible representation of control/non-printable bytes (`0x00` -> `^@`, `0x7f` -> `^?`).
///
/// When `indexing.is_utf8()` is true, valid printable UTF-8 scalar values (`>= U+00A0`) are
/// emitted verbatim, while C1 controls (`U+0080..=U+009F`) and invalid UTF-8 bytes are formatted
/// using `\M-` meta notation.
pub(crate) fn zsh_visible_bytes(input: &[u8], indexing: StrIndexing) -> SmallBytes {
    let mut out = Vec::with_capacity(input.len() + 8);
    let mut i = 0;
    while i < input.len() {
        let b = input[i];
        if indexing.is_utf8()
            && b >= 0x80
            && let Some(ch) = crate::expand::locale::decode_first_utf8_char(&input[i..])
        {
            let cp = ch as u32;
            let clen = ch.len_utf8();
            if (0x80..=0x9f).contains(&cp) {
                out.extend_from_slice(b"\\M-^");
                out.push(((cp as u8) - 0x80) + 0x40);
            } else {
                out.extend_from_slice(&input[i..i + clen]);
            }
            i += clen;
            continue;
        }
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
            0xa0..=0xfe if indexing.is_utf8() => {
                out.extend_from_slice(b"\\M-");
                out.push(b - 0x80);
            }
            0xff => out.extend_from_slice(b"\\M-^?"),
            _ => out.push(b),
        }
        i += 1;
    }
    SmallBytes::from(out)
}

/// Zsh `(QX)` strict unquoting returning `Err` on unmatched quotes (including `$'...'`).
pub(crate) fn zsh_unquote_strict(input: &[u8]) -> Result<SmallBytes, VmError> {
    zsh_unquote_impl(input, true)
}

/// Zsh `(Q)` / `:Q` lenient unquoting (including `$'...'` ANSI-C escape decoding).
pub(crate) fn zsh_unquote_lenient(input: &[u8]) -> SmallBytes {
    zsh_unquote_impl(input, false).unwrap_or_else(|_| SmallBytes::from_slice(input))
}

fn zsh_unquote_impl(input: &[u8], strict: bool) -> Result<SmallBytes, VmError> {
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
        } else if b == b'$' && input.get(i + 1) == Some(&b'\'') {
            i += 2;
            let mut closed = false;
            while i < input.len() {
                if input[i] == b'\'' {
                    i += 1;
                    closed = true;
                    break;
                }
                if input[i] == b'\\' && i + 1 < input.len() {
                    i = decode_ansic_escape(input, i + 1, &mut out);
                } else {
                    out.push(input[i]);
                    i += 1;
                }
            }
            if !closed && strict {
                return Err(VmError::Runtime("unmatched '".to_owned()));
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
    if strict {
        if in_single {
            return Err(VmError::Runtime("unmatched '".to_owned()));
        }
        if in_double {
            return Err(VmError::Runtime("unmatched \"".to_owned()));
        }
    }
    Ok(SmallBytes::from(out))
}

fn decode_ansic_escape(input: &[u8], mut i: usize, out: &mut Vec<u8>) -> usize {
    let esc = input[i];
    i += 1;
    match esc {
        b'a' => out.push(7),
        b'b' => out.push(8),
        b'e' | b'E' => out.push(27),
        b'f' => out.push(12),
        b'n' => out.push(10),
        b'r' => out.push(13),
        b't' => out.push(9),
        b'v' => out.push(11),
        b'\\' | b'\'' | b'"' | b'?' => out.push(esc),
        b'x' => {
            let (val, next) = parse_hex_digits(input, i, 2);
            out.push(val as u8);
            i = next;
        }
        b'u' | b'U' => {
            let max_d = if esc == b'u' { 4 } else { 8 };
            let (val, next) = parse_hex_digits(input, i, max_d);
            if let Some(ch) = char::from_u32(val) {
                let mut buf = [0u8; 4];
                out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            }
            i = next;
        }
        b'0'..=b'7' => {
            let mut val = u32::from(esc - b'0');
            let mut n = 1;
            while n < 3 && i < input.len() && matches!(input[i], b'0'..=b'7') {
                val = (val << 3) | u32::from(input[i] - b'0');
                i += 1;
                n += 1;
            }
            out.push(val as u8);
        }
        b'c' if i < input.len() => {
            let c = input[i];
            out.push(if c == b'?' { 0x7f } else { c & 0x1f });
            i += 1;
        }
        b'C' if input.get(i) == Some(&b'-') && i + 1 < input.len() => {
            let c = input[i + 1];
            out.push(if c == b'?' { 0x7f } else { c & 0x1f });
            i += 2;
        }
        _ => {
            out.push(b'\\');
            out.push(esc);
        }
    }
    i
}

fn parse_hex_digits(input: &[u8], mut i: usize, max_d: usize) -> (u32, usize) {
    let mut val = 0u32;
    let mut n = 0;
    while n < max_d && i < input.len() {
        if let Some(d) = (input[i] as char).to_digit(16) {
            val = (val << 4) | d;
            i += 1;
            n += 1;
        } else {
            break;
        }
    }
    (val, i)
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
                    let (val, next) = parse_hex_digits(input, i + 1, 2);
                    out.push(val as u8);
                    i = next;
                }
                b'u' | b'U' => {
                    let max_digits = if input[i] == b'u' { 4 } else { 8 };
                    let (val, next) = parse_hex_digits(input, i + 1, max_digits);
                    i = next;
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

/// Applies Zsh `(l:w::s1::s2:)` / `(r:w::s1::s2:)` including `(p)` escape expansion, dynamic
/// width expressions (`(mr:${...}:: :)`), and simultaneous `l`+`r`.
pub(crate) fn apply_pad_flags<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    val: ParamVal,
    flags: &[ZshParamFlag],
    indexing: StrIndexing,
) -> Result<ParamVal, VmError> {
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
    let left_spec = match left_raw {
        Some(lr) => Some(parse_pad_spec(ctx, lr, has_p)?),
        None => None,
    };
    let right_spec = match right_raw {
        Some(rr) => Some(parse_pad_spec(ctx, rr, has_p)?),
        None => None,
    };
    Ok(match (left_spec, right_spec) {
        (Some(ls), Some(rs)) => effective.map_strings(|s| {
            let mid_byte = split_midpoint_byte(&s, indexing);
            let left_part = apply_zsh_pad_spec(s.slice(..mid_byte), &ls, indexing);
            let right_part = apply_zsh_pad_spec(s.slice(mid_byte..), &rs, indexing);
            let mut combined = Vec::with_capacity(left_part.len() + right_part.len());
            combined.extend_from_slice(left_part.as_bytes());
            combined.extend_from_slice(right_part.as_bytes());
            SmallBytes::from(combined)
        }),
        (Some(ls), None) => effective.map_strings(|s| apply_zsh_pad_spec(s, &ls, indexing)),
        (None, Some(rs)) => effective.map_strings(|s| apply_zsh_pad_spec(s, &rs, indexing)),
        (None, None) => effective,
    })
}

struct PadSpec {
    is_left: bool,
    width: usize,
    pad: Vec<u8>,
    once: Vec<u8>,
}

fn parse_pad_spec<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    raw: &[u8],
    has_p: bool,
) -> Result<PadSpec, VmError> {
    let is_left = raw[0] == b'l';
    let mut pos = 1usize;
    let Some((delim, _)) = peek_pad_delim(raw, pos) else {
        return Ok(PadSpec {
            is_left,
            width: 0,
            pad: b" ".to_vec(),
            once: Vec::new(),
        });
    };
    let width_raw = read_pad_delim_arg(raw, &mut pos);
    let width_expanded = if width_raw.contains(&b'$') || width_raw.contains(&b'`') {
        crate::expand::zsh_flags::eval_e_string(ctx, SmallBytes::from_slice(width_raw))?
    } else {
        SmallBytes::from_slice(width_raw)
    };
    let width = if let Some(v) = crate::arith::parse::parse_zsh_number(width_expanded.as_bytes()) {
        v.to_int().max(0) as usize
    } else if !width_expanded.is_empty() {
        coerce_scalar_to_arith(ctx, width_expanded.as_bytes(), 0)?
            .to_int()
            .max(0) as usize
    } else {
        0
    };
    let pad_bytes = if raw[pos..].starts_with(delim) {
        read_pad_delim_arg(raw, &mut pos)
    } else {
        b" "
    };
    let once_bytes = if raw[pos..].starts_with(delim) {
        read_pad_delim_arg(raw, &mut pos)
    } else {
        b""
    };
    let decode = |b: &[u8]| -> Vec<u8> {
        if has_p {
            zsh_decode_g_flag(b, b"g::").as_bytes().to_vec()
        } else {
            b.to_vec()
        }
    };
    let pad_dec = decode(pad_bytes);
    let pad = if pad_dec.is_empty() {
        b" ".to_vec()
    } else {
        pad_dec
    };
    let once = decode(once_bytes);
    Ok(PadSpec {
        is_left,
        width,
        pad,
        once,
    })
}

fn split_midpoint_byte(s: &SmallBytes, indexing: StrIndexing) -> usize {
    if indexing.is_utf8()
        && let Ok(text) = s.as_str()
    {
        let offsets: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
        let mid_char = offsets.len() / 2;
        return offsets.get(mid_char).copied().unwrap_or(text.len());
    }
    s.len() / 2
}

/// Zsh `(l:w::s1::s2:)` / `(r:w::s1::s2:)` left/right padding and truncation.
fn apply_zsh_pad_spec(s: SmallBytes, spec: &PadSpec, indexing: StrIndexing) -> SmallBytes {
    let is_left = spec.is_left;
    let width = spec.width;
    let pad_raw = spec.pad.as_slice();
    let once_bytes = spec.once.as_slice();

    if !indexing.is_utf8() {
        return apply_zsh_pad_bytes(s.as_bytes(), width, is_left, pad_raw, once_bytes);
    }
    let Ok(text) = s.as_str() else {
        return apply_zsh_pad_bytes(s.as_bytes(), width, is_left, pad_raw, once_bytes);
    };
    let pad_str = std::str::from_utf8(pad_raw).unwrap_or(" ");
    let once_str = std::str::from_utf8(once_bytes).unwrap_or("");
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

fn apply_zsh_pad_bytes(
    bytes: &[u8],
    width: usize,
    is_left: bool,
    pad: &[u8],
    once: &[u8],
) -> SmallBytes {
    if bytes.len() == width {
        return SmallBytes::from_slice(bytes);
    }
    if bytes.len() > width {
        let sliced = if is_left {
            &bytes[bytes.len() - width..]
        } else {
            &bytes[..width]
        };
        return SmallBytes::from_slice(sliced);
    }
    let need = width - bytes.len();
    let mut out = Vec::with_capacity(width);
    if is_left {
        let once_take = once.len().min(need);
        let fill_need = need - once_take;
        if fill_need > 0 && !pad.is_empty() {
            let plen = pad.len();
            let start = (plen - (fill_need % plen)) % plen;
            for k in 0..fill_need {
                out.push(pad[(start + k) % plen]);
            }
        }
        out.extend_from_slice(&once[once.len() - once_take..]);
        out.extend_from_slice(bytes);
    } else {
        out.extend_from_slice(bytes);
        let once_take = once.len().min(need);
        out.extend_from_slice(&once[..once_take]);
        let fill_need = need - once_take;
        if fill_need > 0 && !pad.is_empty() {
            let plen = pad.len();
            for k in 0..fill_need {
                out.push(pad[k % plen]);
            }
        }
    }
    SmallBytes::from(out)
}

fn peek_pad_delim(raw: &[u8], pos: usize) -> Option<(&[u8], &[u8])> {
    let &b = raw.get(pos)?;
    if b < 0x80 {
        let open = &raw[pos..pos + 1];
        let close: &[u8] = match b {
            b'(' => b")",
            b'[' => b"]",
            b'{' => b"}",
            b'<' => b">",
            _ => open,
        };
        Some((open, close))
    } else {
        let len =
            crate::expand::locale::decode_first_utf8_char(&raw[pos..]).map_or(1, char::len_utf8);
        let slice = &raw[pos..pos + len];
        Some((slice, slice))
    }
}

fn read_pad_delim_arg<'a>(raw: &'a [u8], pos: &mut usize) -> &'a [u8] {
    let Some((open, close)) = peek_pad_delim(raw, *pos) else {
        return b"";
    };
    *pos += open.len();
    let start = *pos;
    while *pos < raw.len() && !raw[*pos..].starts_with(close) {
        if raw[*pos] == b'\\' && *pos + 1 < raw.len() {
            *pos += 2;
        } else {
            *pos += 1;
        }
    }
    let arg = &raw[start..*pos];
    if raw[*pos..].starts_with(close) {
        *pos += close.len();
    }
    arg
}

/// Zsh `(#)` / `(#X)` flag: evaluates each element as arithmetic and converts to character bytes.
pub(crate) fn apply_zsh_codepoint_flag<
    W: osh_sys::OsWorld,
    B: crate::traits::BuiltinDispatcher<W>,
>(
    ctx: &mut crate::vm::ExecCtx<'_, W, B>,
    val: ParamVal,
    has_x_flag: bool,
    indexing: StrIndexing,
) -> Result<ParamVal, VmError> {
    let multibyte = ctx.state.hot_opt(osh_state::HotOptions::MULTIBYTE);
    let convert =
        |ctx: &mut crate::vm::ExecCtx<'_, W, B>, input: &[u8]| -> Result<SmallBytes, VmError> {
            let n = match eval_arith_strict_bytes(ctx, input) {
                Ok(v) => v,
                Err(err) => {
                    if has_x_flag {
                        return Err(err);
                    }
                    return Ok(SmallBytes::empty());
                }
            };
            if !multibyte {
                return Ok(SmallBytes::from_slice(&[(n & 0xff) as u8]));
            }
            if indexing.is_utf8() {
                if let Ok(code) = u32::try_from(n)
                    && let Some(ch) = char::from_u32(code)
                {
                    let mut buf = [0u8; 4];
                    return Ok(SmallBytes::from_slice(ch.encode_utf8(&mut buf).as_bytes()));
                }
                if has_x_flag {
                    return Err(VmError::Runtime("character not in range".to_owned()));
                }
                return Ok(SmallBytes::empty());
            }
            if (0..=0x7f).contains(&n) {
                return Ok(SmallBytes::from_slice(&[n as u8]));
            }
            if has_x_flag {
                return Err(VmError::Runtime("character not in range".to_owned()));
            }
            Ok(SmallBytes::from_slice(&[(n & 0xff) as u8]))
        };

    match val {
        ParamVal::Unset => Ok(ParamVal::Scalar(convert(ctx, b"")?)),
        ParamVal::Scalar(s) => Ok(ParamVal::Scalar(convert(ctx, s.as_bytes())?)),
        ParamVal::Array(elems) => {
            let mut out = Vec::with_capacity(elems.len());
            for e in elems {
                out.push(convert(ctx, e.as_bytes())?);
            }
            Ok(ParamVal::Array(out))
        }
        ParamVal::Assoc(pairs) => {
            let mut out = Vec::with_capacity(pairs.len());
            for (k, v) in pairs {
                out.push((k, convert(ctx, v.as_bytes())?));
            }
            Ok(ParamVal::Assoc(out))
        }
    }
}

fn eval_arith_strict_bytes<W: osh_sys::OsWorld, B: crate::traits::BuiltinDispatcher<W>>(
    ctx: &mut crate::vm::ExecCtx<'_, W, B>,
    input: &[u8],
) -> Result<i64, VmError> {
    if input.iter().all(u8::is_ascii_whitespace) {
        return Ok(0);
    }
    let mut mini = osh_hir::HirUnit::new(ctx.state.policy.dialect);
    let sp = osh_core::Span::new(osh_core::SourceId(0), 0, 0);
    let wid = mini.alloc_word(
        osh_hir::WordExpr {
            parts: smallvec::smallvec![osh_hir::WordPart::Literal {
                bytes: SmallBytes::from_slice(input),
                quoted: true,
            }],
            concat_override: None,
        },
        sp,
    );
    let aid = mini.alloc_arith(osh_hir::ArithExpr::Dynamic(wid), sp);
    Ok(crate::arith::eval_arith(ctx, &mini, aid)?.to_int())
}
