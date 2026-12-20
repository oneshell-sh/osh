//! Numeric arguments of `printf` in Bash, which reads them like C's `strtol` and `strtod`.

use std::borrow::Cow;

/// What was read from an argument, and what is wrong with it.
pub(super) struct Read<T> {
    pub(super) value: T,
    pub(super) error: Option<String>,
}

/// Reads an integer constant of C (`10`, `010`, `0x1f`) or a character (`'A`).
///
/// The result holds the 64 bits of the number. It may be signed or, if `unsigned`, not.
pub(super) fn read_int(raw: Option<&[u8]>, unsigned: bool) -> Read<i64> {
    let Some(raw) = raw else {
        return Read {
            value: 0,
            error: None,
        };
    };
    if let Some(code) = character(raw) {
        return Read {
            value: i64::from(code),
            error: None,
        };
    }
    let text = raw.trim_ascii_start();
    let (negative, digits) = split_sign(text);
    let (radix, digits) = match digits {
        [b'0', b'x' | b'X', hex @ ..] if hex.first().is_some_and(u8::is_ascii_hexdigit) => {
            (16, hex)
        }
        [b'0', ..] => (8, digits),
        _ => (10, digits),
    };
    let len = digits
        .iter()
        .take_while(|&&b| char::from(b).is_digit(radix))
        .count();
    let magnitude = digits[..len].iter().fold(0u128, |acc, &b| {
        let digit = char::from(b).to_digit(radix).unwrap_or(0);
        (acc * u128::from(radix) + u128::from(digit)).min(1 << 65)
    });
    let limit = match (unsigned, negative) {
        (true, _) => u128::from(u64::MAX),
        (false, true) => u128::from(i64::MIN.unsigned_abs()),
        (false, false) => i64::MAX as u128,
    };
    let in_range = magnitude <= limit;
    let bits = magnitude.min(limit) as i64;
    let value = if negative && (in_range || !unsigned) {
        bits.wrapping_neg()
    } else {
        bits
    };
    let error = if len == 0 || len < digits.len() {
        Some(invalid(raw))
    } else if !in_range {
        Some(format!("{}: Numerical result out of range", lossy(raw)))
    } else {
        None
    };
    Read { value, error }
}

/// Reads a floating-point number or a character (`'A`).
pub(super) fn read_float(raw: Option<&[u8]>) -> Read<f64> {
    let Some(raw) = raw else {
        return Read {
            value: 0.0,
            error: None,
        };
    };
    if let Some(code) = character(raw) {
        return Read {
            value: f64::from(code),
            error: None,
        };
    }
    let text = raw.trim_ascii_start();
    let (negative, body) = split_sign(text);
    let (magnitude, len) = if matches!(body, [b'0', b'x' | b'X', d, ..] if d.is_ascii_hexdigit()) {
        let len = body[2..]
            .iter()
            .take_while(|b| b.is_ascii_hexdigit())
            .count();
        let value = body[2..2 + len].iter().fold(0.0, |acc, &b| {
            acc * 16.0 + f64::from(char::from(b).to_digit(16).unwrap_or(0))
        });
        (value, len + 2)
    } else {
        let len = float_len(body);
        let value = std::str::from_utf8(&body[..len]).ok();
        (value.and_then(|s| s.parse().ok()).unwrap_or(0.0), len)
    };
    Read {
        value: if negative { -magnitude } else { magnitude },
        error: (len == 0 || len < body.len()).then(|| invalid(raw)),
    }
}

/// Measures the decimal number, `inf`, or `nan` at the start of `text`.
fn float_len(text: &[u8]) -> usize {
    for word in ["infinity", "inf", "nan"] {
        if text
            .get(..word.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(word.as_bytes()))
        {
            return word.len();
        }
    }
    let digits = |from: usize| {
        text[from..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count()
    };
    let whole = digits(0);
    let fraction = if text.get(whole) == Some(&b'.') {
        1 + digits(whole + 1)
    } else {
        0
    };
    if whole == 0 && fraction <= 1 {
        return 0;
    }
    let end = whole + fraction;
    let sign = usize::from(matches!(text.get(end + 1), Some(b'+' | b'-')));
    let exponent = match text.get(end) {
        Some(b'e' | b'E') if end + 1 + sign <= text.len() => digits(end + 1 + sign),
        _ => 0,
    };
    if exponent == 0 {
        end
    } else {
        end + 1 + sign + exponent
    }
}

/// Returns the code of the character after a leading quote.
fn character(raw: &[u8]) -> Option<u32> {
    let [b'\'' | b'"', rest @ ..] = raw else {
        return None;
    };
    let decoded = std::str::from_utf8(rest)
        .ok()
        .and_then(|s| s.chars().next())
        .map(u32::from);
    Some(decoded.unwrap_or_else(|| rest.first().map_or(0, |&b| u32::from(b))))
}

fn split_sign(text: &[u8]) -> (bool, &[u8]) {
    match text {
        [b'-', rest @ ..] => (true, rest),
        [b'+', rest @ ..] => (false, rest),
        _ => (false, text),
    }
}

fn invalid(raw: &[u8]) -> String {
    let kind = match raw {
        [b'0', b'0'..=b'9', ..] => "octal ",
        [b'0', b'x' | b'X', ..] => "hex ",
        _ => "",
    };
    format!("{}: invalid {kind}number", lossy(raw))
}

fn lossy(raw: &[u8]) -> Cow<'_, str> {
    String::from_utf8_lossy(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_number_in_front() {
        for (raw, value, ok) in [
            ("010", 8, true),
            ("0x1F", 31, true),
            (" -7", -7, true),
            ("08", 0, false),
            ("12abc", 12, false),
            ("0x", 0, false),
            ("-", 0, false),
            ("'A", 65, true),
            ("9223372036854775808", i64::MAX, false),
            ("-9223372036854775809", i64::MIN, false),
        ] {
            let read = read_int(Some(raw.as_bytes()), false);
            assert_eq!((read.value, read.error.is_none()), (value, ok), "{raw}");
        }
        assert_eq!(read_int(Some(b"18446744073709551615"), true).value, -1);
        for (raw, value, ok) in [
            ("1.5x", 1.5, false),
            ("1e3", 1000.0, true),
            ("1e", 1.0, false),
            (".5", 0.5, true),
            (".", 0.0, false),
            ("0x10", 16.0, true),
        ] {
            let read = read_float(Some(raw.as_bytes()));
            assert_eq!((read.value, read.error.is_none()), (value, ok), "{raw}");
        }
    }
}
