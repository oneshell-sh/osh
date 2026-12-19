//! Integer constants of Bash arithmetic: `10`, `010`, `0x1f`, and `base#digits`.

/// Why a token that starts with a digit is not an integer constant.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum IntConstantError {
    /// A base written with a leading zero, as in `010#5`.
    InvalidNumber,
    /// A base outside 2 to 64.
    InvalidBase,
    /// Nothing follows `#`.
    MissingDigits,
    /// A digit that the base does not have, as in `08` or `2#3`.
    DigitTooGreat,
}

impl IntConstantError {
    /// The wording Bash uses.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::InvalidNumber => "invalid number",
            Self::InvalidBase => "invalid arithmetic base",
            Self::MissingDigits => "invalid integer constant",
            Self::DigitTooGreat => "value too great for base",
        }
    }
}

/// Returns the length of the number token at the start of `text`, or 0 if there is none.
#[must_use]
pub fn int_constant_len(text: &[u8]) -> usize {
    if !text.first().is_some_and(u8::is_ascii_digit) {
        return 0;
    }
    text.iter()
        .take_while(|&&b| b.is_ascii_alphanumeric() || matches!(b, b'#' | b'@' | b'_'))
        .count()
}

/// Evaluates a number token as measured by [`int_constant_len`], wrapping on overflow.
///
/// # Errors
///
/// Returns [`IntConstantError`] if the base or a digit is not valid.
pub fn parse_int_constant(token: &[u8]) -> Result<i64, IntConstantError> {
    if let Some(pos) = token.iter().position(|&b| b == b'#') {
        let (base, digits) = (&token[..pos], &token[pos + 1..]);
        if base.starts_with(b"0") {
            // `0x…#` and `08#` fail on their own digits first.
            parse_int_constant(base)?;
            return Err(IntConstantError::InvalidNumber);
        }
        let base = digits_value(base, 10)?;
        let base = u8::try_from(base)
            .ok()
            .filter(|b| (2..=64).contains(b))
            .ok_or(IntConstantError::InvalidBase)?;
        return match digits.first() {
            None | Some(b'#') => Err(IntConstantError::MissingDigits),
            Some(_) => match digits.iter().position(|&b| b == b'#') {
                Some(end) => {
                    digits_value(&digits[..end], base)?;
                    Err(IntConstantError::InvalidNumber)
                }
                None => digits_value(digits, base),
            },
        };
    }
    match token {
        [b'0', b'x' | b'X', hex @ ..] => digits_value(hex, 16),
        [b'0', octal @ ..] => digits_value(octal, 8),
        _ => digits_value(token, 10),
    }
}

fn digits_value(digits: &[u8], base: u8) -> Result<i64, IntConstantError> {
    digits.iter().try_fold(0i64, |acc, &b| {
        let digit = match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'z' => b - b'a' + 10,
            b'A'..=b'Z' if base <= 36 => b - b'A' + 10,
            b'A'..=b'Z' => b - b'A' + 36,
            b'@' => 62,
            _ => 63,
        };
        if digit >= base {
            return Err(IntConstantError::DigitTooGreat);
        }
        Ok(acc
            .wrapping_mul(i64::from(base))
            .wrapping_add(i64::from(digit)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_every_base() {
        for (token, value) in [
            ("0", 0),
            ("010", 8),
            ("0x1F", 31),
            ("0x", 0),
            ("2#101", 5),
            ("36#Z", 35),
            ("62#Z", 61),
            ("64#@", 62),
            ("64#_", 63),
            ("9223372036854775808", i64::MIN),
        ] {
            assert_eq!(parse_int_constant(token.as_bytes()), Ok(value), "{token}");
        }
    }

    #[test]
    fn rejects_what_bash_rejects() {
        for (token, error) in [
            ("08", IntConstantError::DigitTooGreat),
            ("1_000", IntConstantError::DigitTooGreat),
            ("1a", IntConstantError::DigitTooGreat),
            ("3#3", IntConstantError::DigitTooGreat),
            ("08#1", IntConstantError::DigitTooGreat),
            ("010#5", IntConstantError::InvalidNumber),
            ("0#1", IntConstantError::InvalidNumber),
            ("2#1#1", IntConstantError::InvalidNumber),
            ("1#1", IntConstantError::InvalidBase),
            ("65#1", IntConstantError::InvalidBase),
            ("2#", IntConstantError::MissingDigits),
        ] {
            assert_eq!(parse_int_constant(token.as_bytes()), Err(error), "{token}");
        }
    }

    #[test]
    fn measures_the_token() {
        assert_eq!(int_constant_len(b"64#a@_+1"), 6);
        assert_eq!(int_constant_len(b"x1"), 0);
    }
}
