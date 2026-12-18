//! ANSI-C `$'...'` escape decoder for Zsh words.

use osh_core::{SmallBytes, Span};
use osh_frontend::Diagnostic;
use osh_hir::{ParamExpand, ParamOp, ParamTarget, WordExpr, WordPart, ZshParamFlag};
use smallvec::SmallVec;

use super::WordCtx;

pub(super) enum AnsiCSegment {
    Bytes(SmallBytes),
    Unicode(u32),
}

pub(super) enum AnsiCResult {
    Bytes(SmallBytes),
    Deferred(Vec<AnsiCSegment>),
    RuntimeError(&'static str),
}

pub(super) fn ansi_c_result_to_part(
    res: AnsiCResult,
    span: Span,
    ctx: &mut WordCtx<'_, '_>,
) -> WordPart {
    match res {
        AnsiCResult::Bytes(bytes) => WordPart::Literal {
            bytes,
            quoted: true,
        },
        AnsiCResult::RuntimeError(msg) => WordPart::Param(Box::new(crate::param::bad_subst_param(
            SmallBytes::from_slice(msg.as_bytes()),
            ctx.interner,
        ))),
        AnsiCResult::Deferred(segs) => {
            let mut parts = Vec::with_capacity(segs.len());
            for seg in segs {
                match seg {
                    AnsiCSegment::Bytes(bytes) => {
                        if !bytes.is_empty() {
                            parts.push(WordPart::Literal {
                                bytes,
                                quoted: true,
                            });
                        }
                    }
                    AnsiCSegment::Unicode(code) => {
                        let word = WordExpr::literal(code.to_string().into_bytes(), true);
                        let word_id = ctx.unit.alloc_word(word, span);
                        let empty = ctx.interner.intern(b"");
                        let mut zsh_flags = SmallVec::new();
                        zsh_flags.push(ZshParamFlag::Raw(SmallBytes::from_slice(b"__u")));
                        parts.push(WordPart::Param(Box::new(ParamExpand {
                            target: ParamTarget::Named(empty),
                            subscript: None,
                            op: ParamOp::Default {
                                colon_null: false,
                                word: word_id,
                            },
                            zsh_flags,
                            modifiers: SmallVec::new(),
                            split_override: None,
                            glob_override: None,
                            rc_expand_override: None,
                            exists_test: false,
                        })));
                    }
                }
            }
            WordPart::DoubleQuoted(parts)
        }
    }
}

pub(super) fn parse_ansi_c_quoted(
    raw: &[u8],
    start: usize,
    posix_strings: bool,
    span: Span,
) -> Result<(AnsiCResult, usize), Diagnostic> {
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
            if posix_strings && let Some(nul) = out.iter().position(|&c| c == 0) {
                out.truncate(nul);
            }
            return Ok((AnsiCResult::Bytes(SmallBytes::from(out)), i));
        }
        if b != b'\\' {
            if !truncated_nul {
                if posix_strings && b == 0 {
                    truncated_nul = true;
                } else {
                    out.push(b);
                }
            }
            continue;
        }
        let Some(&esc) = raw.get(i) else {
            return Err(Diagnostic::new(span, "unterminated ANSI-C escape"));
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
                let val = read_hex_digits(raw, &mut i, 2);
                out.push(val as u8);
            }
            b'u' | b'U' => {
                let max_d = if esc == b'u' { 4 } else { 8 };
                let code = read_hex_digits(raw, &mut i, max_d);
                if char::from_u32(code).is_none() {
                    out_of_range = true;
                } else if code <= 0x7f {
                    out.push(code as u8);
                } else if !truncated_nul {
                    if posix_strings && let Some(nul) = out.iter().position(|&c| c == 0) {
                        out.truncate(nul);
                        truncated_nul = true;
                    } else {
                        if !out.is_empty() {
                            segs.push(AnsiCSegment::Bytes(SmallBytes::from(std::mem::take(
                                &mut out,
                            ))));
                        }
                        segs.push(AnsiCSegment::Unicode(code));
                        deferred = true;
                    }
                }
            }
            b'C' if raw.get(i) == Some(&b'-') => {
                if let Some(&ctrl) = raw.get(i + 1) {
                    out.push(if ctrl == b'?' { 0x7f } else { ctrl & 0x1f });
                    i += 2;
                } else {
                    out.push(b'\\');
                    out.push(b'C');
                }
            }
            b'M' if raw.get(i) == Some(&b'-') => {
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
                    out.push(ctrl & 0x1f);
                    i += 1;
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
    Err(Diagnostic::new(span, "unterminated ANSI-C quoted string"))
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

fn read_hex_digits(raw: &[u8], pos: &mut usize, max_digits: usize) -> u32 {
    let mut val = 0u32;
    for _ in 0..max_digits {
        let Some(&b) = raw.get(*pos) else {
            break;
        };
        let digit = match b {
            b'0'..=b'9' => u32::from(b - b'0'),
            b'a'..=b'f' => u32::from(b - b'a') + 10,
            b'A'..=b'F' => u32::from(b - b'A') + 10,
            _ => break,
        };
        val = (val << 4) | digit;
        *pos += 1;
    }
    val
}

/// Strips shell quotes from a here-document delimiter, returning `(delimiter, was_quoted)`.
#[must_use]
pub(crate) fn unquote_heredoc_delimiter(raw: &[u8], rc_quotes: bool) -> (SmallBytes, bool) {
    let mut out = Vec::with_capacity(raw.len());
    let mut quoted = false;
    let mut i = 0usize;
    while i < raw.len() {
        match raw[i] {
            b'$' if raw.get(i + 1) == Some(&b'\'') => {
                quoted = true;
                match parse_ansi_c_quoted(
                    raw,
                    i,
                    false,
                    osh_core::Span::new(osh_core::SourceId(0), 0, 0),
                ) {
                    Ok((AnsiCResult::Bytes(decoded), next_i)) => {
                        out.extend_from_slice(decoded.as_bytes());
                        i = next_i;
                    }
                    Ok((AnsiCResult::Deferred(segs), next_i)) => {
                        for seg in segs {
                            match seg {
                                AnsiCSegment::Bytes(b) => out.extend_from_slice(b.as_bytes()),
                                AnsiCSegment::Unicode(c) => {
                                    if let Some(ch) = char::from_u32(c) {
                                        let mut buf = [0u8; 4];
                                        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                                    }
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
