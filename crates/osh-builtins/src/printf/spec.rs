//! Format specification parsing and Zsh numeric argument evaluation for `printf`.

use osh_core::{DialectId, SmallBytes};
use osh_state::{ShellState, Value};

use super::c_number::{Read, read_float, read_int};
use crate::util::parse_int_arg;

#[derive(Default)]
pub(super) struct FmtSpec {
    pub(super) left: bool,
    pub(super) plus: bool,
    pub(super) space: bool,
    pub(super) alt: bool,
    pub(super) zero: bool,
    pub(super) long: bool,
    pub(super) val_pos: Option<usize>,
    pub(super) width: Option<usize>,
    pub(super) precision: Option<usize>,
    pub(super) prec_overflow: bool,
    pub(super) conv: u8,
    pub(super) time_fmt: Option<Vec<u8>>,
    /// What is wrong with a width or precision that was given as an argument.
    pub(super) error: Option<String>,
}

impl FmtSpec {
    /// Reads a width or precision given as an argument. Zsh does not complain about it.
    fn take_int(&mut self, raw: Option<&[u8]>, state: &ShellState) -> i64 {
        let read = eval_int_arg(raw, false, state);
        if state.core.options.dialect.caps().posix_bash_printf {
            self.error = self.error.take().or(read.error);
        }
        read.value
    }

    fn note_range_err(&mut self, state: &ShellState) {
        if state.core.options.dialect.caps().posix_bash_printf {
            self.error = self
                .error
                .take()
                .or_else(|| Some("Value too large for defined data type".to_owned()));
        }
    }
}

pub(super) enum SpecErr {
    OutOfRange(usize),
    MissingFormatChar(Vec<u8>),
    InvalidFormatChar(u8, Vec<u8>),
    InvalidTimeSpec {
        literal: Vec<u8>,
        bad_char: u8,
        next_i: usize,
    },
    TooLarge,
}

/// Hard ceiling for `printf` field width and numeric zero-pad precision (16 MiB) to prevent DoS hangs.
pub(super) const MAX_PAD_WIDTH: usize = 16 * 1024 * 1024;

/// Converts a width or precision to a C `int`. Zsh drops the high bits; others report an error.
fn to_c_int(value: i64, state: &ShellState) -> Result<i32, SpecErr> {
    if state.core.options.dialect == DialectId::Zsh {
        return Ok(value as i32);
    }
    i32::try_from(value).map_err(|_| SpecErr::TooLarge)
}

/// Reads decimal digits; a number beyond `i64` stays too large for [`to_c_int`] to accept.
fn parse_digits(digits: &[u8]) -> i64 {
    digits.iter().fold(0i64, |n, &b| {
        n.saturating_mul(10).saturating_add(i64::from(b - b'0'))
    })
}

/// Positional/sequential argument cursor for one pass over a `printf` format string.
pub(super) struct ArgCursor<'a> {
    pub(super) args: &'a [SmallBytes],
    pub(super) seq: usize,
    pub(super) max_used: usize,
}

impl<'a> ArgCursor<'a> {
    pub(super) const fn new(args: &'a [SmallBytes]) -> Self {
        Self {
            args,
            seq: 0,
            max_used: 0,
        }
    }

    pub(super) fn take_seq_opt(&mut self) -> Option<&'a [u8]> {
        let idx = self.seq;
        self.seq += 1;
        if self.seq > self.max_used {
            self.max_used = self.seq;
        }
        self.args.get(idx).map(SmallBytes::as_bytes)
    }

    pub(super) fn take_pos(&mut self, pos: usize, advance_seq: bool) -> Result<&'a [u8], SpecErr> {
        if pos == 0 || pos > self.args.len() {
            return Err(SpecErr::OutOfRange(pos));
        }
        if pos > self.max_used {
            self.max_used = pos;
        }
        if advance_seq && pos > self.seq {
            self.seq = pos;
        }
        Ok(self.args[pos - 1].as_bytes())
    }

    pub(super) fn take_for_spec(
        &mut self,
        pos: Option<usize>,
    ) -> Result<Option<&'a [u8]>, SpecErr> {
        match pos {
            Some(n) => self.take_pos(n, false).map(Some),
            None => Ok(self.take_seq_opt()),
        }
    }
}

pub(super) fn parse_spec(
    fmt: &[u8],
    mut i: usize,
    cursor: &mut ArgCursor<'_>,
    state: &ShellState,
) -> Result<(FmtSpec, usize), SpecErr> {
    let spec_start = i.saturating_sub(1);
    let mut spec = FmtSpec::default();
    if i >= fmt.len() || fmt[i] == 0 {
        return Err(SpecErr::MissingFormatChar(fmt[spec_start..i].to_vec()));
    }

    // Optional positional argument index `N$` before flags (may also appear mixed with flags).
    if let Some((pos, next_i)) = try_parse_dollar_pos(fmt, i) {
        if pos == 0 || pos > cursor.args.len() {
            return Err(SpecErr::OutOfRange(pos));
        }
        spec.val_pos = Some(pos);
        i = next_i;
    }

    while i < fmt.len() {
        match fmt[i] {
            b'-' => spec.left = true,
            b'+' => spec.plus = true,
            b' ' => spec.space = true,
            b'#' => spec.alt = true,
            b'0' => spec.zero = true,
            b'\'' => {}
            _ => break,
        }
        i += 1;
    }

    if i < fmt.len() && fmt[i] == b'*' {
        i += 1;
        let raw = if let Some((pos, next_i)) = try_parse_dollar_pos(fmt, i) {
            i = next_i;
            Some(cursor.take_pos(pos, true)?)
        } else {
            cursor.take_seq_opt()
        };
        let w = spec.take_int(raw, state);
        if let Ok(w) = to_c_int(w, state) {
            let abs = w.unsigned_abs() as usize;
            if abs > MAX_PAD_WIDTH {
                return Err(SpecErr::TooLarge);
            }
            spec.left |= w < 0;
            spec.width = Some(abs);
        } else {
            spec.note_range_err(state);
        }
    } else {
        let start = i;
        while i < fmt.len() && fmt[i].is_ascii_digit() {
            i += 1;
        }
        if i > start {
            if let Ok(w) = to_c_int(parse_digits(&fmt[start..i]), state) {
                let abs = w.unsigned_abs() as usize;
                if abs > MAX_PAD_WIDTH {
                    return Err(SpecErr::TooLarge);
                }
                spec.left |= w < 0;
                spec.width = Some(abs);
            } else {
                spec.prec_overflow = true;
            }
        }
    }

    if i < fmt.len() && fmt[i] == b'.' {
        i += 1;
        if i < fmt.len() && fmt[i] == b'*' {
            i += 1;
            let raw = if let Some((pos, next_i)) = try_parse_dollar_pos(fmt, i) {
                i = next_i;
                Some(cursor.take_pos(pos, true)?)
            } else {
                cursor.take_seq_opt()
            };
            let p = spec.take_int(raw, state);
            if let Ok(p) = to_c_int(p, state) {
                let prec = usize::try_from(p).ok();
                if prec.is_some_and(|v| v > MAX_PAD_WIDTH) {
                    return Err(SpecErr::TooLarge);
                }
                spec.precision = prec;
            } else {
                spec.note_range_err(state);
            }
        } else {
            let start = i;
            while i < fmt.len() && fmt[i].is_ascii_digit() {
                i += 1;
            }
            if let Ok(p) = to_c_int(parse_digits(&fmt[start..i]), state) {
                let prec = usize::try_from(p).ok();
                if prec.is_some_and(|v| v > MAX_PAD_WIDTH) {
                    return Err(SpecErr::TooLarge);
                }
                spec.precision = prec;
            } else {
                spec.prec_overflow = true;
            }
        }
    }

    if i < fmt.len() && fmt[i] == b'(' && state.core.options.dialect.caps().posix_bash_printf {
        let mut depth = 1usize;
        let open = i + 1;
        let mut j = open;
        while j < fmt.len() && depth > 0 {
            match fmt[j] {
                b'(' => depth += 1,
                b')' => depth -= 1,
                _ => {}
            }
            if depth > 0 {
                j += 1;
            }
        }
        if depth > 0 {
            return Err(SpecErr::MissingFormatChar(fmt[spec_start..j].to_vec()));
        }
        let close = j;
        if close + 1 >= fmt.len() || fmt[close + 1] == 0 {
            return Err(SpecErr::MissingFormatChar(
                fmt[spec_start..close + 1].to_vec(),
            ));
        }
        let after = fmt[close + 1];
        if after != b'T' {
            return Err(SpecErr::InvalidTimeSpec {
                literal: fmt[spec_start..=close + 1].to_vec(),
                bad_char: after,
                next_i: close + 2,
            });
        }
        let inner = &fmt[open..close];
        spec.time_fmt = Some(if inner.is_empty() {
            b"%X".to_vec()
        } else {
            inner.to_vec()
        });
        spec.conv = b'T';
        return Ok((spec, close + 2));
    }

    if i < fmt.len() && matches!(fmt[i], b'l' | b'h' | b'L') {
        spec.long = fmt[i] == b'l';
        i += 1;
    }

    if i >= fmt.len() || fmt[i] == 0 {
        return Err(SpecErr::MissingFormatChar(fmt[spec_start..i].to_vec()));
    }
    let conv = fmt[i];
    i += 1;
    if !matches!(
        conv,
        b's' | b'b'
            | b'q'
            | b'Q'
            | b'c'
            | b'S'
            | b'C'
            | b'd'
            | b'i'
            | b'u'
            | b'x'
            | b'X'
            | b'o'
            | b'f'
            | b'F'
            | b'e'
            | b'E'
            | b'g'
            | b'G'
            | b'n'
    ) {
        return Err(SpecErr::InvalidFormatChar(
            conv,
            fmt[spec_start..i].to_vec(),
        ));
    }
    spec.conv = conv;
    Ok((spec, i))
}

fn try_parse_dollar_pos(fmt: &[u8], start: usize) -> Option<(usize, usize)> {
    let mut j = start;
    while j < fmt.len() && fmt[j].is_ascii_digit() {
        j += 1;
    }
    if j > start && fmt.get(j) == Some(&b'$') {
        let pos = std::str::from_utf8(&fmt[start..j]).ok()?.parse().ok()?;
        return Some((pos, j + 1));
    }
    None
}

/// Formats a Zsh-compatible `bad math expression: ...` diagnostic for an invalid `printf` numeric argument.
fn format_printf_math_err(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return "bad math expression: operand expected at end of string".to_owned();
    }
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    if matches!(bytes[i], b'+' | b'-') {
        i += 1;
    }
    let num_start = i;
    if bytes
        .get(i..i + 2)
        .is_some_and(|p| p == b"0x" || p == b"0X")
    {
        i += 2;
        while i < bytes.len() && bytes[i].is_ascii_hexdigit() {
            i += 1;
        }
    } else {
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'.' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
        }
    }
    if i > num_start && i < bytes.len() {
        let rest = trimmed[i..].trim_start();
        if !rest.is_empty() {
            return format!("bad math expression: operator expected at `{rest}'");
        }
    }
    if let Some(&last) = bytes.last()
        && matches!(
            last,
            b'+' | b'-' | b'*' | b'/' | b'%' | b'&' | b'|' | b'^' | b'?' | b':' | b','
        )
    {
        return "bad math expression: operand expected at end of string".to_owned();
    }
    format!("bad math expression: {trimmed}")
}

/// Evaluates the argument of an integer conversion, which is `unsigned` for `%u` and the like.
pub(super) fn eval_int_arg(raw: Option<&[u8]>, unsigned: bool, state: &ShellState) -> Read<i64> {
    if state.core.options.dialect.caps().posix_bash_printf {
        return read_int(raw, unsigned);
    }
    let raw = raw.unwrap_or(b"");
    let (value, ok) = eval_zsh_int_arg(raw, state);
    Read {
        value,
        error: (!ok).then(|| format_printf_math_err(raw)),
    }
}

/// Evaluates the argument of a floating-point conversion.
pub(super) fn eval_float_arg(raw: Option<&[u8]>, state: &ShellState) -> Read<f64> {
    if state.core.options.dialect.caps().posix_bash_printf {
        return read_float(raw);
    }
    let raw = raw.unwrap_or(b"");
    let (value, ok) = eval_zsh_float_arg(raw, state);
    Read {
        value,
        error: (!ok).then(|| format_printf_math_err(raw)),
    }
}

/// Evaluates a Zsh `printf` integer argument (char quote `'A`, int, float, or variable name).
fn eval_zsh_int_arg(raw: &[u8], state: &ShellState) -> (i64, bool) {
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
    if let Some(n) = parse_int_arg(raw) {
        return (n, true);
    }
    if let Ok(text) = std::str::from_utf8(raw) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return (0, true);
        }
        if let Ok(f) = trimmed.parse::<f64>() {
            return (f as i64, true);
        }
        if let Some(val) = lookup_var_numeric(trimmed.as_bytes(), state) {
            return (val.to_int(), true);
        }
    }
    (0, false)
}

/// Evaluates a Zsh `printf` floating-point argument (char quote `'B`, inf/nan, float, int, or var).
fn eval_zsh_float_arg(raw: &[u8], state: &ShellState) -> (f64, bool) {
    if raw.is_empty() {
        return (0.0, true);
    }
    if (raw[0] == b'\'' || raw[0] == b'"') && raw.len() >= 2 {
        if let Ok(s) = std::str::from_utf8(&raw[1..])
            && let Some(ch) = s.chars().next()
        {
            return (f64::from(ch as u32), true);
        }
        return (f64::from(raw[1]), true);
    }
    let Ok(text) = std::str::from_utf8(raw) else {
        return (0.0, false);
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return (0.0, true);
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "inf" | "+inf" | "infinity" | "+infinity" => return (f64::INFINITY, true),
        "-inf" | "-infinity" => return (f64::NEG_INFINITY, true),
        "nan" | "+nan" | "-nan" => return (f64::NAN, true),
        _ => {}
    }
    if let Ok(f) = trimmed.parse::<f64>() {
        return (f, true);
    }
    if let Some(n) = parse_int_arg(raw) {
        return (n as f64, true);
    }
    if let Some(val) = lookup_var_numeric(trimmed.as_bytes(), state) {
        return (val.to_float(), true);
    }
    (0.0, false)
}

fn lookup_var_numeric(name: &[u8], state: &ShellState) -> Option<Value> {
    if !crate::util::is_valid_ident(name) {
        return None;
    }
    let sym = state.core.interner.lookup(name)?;
    state.core.scopes.get(sym).and_then(|s| s.value.clone())
}

/// Zsh `printf %q` quoting (only escapes `=` at byte 0; leaves `!` unescaped; formats
/// non-ASCII bytes as `$'\ooo'` octal in C/POSIX locale or leaves valid printable UTF-8 intact).
pub(super) fn quote_printf_q(raw: &[u8], utf8: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + 4);
    let mut idx = 0usize;
    while idx < raw.len() {
        let b = raw[idx];
        if b >= 0x80 {
            if utf8
                && let Ok(s) = std::str::from_utf8(&raw[idx..])
                && let Some(ch) = s.chars().next()
                && !ch.is_control()
            {
                let len = ch.len_utf8();
                out.extend_from_slice(&raw[idx..idx + len]);
                idx += len;
                continue;
            }
            out.extend_from_slice(format!("$'\\{:03o}'", b).as_bytes());
            idx += 1;
            continue;
        }
        let needs_escape = match b {
            b'=' => idx == 0,
            b'a'..=b'z'
            | b'A'..=b'Z'
            | b'0'..=b'9'
            | b'_'
            | b'-'
            | b'.'
            | b'/'
            | b':'
            | b'@'
            | b'+'
            | b','
            | b'%'
            | b'!' => false,
            _ => true,
        };
        if needs_escape {
            out.push(b'\\');
        }
        out.push(b);
        idx += 1;
    }
    out
}

/// Expands leading (`all_tabs = false`, `print -xN`) or all (`all_tabs = true`, `print -XN`) tabs.
pub(crate) fn expand_tabs_into(input: &[u8], tab_stop: usize, all_tabs: bool, out: &mut Vec<u8>) {
    let mut col = 0usize;
    let mut leading = true;
    let mut i = 0usize;
    while i < input.len() {
        let b = input[i];
        if b == b'\n' {
            out.push(b);
            col = 0;
            leading = true;
            i += 1;
        } else if b == b'\t' && (all_tabs || leading) {
            let spaces = tab_stop - (col % tab_stop);
            out.resize(out.len() + spaces, b' ');
            col += spaces;
            i += 1;
        } else if b < 0x80 {
            if b != b' ' {
                leading = false;
            }
            out.push(b);
            col += 1;
            i += 1;
        } else {
            leading = false;
            let rest = &input[i..];
            let decoded = match std::str::from_utf8(rest) {
                Ok(s) => s.chars().next(),
                Err(e) if e.valid_up_to() > 0 => std::str::from_utf8(&rest[..e.valid_up_to()])
                    .ok()
                    .and_then(|s| s.chars().next()),
                Err(_) => None,
            };
            if let Some(ch) = decoded {
                let len = ch.len_utf8();
                out.extend_from_slice(&input[i..i + len]);
                col += char_display_width(ch);
                i += len;
            } else {
                out.push(b);
                col += 1;
                i += 1;
            }
        }
    }
}

/// Terminal column display width for a Unicode scalar value (East Asian Wide/Fullwidth = 2).
pub(super) fn char_display_width(ch: char) -> usize {
    let c = ch as u32;
    if ch.is_control()
        || matches!(
            c,
            0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F
        )
    {
        return 0;
    }
    if matches!(
        c,
        0x1100..=0x115F
            | 0x2329..=0x232A
            | 0x2E80..=0x303E
            | 0x3040..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1F9FF
            | 0x20000..=0x3FFFD
    ) {
        2
    } else {
        1
    }
}
