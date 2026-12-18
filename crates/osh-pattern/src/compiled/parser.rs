//! Recursive-descent parser for POSIX, Zsh `EXTENDED_GLOB`, and Ksh `extglob` byte patterns.

use osh_core::SmallBytes;
use osh_hir::ExtGlobKind;

use super::char_class::{ClassMask, Utf8Lead, build_unicode_class, decode_leading_utf8};
use super::{
    ByteSet, GlobNode, PatternCompileFlags, PatternEnv, PatternOpts, pattern_disable, wrap_extglob,
};

/// Maximum nesting depth for grouped subpatterns and `^` negations.
const MAX_PATTERN_DEPTH: usize = 64;

pub(super) fn parse_pattern_bytes(
    pat: &[u8],
    opts: PatternOpts,
    env: PatternEnv<'_>,
    flags: PatternCompileFlags,
) -> GlobNode {
    let last_rparen = pat.iter().rposition(|&b| b == b')');
    let mut parser = PatternParser {
        src: pat,
        pos: 0,
        base_nocase: opts.nocase,
        opts,
        env,
        flags,
        last_rparen,
        depth: 0,
        failed_open: Vec::new(),
    };
    parser.parse_alt(false)
}

struct PatternParser<'a> {
    src: &'a [u8],
    pos: usize,
    base_nocase: bool,
    opts: PatternOpts,
    env: PatternEnv<'a>,
    flags: PatternCompileFlags,
    last_rparen: Option<usize>,
    depth: usize,
    failed_open: Vec<bool>,
}

impl PatternParser<'_> {
    #[inline]
    const fn is_disabled(&self, bit: u16) -> bool {
        (self.flags.disabled_mask & bit) != 0
    }

    #[inline]
    const fn allow_pipe(&self, in_group: bool) -> bool {
        in_group || !self.flags.sh_glob
    }

    fn peek(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }

    fn literal_byte(&self, byte: u8) -> GlobNode {
        if self.opts.nocase != self.base_nocase && byte.is_ascii_alphabetic() {
            GlobNode::CharClass(ByteSet::singleton(byte, self.opts.nocase))
        } else {
            GlobNode::Literal(SmallBytes::from_slice(&[byte]))
        }
    }

    fn parse_alt(&mut self, in_group: bool) -> GlobNode {
        let first = self.parse_exclude(in_group);
        let mut branches = vec![first];
        while self.allow_pipe(in_group) && self.peek() == Some(b'|') {
            self.pos += 1;
            branches.push(self.parse_exclude(in_group));
        }
        if branches.len() == 1 {
            branches.pop().expect("len == 1")
        } else {
            GlobNode::Alt(branches)
        }
    }

    fn is_exclude_tilde(&self, in_group: bool) -> bool {
        if !self.opts.extended_glob
            || self.is_disabled(pattern_disable::TILDE)
            || self.peek() != Some(b'~')
        {
            return false;
        }
        match self.src.get(self.pos + 1).copied() {
            None | Some(b'~' | b'|') => false,
            Some(b')') if in_group => false,
            Some(_) => true,
        }
    }

    fn parse_exclude(&mut self, in_group: bool) -> GlobNode {
        let first = self.parse_seq(in_group);
        if !self.opts.extended_glob || self.is_disabled(pattern_disable::TILDE) {
            return first;
        }
        let mut excludes = Vec::new();
        while self.is_exclude_tilde(in_group) {
            self.pos += 1;
            excludes.push(self.parse_seq(in_group));
        }
        if excludes.is_empty() {
            first
        } else {
            GlobNode::Exclude {
                include: Box::new(first),
                excludes,
            }
        }
    }

    fn parse_seq(&mut self, in_group: bool) -> GlobNode {
        let mut nodes = Vec::new();
        while let Some(b) = self.peek() {
            if (b == b'|' && self.allow_pipe(in_group)) || (in_group && b == b')') {
                break;
            }
            if self.is_exclude_tilde(in_group) {
                break;
            }
            if self.opts.extended_glob && !self.is_disabled(pattern_disable::CARET) && b == b'^' {
                self.pos += 1;
                if self.depth < MAX_PATTERN_DEPTH {
                    self.depth += 1;
                    let rest = self.parse_seq(in_group);
                    self.depth -= 1;
                    nodes.push(GlobNode::Negate(Box::new(rest)));
                    break;
                }
                nodes.push(self.literal_byte(b'^'));
                continue;
            }
            let atom = self.parse_atom();
            let node = self.apply_postfix_repeat(atom);
            nodes.push(node);
        }
        GlobNode::Seq(nodes)
    }

    fn apply_postfix_repeat(&mut self, atom: GlobNode) -> GlobNode {
        if !self.opts.extended_glob {
            return atom;
        }
        if !self.is_disabled(pattern_disable::HASH) && self.peek() == Some(b'#') {
            self.pos += 1;
            let min = if self.peek() == Some(b'#') {
                self.pos += 1;
                1
            } else {
                0
            };
            return GlobNode::Repeat {
                inner: Box::new(atom),
                min,
                max: None,
            };
        }
        if !self.flags.sh_glob
            && !self.is_disabled(pattern_disable::PAREN)
            && self.src[self.pos..].starts_with(b"(#c")
            && let Some((min, max, next_pos)) = parse_count_repeat(self.src, self.pos + 3)
        {
            self.pos = next_pos;
            return GlobNode::Repeat {
                inner: Box::new(atom),
                min,
                max,
            };
        }
        atom
    }

    fn parse_atom(&mut self) -> GlobNode {
        let b = self.src[self.pos];
        if self.opts.ksh_glob
            && matches!(b, b'?' | b'*' | b'+' | b'@' | b'!')
            && self.src.get(self.pos + 1) == Some(&b'(')
        {
            let ksh_bit = match b {
                b'?' => pattern_disable::KSH_QMARK,
                b'*' => pattern_disable::KSH_STAR,
                b'+' => pattern_disable::KSH_PLUS,
                b'@' => pattern_disable::KSH_AT,
                _ => pattern_disable::KSH_BANG,
            };
            if !self.is_disabled(ksh_bit) {
                let saved = self.pos;
                let open_pos = saved + 1;
                self.pos += 2;
                if let Some(inner) = self.parse_group_until_close(open_pos) {
                    let kind = match b {
                        b'?' => ExtGlobKind::ZeroOrOne,
                        b'*' => ExtGlobKind::ZeroOrMore,
                        b'+' => ExtGlobKind::OneOrMore,
                        b'@' => ExtGlobKind::ExactlyOne,
                        _ => ExtGlobKind::Not,
                    };
                    return wrap_extglob(kind, inner);
                }
                self.pos = saved;
            }
        }

        match b {
            b'\\' => {
                self.pos += 1;
                let lit = if let Some(escaped) = self.peek() {
                    self.pos += 1;
                    escaped
                } else {
                    b'\\'
                };
                self.literal_byte(lit)
            }
            b'*' if !self.is_disabled(pattern_disable::STAR) => {
                self.pos += 1;
                GlobNode::Star
            }
            b'?' if !self.is_disabled(pattern_disable::QMARK) => {
                self.pos += 1;
                GlobNode::AnyByte
            }
            b'[' if !self.is_disabled(pattern_disable::BRACKET) => {
                if let Some((node, next_pos)) =
                    parse_bracket(self.src, self.pos + 1, self.opts, self.env)
                {
                    self.pos = next_pos;
                    node
                } else {
                    self.pos += 1;
                    self.literal_byte(b'[')
                }
            }
            b'(' if !self.flags.sh_glob && !self.is_disabled(pattern_disable::PAREN) => {
                if self.opts.extended_glob
                    && self.src.get(self.pos + 1) == Some(&b'#')
                    && let Some((node, next_pos)) = self.try_parse_glob_flags()
                {
                    self.pos = next_pos;
                    return node;
                }
                let saved = self.pos;
                self.pos += 1;
                if let Some(inner) = self.parse_group_until_close(saved) {
                    inner
                } else {
                    self.pos = saved + 1;
                    self.literal_byte(b'(')
                }
            }
            b'<' if !self.flags.sh_glob && !self.is_disabled(pattern_disable::LT) => {
                if let Some((start, end, next_pos)) = parse_numeric_range(self.src, self.pos + 1) {
                    self.pos = next_pos;
                    GlobNode::NumericRange { start, end }
                } else {
                    self.pos += 1;
                    self.literal_byte(b'<')
                }
            }
            _ => {
                self.pos += 1;
                self.literal_byte(b)
            }
        }
    }

    fn parse_group_until_close(&mut self, open_pos: usize) -> Option<GlobNode> {
        if self.last_rparen.is_none_or(|last| open_pos >= last) {
            return None;
        }
        if self.failed_open.get(open_pos).copied().unwrap_or(false) {
            return None;
        }
        if self.depth >= MAX_PATTERN_DEPTH {
            return None;
        }
        let saved_nocase = self.opts.nocase;
        self.depth += 1;
        let node = self.parse_alt(true);
        self.depth -= 1;
        if self.peek() == Some(b')') {
            self.pos += 1;
            self.opts.nocase = saved_nocase;
            Some(node)
        } else {
            self.opts.nocase = saved_nocase;
            if self.failed_open.is_empty() {
                self.failed_open.resize(self.src.len(), false);
            }
            if let Some(slot) = self.failed_open.get_mut(open_pos) {
                *slot = true;
            }
            None
        }
    }

    fn try_parse_glob_flags(&mut self) -> Option<(GlobNode, usize)> {
        let mut i = self.pos + 2;
        let mut depth = 1usize;
        while i < self.src.len() && depth > 0 {
            match self.src[i] {
                b'\\' => i = (i + 2).min(self.src.len()),
                b'(' => {
                    depth += 1;
                    i += 1;
                }
                b')' => {
                    depth -= 1;
                    i += 1;
                }
                _ => i += 1,
            }
        }
        if depth != 0 {
            return None;
        }
        let body = &self.src[self.pos + 2..i - 1];
        if body.is_empty() {
            return None;
        }
        if body[0] == b'q' {
            return Some((GlobNode::Seq(Vec::new()), i));
        }
        let mut anchor: Option<GlobNode> = None;
        let mut next_nocase = self.opts.nocase;
        let mut j = 0usize;
        while j < body.len() {
            match body[j] {
                b'i' => {
                    next_nocase = true;
                    j += 1;
                }
                b'I' => {
                    next_nocase = false;
                    j += 1;
                }
                b's' => {
                    anchor = Some(GlobNode::StartAnchor);
                    j += 1;
                }
                b'e' => {
                    anchor = Some(GlobNode::EndAnchor);
                    j += 1;
                }
                b'b' | b'B' | b'm' | b'M' | b'l' | b'L' | b'u' | b'U' | b'X' => j += 1,
                b'a' | b'c' => {
                    j += 1;
                    while j < body.len() && body[j].is_ascii_digit() {
                        j += 1;
                    }
                }
                _ => return None,
            }
        }
        self.opts.nocase = next_nocase;
        Some((anchor.unwrap_or_else(|| GlobNode::Seq(Vec::new())), i))
    }
}

enum BracketItem {
    Byte(u8),
    Unicode(char),
}

fn parse_bracket(
    src: &[u8],
    start: usize,
    opts: PatternOpts,
    env: PatternEnv<'_>,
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

    while i < src.len() {
        if src[i] == b']' && i > body_start {
            if opts.nocase {
                byte_set.fold_ascii_case();
                positive_raw_bytes.fold_ascii_case();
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
                    opts.nocase,
                    negated,
                )))
            } else {
                GlobNode::CharClass(byte_set)
            };
            return Some((node, i + 1));
        }

        if src[i..].starts_with(b"[:")
            && let Some(rel_end) = src[i + 2..].windows(2).position(|w| w == b":]")
        {
            let class_name = &src[i + 2..i + 2 + rel_end];
            let known_named = named.insert_name(class_name);
            let known_byte = byte_set.insert_posix_class_with_env(class_name, env);
            if known_named || known_byte {
                needs_unicode = true;
                i += 2 + rel_end + 2;
                continue;
            }
        }

        let lo = read_bracket_item(src, &mut i)?;
        if i + 1 < src.len() && src[i] == b'-' && src[i + 1] != b']' {
            i += 1;
            let hi = read_bracket_item(src, &mut i)?;
            match (lo, hi) {
                (BracketItem::Byte(a), BracketItem::Byte(b)) => {
                    byte_set.insert_range(a, b);
                    positive_raw_bytes.insert_range(a, b);
                }
                (lo_item, hi_item) => {
                    needs_unicode = true;
                    let lo_c = bracket_item_to_char(lo_item);
                    let hi_c = bracket_item_to_char(hi_item);
                    if lo_c <= hi_c {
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
            }
        }
    }
    None
}

fn bracket_item_to_char(item: BracketItem) -> char {
    match item {
        BracketItem::Byte(b) => b as char,
        BracketItem::Unicode(c) => c,
    }
}

fn read_bracket_item(src: &[u8], idx: &mut usize) -> Option<BracketItem> {
    if *idx >= src.len() {
        return None;
    }
    if src[*idx] == b'\\' && *idx + 1 < src.len() {
        *idx += 1;
    }
    let b = src[*idx];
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

fn parse_numeric_range(src: &[u8], mut i: usize) -> Option<(Option<u64>, Option<u64>, usize)> {
    let start_begin = i;
    while i < src.len() && src[i].is_ascii_digit() {
        i += 1;
    }
    if i >= src.len() || src[i] != b'-' {
        return None;
    }
    let start = if i > start_begin {
        Some(
            std::str::from_utf8(&src[start_begin..i])
                .ok()?
                .parse()
                .ok()?,
        )
    } else {
        None
    };
    i += 1;
    let end_begin = i;
    while i < src.len() && src[i].is_ascii_digit() {
        i += 1;
    }
    if i >= src.len() || src[i] != b'>' {
        return None;
    }
    let end = if i > end_begin {
        Some(std::str::from_utf8(&src[end_begin..i]).ok()?.parse().ok()?)
    } else {
        None
    };
    Some((start, end, i + 1))
}

fn parse_count_repeat(src: &[u8], mut i: usize) -> Option<(u8, Option<u8>, usize)> {
    let min_begin = i;
    while i < src.len() && src[i].is_ascii_digit() {
        i += 1;
    }
    let has_min = i > min_begin;
    let min = if has_min {
        std::str::from_utf8(&src[min_begin..i])
            .ok()?
            .parse::<u8>()
            .ok()?
    } else {
        0
    };
    if src.get(i) == Some(&b')') {
        return has_min.then_some((min, Some(min), i + 1));
    }
    if src.get(i) != Some(&b',') {
        return None;
    }
    i += 1;
    let max_begin = i;
    while i < src.len() && src[i].is_ascii_digit() {
        i += 1;
    }
    if src.get(i) != Some(&b')') {
        return None;
    }
    let max = if i > max_begin {
        Some(
            std::str::from_utf8(&src[max_begin..i])
                .ok()?
                .parse::<u8>()
                .ok()?,
        )
    } else {
        None
    };
    Some((min, max, i + 1))
}

#[cfg(test)]
mod count_repeat_tests {
    use crate::{PatternOpts, compile_pattern_bytes};

    #[test]
    fn extended_glob_count_repeat_matches_exact_and_bounded_ranges() {
        let ext = PatternOpts {
            extended_glob: true,
            ..PatternOpts::default()
        };
        let exact = compile_pattern_bytes(b"[0-9](#c9)", ext);
        assert!(exact.is_match(b"123456789"));
        assert!(!exact.is_match(b"12345678"));
        assert!(!exact.is_match(b"1234567890"));

        let bounded = compile_pattern_bytes(b"a(#c2,4)", ext);
        assert!(!bounded.is_match(b"a"));
        assert!(bounded.is_match(b"aa"));
        assert!(bounded.is_match(b"aaaa"));
        assert!(!bounded.is_match(b"aaaaa"));

        let upper_only = compile_pattern_bytes(b"x(#c,2)", ext);
        assert!(upper_only.is_match(b""));
        assert!(upper_only.is_match(b"xx"));
        assert!(!upper_only.is_match(b"xxx"));

        let lower_only = compile_pattern_bytes(b"z(#c2,)", ext);
        assert!(!lower_only.is_match(b"z"));
        assert!(lower_only.is_match(b"zz"));
        assert!(lower_only.is_match(b"zzzzzz"));
    }
}
