//! POSIX ERE to Rust `regex` translation and validation for Bash `[[ ... =~ ... ]]`.

fn push_class_escaped(out: &mut String, ch: char) {
    if matches!(ch, '\\' | '^' | '-' | '[' | ']') {
        out.push('\\');
    }
    out.push(ch);
}

fn is_valid_posix_class(name: &str) -> bool {
    matches!(
        name,
        "alnum"
            | "alpha"
            | "blank"
            | "cntrl"
            | "digit"
            | "graph"
            | "lower"
            | "print"
            | "punct"
            | "space"
            | "upper"
            | "xdigit"
    )
}

fn resolve_collsym_char(sym: &str) -> Option<char> {
    let mut chars = sym.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        return Some(ch);
    }
    match sym {
        "NUL" => Some('\0'),
        "SOH" => Some('\x01'),
        "STX" => Some('\x02'),
        "ETX" => Some('\x03'),
        "EOT" => Some('\x04'),
        "ENQ" => Some('\x05'),
        "ACK" => Some('\x06'),
        "alert" => Some('\x07'),
        "BS" | "backspace" => Some('\x08'),
        "HT" | "tab" => Some('\t'),
        "LF" | "newline" => Some('\n'),
        "VT" | "vertical-tab" => Some('\x0b'),
        "FF" | "form-feed" => Some('\x0c'),
        "CR" | "carriage-return" => Some('\r'),
        "ESC" => Some('\x1b'),
        "space" => Some(' '),
        "exclamation-mark" => Some('!'),
        "quotation-mark" => Some('"'),
        "number-sign" => Some('#'),
        "dollar-sign" => Some('$'),
        "percent-sign" => Some('%'),
        "ampersand" => Some('&'),
        "apostrophe" => Some('\''),
        "left-parenthesis" => Some('('),
        "right-parenthesis" => Some(')'),
        "asterisk" => Some('*'),
        "plus-sign" => Some('+'),
        "comma" => Some(','),
        "hyphen" | "hyphen-minus" | "minus" | "dash" => Some('-'),
        "period" | "full-stop" => Some('.'),
        "slash" | "solidus" => Some('/'),
        "zero" => Some('0'),
        "one" => Some('1'),
        "two" => Some('2'),
        "three" => Some('3'),
        "four" => Some('4'),
        "five" => Some('5'),
        "six" => Some('6'),
        "seven" => Some('7'),
        "eight" => Some('8'),
        "nine" => Some('9'),
        "colon" => Some(':'),
        "semicolon" => Some(';'),
        "less-than-sign" => Some('<'),
        "equals-sign" => Some('='),
        "greater-than-sign" => Some('>'),
        "question-mark" => Some('?'),
        "commercial-at" => Some('@'),
        "left-square-bracket" => Some('['),
        "backslash" | "reverse-solidus" => Some('\\'),
        "right-square-bracket" => Some(']'),
        "circumflex" | "circumflex-accent" => Some('^'),
        "underscore" => Some('_'),
        "grave-accent" => Some('`'),
        "left-brace" | "left-curly-bracket" => Some('{'),
        "vertical-line" => Some('|'),
        "right-brace" | "right-curly-bracket" => Some('}'),
        "tilde" => Some('~'),
        "DEL" => Some('\x7f'),
        _ => None,
    }
}

fn find_subbracket_close(bytes: &[u8], type_pos: usize) -> Option<usize> {
    let kind = *bytes.get(type_pos)?;
    if !matches!(kind, b':' | b'.' | b'=') {
        return None;
    }
    let mut i = type_pos + 1;
    while i < bytes.len() {
        if kind != b'.' && bytes[i] == b']' {
            return None;
        }
        if bytes[i] == kind && bytes.get(i + 1) == Some(&b']') {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Translates a Bash POSIX ERE pattern into a Rust `regex`-compatible pattern, validating
/// POSIX bracket expressions, character classes, collating symbols, and equivalence classes.
pub(crate) fn translate_posix_ere(pat: &str) -> Result<String, String> {
    let bytes = pat.as_bytes();
    let mut out = String::with_capacity(pat.len() + 8);
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            if i + 1 >= bytes.len() {
                return Err("trailing backslash".to_owned());
            }
            match bytes[i + 1] {
                b'z' => {
                    out.push('z');
                    i += 2;
                    continue;
                }
                b'A' => {
                    out.push('A');
                    i += 2;
                    continue;
                }
                _ => {
                    let ch = pat[i + 1..].chars().next().expect("valid utf-8 char");
                    out.push('\\');
                    out.push(ch);
                    i += 1 + ch.len_utf8();
                    continue;
                }
            }
        }
        if bytes[i] == b'[' {
            i = translate_bracket(pat, bytes, i, &mut out)?;
            continue;
        }
        let ch = pat[i..].chars().next().expect("valid utf-8 char");
        out.push(ch);
        i += ch.len_utf8();
    }
    Ok(out)
}

fn translate_bracket(
    pat: &str,
    bytes: &[u8],
    open_pos: usize,
    out: &mut String,
) -> Result<usize, String> {
    out.push('[');
    let mut i = open_pos + 1;
    if i < bytes.len() && bytes[i] == b'^' {
        out.push('^');
        i += 1;
    }
    let body_start = i;
    while i < bytes.len() {
        if bytes[i] == b']' {
            if i == body_start {
                out.push_str("\\]");
                i += 1;
                continue;
            }
            out.push(']');
            return Ok(i + 1);
        }
        if bytes[i] == b'['
            && matches!(bytes.get(i + 1), Some(b':' | b'.' | b'='))
            && let Some(close) = find_subbracket_close(bytes, i + 1)
        {
            let kind = bytes[i + 1];
            let body = &pat[i + 2..close];
            match kind {
                b':' => {
                    if !is_valid_posix_class(body) {
                        return Err(format!("Invalid character class name `{body}`"));
                    }
                    out.push_str("[:");
                    out.push_str(body);
                    out.push_str(":]");
                }
                b'.' | b'=' => {
                    let ch = resolve_collsym_char(body)
                        .ok_or_else(|| format!("Invalid collation character `{body}`"))?;
                    push_class_escaped(out, ch);
                }
                _ => unreachable!(),
            }
            i = close + 2;
            continue;
        }
        if bytes[i] == b'[' {
            out.push_str("\\[");
            i += 1;
            continue;
        }
        if bytes[i] == b'\\' {
            out.push_str("\\\\");
            i += 1;
            continue;
        }
        if bytes[i] == b'^' && i > body_start {
            out.push_str("\\^");
            i += 1;
            continue;
        }
        let ch = pat[i..].chars().next().expect("valid utf-8 char");
        out.push(ch);
        i += ch.len_utf8();
    }
    Err("Unmatched [, [^, [:, [., or [=".to_owned())
}
