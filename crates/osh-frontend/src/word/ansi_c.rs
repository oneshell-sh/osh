//! Decodes `$'...'`.

use osh_core::{SmallBytes, SourceId, Span};
use osh_hir::{Reworded, WordPart};

use super::param::bad_subst_param;
use super::{ParsedPart, WordCtx, WordSyntax};
use crate::context::Diagnostic;

enum AnsiCSegment {
    Bytes(SmallBytes),
    Unicode(char),
}

enum AnsiCResult {
    Bytes(SmallBytes),
    Deferred(Vec<AnsiCSegment>),
    RuntimeError(&'static str),
}

/// How a dialect decodes escapes.
#[derive(Copy, Clone)]
struct Escapes {
    /// `\C-x` and `\M-x` are escapes, and a hexadecimal escape can have no digits.
    zsh: bool,
    /// A NUL ends the string.
    stop_at_nul: bool,
}

/// Parses the string whose `$` is at `start`.
pub(super) fn parse_ansi_c_quoted<S: WordSyntax>(
    raw: &[u8],
    start: usize,
    span: Span,
    ctx: &mut WordCtx<'_, '_, S>,
) -> ParsedPart {
    let escapes = Escapes {
        zsh: S::ZSH,
        stop_at_nul: !S::ZSH || ctx.view.options.posix_strings,
    };
    let (result, end) = decode(raw, start, escapes, span)?;
    let literal = |bytes| WordPart::Literal {
        bytes,
        quoted: true,
    };
    let part = match result {
        AnsiCResult::Bytes(bytes) => {
            let text = ctx.locate_code(&raw[start..end], span);
            ctx.reword(Reworded::Quote(bytes.clone()), text);
            literal(bytes)
        }
        AnsiCResult::RuntimeError(message) => WordPart::Param(Box::new(bad_subst_param(
            SmallBytes::from(message),
            ctx.interner,
        ))),
        AnsiCResult::Deferred(segments) => WordPart::DoubleQuoted(
            segments
                .into_iter()
                .map(|segment| match segment {
                    AnsiCSegment::Bytes(bytes) => literal(bytes),
                    AnsiCSegment::Unicode(ch) => WordPart::UnicodeEscape(ch),
                })
                .collect(),
        ),
    };
    Ok((part, end))
}

fn decode(
    raw: &[u8],
    start: usize,
    escapes: Escapes,
    span: Span,
) -> Result<(AnsiCResult, usize), Diagnostic> {
    let Escapes { zsh, stop_at_nul } = escapes;
    let mut out = Vec::new();
    let mut segs: Vec<AnsiCSegment> = Vec::new();
    let mut deferred = false;
    let mut out_of_range = false;
    let mut truncated_nul = false;
    let mut i = start + 2;
    while i < raw.len() {
        let b = raw[i];
        i += 1;
        if b == b'\'' {
            if out_of_range {
                return Ok((AnsiCResult::RuntimeError("character not in range"), i));
            }
            if deferred {
                if !out.is_empty() {
                    segs.push(AnsiCSegment::Bytes(SmallBytes::from(out)));
                }
                return Ok((AnsiCResult::Deferred(segs), i));
            }
            if stop_at_nul && let Some(nul) = out.iter().position(|&c| c == 0) {
                out.truncate(nul);
            }
            return Ok((AnsiCResult::Bytes(SmallBytes::from(out)), i));
        }
        if b != b'\\' {
            if !truncated_nul {
                if stop_at_nul && b == 0 {
                    truncated_nul = true;
                } else {
                    out.push(b);
                }
            }
            continue;
        }
        let Some(&esc) = raw.get(i) else {
            return Err(Diagnostic::unclosed(
                span,
                b'\'',
                "unterminated ANSI-C escape",
            ));
        };
        i += 1;
        match esc {
            b'n' => out.push(b'\n'),
            b't' => out.push(b'\t'),
            b'r' => out.push(b'\r'),
            b'a' => out.push(0x07),
            b'b' => out.push(0x08),
            b'e' | b'E' => out.push(0x1b),
            b'f' => out.push(0x0c),
            b'v' => out.push(0x0b),
            b'\\' => out.push(b'\\'),
            b'\'' => out.push(b'\''),
            b'"' => out.push(b'"'),
            b'?' => out.push(b'?'),
            b'x' => {
                if !zsh && raw.get(i) == Some(&b'{') {
                    i += 1;
                    let mut val = 0u32;
                    while let Some(&d) = raw.get(i) {
                        let Some(digit) = hex_digit_val(d) else {
                            break;
                        };
                        val = ((val << 4) | digit) & 0xff;
                        i += 1;
                    }
                    if raw.get(i) == Some(&b'}') {
                        i += 1;
                    }
                    out.push(val as u8);
                } else {
                    let start = i;
                    let val = read_hex_digits(raw, &mut i, 2);
                    if i == start && !zsh {
                        out.extend_from_slice(b"\\x");
                    } else {
                        out.push(val as u8);
                    }
                }
            }
            b'u' | b'U' => {
                let max_d = if esc == b'u' { 4 } else { 8 };
                let start = i;
                let code = read_hex_digits(raw, &mut i, max_d);
                if !zsh {
                    if i == start {
                        out.extend_from_slice(&[b'\\', esc]);
                        i = start;
                        continue;
                    }
                    if code <= 0x7f {
                        out.push(code as u8);
                    } else if let Some(ch) = char::from_u32(code) {
                        if !truncated_nul {
                            if stop_at_nul && let Some(nul) = out.iter().position(|&c| c == 0) {
                                out.truncate(nul);
                                truncated_nul = true;
                            } else {
                                if !out.is_empty() {
                                    segs.push(AnsiCSegment::Bytes(SmallBytes::from(
                                        std::mem::take(&mut out),
                                    )));
                                }
                                segs.push(AnsiCSegment::Unicode(ch));
                                deferred = true;
                            }
                        }
                    } else {
                        encode_u32_utf8(code, &mut out);
                    }
                    continue;
                }
                let Some(ch) = char::from_u32(code) else {
                    out_of_range = true;
                    continue;
                };
                if code <= 0x7f {
                    out.push(code as u8);
                } else if !truncated_nul {
                    if stop_at_nul && let Some(nul) = out.iter().position(|&c| c == 0) {
                        out.truncate(nul);
                        truncated_nul = true;
                    } else {
                        if !out.is_empty() {
                            segs.push(AnsiCSegment::Bytes(SmallBytes::from(std::mem::take(
                                &mut out,
                            ))));
                        }
                        segs.push(AnsiCSegment::Unicode(ch));
                        deferred = true;
                    }
                }
            }
            b'C' if zsh && raw.get(i) == Some(&b'-') => {
                if let Some(&ctrl) = raw.get(i + 1) {
                    out.push(if ctrl == b'?' { 0x7f } else { ctrl & 0x1f });
                    i += 2;
                } else {
                    out.push(b'\\');
                    out.push(b'C');
                }
            }
            b'M' if zsh && raw.get(i) == Some(&b'-') => {
                if raw.get(i + 1) == Some(&b'\\') {
                    // `\M-\...` metafies the escaped character (e.g., `\M-\\`, `\M-\C-x`, `\M-\'`).
                    i += 2;
                    let ch = decode_meta_escaped_byte(raw, &mut i)?;
                    out.push(ch | 0x80);
                } else if let Some(&ch) = raw.get(i + 1) {
                    out.push(ch | 0x80);
                    i += 2;
                } else {
                    out.push(b'\\');
                    out.push(b'M');
                }
            }
            b'c' => {
                if let Some(&ctrl) = raw.get(i) {
                    if !zsh && ctrl == b'\'' {
                        out.extend_from_slice(b"\\c");
                    } else if !zsh && ctrl == b'\\' && raw.get(i + 1) == Some(&b'\\') {
                        out.push(ctrl & 0x1f);
                        i += 2;
                    } else {
                        out.push(if ctrl == b'?' && !zsh {
                            0x7f
                        } else {
                            ctrl & 0x1f
                        });
                        i += 1;
                    }
                }
            }
            b'0'..=b'7' => {
                let mut val = u32::from(esc - b'0');
                for _ in 0..2 {
                    if let Some(&d @ b'0'..=b'7') = raw.get(i) {
                        val = (val << 3) | u32::from(d - b'0');
                        i += 1;
                    } else {
                        break;
                    }
                }
                out.push((val & 0xff) as u8);
            }
            other => {
                out.push(b'\\');
                out.push(other);
            }
        }
    }
    Err(Diagnostic::unclosed(
        span,
        b'\'',
        "unterminated ANSI-C quoted string",
    ))
}

fn decode_meta_escaped_byte(raw: &[u8], i: &mut usize) -> Result<u8, Diagnostic> {
    let Some(&esc) = raw.get(*i) else {
        return Ok(b'\\');
    };
    *i += 1;
    Ok(match esc {
        b'n' => b'\n',
        b't' => b'\t',
        b'r' => b'\r',
        b'a' => 0x07,
        b'b' => 0x08,
        b'e' | b'E' => 0x1b,
        b'f' => 0x0c,
        b'v' => 0x0b,
        b'\\' => b'\\',
        b'\'' => b'\'',
        b'"' => b'"',
        b'?' => b'?',
        b'x' => read_hex_digits(raw, i, 2) as u8,
        b'C' if raw.get(*i) == Some(&b'-') => {
            if let Some(&ctrl) = raw.get(*i + 1) {
                *i += 2;
                if ctrl == b'?' { 0x7f } else { ctrl & 0x1f }
            } else {
                b'C'
            }
        }
        b'c' => {
            if let Some(&ctrl) = raw.get(*i) {
                *i += 1;
                ctrl & 0x1f
            } else {
                b'c'
            }
        }
        b'0'..=b'7' => {
            let mut val = u32::from(esc - b'0');
            for _ in 0..2 {
                if let Some(&d @ b'0'..=b'7') = raw.get(*i) {
                    val = (val << 3) | u32::from(d - b'0');
                    *i += 1;
                } else {
                    break;
                }
            }
            (val & 0xff) as u8
        }
        other => other,
    })
}

fn hex_digit_val(b: u8) -> Option<u32> {
    match b {
        b'0'..=b'9' => Some(u32::from(b - b'0')),
        b'a'..=b'f' => Some(u32::from(b - b'a') + 10),
        b'A'..=b'F' => Some(u32::from(b - b'A') + 10),
        _ => None,
    }
}

fn encode_u32_utf8(wc: u32, out: &mut Vec<u8>) {
    if wc < 0x80 {
        out.push(wc as u8);
    } else if wc < 0x800 {
        out.push(((wc >> 6) | 0xc0) as u8);
        out.push(((wc & 0x3f) | 0x80) as u8);
    } else if wc < 0x1_0000 {
        out.push(((wc >> 12) | 0xe0) as u8);
        out.push((((wc >> 6) & 0x3f) | 0x80) as u8);
        out.push(((wc & 0x3f) | 0x80) as u8);
    } else if wc < 0x20_0000 {
        out.push(((wc >> 18) | 0xf0) as u8);
        out.push((((wc >> 12) & 0x3f) | 0x80) as u8);
        out.push((((wc >> 6) & 0x3f) | 0x80) as u8);
        out.push(((wc & 0x3f) | 0x80) as u8);
    } else if wc < 0x0400_0000 {
        out.push(((wc >> 24) | 0xf8) as u8);
        out.push((((wc >> 18) & 0x3f) | 0x80) as u8);
        out.push((((wc >> 12) & 0x3f) | 0x80) as u8);
        out.push((((wc >> 6) & 0x3f) | 0x80) as u8);
        out.push(((wc & 0x3f) | 0x80) as u8);
    } else if wc < 0x8000_0000 {
        out.push(((wc >> 30) | 0xfc) as u8);
        out.push((((wc >> 24) & 0x3f) | 0x80) as u8);
        out.push((((wc >> 18) & 0x3f) | 0x80) as u8);
        out.push((((wc >> 12) & 0x3f) | 0x80) as u8);
        out.push((((wc >> 6) & 0x3f) | 0x80) as u8);
        out.push(((wc & 0x3f) | 0x80) as u8);
    }
}

fn read_hex_digits(raw: &[u8], pos: &mut usize, max_digits: usize) -> u32 {
    let mut val = 0u32;
    for _ in 0..max_digits {
        let Some(&b) = raw.get(*pos) else {
            break;
        };
        let Some(digit) = hex_digit_val(b) else {
            break;
        };
        val = (val << 4) | digit;
        *pos += 1;
    }
    val
}

/// Removes the quotes from the delimiter of a here-document.
///
/// Returns the delimiter and whether it had quotes, which make the body literal.
#[must_use]
pub fn unquote_heredoc_delimiter<S: WordSyntax>(raw: &[u8], rc_quotes: bool) -> (SmallBytes, bool) {
    let mut out = Vec::with_capacity(raw.len());
    let mut quoted = false;
    let mut i = 0usize;
    while i < raw.len() {
        match raw[i] {
            b'$' if !S::ZSH && raw.get(i + 1) == Some(&b'"') => i += 1,
            b'$' if raw.get(i + 1) == Some(&b'\'') => {
                quoted = true;
                let escapes = Escapes {
                    zsh: S::ZSH,
                    stop_at_nul: false,
                };
                match decode(raw, i, escapes, Span::new(SourceId(0), 0, 0)) {
                    Ok((AnsiCResult::Bytes(decoded), next_i)) => {
                        out.extend_from_slice(decoded.as_bytes());
                        i = next_i;
                    }
                    Ok((AnsiCResult::Deferred(segs), next_i)) => {
                        for seg in segs {
                            match seg {
                                AnsiCSegment::Bytes(b) => out.extend_from_slice(b.as_bytes()),
                                AnsiCSegment::Unicode(ch) => {
                                    let mut buf = [0u8; 4];
                                    out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                                }
                            }
                        }
                        i = next_i;
                    }
                    _ => {
                        out.push(b'$');
                        i += 1;
                    }
                }
            }
            b'\'' => {
                quoted = true;
                i += 1;
                while i < raw.len() {
                    if raw[i] == b'\'' {
                        if rc_quotes && raw.get(i + 1) == Some(&b'\'') {
                            out.push(b'\'');
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    out.push(raw[i]);
                    i += 1;
                }
            }
            b'"' => {
                quoted = true;
                i += 1;
                while i < raw.len() && raw[i] != b'"' {
                    if raw[i] == b'\\'
                        && matches!(raw.get(i + 1), Some(b'"' | b'\\' | b'$' | b'`' | b'\n'))
                    {
                        i += 1;
                    }
                    out.push(raw[i]);
                    i += 1;
                }
                if i < raw.len() {
                    i += 1;
                }
            }
            b'\\' => {
                quoted = true;
                i += 1;
                if i < raw.len() {
                    out.push(raw[i]);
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
