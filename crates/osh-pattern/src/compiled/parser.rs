//! Recursive-descent parser for POSIX, Zsh `EXTENDED_GLOB`, and Ksh `extglob` byte patterns.

use osh_core::SmallBytes;
use osh_hir::ExtGlobKind;

use super::bracket::{ksh_patscan, parse_bracket};
use super::{
    CaseMode, GlobNode, PatternCompileFlags, PatternEnv, PatternOpts, pattern_disable, wrap_extglob,
};

/// Maximum nesting depth for grouped subpatterns and `^` negations.
const MAX_PATTERN_DEPTH: usize = 64;

pub(super) fn parse_pattern_bytes(
    pat: &[u8],
    opts: PatternOpts,
    env: PatternEnv<'_>,
    flags: PatternCompileFlags,
) -> (GlobNode, u16) {
    let last_rparen = pat.iter().rposition(|&b| b == b')');
    let base_case = if opts.nocase {
        CaseMode::Insensitive
    } else {
        CaseMode::Sensitive
    };
    let mut parser = PatternParser {
        src: pat,
        pos: 0,
        base_case,
        case_mode: base_case,
        approx_errors: 0,
        capture_groups: false,
        next_capture_slot: 0,
        opts,
        env,
        flags,
        last_rparen,
        depth: 0,
        failed_open: Vec::new(),
    };
    let root = parser.parse_alt(false);
    (root, parser.next_capture_slot)
}

struct PatternParser<'a> {
    src: &'a [u8],
    pos: usize,
    base_case: CaseMode,
    case_mode: CaseMode,
    approx_errors: u8,
    capture_groups: bool,
    next_capture_slot: u16,
    opts: PatternOpts,
    env: PatternEnv<'a>,
    flags: PatternCompileFlags,
    last_rparen: Option<usize>,
    depth: usize,
    failed_open: Vec<bool>,
}

enum ParsedGlobFlag {
    Node(GlobNode),
    SetApprox(u8),
}

impl PatternParser<'_> {
    #[inline]
    const fn is_disabled(&self, bit: u16) -> bool {
        (self.flags.disabled_mask & bit) != 0
    }

    #[inline]
    const fn allow_pipe(&self, in_group: bool) -> bool {
        in_group || !self.opts.sh_glob
    }

    fn peek(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }

    fn literal_byte(&self, byte: u8) -> GlobNode {
        if self.case_mode != self.base_case && byte.is_ascii_alphabetic() {
            GlobNode::LiteralCase {
                bytes: SmallBytes::from_slice(&[byte]),
                mode: self.case_mode,
            }
        } else {
            GlobNode::Literal(SmallBytes::from_slice(&[byte]))
        }
    }

    fn parse_alt(&mut self, in_group: bool) -> GlobNode {
        let saved_case = self.case_mode;
        let saved_approx = self.approx_errors;
        let saved_capture = self.capture_groups;
        let first = self.parse_exclude(in_group);
        let mut branches = vec![first];
        while self.allow_pipe(in_group) && self.peek() == Some(b'|') {
            self.pos += 1;
            self.case_mode = saved_case;
            self.approx_errors = saved_approx;
            self.capture_groups = saved_capture;
            branches.push(self.parse_exclude(in_group));
        }
        if branches.len() == 1 {
            branches.pop().expect("len == 1")
        } else {
            self.case_mode = saved_case;
            self.approx_errors = saved_approx;
            self.capture_groups = saved_capture;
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
        let saved_approx = self.approx_errors;
        while self.is_exclude_tilde(in_group) {
            self.pos += 1;
            // `(#aN)` does not cross `~`; `(#i)`/`(#l)` do cross `~` in Zsh.
            self.approx_errors = 0;
            excludes.push(self.parse_seq(in_group));
        }
        self.approx_errors = saved_approx;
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
        let mut out_nodes = Vec::new();
        let mut cur_nodes = Vec::new();
        let mut active_approx: Option<u8> = None;

        let flush_segment =
            |out: &mut Vec<GlobNode>, cur: &mut Vec<GlobNode>, approx: Option<u8>| {
                if cur.is_empty() {
                    return;
                }
                let seg = if cur.len() == 1 {
                    cur.pop().expect("len == 1")
                } else {
                    GlobNode::Seq(std::mem::take(cur))
                };
                match approx {
                    Some(n) if n > 0 => out.push(GlobNode::Approx {
                        max_errors: n,
                        inner: Box::new(seg),
                    }),
                    _ => out.push(seg),
                }
            };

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
                    cur_nodes.push(GlobNode::Negate(Box::new(rest)));
                    break;
                }
                cur_nodes.push(self.literal_byte(b'^'));
                continue;
            }
            match self.parse_atom_or_flag() {
                ParsedGlobFlag::SetApprox(n) => {
                    flush_segment(&mut out_nodes, &mut cur_nodes, active_approx);
                    active_approx = Some(n);
                    self.approx_errors = n;
                }
                ParsedGlobFlag::Node(atom) => {
                    let node = self.apply_postfix_repeat(atom);
                    cur_nodes.push(node);
                }
            }
        }
        flush_segment(&mut out_nodes, &mut cur_nodes, active_approx);
        GlobNode::Seq(out_nodes)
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
        if !self.opts.sh_glob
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

    fn parse_atom_or_flag(&mut self) -> ParsedGlobFlag {
        let b = self.src[self.pos];
        if self.opts.ksh_glob
            && self.opts.extended_glob
            && b == b'@'
            && !self.is_disabled(pattern_disable::KSH_AT)
            && self.src.get(self.pos + 1) == Some(&b'(')
            && self.src.get(self.pos + 2) == Some(&b'#')
        {
            let saved = self.pos;
            self.pos += 1;
            if let Some((flag, next_pos)) = self.try_parse_glob_flags() {
                self.pos = next_pos;
                return flag;
            }
            self.pos = saved;
        }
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
                let ksh_ok = !self.opts.sh_glob
                    || ksh_patscan(self.src, open_pos, self.flags.pathname).is_some();
                if ksh_ok {
                    self.pos += 2;
                    if let Some(inner) = self.parse_group_until_close(open_pos) {
                        let kind = match b {
                            b'?' => ExtGlobKind::ZeroOrOne,
                            b'*' => ExtGlobKind::ZeroOrMore,
                            b'+' => ExtGlobKind::OneOrMore,
                            b'@' => ExtGlobKind::ExactlyOne,
                            _ => ExtGlobKind::Not,
                        };
                        return ParsedGlobFlag::Node(wrap_extglob(kind, inner));
                    }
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
                ParsedGlobFlag::Node(self.literal_byte(lit))
            }
            b'*' if !self.is_disabled(pattern_disable::STAR) => {
                self.pos += 1;
                ParsedGlobFlag::Node(GlobNode::Star)
            }
            b'?' if !self.is_disabled(pattern_disable::QMARK) => {
                self.pos += 1;
                ParsedGlobFlag::Node(GlobNode::AnyByte)
            }
            b'[' if !self.is_disabled(pattern_disable::BRACKET) => {
                if let Some((node, next_pos)) = parse_bracket(
                    self.src,
                    self.pos + 1,
                    self.case_mode,
                    self.env,
                    self.opts.sh_glob,
                    self.flags.pathname,
                ) {
                    self.pos = next_pos;
                    ParsedGlobFlag::Node(node)
                } else {
                    self.pos += 1;
                    ParsedGlobFlag::Node(self.literal_byte(b'['))
                }
            }
            b'(' if !self.opts.sh_glob && !self.is_disabled(pattern_disable::PAREN) => {
                if self.opts.extended_glob
                    && self.src.get(self.pos + 1) == Some(&b'#')
                    && let Some((flag, next_pos)) = self.try_parse_glob_flags()
                {
                    self.pos = next_pos;
                    return flag;
                }
                let saved = self.pos;
                let saved_slot = self.next_capture_slot;
                let cap_slot = if self.capture_groups && self.opts.extended_glob {
                    let slot = self.next_capture_slot;
                    self.next_capture_slot = self.next_capture_slot.saturating_add(1);
                    Some(slot)
                } else {
                    None
                };
                self.pos += 1;
                if let Some(inner) = self.parse_group_until_close(saved) {
                    let node = match cap_slot {
                        Some(slot) => GlobNode::Capture {
                            slot,
                            inner: Box::new(inner),
                        },
                        None => inner,
                    };
                    ParsedGlobFlag::Node(node)
                } else {
                    self.next_capture_slot = saved_slot;
                    self.pos = saved + 1;
                    ParsedGlobFlag::Node(self.literal_byte(b'('))
                }
            }
            b'<' if !self.opts.sh_glob && !self.is_disabled(pattern_disable::LT) => {
                if let Some((start, end, next_pos)) = parse_numeric_range(self.src, self.pos + 1) {
                    self.pos = next_pos;
                    ParsedGlobFlag::Node(GlobNode::NumericRange { start, end })
                } else {
                    self.pos += 1;
                    ParsedGlobFlag::Node(self.literal_byte(b'<'))
                }
            }
            _ => {
                self.pos += 1;
                ParsedGlobFlag::Node(self.literal_byte(b))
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
        let saved_case = self.case_mode;
        let saved_approx = self.approx_errors;
        let saved_capture = self.capture_groups;
        self.depth += 1;
        let node = self.parse_alt(true);
        self.depth -= 1;
        if self.peek() == Some(b')') {
            self.pos += 1;
            self.case_mode = saved_case;
            self.approx_errors = saved_approx;
            self.capture_groups = saved_capture;
            Some(node)
        } else {
            self.case_mode = saved_case;
            self.approx_errors = saved_approx;
            self.capture_groups = saved_capture;
            if self.failed_open.is_empty() {
                self.failed_open.resize(self.src.len(), false);
            }
            if let Some(slot) = self.failed_open.get_mut(open_pos) {
                *slot = true;
            }
            None
        }
    }

    fn try_parse_glob_flags(&mut self) -> Option<(ParsedGlobFlag, usize)> {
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
            return Some((ParsedGlobFlag::Node(GlobNode::Seq(Vec::new())), i));
        }
        let mut anchor: Option<GlobNode> = None;
        let mut next_case = self.case_mode;
        let mut next_approx: Option<u8> = None;
        let mut next_capture = self.capture_groups;
        let mut j = 0usize;
        while j < body.len() {
            match body[j] {
                b'i' => {
                    next_case = CaseMode::Insensitive;
                    j += 1;
                }
                b'I' => {
                    next_case = CaseMode::Sensitive;
                    j += 1;
                }
                b'l' => {
                    next_case = CaseMode::LowerMatchesUpper;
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
                b'b' => {
                    next_capture = true;
                    j += 1;
                }
                b'B' => {
                    next_capture = false;
                    j += 1;
                }
                b'm' | b'M' | b'L' | b'u' | b'U' | b'X' => j += 1,
                b'a' => {
                    j += 1;
                    let num_start = j;
                    while j < body.len() && body[j].is_ascii_digit() {
                        j += 1;
                    }
                    let n = if j > num_start {
                        std::str::from_utf8(&body[num_start..j])
                            .ok()
                            .and_then(|s| s.parse::<u8>().ok())
                            .unwrap_or(u8::MAX)
                    } else {
                        0
                    };
                    next_approx = Some(n);
                }
                b'c' => {
                    // Misplaced `(#c...)` without a preceding atom is a bad pattern in Zsh.
                    return Some((ParsedGlobFlag::Node(GlobNode::NeverMatch), i));
                }
                _ => return None,
            }
        }
        self.case_mode = next_case;
        self.capture_groups = next_capture;
        if let Some(n) = next_approx {
            Some((ParsedGlobFlag::SetApprox(n), i))
        } else {
            Some((
                ParsedGlobFlag::Node(anchor.unwrap_or_else(|| GlobNode::Seq(Vec::new()))),
                i,
            ))
        }
    }
}

/// Parses a range such as `1-9>` at `i`, after its `<`.
///
/// Returns its bounds, if it has them, and the position after the `>`.
#[must_use]
pub fn parse_numeric_range(src: &[u8], mut i: usize) -> Option<(Option<u64>, Option<u64>, usize)> {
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
