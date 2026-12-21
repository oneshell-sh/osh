//! Bracket expression (`[...]`) and POSIX sub-bracket (`[:...:]`, `[....]`, `[=..=]`) parser.

use super::char_class::{ClassMask, Utf8Lead, build_unicode_class, decode_leading_utf8};
use super::collsyms::{CollSym, resolve_collsym};
use super::{ByteSet, CaseMode, GlobNode, PatternEnv};

enum BracketItem {
    Byte(u8),
    Unicode(char),
    Invalid,
}

/// Scans a POSIX sub-bracket expression (`[:class:]`, `[.sym.]`, `[=c=]`) starting at
/// `type_pos` (the `:`, `.`, or `=` byte after `[`). Returns the index of the closing
/// `type` byte (followed immediately by `]`), or `None` if malformed/unclosed.
pub(super) fn parse_subbracket(src: &[u8], type_pos: usize, pathname: bool) -> Option<usize> {
    let kind = *src.get(type_pos)?;
    if !matches!(kind, b':' | b'.' | b'=') {
        return None;
    }
    let mut i = type_pos + 1;
    while i < src.len() {
        let b = src[i];
        if pathname && b == b'/' {
            return None;
        }
        if kind != b'.' && b == b']' {
            return None;
        }
        if b == kind && src.get(i + 1) == Some(&b']') {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Scans a Ksh/Bash extglob group `?(...)`, `*(...)`, `+(...)`, `@(...)`, `!(...)` starting
/// at `open_paren_pos` (the `(` byte). Returns the index of the matching `)`, respecting
/// nested `(...)`, `[...]`, POSIX sub-brackets, and `\` escapes.
pub(super) fn ksh_patscan(src: &[u8], open_paren_pos: usize, pathname: bool) -> Option<usize> {
    let mut i = open_paren_pos + 1;
    let mut pnest = 0usize;
    let mut bnest = 0usize;
    let mut bstart = 0usize;
    while i < src.len() {
        match src[i] {
            b'\\' => {
                if i + 1 >= src.len() {
                    return None;
                }
                i += 2;
                continue;
            }
            b'[' => {
                if bnest == 0 {
                    bnest = 1;
                    i += 1;
                    if src.get(i).is_some_and(|&c| c == b'!' || c == b'^') {
                        i += 1;
                    }
                    bstart = i;
                    continue;
                }
                if matches!(src.get(i + 1), Some(b':' | b'.' | b'='))
                    && let Some(close) = parse_subbracket(src, i + 1, pathname)
                {
                    i = close + 2;
                    continue;
                }
            }
            b']' if bnest > 0 => {
                if i > bstart {
                    bnest -= 1;
                }
            }
            b'(' if bnest == 0 => pnest += 1,
            b')' if bnest == 0 => {
                if pnest == 0 {
                    return Some(i);
                }
                pnest -= 1;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

pub(super) fn parse_bracket(
    src: &[u8],
    start: usize,
    case_mode: CaseMode,
    env: PatternEnv<'_>,
    posix_brackets: bool,
    pathname: bool,
) -> Option<(GlobNode, usize)> {
    let mut i = start;
    if i >= src.len() {
        return None;
    }
    let negated = matches!(src[i], b'^' | b'!');
    if negated {
        i += 1;
    }
    let body_start = i;
    let mut byte_set = ByteSet::empty();
    let mut positive_raw_bytes = ByteSet::empty();
    let mut unicode_chars: Vec<char> = Vec::new();
    let mut unicode_ranges: Vec<(char, char)> = Vec::new();
    let mut named = ClassMask::default();
    let mut needs_unicode = negated;
    let range_collate = env.collate_locale.filter(|l| !is_c_or_posix_locale(l));
    let mut collate: Option<osh_sys::CollateLocale> = None;

    while i < src.len() {
        if pathname && src[i] == b'/' {
            return None;
        }
        if src[i] == b']' && i > body_start {
            match case_mode {
                CaseMode::Insensitive => {
                    byte_set.fold_ascii_case();
                    positive_raw_bytes.fold_ascii_case();
                }
                CaseMode::LowerMatchesUpper => {
                    byte_set.fold_ascii_lower_to_upper();
                    positive_raw_bytes.fold_ascii_lower_to_upper();
                }
                CaseMode::Sensitive => {}
            }
            if negated {
                byte_set.invert();
            }
            let node = if needs_unicode {
                GlobNode::UnicodeClass(Box::new(build_unicode_class(
                    byte_set,
                    positive_raw_bytes,
                    unicode_chars,
                    unicode_ranges,
                    named,
                    env,
                    case_mode == CaseMode::Insensitive,
                    negated,
                )))
            } else {
                GlobNode::CharClass(byte_set)
            };
            return Some((node, i + 1));
        }

        if src[i..].starts_with(b"[:")
            && let Some(close) = parse_subbracket(src, i + 1, pathname)
        {
            let class_name = &src[i + 2..close];
            let known_named = named.insert_name(class_name);
            let known_byte = byte_set.insert_posix_class_with_env(class_name, env);
            if known_named || known_byte {
                needs_unicode = true;
            }
            i = close + 2;
            continue;
        }

        if posix_brackets
            && src[i..].starts_with(b"[=")
            && let Some(close) = parse_subbracket(src, i + 1, pathname)
        {
            let sym = &src[i + 2..close];
            match resolve_collsym(sym) {
                CollSym::Byte(b) => {
                    if pathname && b == b'/' {
                        return None;
                    }
                    byte_set.insert(b);
                    positive_raw_bytes.insert(b);
                }
                CollSym::Unicode(ch) => {
                    needs_unicode = true;
                    unicode_chars.push(ch);
                    let mut enc = [0u8; 4];
                    for &b in ch.encode_utf8(&mut enc).as_bytes() {
                        byte_set.insert(b);
                    }
                }
                CollSym::Invalid => {}
            }
            i = close + 2;
            continue;
        }

        let lo = read_bracket_item(src, &mut i, posix_brackets, pathname)?;
        if pathname && matches!(lo, BracketItem::Byte(b'/')) {
            return None;
        }
        if i + 1 < src.len() && src[i] == b'-' && src[i + 1] != b']' {
            i += 1;
            let hi = read_bracket_item(src, &mut i, posix_brackets, pathname)?;
            if pathname && matches!(hi, BracketItem::Byte(b'/')) {
                return None;
            }
            match (lo, hi) {
                (BracketItem::Invalid, _) | (_, BracketItem::Invalid) => {}
                (BracketItem::Byte(a), BracketItem::Byte(b)) => {
                    if let Some(loc_bytes) = range_collate {
                        let loc = collate
                            .get_or_insert_with(|| osh_sys::CollateLocale::new(Some(loc_bytes)));
                        if loc.cmp_bytes(&[a], &[b]) != std::cmp::Ordering::Greater {
                            for c in 1u8..=127u8 {
                                if pathname && c == b'/' {
                                    continue;
                                }
                                if loc.cmp_bytes(&[a], &[c]) != std::cmp::Ordering::Greater
                                    && loc.cmp_bytes(&[c], &[b]) != std::cmp::Ordering::Greater
                                {
                                    byte_set.insert(c);
                                    positive_raw_bytes.insert(c);
                                }
                            }
                        }
                    } else {
                        byte_set.insert_range(a, b);
                        positive_raw_bytes.insert_range(a, b);
                    }
                }
                (lo_item, hi_item) => {
                    needs_unicode = true;
                    if let (Some(lo_c), Some(hi_c)) =
                        (bracket_item_to_char(lo_item), bracket_item_to_char(hi_item))
                        && lo_c <= hi_c
                    {
                        unicode_ranges.push((lo_c, hi_c));
                    }
                }
            }
        } else {
            match lo {
                BracketItem::Byte(b) => {
                    byte_set.insert(b);
                    positive_raw_bytes.insert(b);
                }
                BracketItem::Unicode(ch) => {
                    needs_unicode = true;
                    unicode_chars.push(ch);
                    let mut enc = [0u8; 4];
                    for &b in ch.encode_utf8(&mut enc).as_bytes() {
                        byte_set.insert(b);
                    }
                }
                BracketItem::Invalid => {}
            }
        }
    }
    None
}

fn bracket_item_to_char(item: BracketItem) -> Option<char> {
    match item {
        BracketItem::Byte(b) => Some(b as char),
        BracketItem::Unicode(c) => Some(c),
        BracketItem::Invalid => None,
    }
}

fn read_bracket_item(
    src: &[u8],
    idx: &mut usize,
    posix_brackets: bool,
    pathname: bool,
) -> Option<BracketItem> {
    if *idx >= src.len() {
        return None;
    }
    if posix_brackets
        && src[*idx..].starts_with(b"[.")
        && let Some(close) = parse_subbracket(src, *idx + 1, pathname)
    {
        let sym = &src[*idx + 2..close];
        *idx = close + 2;
        return Some(match resolve_collsym(sym) {
            CollSym::Byte(b) => BracketItem::Byte(b),
            CollSym::Unicode(ch) => BracketItem::Unicode(ch),
            CollSym::Invalid => BracketItem::Invalid,
        });
    }
    if src[*idx] == b'\\' && *idx + 1 < src.len() {
        *idx += 1;
        if pathname && src[*idx] == b'/' {
            return None;
        }
    }
    let b = src[*idx];
    if pathname && b == b'/' {
        return None;
    }
    if b < 0x80 {
        *idx += 1;
        return Some(BracketItem::Byte(b));
    }
    match decode_leading_utf8(&src[*idx..]) {
        Utf8Lead::Valid(ch, len) => {
            *idx += len;
            Some(BracketItem::Unicode(ch))
        }
        Utf8Lead::Incomplete | Utf8Lead::Invalid => {
            *idx += 1;
            Some(BracketItem::Byte(b))
        }
    }
}

fn is_c_or_posix_locale(loc: &[u8]) -> bool {
    loc.is_empty()
        || loc == b"C"
        || loc == b"POSIX"
        || loc.eq_ignore_ascii_case(b"C.UTF-8")
        || loc.eq_ignore_ascii_case(b"C.utf8")
}

#[cfg(test)]
mod tests {
    use crate::compiled::{
        PatternCompileFlags, PatternEnv, PatternOpts, compile_pattern_bytes_full,
    };

    #[test]
    fn bracket_range_respects_optional_collate_locale() {
        let compile = |loc: Option<&[u8]>| {
            compile_pattern_bytes_full(
                b"[A-Z]",
                PatternOpts::default(),
                PatternEnv {
                    collate_locale: loc,
                    ..PatternEnv::default()
                },
                PatternCompileFlags::default(),
            )
        };
        let ascii = compile(None);
        assert!(ascii.is_match(b"A") && ascii.is_match(b"Z"));
        assert!(!ascii.is_match(b"b") && !ascii.is_match(b"a"));

        let c_loc = compile(Some(b"C"));
        assert!(c_loc.is_match(b"A") && !c_loc.is_match(b"b"));

        let en_loc = compile(Some(b"en_US.UTF-8"));
        assert!(en_loc.is_match(b"A") && en_loc.is_match(b"b") && en_loc.is_match(b"z"));
        assert!(!en_loc.is_match(b"a"));
    }
}
