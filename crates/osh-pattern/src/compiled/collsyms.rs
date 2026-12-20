//! POSIX.2 Table 2.8 collating symbol lookup (`[[.hyphen.]]`, `[[.space.]]`, etc.).

use super::char_class::{Utf8Lead, decode_leading_utf8};

pub(super) enum CollSym {
    Byte(u8),
    Unicode(char),
    Invalid,
}

/// Resolves a collating symbol body `sym` from `[.sym.]` or `[=sym=]`.
pub(super) fn resolve_collsym(sym: &[u8]) -> CollSym {
    if sym.is_empty() {
        return CollSym::Invalid;
    }
    if sym.len() == 1 {
        return CollSym::Byte(sym[0]);
    }
    if sym[0] >= 0x80
        && let Utf8Lead::Valid(ch, len) = decode_leading_utf8(sym)
        && len == sym.len()
    {
        return CollSym::Unicode(ch);
    }
    match sym {
        b"NUL" => CollSym::Byte(0x00),
        b"SOH" => CollSym::Byte(0x01),
        b"STX" => CollSym::Byte(0x02),
        b"ETX" => CollSym::Byte(0x03),
        b"EOT" => CollSym::Byte(0x04),
        b"ENQ" => CollSym::Byte(0x05),
        b"ACK" => CollSym::Byte(0x06),
        b"alert" => CollSym::Byte(0x07),
        b"BS" | b"backspace" => CollSym::Byte(0x08),
        b"HT" | b"tab" => CollSym::Byte(b'\t'),
        b"LF" | b"newline" => CollSym::Byte(b'\n'),
        b"VT" | b"vertical-tab" => CollSym::Byte(0x0B),
        b"FF" | b"form-feed" => CollSym::Byte(0x0C),
        b"CR" | b"carriage-return" => CollSym::Byte(b'\r'),
        b"SO" => CollSym::Byte(0x0E),
        b"SI" => CollSym::Byte(0x0F),
        b"DLE" => CollSym::Byte(0x10),
        b"DC1" => CollSym::Byte(0x11),
        b"DC2" => CollSym::Byte(0x12),
        b"DC3" => CollSym::Byte(0x13),
        b"DC4" => CollSym::Byte(0x14),
        b"NAK" => CollSym::Byte(0x15),
        b"SYN" => CollSym::Byte(0x16),
        b"ETB" => CollSym::Byte(0x17),
        b"CAN" => CollSym::Byte(0x18),
        b"EM" => CollSym::Byte(0x19),
        b"SUB" => CollSym::Byte(0x1A),
        b"ESC" => CollSym::Byte(0x1B),
        b"IS4" | b"FS" => CollSym::Byte(0x1C),
        b"IS3" | b"GS" => CollSym::Byte(0x1D),
        b"IS2" | b"RS" => CollSym::Byte(0x1E),
        b"IS1" | b"US" => CollSym::Byte(0x1F),
        b"space" => CollSym::Byte(b' '),
        b"exclamation-mark" => CollSym::Byte(b'!'),
        b"quotation-mark" => CollSym::Byte(b'"'),
        b"number-sign" => CollSym::Byte(b'#'),
        b"dollar-sign" => CollSym::Byte(b'$'),
        b"percent-sign" => CollSym::Byte(b'%'),
        b"ampersand" => CollSym::Byte(b'&'),
        b"apostrophe" => CollSym::Byte(b'\''),
        b"left-parenthesis" => CollSym::Byte(b'('),
        b"right-parenthesis" => CollSym::Byte(b')'),
        b"asterisk" => CollSym::Byte(b'*'),
        b"plus-sign" => CollSym::Byte(b'+'),
        b"comma" => CollSym::Byte(b','),
        b"hyphen" | b"hyphen-minus" | b"minus" | b"dash" => CollSym::Byte(b'-'),
        b"period" | b"full-stop" => CollSym::Byte(b'.'),
        b"slash" | b"solidus" => CollSym::Byte(b'/'),
        b"zero" => CollSym::Byte(b'0'),
        b"one" => CollSym::Byte(b'1'),
        b"two" => CollSym::Byte(b'2'),
        b"three" => CollSym::Byte(b'3'),
        b"four" => CollSym::Byte(b'4'),
        b"five" => CollSym::Byte(b'5'),
        b"six" => CollSym::Byte(b'6'),
        b"seven" => CollSym::Byte(b'7'),
        b"eight" => CollSym::Byte(b'8'),
        b"nine" => CollSym::Byte(b'9'),
        b"colon" => CollSym::Byte(b':'),
        b"semicolon" => CollSym::Byte(b';'),
        b"less-than-sign" => CollSym::Byte(b'<'),
        b"equals-sign" => CollSym::Byte(b'='),
        b"greater-than-sign" => CollSym::Byte(b'>'),
        b"question-mark" => CollSym::Byte(b'?'),
        b"commercial-at" => CollSym::Byte(b'@'),
        b"left-square-bracket" => CollSym::Byte(b'['),
        b"backslash" | b"reverse-solidus" => CollSym::Byte(b'\\'),
        b"right-square-bracket" => CollSym::Byte(b']'),
        b"circumflex" | b"circumflex-accent" => CollSym::Byte(b'^'),
        b"underscore" => CollSym::Byte(b'_'),
        b"grave-accent" => CollSym::Byte(b'`'),
        b"left-brace" | b"left-curly-bracket" => CollSym::Byte(b'{'),
        b"vertical-line" => CollSym::Byte(b'|'),
        b"right-brace" | b"right-curly-bracket" => CollSym::Byte(b'}'),
        b"tilde" => CollSym::Byte(b'~'),
        b"DEL" => CollSym::Byte(0x7F),
        _ => CollSym::Invalid,
    }
}
