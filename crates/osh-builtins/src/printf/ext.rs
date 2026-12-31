//! Extended `printf` specifiers: `%(...)T` strftime, `%ls`/`%S`, `%lc`/`%C`, and locale helpers.

use osh_core::{DialectId, ExitStatus, SmallBytes, Symbol, split_subscript};
use osh_state::ShellState;
use osh_sys::OsWorld;
use osh_vm::{BuiltinServices, EvalHost, VmError};

use super::spec::{FmtSpec, char_display_width, eval_int_arg};
use crate::util::{get_var_scalar, is_valid_ident, write_builtin_stderr};
use crate::var_target::check_target;

/// Resolves a POSIX locale category (`LC_ALL` > `category` > `LANG`).
pub(super) fn effective_locale_var(state: &ShellState, category: &[u8]) -> Option<SmallBytes> {
    for name in [b"LC_ALL".as_slice(), category, b"LANG"] {
        if let Some(val) = get_var_scalar(state, name)
            && !val.is_empty()
        {
            return Some(val);
        }
    }
    None
}

/// Replaces ASCII decimal point `.` with the active `LC_NUMERIC` radix character when non-`.`.
pub(super) fn localize_decimal_point(state: &ShellState, body: &mut String) {
    let lc_num = effective_locale_var(state, b"LC_NUMERIC");
    let dp = osh_sys::locale_decimal_point(lc_num.as_ref().map(SmallBytes::as_bytes));
    if dp != b'.' && dp.is_ascii() {
        let rep = char::from(dp);
        let mut buf = [0u8; 4];
        let rep_s = rep.encode_utf8(&mut buf);
        if body.contains('.') {
            *body = body.replace('.', rep_s);
        }
    }
}

/// Formats `%ls` / `%S` using character precision and terminal display width padding.
pub(super) fn format_wide_string(raw: &[u8], spec: &FmtSpec, utf8: bool, out: &mut Vec<u8>) {
    if !utf8 {
        let slice = match spec.precision {
            Some(p) if p < raw.len() => &raw[..p],
            _ => raw,
        };
        pad_bytes(slice, spec.width, spec.left, b' ', out);
        return;
    }
    if let Ok(s) = std::str::from_utf8(raw) {
        let truncated = match spec.precision {
            Some(p) => match s.char_indices().nth(p) {
                Some((idx, _)) => &s[..idx],
                None => s,
            },
            None => s,
        };
        let disp_len: usize = truncated.chars().map(char_display_width).sum();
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
    pad_bytes(raw, spec.width, spec.left, b' ', out);
}

/// Formats `%lc` / `%C` using the first character (or NUL byte when empty) and display width.
pub(super) fn format_wide_char(raw: &[u8], spec: &FmtSpec, utf8: bool, out: &mut Vec<u8>) {
    if raw.is_empty() {
        pad_with_len(&[0], 1, spec.width, spec.left, b' ', out);
        return;
    }
    if utf8 && let Some(ch) = decode_first_char(raw) {
        let mut buf = [0u8; 4];
        let encoded = ch.encode_utf8(&mut buf);
        let disp_len = char_display_width(ch);
        pad_with_len(
            encoded.as_bytes(),
            disp_len,
            spec.width,
            spec.left,
            b' ',
            out,
        );
        return;
    }
    pad_with_len(&raw[..1], 1, spec.width, spec.left, b' ', out);
}

fn decode_first_char(bytes: &[u8]) -> Option<char> {
    let max = bytes.len().min(4);
    for len in 1..=max {
        if let Ok(s) = std::str::from_utf8(&bytes[..len])
            && let Some(ch) = s.chars().next()
        {
            return Some(ch);
        }
    }
    None
}

/// Formats `%(fmt)T` using `strftime_l` and `TZ` from `state`.
pub(super) fn format_time_spec<W: OsWorld>(
    raw_opt: Option<&[u8]>,
    spec: &FmtSpec,
    state: &ShellState,
    world: &mut W,
    status: &mut ExitStatus,
    out: &mut Vec<u8>,
) {
    let time_fmt = spec.time_fmt.as_deref().unwrap_or(b"%X");
    let epoch = match raw_opt {
        None | Some(b"") => world.realtime_now().0,
        Some(raw) => {
            let read = eval_int_arg(Some(raw), false, state);
            if let Some(msg) = read.error {
                write_builtin_stderr(state, world, "printf", &msg);
                *status = ExitStatus::FAILURE;
            }
            if read.value == -1 {
                world.realtime_now().0
            } else if read.value == -2 {
                let now = world.realtime_now().0;
                let elapsed =
                    i64::try_from(state.core.seconds_start.elapsed().as_secs()).unwrap_or(0);
                now.saturating_sub(elapsed)
            } else {
                read.value
            }
        }
    };
    let tz = get_var_scalar(state, b"TZ");
    let lc_time = effective_locale_var(state, b"LC_TIME");
    let formatted = osh_sys::format_strftime_with_tz(
        time_fmt,
        epoch,
        tz.as_ref().map(SmallBytes::as_bytes),
        lc_time.as_ref().map(SmallBytes::as_bytes),
    )
    .unwrap_or_default();
    let multibyte = state.core.options.get(osh_core::OptId::Multibyte);
    let utf8 = crate::util::is_utf8_locale(state);
    format_string_spec(&formatted, spec, multibyte, utf8, out);
}

pub(super) fn format_numeric(prefix: &str, digits: &str, spec: &FmtSpec, out: &mut Vec<u8>) {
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

pub(super) fn format_zero_padded_signed(
    prefix: &str,
    body: &str,
    width: Option<usize>,
    out: &mut Vec<u8>,
) {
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

pub(super) fn format_string_spec(
    raw: &[u8],
    spec: &FmtSpec,
    multibyte: bool,
    utf8: bool,
    out: &mut Vec<u8>,
) {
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

pub(super) fn pad_with_len(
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

pub(super) fn pad_bytes(data: &[u8], width: Option<usize>, left: bool, pad: u8, out: &mut Vec<u8>) {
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

const MAX_F64_DIGITS: usize = 1100;

pub(super) fn format_fixed(val: f64, prec: usize) -> String {
    let exact = prec.min(MAX_F64_DIGITS);
    let mut out = format!("{val:.exact$}");
    out.extend(std::iter::repeat_n('0', prec - exact));
    out
}

pub(super) fn format_exp(val: f64, prec: usize, marker: char) -> String {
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

pub(super) fn format_general(val: f64, prec: usize, upper: bool) -> String {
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

pub(super) fn store_printf_scalar<W: OsWorld>(
    sym: Symbol,
    combined: Vec<u8>,
    status: ExitStatus,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let is_bash = state.core.options.dialect == DialectId::Bash;
    if is_bash
        && let Ok((_, None, true, _)) = state
            .core
            .scopes
            .resolve_nameref_for_declare(sym, false, false)
    {
        let valid_nr_val = !combined.is_empty()
            && (is_valid_ident(&combined)
                || split_subscript(&combined).is_some_and(|(base, _)| {
                    is_valid_ident(base) && valid_printf_subscript(&combined, base.len())
                }));
        if !valid_nr_val {
            write_builtin_stderr(
                state,
                world,
                "printf",
                &format!(
                    "`{}': not a valid identifier",
                    String::from_utf8_lossy(&combined)
                ),
            );
            return Ok(ExitStatus::FAILURE);
        }
    }
    match BuiltinServices::store_text(sym, SmallBytes::from(combined), state, world, host) {
        Ok(()) => Ok(status),
        Err(VmError::State(err)) if is_bash => {
            write_builtin_stderr(state, world, "printf", &state.describe_error(&err));
            Ok(ExitStatus::FAILURE)
        }
        Err(VmError::Runtime(msg)) if is_bash => {
            write_builtin_stderr(state, world, "printf", &msg);
            Ok(ExitStatus::FAILURE)
        }
        Err(err) => Err(err),
    }
}

pub(super) fn check_printf_target<W: OsWorld>(
    target: &[u8],
    state: &ShellState,
    world: &mut W,
) -> bool {
    if !state.core.options.dialect.caps().bash_ext
        || !target.contains(&b'[')
        || (state.get_bash_shopt("assoc_expand_once") == Some(true)
            && !state.core.scopes.bash_unquoted_array_refs.is_empty())
    {
        return check_target("printf", target, state, world);
    }
    let valid = if let Some((base, _)) = split_subscript(target)
        && is_valid_ident(base)
    {
        valid_printf_subscript(target, base.len())
    } else {
        false
    };
    if !valid {
        let text = String::from_utf8_lossy(target);
        write_builtin_stderr(
            state,
            world,
            "printf",
            &format!("`{text}': not a valid identifier"),
        );
    }
    valid
}

fn valid_printf_subscript(target: &[u8], open_idx: usize) -> bool {
    let mut i = open_idx + 1;
    let mut depth = 1usize;
    let mut in_sq = false;
    let mut in_dq = false;
    let mut esc = false;
    while i < target.len() {
        let b = target[i];
        i += 1;
        if esc {
            esc = false;
            continue;
        }
        if !in_sq && b == b'\\' {
            esc = true;
            continue;
        }
        if !in_dq && b == b'\'' {
            in_sq = !in_sq;
            continue;
        }
        if !in_sq && b == b'"' {
            in_dq = !in_dq;
            continue;
        }
        if !in_sq && !in_dq {
            if b == b'[' {
                depth += 1;
            } else if b == b']' {
                depth -= 1;
                if depth == 0 {
                    return i == target.len();
                }
            }
        }
    }
    false
}
