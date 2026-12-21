//! UTF-8 boundary helpers, single-byte predicates, and O(N) two-pointer linear glob matcher.

use crate::compiled::{ByteSet, CaseMode, GlobNode, LinearAtom};

#[derive(Copy, Clone)]
pub(super) struct MatchFlags {
    pub(super) nocase: bool,
    pub(super) multibyte: bool,
    pub(super) period: bool,
    pub(super) pathname: bool,
    pub(super) has_anchors: bool,
}

#[inline]
pub(super) fn at_period_dot(full_text: &[u8], pos: usize, flags: MatchFlags) -> bool {
    flags.period
        && full_text.get(pos) == Some(&b'.')
        && (pos == 0 || (flags.pathname && full_text[pos - 1] == b'/'))
}

pub(super) fn starts_with_literal_slash(node: &GlobNode) -> bool {
    match node {
        GlobNode::Literal(b) | GlobNode::LiteralCase { bytes: b, .. } => {
            b.as_bytes().starts_with(b"/")
        }
        GlobNode::Seq(nodes) => nodes.first().is_some_and(starts_with_literal_slash),
        _ => false,
    }
}

/// Byte length of the UTF-8 character starting at `bytes[0]`, or `1` for an invalid byte.
#[inline]
pub(super) fn utf8_char_len(bytes: &[u8]) -> usize {
    let Some(&b0) = bytes.first() else {
        return 0;
    };
    if b0 < 0x80 {
        return 1;
    }
    let expected = match b0 {
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => return 1,
    };
    if bytes.len() >= expected && std::str::from_utf8(&bytes[..expected]).is_ok() {
        expected
    } else {
        1
    }
}

/// Byte length of the UTF-8 character ending at `bytes.len()`, or `1` for an invalid byte.
#[inline]
pub(super) fn prev_utf8_char_len(bytes: &[u8]) -> usize {
    let len = bytes.len();
    if len == 0 {
        return 0;
    }
    if bytes[len - 1] < 0x80 {
        return 1;
    }
    for back in 2..=len.min(4) {
        if utf8_char_len(&bytes[len - back..]) == back {
            return back;
        }
    }
    1
}

/// Returns `true` if `pos` is a UTF-8 character boundary within `text` (invalid bytes are 1-byte chars).
#[inline]
pub(super) fn is_utf8_boundary(text: &[u8], pos: usize) -> bool {
    if pos == 0 || pos == text.len() || (text[pos] & 0xC0) != 0x80 {
        return true;
    }
    for back in 1..=pos.min(3) {
        if utf8_char_len(&text[pos - back..]) > back {
            return false;
        }
    }
    true
}

#[derive(Copy, Clone)]
pub(super) enum SingleBytePred {
    Any,
    Byte(u8),
    Class(ByteSet),
}

impl SingleBytePred {
    #[inline]
    pub(super) fn from_node(node: &GlobNode, multibyte: bool) -> Option<Self> {
        match node {
            GlobNode::AnyByte if !multibyte => Some(Self::Any),
            GlobNode::CharClass(set) if !multibyte || set.is_ascii_only() => {
                Some(Self::Class(*set))
            }
            GlobNode::Literal(lit)
                if lit.len() == 1 && (!multibyte || lit.as_bytes()[0] < 0x80) =>
            {
                Some(Self::Byte(lit.as_bytes()[0]))
            }
            _ => None,
        }
    }

    #[inline]
    pub(super) fn matches(self, byte: u8, nocase: bool) -> bool {
        match self {
            Self::Any => true,
            Self::Byte(b) => eq_byte(byte, b, nocase),
            Self::Class(set) => set.contains(byte),
        }
    }
}

#[inline]
pub(super) fn eq_byte(a: u8, b: u8, nocase: bool) -> bool {
    if nocase {
        a.eq_ignore_ascii_case(&b)
    } else {
        a == b
    }
}

#[inline]
pub(super) fn eq_bytes(a: &[u8], b: &[u8], nocase: bool) -> bool {
    if nocase {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// Zero-allocation O(N) iterative two-pointer glob matcher for `*`, `?`, literals, and `[...]`.
pub(super) fn match_linear(
    atoms: &[LinearAtom],
    text: &[u8],
    nocase: bool,
    multibyte: bool,
) -> bool {
    let mut pi = 0usize;
    let mut ti = 0usize;
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < text.len() {
        if pi < atoms.len() {
            match atoms[pi] {
                LinearAtom::Star => {
                    star_pi = Some(pi);
                    star_ti = ti;
                    pi += 1;
                    continue;
                }
                LinearAtom::AnyByte => {
                    pi += 1;
                    ti += if multibyte {
                        utf8_char_len(&text[ti..])
                    } else {
                        1
                    };
                    continue;
                }
                LinearAtom::Byte(b) if eq_byte(text[ti], b, nocase) => {
                    pi += 1;
                    ti += 1;
                    continue;
                }
                LinearAtom::Class(set) if set.contains(text[ti]) => {
                    pi += 1;
                    ti += 1;
                    continue;
                }
                _ => {}
            }
        }
        if let Some(sp) = star_pi {
            star_ti += if multibyte {
                utf8_char_len(&text[star_ti..])
            } else {
                1
            };
            ti = star_ti;
            pi = sp + 1;
        } else {
            return false;
        }
    }

    while pi < atoms.len() && matches!(atoms[pi], LinearAtom::Star) {
        pi += 1;
    }
    pi == atoms.len()
}

#[inline]
pub(super) fn eq_bytes_case(text: &[u8], pat: &[u8], mode: CaseMode) -> bool {
    if text.len() != pat.len() {
        return false;
    }
    match mode {
        CaseMode::Sensitive => text == pat,
        CaseMode::Insensitive => text.eq_ignore_ascii_case(pat),
        CaseMode::LowerMatchesUpper => text
            .iter()
            .zip(pat.iter())
            .all(|(&t, &p)| t == p || (p.is_ascii_lowercase() && t == p.to_ascii_uppercase())),
    }
}
