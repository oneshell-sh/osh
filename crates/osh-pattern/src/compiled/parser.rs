//! Recursive-descent parser for POSIX, Zsh `EXTENDED_GLOB`, and Ksh `extglob` byte patterns.

use osh_core::SmallBytes;
use osh_hir::ExtGlobKind;

use super::{ByteSet, GlobNode, PatternOpts, wrap_extglob};

pub(super) fn parse_pattern_bytes(pat: &[u8], opts: PatternOpts) -> GlobNode {
    let mut parser = PatternParser {
        src: pat,
        pos: 0,
        opts,
    };
    parser.parse_alt(false)
}

struct PatternParser<'a> {
    src: &'a [u8],
    pos: usize,
    opts: PatternOpts,
}

impl PatternParser<'_> {
    fn peek(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }

    fn parse_alt(&mut self, in_group: bool) -> GlobNode {
        let first = self.parse_exclude(in_group);
        if !in_group {
            return first;
        }
        let mut branches = vec![first];
        while self.peek() == Some(b'|') {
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
        if !self.opts.extended_glob || self.peek() != Some(b'~') {
            return false;
        }
        match self.src.get(self.pos + 1).copied() {
            None | Some(b'~') => false,
            Some(b')' | b'|') if in_group => false,
            Some(_) => true,
        }
    }

    fn parse_exclude(&mut self, in_group: bool) -> GlobNode {
        let first = self.parse_seq(in_group);
        if !self.opts.extended_glob {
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
            if in_group && matches!(b, b')' | b'|') {
                break;
            }
            if self.is_exclude_tilde(in_group) {
                break;
            }
            if self.opts.extended_glob && b == b'^' {
                self.pos += 1;
                let rest = self.parse_seq(in_group);
                nodes.push(GlobNode::Negate(Box::new(rest)));
                break;
            }
            let atom = self.parse_atom();
            let node = self.apply_postfix_repeat(atom);
            nodes.push(node);
        }
        GlobNode::Seq(nodes)
    }

    fn apply_postfix_repeat(&mut self, atom: GlobNode) -> GlobNode {
        if !self.opts.extended_glob || self.peek() != Some(b'#') {
            return atom;
        }
        self.pos += 1;
        let min = if self.peek() == Some(b'#') {
            self.pos += 1;
            1
        } else {
            0
        };
        GlobNode::Repeat {
            inner: Box::new(atom),
            min,
            max: None,
        }
    }

    fn parse_atom(&mut self) -> GlobNode {
        let b = self.src[self.pos];
        if self.opts.ksh_glob
            && matches!(b, b'?' | b'*' | b'+' | b'@' | b'!')
            && self.src.get(self.pos + 1) == Some(&b'(')
        {
            let saved = self.pos;
            self.pos += 2;
            if let Some(inner) = self.parse_group_until_close() {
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

        match b {
            b'\\' => {
                self.pos += 1;
                let lit = if let Some(escaped) = self.peek() {
                    self.pos += 1;
                    escaped
                } else {
                    b'\\'
                };
                GlobNode::Literal(SmallBytes::from_slice(&[lit]))
            }
            b'*' => {
                self.pos += 1;
                GlobNode::Star
            }
            b'?' => {
                self.pos += 1;
                GlobNode::AnyByte
            }
            b'[' => {
                if let Some((set, next_pos)) = parse_bracket(self.src, self.pos + 1, self.opts) {
                    self.pos = next_pos;
                    GlobNode::CharClass(set)
                } else {
                    self.pos += 1;
                    GlobNode::Literal(SmallBytes::from_slice(b"["))
                }
            }
            b'(' => {
                let saved = self.pos;
                self.pos += 1;
                if let Some(inner) = self.parse_group_until_close() {
                    inner
                } else {
                    self.pos = saved + 1;
                    GlobNode::Literal(SmallBytes::from_slice(b"("))
                }
            }
            b'<' => {
                if let Some((start, end, next_pos)) = parse_numeric_range(self.src, self.pos + 1) {
                    self.pos = next_pos;
                    GlobNode::NumericRange { start, end }
                } else {
                    self.pos += 1;
                    GlobNode::Literal(SmallBytes::from_slice(b"<"))
                }
            }
            _ => {
                self.pos += 1;
                GlobNode::Literal(SmallBytes::from_slice(&[b]))
            }
        }
    }

    fn parse_group_until_close(&mut self) -> Option<GlobNode> {
        let node = self.parse_alt(true);
        if self.peek() == Some(b')') {
            self.pos += 1;
            Some(node)
        } else {
            None
        }
    }
}

fn parse_bracket(src: &[u8], start: usize, opts: PatternOpts) -> Option<(ByteSet, usize)> {
    let mut i = start;
    if i >= src.len() {
        return None;
    }
    let negated = matches!(src[i], b'^' | b'!');
    if negated {
        i += 1;
    }
    let body_start = i;
    let mut set = ByteSet::empty();

    while i < src.len() {
        if src[i] == b']' && i > body_start {
            if opts.nocase {
                set.fold_ascii_case();
            }
            if negated {
                set.invert();
            }
            return Some((set, i + 1));
        }

        if src[i..].starts_with(b"[:")
            && let Some(rel_end) = src[i + 2..].windows(2).position(|w| w == b":]")
        {
            let class_name = &src[i + 2..i + 2 + rel_end];
            if set.insert_posix_class(class_name) {
                i += 2 + rel_end + 2;
                continue;
            }
        }

        let lo = read_bracket_byte(src, &mut i)?;
        if i + 1 < src.len() && src[i] == b'-' && src[i + 1] != b']' {
            i += 1;
            let hi = read_bracket_byte(src, &mut i)?;
            set.insert_range(lo, hi);
        } else {
            set.insert(lo);
        }
    }
    None
}

fn read_bracket_byte(src: &[u8], idx: &mut usize) -> Option<u8> {
    if *idx >= src.len() {
        return None;
    }
    let b = src[*idx];
    *idx += 1;
    if b == b'\\' && *idx < src.len() {
        let escaped = src[*idx];
        *idx += 1;
        Some(escaped)
    } else {
        Some(b)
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
