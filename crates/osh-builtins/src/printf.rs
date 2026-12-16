//! POSIX / Zsh `printf` builtin implementation (`-v var`, `%q`, `%b`, argument cycling).

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{ShellState, Value};
use osh_sys::OsWorld;
use osh_vm::VmError;

use crate::util::{
    is_valid_ident, parse_int_arg, shell_quote_zsh, unescape_bytes, write_all_fd, write_stderr,
};

#[derive(Default)]
struct FmtSpec {
    left: bool,
    plus: bool,
    space: bool,
    alt: bool,
    zero: bool,
    width: Option<usize>,
    precision: Option<usize>,
    conv: u8,
}

/// Runs `printf [-v var] format [args...]`, writing output to `out_fd` unless `-v` is given.
pub(crate) fn run_printf<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    out_fd: Fd,
) -> Result<ExitStatus, VmError> {
    let mut idx = 0usize;
    let mut target_var: Option<&[u8]> = None;

    while idx < args.len() {
        let a = args[idx].as_bytes();
        if a == b"--" {
            idx += 1;
            break;
        }
        if a == b"-v" {
            idx += 1;
            let Some(v) = args.get(idx) else {
                write_stderr(world, "printf", "option requires an argument: -v");
                return Ok(ExitStatus::FAILURE);
            };
            target_var = Some(v.as_bytes());
            idx += 1;
            continue;
        }
        if let Some(rest) = a.strip_prefix(b"-v")
            && !rest.is_empty()
        {
            target_var = Some(rest);
            idx += 1;
            continue;
        }
        break;
    }

    if idx >= args.len() {
        write_stderr(world, "printf", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    }

    let fmt_bytes = args[idx].as_bytes();
    let val_args = &args[idx + 1..];
    let mut out = Vec::with_capacity(fmt_bytes.len() + 32);
    let mut status = ExitStatus::SUCCESS;

    let mut arg_idx = 0usize;
    loop {
        let start_arg = arg_idx;
        let stopped = format_once(fmt_bytes, val_args, &mut arg_idx, &mut out, &mut status);
        if stopped || arg_idx >= val_args.len() || arg_idx == start_arg {
            break;
        }
    }

    if let Some(var_name) = target_var {
        if !is_valid_ident(var_name) {
            write_stderr(world, "printf", "invalid variable name");
            return Ok(ExitStatus::FAILURE);
        }
        let sym = state.intern(var_name);
        let policy = state.policy.clone();
        state.scopes.set_var(
            sym,
            Value::Scalar(SmallBytes::from(out)),
            AssignScope::Default,
            &policy,
        )?;
        return Ok(status);
    }

    write_all_fd(world, out_fd, &out)?;
    Ok(status)
}

fn format_once(
    fmt: &[u8],
    args: &[SmallBytes],
    arg_idx: &mut usize,
    out: &mut Vec<u8>,
    status: &mut ExitStatus,
) -> bool {
    let mut i = 0;
    while i < fmt.len() {
        match fmt[i] {
            b'\\' => {
                let consumed = decode_single_escape(&fmt[i..], out);
                if consumed == 0 {
                    return true;
                }
                i += consumed;
            }
            b'%' => {
                if i + 1 < fmt.len() && fmt[i + 1] == b'%' {
                    out.push(b'%');
                    i += 2;
                    continue;
                }
                let (spec, next_i) = parse_spec(fmt, i + 1, args, arg_idx);
                i = next_i;
                if format_arg(&spec, args, arg_idx, out, status) {
                    return true;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    false
}

/// Decodes one escape sequence at the start of `s` (starting with `\\`).
/// Returns `0` when `\c` stops output; otherwise returns number of bytes consumed.
fn decode_single_escape(s: &[u8], out: &mut Vec<u8>) -> usize {
    if s.len() < 2 {
        out.push(b'\\');
        return s.len();
    }
    match s[1] {
        b'a' => {
            out.push(0x07);
            2
        }
        b'b' => {
            out.push(0x08);
            2
        }
        b'c' => 0,
        b'e' | b'E' => {
            out.push(0x1b);
            2
        }
        b'f' => {
            out.push(0x0c);
            2
        }
        b'n' => {
            out.push(b'\n');
            2
        }
        b'r' => {
            out.push(b'\r');
            2
        }
        b't' => {
            out.push(b'\t');
            2
        }
        b'v' => {
            out.push(0x0b);
            2
        }
        b'\\' => {
            out.push(b'\\');
            2
        }
        b'"' => {
            out.push(b'"');
            2
        }
        b'\'' => {
            out.push(b'\'');
            2
        }
        b'0'..=b'7' => {
            let mut j = 1;
            let mut val = 0u32;
            let mut digits = 0;
            while j < s.len() && digits < 3 && (b'0'..=b'7').contains(&s[j]) {
                val = (val << 3) | u32::from(s[j] - b'0');
                j += 1;
                digits += 1;
            }
            out.push((val & 0xff) as u8);
            j
        }
        b'x' => {
            let mut j = 2;
            let mut val = 0u32;
            let mut digits = 0;
            while j < s.len() && digits < 2 {
                if let Some(d) = hex_digit(s[j]) {
                    val = (val << 4) | d;
                    j += 1;
                    digits += 1;
                } else {
                    break;
                }
            }
            if digits > 0 {
                out.push((val & 0xff) as u8);
                j
            } else {
                out.extend_from_slice(b"\\x");
                2
            }
        }
        b'u' | b'U' => {
            let max_d = if s[1] == b'u' { 4 } else { 8 };
            let mut j = 2;
            let mut val = 0u32;
            let mut digits = 0;
            while j < s.len() && digits < max_d {
                if let Some(d) = hex_digit(s[j]) {
                    val = (val << 4) | d;
                    j += 1;
                    digits += 1;
                } else {
                    break;
                }
            }
            if digits > 0
                && let Some(ch) = char::from_u32(val)
            {
                let mut enc = [0u8; 4];
                out.extend_from_slice(ch.encode_utf8(&mut enc).as_bytes());
                j
            } else {
                out.push(b'\\');
                out.push(s[1]);
                2
            }
        }
        other => {
            out.push(b'\\');
            out.push(other);
            2
        }
    }
}

fn hex_digit(b: u8) -> Option<u32> {
    match b {
        b'0'..=b'9' => Some(u32::from(b - b'0')),
        b'a'..=b'f' => Some(u32::from(b - b'a' + 10)),
        b'A'..=b'F' => Some(u32::from(b - b'A' + 10)),
        _ => None,
    }
}

fn parse_spec(
    fmt: &[u8],
    mut i: usize,
    args: &[SmallBytes],
    arg_idx: &mut usize,
) -> (FmtSpec, usize) {
    let mut spec = FmtSpec::default();
    while i < fmt.len() {
        match fmt[i] {
            b'-' => spec.left = true,
            b'+' => spec.plus = true,
            b' ' => spec.space = true,
            b'#' => spec.alt = true,
            b'0' => spec.zero = true,
            _ => break,
        }
        i += 1;
    }

    if i < fmt.len() && fmt[i] == b'*' {
        i += 1;
        let w = take_int_arg(args, arg_idx).0;
        if w < 0 {
            spec.left = true;
            spec.width = Some(w.unsigned_abs() as usize);
        } else {
            spec.width = Some(w as usize);
        }
    } else {
        let start = i;
        while i < fmt.len() && fmt[i].is_ascii_digit() {
            i += 1;
        }
        if i > start {
            spec.width = std::str::from_utf8(&fmt[start..i])
                .ok()
                .and_then(|s| s.parse().ok());
        }
    }

    if i < fmt.len() && fmt[i] == b'.' {
        i += 1;
        if i < fmt.len() && fmt[i] == b'*' {
            i += 1;
            let p = take_int_arg(args, arg_idx).0;
            spec.precision = (p >= 0).then_some(p as usize);
        } else {
            let start = i;
            while i < fmt.len() && fmt[i].is_ascii_digit() {
                i += 1;
            }
            let val = if i > start {
                std::str::from_utf8(&fmt[start..i])
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0)
            } else {
                0
            };
            spec.precision = Some(val);
        }
    }

    while i < fmt.len() && matches!(fmt[i], b'l' | b'h' | b'z' | b'j' | b't') {
        i += 1;
    }

    if i < fmt.len() {
        spec.conv = fmt[i];
        i += 1;
    }
    (spec, i)
}

fn take_raw_arg<'a>(args: &'a [SmallBytes], arg_idx: &mut usize) -> &'a [u8] {
    if *arg_idx < args.len() {
        let a = args[*arg_idx].as_bytes();
        *arg_idx += 1;
        a
    } else {
        b""
    }
}

fn take_int_arg(args: &[SmallBytes], arg_idx: &mut usize) -> (i64, bool) {
    let raw = take_raw_arg(args, arg_idx);
    if raw.is_empty() {
        return (0, true);
    }
    if (raw[0] == b'\'' || raw[0] == b'"') && raw.len() >= 2 {
        if let Ok(s) = std::str::from_utf8(&raw[1..])
            && let Some(ch) = s.chars().next()
        {
            return (i64::from(ch as u32), true);
        }
        return (i64::from(raw[1]), true);
    }
    match parse_int_arg(raw) {
        Some(n) => (n, true),
        None => (0, false),
    }
}

fn take_float_arg(args: &[SmallBytes], arg_idx: &mut usize) -> (f64, bool) {
    let raw = take_raw_arg(args, arg_idx);
    if raw.is_empty() {
        return (0.0, true);
    }
    let Ok(text) = std::str::from_utf8(raw) else {
        return (0.0, false);
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return (0.0, true);
    }
    if let Ok(f) = trimmed.parse::<f64>() {
        return (f, true);
    }
    match parse_int_arg(raw) {
        Some(n) => (n as f64, true),
        None => (0.0, false),
    }
}

fn format_arg(
    spec: &FmtSpec,
    args: &[SmallBytes],
    arg_idx: &mut usize,
    out: &mut Vec<u8>,
    status: &mut ExitStatus,
) -> bool {
    match spec.conv {
        b's' => {
            let raw = take_raw_arg(args, arg_idx);
            let slice = match spec.precision {
                Some(p) if p < raw.len() => &raw[..p],
                _ => raw,
            };
            pad_bytes(slice, spec.width, spec.left, b' ', out);
        }
        b'b' => {
            let raw = take_raw_arg(args, arg_idx);
            let mut expanded = Vec::with_capacity(raw.len());
            let stop = unescape_bytes(raw, &mut expanded, false);
            let slice = match spec.precision {
                Some(p) if p < expanded.len() => &expanded[..p],
                _ => &expanded,
            };
            pad_bytes(slice, spec.width, spec.left, b' ', out);
            return stop;
        }
        b'q' => {
            let raw = take_raw_arg(args, arg_idx);
            let quoted = shell_quote_zsh(raw);
            pad_bytes(&quoted, spec.width, spec.left, b' ', out);
        }
        b'c' => {
            let raw = take_raw_arg(args, arg_idx);
            let ch = raw.first().copied().unwrap_or(0);
            pad_bytes(&[ch], spec.width, spec.left, b' ', out);
        }
        b'd' | b'i' => {
            let (n, ok) = take_int_arg(args, arg_idx);
            if !ok {
                *status = ExitStatus::FAILURE;
            }
            let sign = if n < 0 {
                "-"
            } else if spec.plus {
                "+"
            } else if spec.space {
                " "
            } else {
                ""
            };
            let mag = n.unsigned_abs();
            format_numeric(sign, &mag.to_string(), spec, out);
        }
        b'u' => {
            let (n, ok) = take_int_arg(args, arg_idx);
            if !ok {
                *status = ExitStatus::FAILURE;
            }
            let u = n as u64;
            format_numeric("", &u.to_string(), spec, out);
        }
        b'x' | b'X' => {
            let (n, ok) = take_int_arg(args, arg_idx);
            if !ok {
                *status = ExitStatus::FAILURE;
            }
            let u = n as u64;
            let digits = if spec.conv == b'x' {
                format!("{u:x}")
            } else {
                format!("{u:X}")
            };
            let prefix = if spec.alt && u != 0 {
                if spec.conv == b'x' { "0x" } else { "0X" }
            } else {
                ""
            };
            format_numeric(prefix, &digits, spec, out);
        }
        b'o' => {
            let (n, ok) = take_int_arg(args, arg_idx);
            if !ok {
                *status = ExitStatus::FAILURE;
            }
            let u = n as u64;
            let digits = format!("{u:o}");
            let prefix = if spec.alt && u != 0 { "0" } else { "" };
            format_numeric(prefix, &digits, spec, out);
        }
        b'f' | b'F' | b'e' | b'E' | b'g' | b'G' => {
            let (f, ok) = take_float_arg(args, arg_idx);
            if !ok {
                *status = ExitStatus::FAILURE;
            }
            let prec = spec.precision.unwrap_or(6);
            let neg = f.is_sign_negative();
            let abs = f.abs();
            let sign = if neg {
                "-"
            } else if spec.plus {
                "+"
            } else if spec.space {
                " "
            } else {
                ""
            };
            let body = match spec.conv {
                b'f' | b'F' => format!("{abs:.prec$}"),
                b'e' => format_exp(abs, prec, 'e'),
                b'E' => format_exp(abs, prec, 'E'),
                b'g' | b'G' => format_general(abs, prec, spec.conv == b'G'),
                _ => unreachable!(),
            };
            let mut full = String::with_capacity(sign.len() + body.len());
            full.push_str(sign);
            full.push_str(&body);
            let pad = if spec.zero && !spec.left { b'0' } else { b' ' };
            if pad == b'0' && !sign.is_empty() {
                format_zero_padded_signed(sign, &body, spec.width, out);
            } else {
                pad_bytes(full.as_bytes(), spec.width, spec.left, pad, out);
            }
        }
        other => {
            out.push(b'%');
            if other != 0 {
                out.push(other);
            }
        }
    }
    false
}

fn format_numeric(prefix: &str, digits: &str, spec: &FmtSpec, out: &mut Vec<u8>) {
    let digits = if spec.precision == Some(0) && digits == "0" {
        ""
    } else {
        digits
    };
    let mut padded_digits = String::new();
    if let Some(prec) = spec.precision
        && prec > digits.len()
    {
        for _ in 0..(prec - digits.len()) {
            padded_digits.push('0');
        }
    }
    padded_digits.push_str(digits);

    if spec.zero && !spec.left && spec.precision.is_none() {
        format_zero_padded_signed(prefix, &padded_digits, spec.width, out);
    } else {
        let mut combined = String::with_capacity(prefix.len() + padded_digits.len());
        combined.push_str(prefix);
        combined.push_str(&padded_digits);
        pad_bytes(combined.as_bytes(), spec.width, spec.left, b' ', out);
    }
}

fn format_zero_padded_signed(prefix: &str, body: &str, width: Option<usize>, out: &mut Vec<u8>) {
    let total = prefix.len() + body.len();
    out.extend_from_slice(prefix.as_bytes());
    if let Some(w) = width
        && w > total
    {
        for _ in 0..(w - total) {
            out.push(b'0');
        }
    }
    out.extend_from_slice(body.as_bytes());
}

fn pad_bytes(data: &[u8], width: Option<usize>, left: bool, pad: u8, out: &mut Vec<u8>) {
    let w = width.unwrap_or(0);
    if w <= data.len() {
        out.extend_from_slice(data);
        return;
    }
    let diff = w - data.len();
    if left {
        out.extend_from_slice(data);
        out.resize(out.len() + diff, b' ');
    } else {
        out.resize(out.len() + diff, pad);
        out.extend_from_slice(data);
    }
}

fn format_exp(val: f64, prec: usize, marker: char) -> String {
    let raw = format!("{val:.prec$e}");
    let Some((mant, exp_str)) = raw.split_once('e') else {
        return raw;
    };
    let exp_val: i32 = exp_str.parse().unwrap_or(0);
    let sign = if exp_val < 0 { '-' } else { '+' };
    let abs_exp = exp_val.unsigned_abs();
    format!("{mant}{marker}{sign}{abs_exp:02}")
}

fn format_general(val: f64, prec: usize, upper: bool) -> String {
    let sig = prec.max(1);
    if val == 0.0 {
        return "0".to_owned();
    }
    let exp = val.log10().floor() as i32;
    if exp < -4 || exp >= sig as i32 {
        let marker = if upper { 'E' } else { 'e' };
        let s = format_exp(val, sig - 1, marker);
        if let Some((mant, rest)) = s.split_once(marker) {
            let trimmed = trim_trailing_zeros(mant);
            return format!("{trimmed}{marker}{rest}");
        }
        s
    } else {
        let frac = (sig as i32 - 1 - exp).max(0) as usize;
        let s = format!("{val:.frac$}");
        trim_trailing_zeros(&s).to_owned()
    }
}

fn trim_trailing_zeros(s: &str) -> &str {
    if !s.contains('.') {
        return s;
    }
    let trimmed = s.trim_end_matches('0');
    trimmed.strip_suffix('.').unwrap_or(trimmed)
}
