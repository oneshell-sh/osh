//! Balanced delimiter, quote, parameter, and substitution scanning helpers for Bash/POSIX.

use osh_core::{SmallBytes, Span};
use osh_frontend::Diagnostic;

/// Returns `true` when `b` is a valid POSIX/Bash identifier start (`[A-Za-z_]`).
#[inline]
pub(crate) const fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

/// Returns `true` when `b` is a valid POSIX/Bash identifier continuation (`[A-Za-z0-9_]`).
#[inline]
pub(crate) const fn is_ident_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Returns `true` when `name` is a valid non-empty POSIX/Bash identifier.
#[inline]
pub(crate) fn is_valid_ident(name: &[u8]) -> bool {
    let Some(&first) = name.first() else {
        return false;
    };
    is_ident_start(first) && name[1..].iter().all(|&b| is_ident_cont(b))
}

/// Returns `true` if `b` is a shell word-separating metacharacter.
#[inline]
pub(crate) const fn is_meta(b: u8) -> bool {
    matches!(
        b,
        b' ' | b'\t' | b'\r' | b'\n' | b'|' | b'&' | b';' | b'(' | b')' | b'<' | b'>'
    )
}

/// Skips a single-quoted string starting at `raw[start] == b'\''`, returning index after closing `'`.
pub(crate) fn skip_single_quoted(raw: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 1;
    while i < raw.len() {
        if raw[i] == b'\'' {
            return Some(i + 1);
        }
        i += 1;
    }
    None
}

/// Skips an ANSI-C `$'...'` string starting at `raw[start] == b'$'`, returning index after closing `'`.
pub(crate) fn skip_ansi_c_quoted(raw: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 2;
    while i < raw.len() {
        match raw[i] {
            b'\\' => i += 2,
            b'\'' => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
}

/// Skips a backtick substitution starting at `raw[start] == b'`'`, returning index after closing `` ` ``.
pub(crate) fn skip_backtick(raw: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 1;
    while i < raw.len() {
        match raw[i] {
            b'\\' => i += 2,
            b'`' => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
}

/// Skips a double-quoted string starting at `raw[start] == b'"'`, returning index after closing `"`.
pub(crate) fn skip_double_quoted(raw: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 1;
    while i < raw.len() {
        match raw[i] {
            b'\\' => i += 2,
            b'"' => return Some(i + 1),
            b'`' => i = skip_backtick(raw, i)?,
            b'$' if raw.get(i + 1) == Some(&b'{') => {
                i = find_matching_param_brace(raw, i + 1, true)? + 1;
            }
            b'$' if raw.get(i + 1) == Some(&b'(') => {
                if raw.get(i + 2) == Some(&b'(')
                    && let Some(end) = find_arith_end(raw, i + 3)
                {
                    i = end + 2;
                } else {
                    i = find_matching_paren_shell(raw, i + 1)? + 1;
                }
            }
            _ => i += 1,
        }
    }
    None
}

/// Finds the matching `}` for `${...}` where `raw[open] == b'{'`.
///
/// Handles Bash 5.3 no-fork command substitution `${ cmd; }` as well as nested
/// `${...}`, `$(...)`, quotes, and backslash escapes.
pub(crate) fn find_matching_param_brace(raw: &[u8], open: usize, in_double: bool) -> Option<usize> {
    let is_nofork = matches!(raw.get(open + 1), Some(b' ' | b'\t' | b'\n' | b'\r' | b'|'));
    let mut depth = 1usize;
    let mut i = open + 1;
    while i < raw.len() {
        match raw[i] {
            b'\\' => i += 2,
            b'\'' if !in_double || is_nofork => i = skip_single_quoted(raw, i)?,
            b'"' => i = skip_double_quoted(raw, i)?,
            b'`' => i = skip_backtick(raw, i)?,
            b'$' if raw.get(i + 1) == Some(&b'\'') => i = skip_ansi_c_quoted(raw, i)?,
            b'$' if raw.get(i + 1) == Some(&b'{') => {
                i = find_matching_param_brace(raw, i + 1, in_double)? + 1;
            }
            b'$' if raw.get(i + 1) == Some(&b'(') => {
                if raw.get(i + 2) == Some(&b'(')
                    && let Some(end) = find_arith_end(raw, i + 3)
                {
                    i = end + 2;
                } else {
                    i = find_matching_paren_shell(raw, i + 1)? + 1;
                }
            }
            b'{' if is_nofork => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// Finds the closing `))` of `$((...))` starting at `start` (the byte right after `$((`).
/// Returns the index of the first `)` in `))`.
pub(crate) fn find_arith_end(raw: &[u8], start: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = start;
    while i < raw.len() {
        match raw[i] {
            b'\\' => i += 2,
            b'\'' => i = skip_single_quoted(raw, i)?,
            b'"' => i = skip_double_quoted(raw, i)?,
            b'`' => i = skip_backtick(raw, i)?,
            b'$' if raw.get(i + 1) == Some(&b'{') => {
                i = find_matching_param_brace(raw, i + 1, false)? + 1;
            }
            b'$' if raw.get(i + 1) == Some(&b'(') => {
                i = find_matching_paren_shell(raw, i + 1)? + 1;
            }
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                if depth == 0 && raw.get(i + 1) == Some(&b')') {
                    return Some(i);
                }
                if depth == 0 {
                    return None;
                }
                depth -= 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// Finds the matching `)` for `$(...)` or `<(...)` where `raw[open] == b'('`, tracking
/// quotes, comments, and `case ... esac` arm parens.
pub(crate) fn find_matching_paren_shell(raw: &[u8], open: usize) -> Option<usize> {
    let mut depth = 1usize;
    let mut i = open + 1;
    let mut in_case_arm = false;
    let mut case_depth = 0usize;
    let mut word_start: Option<usize> = None;

    while i < raw.len() {
        let b = raw[i];
        match b {
            b'\\' => {
                word_start = None;
                i += 2;
                continue;
            }
            b'\'' => {
                word_start = None;
                i = skip_single_quoted(raw, i)?;
                continue;
            }
            b'"' => {
                word_start = None;
                i = skip_double_quoted(raw, i)?;
                continue;
            }
            b'`' => {
                word_start = None;
                i = skip_backtick(raw, i)?;
                continue;
            }
            b'$' if raw.get(i + 1) == Some(&b'\'') => {
                word_start = None;
                i = skip_ansi_c_quoted(raw, i)?;
                continue;
            }
            b'$' if raw.get(i + 1) == Some(&b'{') => {
                word_start = None;
                i = find_matching_param_brace(raw, i + 1, false)? + 1;
                continue;
            }
            b'$' if raw.get(i + 1) == Some(&b'(') => {
                word_start = None;
                if raw.get(i + 2) == Some(&b'(')
                    && let Some(end) = find_arith_end(raw, i + 3)
                {
                    i = end + 2;
                } else {
                    i = find_matching_paren_shell(raw, i + 1)? + 1;
                }
                continue;
            }
            b'#' if i == open + 1
                || matches!(
                    raw.get(i.wrapping_sub(1)),
                    Some(b' ' | b'\t' | b'\n' | b';' | b'(')
                ) =>
            {
                word_start = None;
                while i < raw.len() && raw[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            _ => {}
        }

        if is_ident_cont(b) {
            if word_start.is_none() {
                word_start = Some(i);
            }
            i += 1;
            continue;
        }
        if let Some(ws) = word_start.take() {
            match &raw[ws..i] {
                b"case" => case_depth += 1,
                b"in" if case_depth > 0 => in_case_arm = true,
                b"esac" if case_depth > 0 => {
                    case_depth -= 1;
                    in_case_arm = false;
                }
                _ => {}
            }
        }
        match b {
            b';' if case_depth > 0 && raw.get(i + 1) == Some(&b';') => {
                in_case_arm = true;
                i += 2;
                if raw.get(i) == Some(&b'&') {
                    i += 1;
                }
            }
            b';' if case_depth > 0 && raw.get(i + 1) == Some(&b'&') => {
                in_case_arm = true;
                i += 2;
            }
            b'(' => {
                if !in_case_arm {
                    depth += 1;
                }
                i += 1;
            }
            b')' => {
                if in_case_arm {
                    in_case_arm = false;
                } else {
                    depth -= 1;
                    if depth == 0 {
                        return Some(i);
                    }
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// Finds matching `)` for simple parenthesized groups (`extglob` `?(...)`, etc.).
pub(crate) fn find_matching_paren(raw: &[u8], open: usize) -> Option<usize> {
    let mut depth = 1usize;
    let mut i = open + 1;
    while i < raw.len() {
        match raw[i] {
            b'\\' => i += 2,
            b'\'' => i = skip_single_quoted(raw, i)?,
            b'"' => i = skip_double_quoted(raw, i)?,
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// Finds matching `]` for `${arr[...]}` where `raw[open] == b'['`.
pub(crate) fn find_matching_bracket(raw: &[u8], open: usize) -> Option<usize> {
    let mut depth = 1usize;
    let mut i = open + 1;
    while i < raw.len() {
        match raw[i] {
            b'\\' => i += 2,
            b'\'' => i = skip_single_quoted(raw, i)?,
            b'"' => i = skip_double_quoted(raw, i)?,
            b'[' => {
                depth += 1;
                i += 1;
            }
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// Finds matching `}` for brace expansion `{a,b}` where `raw[open] == b'{'`.
pub(crate) fn find_matching_brace(raw: &[u8], open: usize) -> Option<usize> {
    let mut depth = 1usize;
    let mut i = open + 1;
    while i < raw.len() {
        match raw[i] {
            b'\\' => i += 2,
            b'\'' => i = skip_single_quoted(raw, i)?,
            b'"' => i = skip_double_quoted(raw, i)?,
            b'$' if raw.get(i + 1) == Some(&b'{') => {
                i = find_matching_param_brace(raw, i + 1, false)? + 1;
            }
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// Unquotes a here-document delimiter word, returning `(delimiter_bytes, was_quoted)`.
pub(crate) fn unquote_heredoc_delimiter(raw: &[u8]) -> (SmallBytes, bool) {
    let mut out = Vec::with_capacity(raw.len());
    let mut quoted = false;
    let mut i = 0usize;
    while i < raw.len() {
        match raw[i] {
            b'\\' => {
                quoted = true;
                i += 1;
                if i < raw.len() {
                    out.push(raw[i]);
                    i += 1;
                }
            }
            b'\'' => {
                quoted = true;
                i += 1;
                while i < raw.len() && raw[i] != b'\'' {
                    out.push(raw[i]);
                    i += 1;
                }
                if i < raw.len() {
                    i += 1;
                }
            }
            b'"' => {
                quoted = true;
                i += 1;
                while i < raw.len() && raw[i] != b'"' {
                    if raw[i] == b'\\'
                        && i + 1 < raw.len()
                        && matches!(raw[i + 1], b'"' | b'\\' | b'$' | b'`')
                    {
                        out.push(raw[i + 1]);
                        i += 2;
                    } else {
                        out.push(raw[i]);
                        i += 1;
                    }
                }
                if i < raw.len() {
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    (SmallBytes::from(out), quoted)
}

/// Decodes a Bash ANSI-C `$'...'` string starting at `raw[start] == b'$'`.
pub(crate) fn parse_ansi_c_quoted(
    raw: &[u8],
    start: usize,
    span: Span,
) -> Result<(SmallBytes, usize), Diagnostic> {
    let mut out = Vec::new();
    let mut i = start + 2;
    while i < raw.len() {
        match raw[i] {
            b'\'' => return Ok((SmallBytes::from(out), i + 1)),
            b'\\' => {
                i += 1;
                let Some(&esc) = raw.get(i) else {
                    return Err(Diagnostic::unclosed(
                        span,
                        b'\'',
                        "unterminated ANSI-C string",
                    ));
                };
                match esc {
                    b'a' => {
                        out.push(0x07);
                        i += 1;
                    }
                    b'b' => {
                        out.push(0x08);
                        i += 1;
                    }
                    b'e' | b'E' => {
                        out.push(0x1b);
                        i += 1;
                    }
                    b'f' => {
                        out.push(0x0c);
                        i += 1;
                    }
                    b'n' => {
                        out.push(b'\n');
                        i += 1;
                    }
                    b'r' => {
                        out.push(b'\r');
                        i += 1;
                    }
                    b't' => {
                        out.push(b'\t');
                        i += 1;
                    }
                    b'v' => {
                        out.push(0x0b);
                        i += 1;
                    }
                    b'\\' => {
                        out.push(b'\\');
                        i += 1;
                    }
                    b'\'' => {
                        out.push(b'\'');
                        i += 1;
                    }
                    b'"' => {
                        out.push(b'"');
                        i += 1;
                    }
                    b'?' => {
                        out.push(b'?');
                        i += 1;
                    }
                    b'x' => {
                        i += 1;
                        let (val, consumed) = read_hex(&raw[i..], 2);
                        if consumed > 0 {
                            out.push(val as u8);
                            i += consumed;
                        } else {
                            out.extend_from_slice(b"\\x");
                        }
                    }
                    b'u' | b'U' => {
                        let max_d = if esc == b'u' { 4 } else { 8 };
                        i += 1;
                        let (val, consumed) = read_hex(&raw[i..], max_d);
                        if consumed > 0
                            && let Some(ch) = char::from_u32(val)
                        {
                            let mut buf = [0u8; 4];
                            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                            i += consumed;
                        } else {
                            out.push(b'\\');
                            out.push(esc);
                        }
                    }
                    b'c' => {
                        i += 1;
                        if let Some(&ch) = raw.get(i) {
                            let ctrl = if ch == b'?' { 0x7f } else { ch & 0x1f };
                            out.push(ctrl);
                            i += 1;
                        }
                    }
                    b'0'..=b'7' => {
                        let mut val = 0u32;
                        let mut n = 0;
                        while n < 3 && i < raw.len() && matches!(raw[i], b'0'..=b'7') {
                            val = (val << 3) | u32::from(raw[i] - b'0');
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
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    Err(Diagnostic::unclosed(
        span,
        b'\'',
        "unterminated ANSI-C string",
    ))
}

fn read_hex(slice: &[u8], max_digits: usize) -> (u32, usize) {
    let mut val = 0u32;
    let mut n = 0usize;
    while n < max_digits && n < slice.len() {
        let Some(d) = (slice[n] as char).to_digit(16) else {
            break;
        };
        val = (val << 4) | d;
        n += 1;
    }
    (val, n)
}
