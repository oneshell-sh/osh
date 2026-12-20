//! POSIX / Zsh `printf` builtin implementation (`-v var`, `%q`, `%b`, `%n`, positional args).

mod c_number;
pub(crate) mod spec;

use osh_core::{DialectId, ExitStatus, Fd, SmallBytes, split_subscript};
use osh_hir::AssignScope;
use osh_state::{Message, ShellState, Value};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError, store_text};

use crate::flags::FlagParser;
use crate::printf::spec::{
    ArgCursor, FmtSpec, SpecErr, eval_float_arg, eval_int_arg, parse_spec, quote_printf_q,
};
use crate::util::{
    is_valid_ident, unescape_bytes, write_all_fd, write_builtin_stderr, write_shell_stderr,
};
use crate::var_target::{assign_target, check_target};

/// Runs `printf [-v var] format [args...]`, writing output to `out_fd` unless `-v` is given.
pub(crate) fn run_printf<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
    out_fd: Fd,
) -> Result<ExitStatus, VmError> {
    let mut target_var: Option<&[u8]> = None;
    let mut fp = FlagParser::new(args);
    while fp
        .peek_raw()
        .is_none_or(|a| a == b"--" || a.starts_with(b"-v"))
    {
        let Some((_, c)) = fp.next_flag() else {
            break;
        };
        if c == b'v' {
            match fp.take_arg_or_err(state, world, "printf", b'v') {
                Ok(v) => target_var = Some(v),
                Err(st) => return Ok(st),
            }
        }
    }

    let rest = fp.rest();
    let Some((fmt_arg, val_args)) = rest.split_first() else {
        write_builtin_stderr(state, world, "printf", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    };
    let fmt_bytes = fmt_arg.as_bytes();
    let mut status = ExitStatus::SUCCESS;
    let mut pass_outputs: Vec<Vec<u8>> = Vec::new();

    let mut base_idx = 0usize;
    loop {
        let mut pass_out = Vec::with_capacity(fmt_bytes.len() + 32);
        let mut cursor = ArgCursor::new(&val_args[base_idx..]);
        let stopped = format_once(
            fmt_bytes,
            &mut cursor,
            &mut pass_out,
            &mut status,
            state,
            world,
        )?;
        if !pass_out.is_empty() || pass_outputs.is_empty() {
            pass_outputs.push(pass_out);
        }
        let consumed = cursor.max_used;
        base_idx += consumed;
        if stopped || base_idx >= val_args.len() || consumed == 0 {
            break;
        }
    }

    if let Some(var_name) = target_var {
        let mut combined = Vec::new();
        for p in &pass_outputs {
            combined.extend_from_slice(p);
        }
        if !check_target("printf", var_name, state, world) {
            return Ok(if state.policy.dialect == DialectId::Zsh {
                ExitStatus::FAILURE
            } else {
                ExitStatus::MISUSE
            });
        }
        if split_subscript(var_name).is_some() {
            let text = SmallBytes::from(combined);
            let stored = assign_target(var_name, text, state, world, host)?;
            return Ok(if stored { status } else { ExitStatus::FAILURE });
        }
        let sym = state.intern(var_name);
        let existing_is_array = state
            .scopes
            .get(sym, state.policy.scope_mode)
            .and_then(|s| s.value.as_ref())
            .is_some_and(Value::is_array);
        if pass_outputs.len() <= 1 || !existing_is_array {
            store_text(sym, SmallBytes::from(combined), state, world, host)?;
            return Ok(status);
        }
        let policy = state.policy.clone();
        let val = Value::DenseArray(pass_outputs.into_iter().map(SmallBytes::from).collect());
        state
            .scopes
            .set_var(sym, val, AssignScope::Default, &policy)?;
        return Ok(status);
    }

    let mut combined = Vec::new();
    for p in pass_outputs {
        combined.extend_from_slice(&p);
    }
    if !combined.is_empty() {
        write_all_fd(world, out_fd, &combined)?;
    }
    Ok(status)
}

fn format_once<W: OsWorld>(
    fmt: &[u8],
    cursor: &mut ArgCursor<'_>,
    out: &mut Vec<u8>,
    status: &mut ExitStatus,
    state: &mut ShellState,
    world: &mut W,
) -> Result<bool, VmError> {
    let mut i = 0;
    while i < fmt.len() {
        match fmt[i] {
            b'\\' => {
                let consumed = decode_single_escape(&fmt[i..], out);
                if consumed == 0 {
                    return Ok(true);
                }
                i += consumed;
            }
            b'%' => {
                if i + 1 < fmt.len() && fmt[i + 1] == b'%' {
                    out.push(b'%');
                    i += 2;
                    continue;
                }
                let (mut spec, next_i) = match parse_spec(fmt, i + 1, cursor, state) {
                    Ok(pair) => pair,
                    Err(SpecErr::OutOfRange(n)) => {
                        write_builtin_stderr(
                            state,
                            world,
                            "printf",
                            &format!("{n}: argument specifier out of range"),
                        );
                        *status = ExitStatus::FAILURE;
                        return Ok(true);
                    }
                    Err(SpecErr::TooLarge) => {
                        write_builtin_stderr(
                            state,
                            world,
                            "printf",
                            "Value too large for defined data type",
                        );
                        *status = ExitStatus::FAILURE;
                        return Ok(true);
                    }
                    Err(SpecErr::InvalidDirective(dir)) => {
                        write_builtin_stderr(
                            state,
                            world,
                            "printf",
                            &format!("{}: invalid directive", String::from_utf8_lossy(&dir)),
                        );
                        *status = ExitStatus::FAILURE;
                        return Ok(true);
                    }
                };
                i = next_i;
                report_number(state, world, spec.error.take(), status);
                if format_arg(&spec, cursor, out, status, state, world)? {
                    return Ok(true);
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    Ok(false)
}

/// Reports what is wrong with a numeric argument, if anything.
fn report_number<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    error: Option<String>,
    status: &mut ExitStatus,
) {
    let Some(msg) = error else {
        return;
    };
    if state.policy.dialect == DialectId::Zsh {
        write_shell_stderr(state, world, &msg);
    } else {
        write_builtin_stderr(state, world, "printf", &msg);
    }
    *status = ExitStatus::FAILURE;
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

fn format_arg<W: OsWorld>(
    spec: &FmtSpec,
    cursor: &mut ArgCursor<'_>,
    out: &mut Vec<u8>,
    status: &mut ExitStatus,
    state: &mut ShellState,
    world: &mut W,
) -> Result<bool, VmError> {
    let raw = match cursor.take_for_spec(spec.val_pos) {
        Ok(b) => b,
        Err(SpecErr::OutOfRange(n)) => {
            write_builtin_stderr(
                state,
                world,
                "printf",
                &format!("{n}: argument specifier out of range"),
            );
            *status = ExitStatus::FAILURE;
            return Ok(true);
        }
        Err(SpecErr::InvalidDirective(_) | SpecErr::TooLarge) => return Ok(true),
    };
    match spec.conv {
        b's' => {
            let multibyte = state.hot_opt(osh_state::HotOptions::MULTIBYTE);
            let utf8 = crate::util::is_utf8_locale(state);
            format_string_spec(raw, spec, multibyte, utf8, out);
        }
        b'b' => {
            let mut expanded = Vec::with_capacity(raw.len());
            let stop = unescape_bytes(raw, &mut expanded, false, false);
            let multibyte = state.hot_opt(osh_state::HotOptions::MULTIBYTE);
            let utf8 = crate::util::is_utf8_locale(state);
            format_string_spec(&expanded, spec, multibyte, utf8, out);
            return Ok(stop);
        }
        b'q' => {
            let utf8 = crate::util::is_utf8_locale(state);
            let quoted = if state.policy.dialect == osh_core::DialectId::Bash {
                let mut quoted = Vec::new();
                state.bash_quoter().backslash(raw, &mut quoted);
                quoted
            } else {
                quote_printf_q(raw, utf8)
            };
            pad_bytes(&quoted, spec.width, spec.left, b' ', out);
        }
        b'c' => {
            let ch = raw.first().copied().unwrap_or(0);
            pad_bytes(&[ch], spec.width, spec.left, b' ', out);
        }
        b'n' => {
            if is_valid_ident(raw) {
                let sym = state.intern(raw);
                let policy = state.policy.clone();
                state.scopes.set_var(
                    sym,
                    Value::Integer(out.len() as i64),
                    AssignScope::Default,
                    &policy,
                )?;
            } else {
                write_shell_stderr(
                    state,
                    world,
                    &state.message(Message::NotIdentifier {
                        text: &String::from_utf8_lossy(raw),
                    }),
                );
                *status = ExitStatus::FAILURE;
            }
        }
        b'd' | b'i' => {
            let read = eval_int_arg(raw, false, state);
            report_number(state, world, read.error, status);
            let n = read.value;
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
            let read = eval_int_arg(raw, true, state);
            report_number(state, world, read.error, status);
            let n = read.value;
            let u = n as u64;
            format_numeric("", &u.to_string(), spec, out);
        }
        b'x' | b'X' => {
            let read = eval_int_arg(raw, true, state);
            report_number(state, world, read.error, status);
            let n = read.value;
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
            let read = eval_int_arg(raw, true, state);
            report_number(state, world, read.error, status);
            let n = read.value;
            let u = n as u64;
            let digits = format!("{u:o}");
            let prefix = if spec.alt && u != 0 { "0" } else { "" };
            format_numeric(prefix, &digits, spec, out);
        }
        b'f' | b'F' | b'e' | b'E' | b'g' | b'G' => {
            let read = eval_float_arg(raw, state);
            report_number(state, world, read.error, status);
            let f = read.value;
            if f.is_nan() {
                let body = if matches!(spec.conv, b'F' | b'E' | b'G') {
                    "NAN"
                } else {
                    "nan"
                };
                pad_bytes(body.as_bytes(), spec.width, spec.left, b' ', out);
                return Ok(false);
            }
            let neg = f.is_sign_negative();
            let sign = if neg {
                "-"
            } else if spec.plus {
                "+"
            } else if spec.space {
                " "
            } else {
                ""
            };
            if f.is_infinite() {
                let body = if matches!(spec.conv, b'F' | b'E' | b'G') {
                    "INF"
                } else {
                    "inf"
                };
                let mut full = String::with_capacity(sign.len() + body.len());
                full.push_str(sign);
                full.push_str(body);
                pad_bytes(full.as_bytes(), spec.width, spec.left, b' ', out);
                return Ok(false);
            }
            let prec = spec.precision.unwrap_or(6);
            let abs = f.abs();
            let body = match spec.conv {
                b'f' | b'F' => format_fixed(abs, prec),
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
    Ok(false)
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

fn format_string_spec(raw: &[u8], spec: &FmtSpec, multibyte: bool, utf8: bool, out: &mut Vec<u8>) {
    if !multibyte {
        let slice = match spec.precision {
            Some(p) if p < raw.len() => &raw[..p],
            _ => raw,
        };
        pad_bytes(slice, spec.width, spec.left, b' ', out);
        return;
    }
    if utf8 {
        if let Ok(s) = std::str::from_utf8(raw) {
            let truncated = match spec.precision {
                Some(p) => match s.char_indices().nth(p) {
                    Some((byte_idx, _)) => &s[..byte_idx],
                    None => s,
                },
                None => s,
            };
            let disp_len = truncated.chars().count();
            pad_with_len(
                truncated.as_bytes(),
                disp_len,
                spec.width,
                spec.left,
                b' ',
                out,
            );
            return;
        }
    } else if let Some(p) = spec.precision {
        // In C/POSIX locale with MULTIBYTE on, any non-ASCII byte before precision `p` fails
        // multibyte decoding, matching Zsh's fallback of printing the untruncated string.
        let check_end = p.min(raw.len());
        if raw[..check_end].iter().all(|&b| b < 0x80) {
            pad_bytes(&raw[..check_end], spec.width, spec.left, b' ', out);
        } else {
            pad_bytes(raw, spec.width, spec.left, b' ', out);
        }
        return;
    }
    pad_bytes(raw, spec.width, spec.left, b' ', out);
}

fn pad_with_len(
    data: &[u8],
    disp_len: usize,
    width: Option<usize>,
    left: bool,
    pad: u8,
    out: &mut Vec<u8>,
) {
    let w = width.unwrap_or(0);
    if w <= disp_len {
        out.extend_from_slice(data);
        return;
    }
    let diff = w - disp_len;
    if left {
        out.extend_from_slice(data);
        out.resize(out.len() + diff, b' ');
    } else {
        out.resize(out.len() + diff, pad);
        out.extend_from_slice(data);
    }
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

/// No `f64` has more decimal digits than this; further ones are zeros, and Rust's formatter only
/// accepts a limited precision.
const MAX_F64_DIGITS: usize = 1100;

fn format_fixed(val: f64, prec: usize) -> String {
    let exact = prec.min(MAX_F64_DIGITS);
    let mut out = format!("{val:.exact$}");
    out.extend(std::iter::repeat_n('0', prec - exact));
    out
}

fn format_exp(val: f64, prec: usize, marker: char) -> String {
    let exact = prec.min(MAX_F64_DIGITS);
    let raw = format!("{val:.exact$e}");
    let Some((mant, exp_str)) = raw.split_once('e') else {
        return raw;
    };
    let zeros = "0".repeat(prec - exact);
    let exp_val: i32 = exp_str.parse().unwrap_or(0);
    let sign = if exp_val < 0 { '-' } else { '+' };
    let abs_exp = exp_val.unsigned_abs();
    format!("{mant}{zeros}{marker}{sign}{abs_exp:02}")
}

fn format_general(val: f64, prec: usize, upper: bool) -> String {
    let sig = prec.clamp(1, MAX_F64_DIGITS);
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
