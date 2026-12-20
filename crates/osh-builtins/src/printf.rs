//! POSIX / Zsh `printf` builtin implementation (`-v var`, `%q`, `%b`, `%n`, positional args).

mod c_number;
mod ext;
pub(crate) mod spec;

use osh_core::{DialectId, ExitStatus, Fd, SmallBytes, split_subscript};
use osh_hir::AssignScope;
use osh_state::{Message, ShellState, Value};
use osh_sys::OsWorld;
use osh_vm::{EvalHost, VmError, store_text};

use crate::flags::FlagParser;
use crate::printf::ext::{
    format_exp, format_fixed, format_general, format_numeric, format_string_spec,
    format_zero_padded_signed, pad_bytes,
};
use crate::printf::spec::{
    ArgCursor, FmtSpec, SpecErr, eval_float_arg, eval_int_arg, parse_spec, quote_printf_q,
};
use crate::util::{
    is_valid_ident, unescape_bytes_ex, write_all_fd, write_builtin_stderr, write_shell_stderr,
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
    let is_bash = state.policy.dialect == DialectId::Bash;
    let mut target_var: Option<&[u8]> = None;
    let mut fp = FlagParser::new(args);
    while is_bash
        || fp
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
        } else if is_bash {
            return Ok(fp.bad_option(state, world, "printf", c));
        }
    }

    let rest = fp.rest();
    let Some((fmt_arg, val_args)) = rest.split_first() else {
        if is_bash {
            let _ = write_all_fd(
                world,
                Fd::STDERR,
                b"printf: usage: printf [-v var] format [arguments]\n",
            );
            return Ok(ExitStatus::MISUSE);
        }
        write_builtin_stderr(state, world, "printf", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    };
    let fmt_bytes = fmt_arg.as_bytes();
    let mut status = ExitStatus::SUCCESS;
    let mut pass_outputs: Vec<Vec<u8>> = Vec::new();

    let direct_out_fd = target_var.is_none().then_some(out_fd);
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
            direct_out_fd,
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
        if !check_printf_target(var_name, state, world) {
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

fn check_printf_target<W: OsWorld>(target: &[u8], state: &ShellState, world: &mut W) -> bool {
    if state.policy.dialect != DialectId::Bash || !target.contains(&b'[') {
        return check_target("printf", target, state, world);
    }
    let valid = if let Some((base, _)) = split_subscript(target)
        && is_valid_ident(base)
    {
        state.get_bash_shopt("assoc_expand_once") == Some(true)
            || valid_printf_subscript(target, base.len())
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

fn format_once<W: OsWorld>(
    fmt: &[u8],
    cursor: &mut ArgCursor<'_>,
    out: &mut Vec<u8>,
    status: &mut ExitStatus,
    state: &mut ShellState,
    world: &mut W,
    direct_out_fd: Option<Fd>,
) -> Result<bool, VmError> {
    let is_bash = state.policy.dialect == DialectId::Bash;
    let lc_ctype = ext::effective_locale_var(state, b"LC_CTYPE");
    let mut i = 0;
    while i < fmt.len() {
        match fmt[i] {
            b'\\' => {
                let consumed = decode_single_escape(
                    &fmt[i..],
                    out,
                    is_bash,
                    lc_ctype.as_ref().map(SmallBytes::as_bytes),
                );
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
                    Err(SpecErr::MissingFormatChar(dir)) => {
                        let msg = if is_bash {
                            format!(
                                "`{}': missing format character",
                                String::from_utf8_lossy(&dir)
                            )
                        } else {
                            format!("{}: invalid directive", String::from_utf8_lossy(&dir))
                        };
                        write_builtin_stderr(state, world, "printf", &msg);
                        *status = ExitStatus::FAILURE;
                        return Ok(true);
                    }
                    Err(SpecErr::InvalidFormatChar(ch, dir)) => {
                        let msg = if is_bash {
                            format!("`{}': invalid format character", char::from(ch))
                        } else {
                            format!("{}: invalid directive", String::from_utf8_lossy(&dir))
                        };
                        write_builtin_stderr(state, world, "printf", &msg);
                        *status = ExitStatus::FAILURE;
                        return Ok(true);
                    }
                    Err(SpecErr::InvalidTimeSpec {
                        literal,
                        bad_char,
                        next_i,
                    }) => {
                        write_builtin_stderr(
                            state,
                            world,
                            "printf",
                            &format!(
                                "warning: `{}': invalid time format specification",
                                char::from(bad_char)
                            ),
                        );
                        out.extend_from_slice(&literal);
                        *status = ExitStatus::FAILURE;
                        i = next_i;
                        continue;
                    }
                };
                i = next_i;
                report_number(state, world, spec.error.take(), status);
                if format_arg(&spec, cursor, out, status, state, world, direct_out_fd)? {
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
fn decode_single_escape(
    s: &[u8],
    out: &mut Vec<u8>,
    is_bash: bool,
    lc_ctype: Option<&[u8]>,
) -> usize {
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
        b'c' if !is_bash => 0,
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
        b'?' => {
            out.push(b'?');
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
            if digits > 0 {
                out.extend_from_slice(&osh_sys::encode_unicode_for_locale(val, lc_ctype));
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
    direct_out_fd: Option<Fd>,
) -> Result<bool, VmError> {
    let raw_opt = match cursor.take_for_spec(spec.val_pos) {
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
        Err(_) => return Ok(true),
    };
    let raw = raw_opt.unwrap_or(b"");
    match spec.conv {
        b'T' => {
            ext::format_time_spec(raw_opt, spec, state, world, status, out);
        }
        b'S' => {
            let utf8 = crate::util::is_utf8_locale(state);
            ext::format_wide_string(raw, spec, utf8, out);
        }
        b'C' => {
            let utf8 = crate::util::is_utf8_locale(state);
            ext::format_wide_char(raw, spec, utf8, out);
        }
        b's' => {
            let multibyte = state.hot_opt(osh_state::HotOptions::MULTIBYTE);
            let utf8 = crate::util::is_utf8_locale(state);
            if spec.long {
                ext::format_wide_string(raw, spec, multibyte && utf8, out);
            } else {
                format_string_spec(raw, spec, multibyte, utf8, out);
            }
        }
        b'b' => {
            let mut expanded = Vec::with_capacity(raw.len());
            let allow_bare_octal = state.policy.dialect != DialectId::Zsh;
            let lc_ctype = ext::effective_locale_var(state, b"LC_CTYPE");
            let (stop, missing_hex) = unescape_bytes_ex(
                raw,
                &mut expanded,
                allow_bare_octal,
                false,
                false,
                lc_ctype.as_ref().map(SmallBytes::as_bytes),
            );
            if missing_hex && state.policy.dialect == DialectId::Bash {
                write_builtin_stderr(state, world, "printf", "missing hex digit for \\x");
                *status = ExitStatus::FAILURE;
            }
            let multibyte = state.hot_opt(osh_state::HotOptions::MULTIBYTE);
            let utf8 = crate::util::is_utf8_locale(state);
            format_string_spec(&expanded, spec, multibyte, utf8, out);
            return Ok(stop);
        }
        b'q' | b'Q' => {
            let utf8 = crate::util::is_utf8_locale(state);
            if spec.conv == b'Q' && spec.prec_overflow && state.policy.dialect != DialectId::Zsh {
                write_builtin_stderr(
                    state,
                    world,
                    "printf",
                    "Value too large for defined data type",
                );
                *status = ExitStatus::FAILURE;
            }
            let input_slice: &[u8] = if spec.conv == b'Q' {
                match spec.precision {
                    Some(p) if utf8 => match std::str::from_utf8(raw) {
                        Ok(s) => match s.char_indices().nth(p) {
                            Some((idx, _)) => &raw[..idx],
                            None => raw,
                        },
                        Err(_) => &raw[..p.min(raw.len())],
                    },
                    Some(p) => &raw[..p.min(raw.len())],
                    None => raw,
                }
            } else {
                raw
            };
            let quoted = if state.policy.dialect == DialectId::Bash {
                let mut quoted = Vec::new();
                let quoter = state.bash_quoter();
                if spec.alt {
                    quoter.value(input_slice, &mut quoted);
                } else {
                    quoter.backslash(input_slice, &mut quoted);
                }
                quoted
            } else {
                quote_printf_q(input_slice, utf8)
            };
            let final_slice = if spec.conv == b'q' {
                match spec.precision {
                    Some(p) if p < quoted.len() => &quoted[..p],
                    _ => quoted.as_slice(),
                }
            } else {
                quoted.as_slice()
            };
            pad_bytes(final_slice, spec.width, spec.left, b' ', out);
        }
        b'c' => {
            let utf8 = crate::util::is_utf8_locale(state);
            if spec.long {
                ext::format_wide_char(raw, spec, utf8, out);
            } else {
                let ch = raw.first().copied().unwrap_or(0);
                pad_bytes(&[ch], spec.width, spec.left, b' ', out);
            }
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
                if let Some(fd) = direct_out_fd
                    && !out.is_empty()
                {
                    write_all_fd(world, fd, out)?;
                    out.clear();
                }
                let text = String::from_utf8_lossy(raw);
                if state.policy.dialect == DialectId::Zsh {
                    write_shell_stderr(
                        state,
                        world,
                        &state.message(Message::NotIdentifier { text: &text }),
                    );
                } else {
                    write_builtin_stderr(
                        state,
                        world,
                        "printf",
                        &format!("`{text}': not a valid identifier"),
                    );
                }
                *status = ExitStatus::FAILURE;
            }
        }
        b'd' | b'i' => {
            let read = eval_int_arg(raw_opt, false, state);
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
            let read = eval_int_arg(raw_opt, true, state);
            report_number(state, world, read.error, status);
            let n = read.value;
            let u = n as u64;
            format_numeric("", &u.to_string(), spec, out);
        }
        b'x' | b'X' => {
            let read = eval_int_arg(raw_opt, true, state);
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
            let read = eval_int_arg(raw_opt, true, state);
            report_number(state, world, read.error, status);
            let n = read.value;
            let u = n as u64;
            let digits = format!("{u:o}");
            let prefix = if spec.alt && u != 0 { "0" } else { "" };
            format_numeric(prefix, &digits, spec, out);
        }
        b'f' | b'F' | b'e' | b'E' | b'g' | b'G' => {
            let read = eval_float_arg(raw_opt, state);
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
            let mut body = match spec.conv {
                b'f' | b'F' => format_fixed(abs, prec),
                b'e' => format_exp(abs, prec, 'e'),
                b'E' => format_exp(abs, prec, 'E'),
                b'g' | b'G' => format_general(abs, prec, spec.conv == b'G'),
                _ => unreachable!(),
            };
            if state.policy.dialect != DialectId::Zsh {
                ext::localize_decimal_point(state, &mut body);
            }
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
