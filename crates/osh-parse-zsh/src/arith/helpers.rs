//! Helper parsers for Zsh arithmetic output-base prefixes, `##` character escapes, and dynamic word triggers.

use osh_core::{SmallBytes, Span};
use osh_frontend::Diagnostic;

/// Returns `true` for ASCII bytes that can start a valid Zsh math token.
#[inline]
fn is_valid_math_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'_' | b'.'
                | b','
                | b'('
                | b')'
                | b'['
                | b']'
                | b'?'
                | b':'
                | b'+'
                | b'-'
                | b'*'
                | b'/'
                | b'%'
                | b'&'
                | b'|'
                | b'^'
                | b'~'
                | b'!'
                | b'<'
                | b'>'
                | b'='
                | b'#'
                | b'$'
                | b'\''
                | b'"'
                | b'`'
                | b'\\'
        )
}

/// Formats Zsh's diagnostic for unexpected trailing bytes after a parsed arithmetic expression.
pub(super) fn trailing_arith_diagnostic(span: Span, rest: &[u8]) -> Diagnostic {
    if rest.first() == Some(&b':') {
        return Diagnostic::new(span, "':' without '?'");
    }
    if let Some(&b) = rest.first()
        && !is_valid_math_byte(b)
    {
        return Diagnostic::new(span, format!("illegal character: {}", b as char));
    }
    Diagnostic::new(
        span,
        format!("operator expected at `{}'", String::from_utf8_lossy(rest)),
    )
}

/// Formats Zsh's diagnostic when `parse_primary` encounters a non-operand byte.
pub(super) fn unexpected_primary_diagnostic(span: Span, rest: &[u8]) -> Diagnostic {
    let b = rest[0];
    if is_valid_math_byte(b) {
        Diagnostic::new(
            span,
            format!("operand expected at `{}'", String::from_utf8_lossy(rest)),
        )
    } else {
        Diagnostic::new(span, format!("illegal character: {}", b as char))
    }
}

/// Encodes a leading-zero integer literal for deferred `OCTAL_ZEROES` evaluation.
///
/// When the literal contains non-octal digits (`8` or `9`), appends `\0` followed by the
/// remaining arithmetic input starting at the first invalid octal digit so runtime evaluation
/// under `OCTAL_ZEROES` reports Zsh's exact `operator expected at \`<rest>'` diagnostic.
pub(super) fn encode_leading_zero_int(input: &[u8], start: usize, end: usize) -> SmallBytes {
    let slice = &input[start..end];
    let mut out = Vec::with_capacity(slice.len());
    let mut bad_octal_off: Option<usize> = None;
    for (idx, &b) in slice.iter().enumerate() {
        if b == b'_' {
            continue;
        }
        if bad_octal_off.is_none() && matches!(b, b'8' | b'9') {
            bad_octal_off = Some(start + idx);
        }
        out.push(b);
    }
    if let Some(off) = bad_octal_off {
        out.push(0);
        out.extend_from_slice(&input[off..]);
    }
    SmallBytes::from(out)
}

/// Parsed Zsh `[#base]`, `[##base]`, `[#_]`, `[#base_group]` output formatting prefix.
#[derive(Copy, Clone, Debug)]
pub(super) struct ArithFormatSpec {
    pub(super) base: Option<u8>,
    pub(super) no_radix: bool,
    pub(super) sep_group: Option<u8>,
}

/// Parses the contents inside `[#...]` (after the leading `[#`, before `]`).
pub(super) fn parse_format_prefix_inner(inner: &[u8]) -> Option<ArithFormatSpec> {
    let (no_radix, rest) = match inner.strip_prefix(b"#") {
        Some(r) => (true, r),
        None => (false, inner),
    };
    if rest.is_empty() {
        return Some(ArithFormatSpec {
            base: None,
            no_radix,
            sep_group: None,
        });
    }
    let (base_part, sep_part) = match rest.iter().position(|&b| b == b'_') {
        Some(pos) => (&rest[..pos], Some(&rest[pos + 1..])),
        None => (rest, None),
    };
    let base = if base_part.is_empty() {
        None
    } else {
        let s = std::str::from_utf8(base_part).ok()?;
        let n: u8 = s.parse().ok()?;
        if !(2..=36).contains(&n) {
            return None;
        }
        Some(n)
    };
    let sep_group = match sep_part {
        None => None,
        Some(b"") => Some(3),
        Some(sp) => {
            let s = std::str::from_utf8(sp).ok()?;
            let n: u8 = s.parse().ok()?;
            Some(n.max(1))
        }
    };
    Some(ArithFormatSpec {
        base,
        no_radix,
        sep_group,
    })
}

/// Scans raw bytes inside a math function call `(...)` until its matching `)`.
pub(super) fn scan_raw_call_args(input: &[u8], start: usize) -> Option<(&[u8], usize)> {
    let mut pos = start;
    let mut depth = 1usize;
    while pos < input.len() && depth > 0 {
        match input[pos] {
            b'(' => depth += 1,
            b')' => depth -= 1,
            _ => {}
        }
        if depth > 0 {
            pos += 1;
        }
    }
    if depth == 0 {
        Some((&input[start..pos], pos + 1))
    } else {
        None
    }
}

/// Decodes a Zsh `##<char>` literal right after `##`, deferring non-ASCII literals to runtime
/// [`osh_hir::ArithExpr::CharLiteral`] so `MULTIBYTE` and `LC_ALL`/`LC_CTYPE`/`LANG` are honored.
pub(super) fn decode_hash_hash_expr(slice: &[u8]) -> Option<(osh_hir::ArithExpr, usize)> {
    let &first = slice.first()?;
    if first >= 0x80 {
        let char_len = first_utf8_char_len(slice);
        let raw = SmallBytes::from_slice(&slice[..char_len]);
        let next_byte = slice[char_len..].iter().copied().find(|&b| b < 0x80);
        return Some((osh_hir::ArithExpr::CharLiteral { raw, next_byte }, char_len));
    }
    let (code, consumed) = decode_hash_hash_char(slice)?;
    Some((osh_hir::ArithExpr::Int(code), consumed))
}

fn first_utf8_char_len(slice: &[u8]) -> usize {
    let max = slice.len().min(4);
    for len in 1..=max {
        if let Ok(s) = std::str::from_utf8(&slice[..len])
            && let Some(ch) = s.chars().next()
        {
            return ch.len_utf8();
        }
    }
    1
}

/// Decodes a Zsh `##<char>` character literal starting right after `##`, returning `(codepoint, consumed_bytes)`.
pub(super) fn decode_hash_hash_char(slice: &[u8]) -> Option<(i64, usize)> {
    let &first = slice.first()?;
    if first != b'\\' {
        let s = std::str::from_utf8(slice).ok();
        if let Some(ch) = s.and_then(|t| t.chars().next()) {
            return Some((i64::from(ch as u32), ch.len_utf8()));
        }
        return Some((i64::from(first), 1));
    }
    let &esc = slice.get(1)?;
    match esc {
        b'a' => Some((7, 2)),
        b'b' => Some((8, 2)),
        b'e' | b'E' => Some((27, 2)),
        b'f' => Some((12, 2)),
        b'n' => Some((10, 2)),
        b'r' => Some((13, 2)),
        b't' => Some((9, 2)),
        b'v' => Some((11, 2)),
        b'C' if slice.get(2) == Some(&b'-') => {
            let &ch = slice.get(3)?;
            let code = if ch == b'?' { 127 } else { ch & 0x1f };
            Some((i64::from(code), 4))
        }
        b'M' if slice.get(2) == Some(&b'-') => {
            let (inner, len) = decode_hash_hash_char(&slice[3..])?;
            Some((inner | 0x80, 3 + len))
        }
        b'u' | b'U' => {
            let max_digits = if esc == b'u' { 4 } else { 8 };
            let mut val = 0u32;
            let mut n = 0usize;
            while n < max_digits {
                let Some(&d) = slice.get(2 + n) else { break };
                let Some(hd) = (d as char).to_digit(16) else {
                    break;
                };
                val = (val << 4) | hd;
                n += 1;
            }
            if n > 0 {
                Some((i64::from(val), 2 + n))
            } else {
                Some((i64::from(esc), 2))
            }
        }
        b'x' => {
            let mut val = 0u32;
            let mut n = 0usize;
            while n < 2 {
                let Some(&d) = slice.get(2 + n) else { break };
                let Some(hd) = (d as char).to_digit(16) else {
                    break;
                };
                val = (val << 4) | hd;
                n += 1;
            }
            if n > 0 {
                Some((i64::from(val), 2 + n))
            } else {
                Some((i64::from(b'x'), 2))
            }
        }
        b'0'..=b'7' => {
            let mut val = 0u32;
            let mut n = 0usize;
            while n < 3 {
                let Some(&d) = slice.get(1 + n) else { break };
                if !matches!(d, b'0'..=b'7') {
                    break;
                }
                val = (val << 3) | u32::from(d - b'0');
                n += 1;
            }
            Some((i64::from(val & 0xff), 1 + n))
        }
        other => Some((i64::from(other), 2)),
    }
}

/// Returns `true` when raw arithmetic text requires full Zsh word expansion before math parsing
/// (e.g., POSIX double quotes `"6+2" / "1+3"` or `$1_000_000` numeric-suffix substitution).
pub(super) fn needs_dynamic_word_expansion(raw: &[u8]) -> bool {
    let mut i = 0usize;
    while i < raw.len() {
        match raw[i] {
            b'\\' => i += 2,
            b'#' if raw.get(i + 1) == Some(&b'#') => {
                // Skip `##\"` or `##"` literal character codepoint.
                i += 2;
                if raw.get(i) == Some(&b'\\') {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            b'"' => return true,
            b'$' if raw.get(i + 1).is_some_and(u8::is_ascii_digit)
                && raw.get(i + 2) == Some(&b'_') =>
            {
                return true;
            }
            _ => i += 1,
        }
    }
    false
}

pub(super) fn strip_underscores(bytes: &[u8]) -> String {
    bytes
        .iter()
        .copied()
        .filter(|&b| b != b'_')
        .map(char::from)
        .collect()
}

/// Value of a decimal literal in Bash, which wraps modulo 2^64 instead of reporting overflow.
pub(super) fn wrapping_decimal(digits: &str) -> i64 {
    digits
        .bytes()
        .filter(u8::is_ascii_digit)
        .fold(0i64, |n, b| {
            n.wrapping_mul(10).wrapping_add(i64::from(b - b'0'))
        })
}

pub(super) fn has_exact_only_sub_flag_prefix(raw: &[u8]) -> bool {
    if raw.first() != Some(&b'(') {
        return false;
    }
    let Some(close) = raw[1..].iter().position(|&b| b == b')').map(|i| i + 1) else {
        return false;
    };
    let flags = &raw[1..close];
    !flags.is_empty()
        && flags
            .iter()
            .all(|&b| matches!(b, b'e' | b'w' | b'f' | b'p'))
}

/// Returns `(op, precedence, byte_len, right_assoc)` for a binary arithmetic operator at `rest`.
pub(super) fn peek_arith_bin_op(
    rest: &[u8],
    c_precedences: bool,
) -> Option<(osh_hir::ArithBinOp, u8, usize, bool)> {
    use osh_hir::ArithBinOp;
    // Zsh default (NO_C_PRECEDENCES): `<<`/`>>` (11) > `&` (10) > `^` (9) > `|` (8) >
    // `**` (7, right) > `*`/`/`/`%` (6) > `+`/`-` (5) > rel (4) > eq (3) > `&&` (2) > `||` (1).
    // C_PRECEDENCES: `**` (11, right) > `*`/`/`/`%` (10) > `+`/`-` (9) > `<<`/`>>` (8) >
    // rel (7) > eq (6) > `&` (5) > `^` (4) > `|` (3) > `&&` (2) > `||` (1).
    if rest.starts_with(b"||") {
        Some((ArithBinOp::LogOr, 1, 2, false))
    } else if rest.starts_with(b"&&") {
        Some((ArithBinOp::LogAnd, 2, 2, false))
    } else if rest.starts_with(b"==") {
        Some((ArithBinOp::Eq, if c_precedences { 6 } else { 3 }, 2, false))
    } else if rest.starts_with(b"!=") {
        Some((ArithBinOp::Ne, if c_precedences { 6 } else { 3 }, 2, false))
    } else if rest.starts_with(b"<=") {
        Some((ArithBinOp::Le, if c_precedences { 7 } else { 4 }, 2, false))
    } else if rest.starts_with(b">=") {
        Some((ArithBinOp::Ge, if c_precedences { 7 } else { 4 }, 2, false))
    } else if rest.starts_with(b"<<") && !rest.starts_with(b"<<=") {
        Some((
            ArithBinOp::Shl,
            if c_precedences { 8 } else { 11 },
            2,
            false,
        ))
    } else if rest.starts_with(b">>") && !rest.starts_with(b">>=") {
        Some((
            ArithBinOp::Shr,
            if c_precedences { 8 } else { 11 },
            2,
            false,
        ))
    } else if rest.starts_with(b"<") && !rest.starts_with(b"<<=") {
        Some((ArithBinOp::Lt, if c_precedences { 7 } else { 4 }, 1, false))
    } else if rest.starts_with(b">") && !rest.starts_with(b">>=") {
        Some((ArithBinOp::Gt, if c_precedences { 7 } else { 4 }, 1, false))
    } else if rest.starts_with(b"+") && !rest.starts_with(b"+=") && !rest.starts_with(b"++") {
        Some((ArithBinOp::Add, if c_precedences { 9 } else { 5 }, 1, false))
    } else if rest.starts_with(b"-") && !rest.starts_with(b"-=") && !rest.starts_with(b"--") {
        Some((ArithBinOp::Sub, if c_precedences { 9 } else { 5 }, 1, false))
    } else if rest.starts_with(b"**") {
        Some((ArithBinOp::Pow, if c_precedences { 11 } else { 7 }, 2, true))
    } else if rest.starts_with(b"*") && !rest.starts_with(b"*=") {
        Some((
            ArithBinOp::Mul,
            if c_precedences { 10 } else { 6 },
            1,
            false,
        ))
    } else if rest.starts_with(b"/") && !rest.starts_with(b"/=") {
        Some((
            ArithBinOp::Div,
            if c_precedences { 10 } else { 6 },
            1,
            false,
        ))
    } else if rest.starts_with(b"%") && !rest.starts_with(b"%=") {
        Some((
            ArithBinOp::Rem,
            if c_precedences { 10 } else { 6 },
            1,
            false,
        ))
    } else if rest.starts_with(b"|") && !rest.starts_with(b"|=") {
        Some((
            ArithBinOp::BitOr,
            if c_precedences { 3 } else { 8 },
            1,
            false,
        ))
    } else if rest.starts_with(b"^") && !rest.starts_with(b"^=") {
        Some((
            ArithBinOp::BitXor,
            if c_precedences { 4 } else { 9 },
            1,
            false,
        ))
    } else if rest.starts_with(b"&") && !rest.starts_with(b"&=") {
        Some((
            ArithBinOp::BitAnd,
            if c_precedences { 5 } else { 10 },
            1,
            false,
        ))
    } else {
        None
    }
}

/// Returns `true` when `input` contains bitwise or shift operators whose precedence differs
/// between Zsh default (`NO_C_PRECEDENCES`) and `C_PRECEDENCES`.
pub(super) fn has_c_prec_sensitive_ops(input: &[u8]) -> bool {
    let mut i = 0;
    while i < input.len() {
        match input[i] {
            b'&' if input.get(i + 1) != Some(&b'&') => return true,
            b'|' if input.get(i + 1) != Some(&b'|') => return true,
            b'^' => return true,
            b'<' if input.get(i + 1) == Some(&b'<') => return true,
            b'>' if input.get(i + 1) == Some(&b'>') => return true,
            b'&' | b'|' => i += 2,
            _ => i += 1,
        }
    }
    false
}

pub(super) fn scan_embedded_word_pos(input: &[u8], start: usize, is_posix: bool) -> usize {
    let mut pos = scan_embedded_atom(input, start, is_posix);
    while pos < input.len() {
        let b = input[pos];
        if b.is_ascii_alphanumeric() || b == b'_' {
            pos += 1;
        } else if matches!(b, b'$' | b'\'' | b'"' | b'`') {
            let next = scan_embedded_atom(input, pos, is_posix);
            if next <= pos {
                break;
            }
            pos = next;
        } else {
            break;
        }
    }
    pos
}

fn scan_embedded_atom(input: &[u8], start: usize, is_posix: bool) -> usize {
    let rest = &input[start..];
    if rest.starts_with(b"${") {
        crate::word::find_matching_brace(input, start + 1).map_or(input.len(), |e| e + 1)
    } else if rest.starts_with(b"$[") {
        crate::word::find_bracket_arith_end(input, start + 2).map_or(input.len(), |e| e + 1)
    } else if rest.starts_with(b"$((") {
        crate::word::find_arith_end(input, start + 3).map_or(input.len(), |e| e + 2)
    } else if rest.starts_with(b"$(") {
        crate::word::find_matching_paren_shell(input, start + 1).map_or(input.len(), |e| e + 1)
    } else if rest.starts_with(b"$'") {
        crate::word::skip_ansi_c_quoted(input, start).unwrap_or(input.len())
    } else if input.get(start) == Some(&b'$') {
        let mut pos = start + 1;
        let mut p = pos;
        let mut saw_hash = false;
        while let Some(&ch) = input.get(p) {
            match ch {
                b'+' => p += 1,
                b'=' | b'~' | b'^' => {
                    p += 1;
                    if input.get(p) == Some(&ch) {
                        p += 1;
                    }
                }
                b'#' => {
                    saw_hash = true;
                    p += 1;
                }
                _ => break,
            }
        }
        if input
            .get(p)
            .is_some_and(|&c| c.is_ascii_alphabetic() || c == b'_')
            && (!is_posix || !saw_hash)
        {
            pos = p;
            while input
                .get(pos)
                .is_some_and(|&c| c.is_ascii_alphanumeric() || c == b'_')
            {
                pos += 1;
            }
            while input.get(pos) == Some(&b'[')
                && let Some(rb) = crate::param::find_matching_bracket(input, pos)
            {
                pos = rb + 1;
            }
        } else if !is_posix && saw_hash && matches!(input.get(p), Some(b'*' | b'@')) {
            pos = p + 1;
        } else if !is_posix && saw_hash && input.get(p).is_some_and(u8::is_ascii_digit) {
            pos = p;
            while input.get(pos).is_some_and(u8::is_ascii_digit) {
                pos += 1;
            }
        } else if input.get(pos).is_some_and(|&c| {
            matches!(c, b'?' | b'$' | b'!' | b'#' | b'@' | b'*' | b'-') || c.is_ascii_digit()
        }) {
            pos += 1;
        }
        pos
    } else if input.get(start) == Some(&b'\'') {
        crate::word::skip_single_quoted(input, start).unwrap_or(input.len())
    } else if input.get(start) == Some(&b'"') {
        crate::word::skip_double_quoted(input, start).unwrap_or(input.len())
    } else if input.get(start) == Some(&b'`') {
        crate::word::skip_backtick(input, start).unwrap_or(input.len())
    } else {
        start
    }
}
