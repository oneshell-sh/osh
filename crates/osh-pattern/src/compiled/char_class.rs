//! Unicode-aware and Zsh-extended bracket character class (`[[:lower:]]`, `[[:IDENT:]]`,
//! `[[:INCOMPLETE:]]`, `[[:INVALID:]]`, `[\ucc]`, `[^x]`, etc.).

use super::{ByteSet, PatternEnv};

/// Bitmask of named POSIX/Zsh character classes present inside a bracket expression.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Default, Debug)]
pub(crate) struct ClassMask(u32);

impl ClassMask {
    const ALPHA: u32 = 1 << 0;
    const DIGIT: u32 = 1 << 1;
    const ALNUM: u32 = 1 << 2;
    const SPACE: u32 = 1 << 3;
    const BLANK: u32 = 1 << 4;
    const LOWER: u32 = 1 << 5;
    const UPPER: u32 = 1 << 6;
    const XDIGIT: u32 = 1 << 7;
    const CNTRL: u32 = 1 << 8;
    const GRAPH: u32 = 1 << 9;
    const PRINT: u32 = 1 << 10;
    const PUNCT: u32 = 1 << 11;
    const ASCII: u32 = 1 << 12;
    const WORD_ASCII: u32 = 1 << 13;
    const IDENT: u32 = 1 << 14;
    const IFS: u32 = 1 << 15;
    const IFSSPACE: u32 = 1 << 16;
    const WORD_ZSH: u32 = 1 << 17;
    const INCOMPLETE: u32 = 1 << 18;
    const INVALID: u32 = 1 << 19;

    pub(crate) fn insert_name(&mut self, name: &[u8]) -> bool {
        let bit = match name {
            b"alpha" => Self::ALPHA,
            b"digit" => Self::DIGIT,
            b"alnum" => Self::ALNUM,
            b"space" => Self::SPACE,
            b"blank" => Self::BLANK,
            b"lower" => Self::LOWER,
            b"upper" => Self::UPPER,
            b"xdigit" => Self::XDIGIT,
            b"cntrl" => Self::CNTRL,
            b"graph" => Self::GRAPH,
            b"print" => Self::PRINT,
            b"punct" => Self::PUNCT,
            b"ascii" => Self::ASCII,
            b"word" => Self::WORD_ASCII,
            b"IDENT" => Self::IDENT,
            b"IFS" => Self::IFS,
            b"IFSSPACE" => Self::IFSSPACE,
            b"WORD" => Self::WORD_ZSH,
            b"INCOMPLETE" => Self::INCOMPLETE,
            b"INVALID" => Self::INVALID,
            _ => return false,
        };
        self.0 |= bit;
        true
    }

    #[inline]
    const fn has(self, bit: u32) -> bool {
        (self.0 & bit) != 0
    }
}

/// Compiled bracket expression supporting both byte mode and UTF-8 multibyte mode.
#[derive(Clone, Eq, PartialEq, Debug)]
pub(crate) struct UnicodeCharClass {
    /// Complete single-byte match table used when `multibyte == false` (already folded + negated).
    pub(crate) byte_mode: ByteSet,
    /// Positive raw single-byte entries (ASCII chars and non-UTF-8 raw bytes like `\xcc`).
    pub(crate) positive_raw_bytes: ByteSet,
    /// Positive non-ASCII Unicode scalar values (e.g. `\ucc`, `é`).
    pub(crate) unicode_chars: Vec<char>,
    /// Positive Unicode scalar ranges (inclusive).
    pub(crate) unicode_ranges: Vec<(char, char)>,
    /// Named POSIX/Zsh character classes (`[:lower:]`, `[:IDENT:]`, `[:INCOMPLETE:]`, etc.).
    pub(crate) named: ClassMask,
    /// Runtime `IFS` bytes captured when `[:IFS:]` / `[:IFSSPACE:]` is referenced.
    pub(crate) ifs: Vec<u8>,
    /// Runtime `WORDCHARS` bytes captured when `[:WORD:]` is referenced.
    pub(crate) wordchars: Vec<u8>,
    /// `POSIX_IDENTIFIERS` option captured when `[:IDENT:]` is referenced.
    pub(crate) posix_identifiers: bool,
    /// Case-insensitive matching flag.
    pub(crate) nocase: bool,
    /// Whether the bracket expression is negated (`[^...]` / `[!...]`).
    pub(crate) negated: bool,
}

impl UnicodeCharClass {
    /// Attempts to match one character (or one raw invalid/incomplete byte) at `text[pos..]`.
    /// Returns `Some(consumed_bytes)` on match, or `None` on mismatch.
    pub(crate) fn match_at(&self, text: &[u8], pos: usize, multibyte: bool) -> Option<usize> {
        let rest = text.get(pos..)?;
        if rest.is_empty() {
            return None;
        }
        if !multibyte {
            return self.byte_mode.contains(rest[0]).then_some(1);
        }

        let b0 = rest[0];
        if b0 < 0x80 {
            let ch = b0 as char;
            let matched = self.matches_valid_char(ch) ^ self.negated;
            return matched.then_some(1);
        }

        // Check whether `rest` starts with a valid UTF-8 scalar value.
        match decode_leading_utf8(rest) {
            Utf8Lead::Valid(ch, len) => {
                let matched = self.matches_valid_char(ch) ^ self.negated;
                matched.then_some(len)
            }
            Utf8Lead::Incomplete => {
                let pos_hit =
                    self.positive_raw_bytes.contains(b0) || self.named.has(ClassMask::INCOMPLETE);
                (pos_hit ^ self.negated).then_some(1)
            }
            Utf8Lead::Invalid => {
                let pos_hit =
                    self.positive_raw_bytes.contains(b0) || self.named.has(ClassMask::INVALID);
                (pos_hit ^ self.negated).then_some(1)
            }
        }
    }

    fn matches_valid_char(&self, ch: char) -> bool {
        if ch.is_ascii() {
            let b = ch as u8;
            if self.positive_raw_bytes.contains(b) {
                return true;
            }
        } else {
            if self.unicode_chars.contains(&ch) {
                return true;
            }
            if self.nocase && self.unicode_chars.iter().any(|&c| eq_char_nocase(c, ch)) {
                return true;
            }
            for &(lo, hi) in &self.unicode_ranges {
                if ch >= lo && ch <= hi {
                    return true;
                }
            }
        }
        self.named.0 != 0 && self.matches_named_char(ch)
    }

    fn matches_named_char(&self, ch: char) -> bool {
        let m = self.named;
        if m.has(ClassMask::LOWER) && (ch.is_lowercase() || (self.nocase && ch.is_uppercase())) {
            return true;
        }
        if m.has(ClassMask::UPPER) && (ch.is_uppercase() || (self.nocase && ch.is_lowercase())) {
            return true;
        }
        if m.has(ClassMask::ALPHA) && ch.is_alphabetic() {
            return true;
        }
        if m.has(ClassMask::DIGIT) && ch.is_ascii_digit() {
            return true;
        }
        if m.has(ClassMask::ALNUM) && ch.is_alphanumeric() {
            return true;
        }
        if m.has(ClassMask::SPACE) && ch.is_whitespace() {
            return true;
        }
        if m.has(ClassMask::BLANK)
            && (ch == ' '
                || ch == '\t'
                || (ch.is_whitespace()
                    && !matches!(
                        ch,
                        '\n' | '\r' | '\x0b' | '\x0c' | '\u{00A0}' | '\u{2028}' | '\u{2029}'
                    )))
        {
            return true;
        }
        if m.has(ClassMask::XDIGIT) && ch.is_ascii_hexdigit() {
            return true;
        }
        if m.has(ClassMask::CNTRL) && ch.is_control() {
            return true;
        }
        if m.has(ClassMask::GRAPH) && !ch.is_control() && !ch.is_whitespace() {
            return true;
        }
        if m.has(ClassMask::PRINT) && !ch.is_control() {
            return true;
        }
        if m.has(ClassMask::PUNCT) && is_unicode_punct(ch) {
            return true;
        }
        if m.has(ClassMask::ASCII) && ch.is_ascii() {
            return true;
        }
        if m.has(ClassMask::WORD_ASCII) && (ch.is_ascii_alphanumeric() || ch == '_') {
            return true;
        }
        if m.has(ClassMask::IDENT) {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                return true;
            }
            if !self.posix_identifiers && ch.is_alphanumeric() {
                return true;
            }
        }
        if m.has(ClassMask::IFS) && ch_in_bytes(ch, &self.ifs) {
            return true;
        }
        if m.has(ClassMask::IFSSPACE) && ch.is_whitespace() && ch_in_bytes(ch, &self.ifs) {
            return true;
        }
        if m.has(ClassMask::WORD_ZSH) && (ch.is_alphanumeric() || ch_in_bytes(ch, &self.wordchars))
        {
            return true;
        }
        false
    }
}

/// Decodes a UTF-8 char at `src[0..]`, distinguishing valid char, truncated incomplete prefix,
/// and invalid byte sequence (matching POSIX `mbrtowc` `(size_t)-2` vs `(size_t)-1`).
pub(crate) enum Utf8Lead {
    Valid(char, usize),
    Incomplete,
    Invalid,
}

#[inline]
pub(crate) fn decode_leading_utf8(bytes: &[u8]) -> Utf8Lead {
    let b0 = bytes[0];
    if b0 < 0x80 {
        return Utf8Lead::Valid(b0 as char, 1);
    }
    let check_len = bytes.len().min(4);
    match std::str::from_utf8(&bytes[..check_len]) {
        Ok(s) => match s.chars().next() {
            Some(ch) => Utf8Lead::Valid(ch, ch.len_utf8()),
            None => Utf8Lead::Invalid,
        },
        Err(e) if e.valid_up_to() > 0 => match std::str::from_utf8(&bytes[..e.valid_up_to()]) {
            Ok(s) => match s.chars().next() {
                Some(ch) => Utf8Lead::Valid(ch, ch.len_utf8()),
                None => Utf8Lead::Invalid,
            },
            Err(_) => Utf8Lead::Invalid,
        },
        Err(e) => {
            if e.error_len().is_none() {
                Utf8Lead::Incomplete
            } else {
                Utf8Lead::Invalid
            }
        }
    }
}

fn is_unicode_punct(ch: char) -> bool {
    ch.is_ascii_punctuation()
        || (!ch.is_ascii() && !ch.is_alphanumeric() && !ch.is_whitespace() && !ch.is_control())
}

fn eq_char_nocase(a: char, b: char) -> bool {
    a.to_lowercase().eq(b.to_lowercase())
}

fn ch_in_bytes(ch: char, bytes: &[u8]) -> bool {
    let mut buf = [0u8; 4];
    let enc = ch.encode_utf8(&mut buf).as_bytes();
    if enc.len() == 1 {
        bytes.contains(&enc[0])
    } else {
        bytes.windows(enc.len()).any(|w| w == enc)
    }
}

/// Builds a [`UnicodeCharClass`] from parsed bracket elements when needed.
#[expect(
    clippy::too_many_arguments,
    reason = "constructs compiled bracket class from byte set, unicode chars/ranges, named mask, env, and flags"
)]
pub(crate) fn build_unicode_class(
    byte_mode: ByteSet,
    positive_raw_bytes: ByteSet,
    unicode_chars: Vec<char>,
    unicode_ranges: Vec<(char, char)>,
    named: ClassMask,
    env: PatternEnv<'_>,
    nocase: bool,
    negated: bool,
) -> UnicodeCharClass {
    let ifs = if named.has(ClassMask::IFS) || named.has(ClassMask::IFSSPACE) {
        env.ifs.to_vec()
    } else {
        Vec::new()
    };
    let wordchars = if named.has(ClassMask::WORD_ZSH) {
        env.wordchars.to_vec()
    } else {
        Vec::new()
    };
    UnicodeCharClass {
        byte_mode,
        positive_raw_bytes,
        unicode_chars,
        unicode_ranges,
        named,
        ifs,
        wordchars,
        posix_identifiers: env.posix_identifiers,
        nocase,
        negated,
    }
}
