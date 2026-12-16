//! Zsh glob qualifier mode-spec (`f:g+w:`, `f+020`), delimited-arg, and path-modifier helpers.

use osh_core::SmallBytes;

#[derive(Clone, Copy, Debug)]
pub(super) enum ModeOp {
    Plus,
    Minus,
    Equal,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ModeClause {
    pub(super) mask: u32,
    pub(super) op: ModeOp,
    pub(super) bits: u32,
}

pub(super) fn eval_mode_clauses(mode: u32, clauses: &[ModeClause]) -> bool {
    let perms = mode & 0o7777;
    for clause in clauses {
        let matched = match clause.op {
            ModeOp::Plus => (perms & clause.bits) == clause.bits,
            ModeOp::Minus => (perms & clause.bits) == 0,
            ModeOp::Equal => (perms & clause.mask) == clause.bits,
        };
        if !matched {
            return false;
        }
    }
    true
}

pub(super) fn parse_f_qualifier_arg(bytes: &[u8], pos: &mut usize) -> Option<Vec<ModeClause>> {
    let first = *bytes.get(*pos)?;
    if matches!(first, b'+' | b'-' | b'=') || (b'0'..=b'7').contains(&first) {
        let op = match first {
            b'+' => {
                *pos += 1;
                ModeOp::Plus
            }
            b'-' => {
                *pos += 1;
                ModeOp::Minus
            }
            b'=' => {
                *pos += 1;
                ModeOp::Equal
            }
            _ => ModeOp::Equal,
        };
        let start = *pos;
        while bytes.get(*pos).is_some_and(|&c| (b'0'..=b'7').contains(&c)) {
            *pos += 1;
        }
        if *pos == start {
            return None;
        }
        let bits = u32::from_str_radix(std::str::from_utf8(&bytes[start..*pos]).ok()?, 8).ok()?;
        return Some(vec![ModeClause {
            mask: 0o7777,
            op,
            bits,
        }]);
    }
    let spec = parse_delimited_arg(bytes, pos)?;
    parse_symbolic_mode_spec(spec)
}

fn parse_symbolic_mode_spec(spec: &[u8]) -> Option<Vec<ModeClause>> {
    if spec.is_empty() {
        return None;
    }
    let mut clauses = Vec::new();
    for part in spec.split(|&b| b == b',') {
        if part.is_empty() {
            return None;
        }
        if part.iter().all(|&b| (b'0'..=b'7').contains(&b)) {
            let bits = u32::from_str_radix(std::str::from_utf8(part).ok()?, 8).ok()?;
            clauses.push(ModeClause {
                mask: 0o7777,
                op: ModeOp::Equal,
                bits,
            });
            continue;
        }
        let mut idx = 0usize;
        let (mut who_u, mut who_g, mut who_o) = (false, false, false);
        while idx < part.len() {
            match part[idx] {
                b'u' => who_u = true,
                b'g' => who_g = true,
                b'o' => who_o = true,
                b'a' => (who_u, who_g, who_o) = (true, true, true),
                _ => break,
            }
            idx += 1;
        }
        if !who_u && !who_g && !who_o {
            (who_u, who_g, who_o) = (true, true, true);
        }
        let op = match *part.get(idx)? {
            b'+' => ModeOp::Plus,
            b'-' => ModeOp::Minus,
            b'=' => ModeOp::Equal,
            _ => return None,
        };
        idx += 1;
        let mut mask = 0u32;
        if who_u {
            mask |= 0o4700;
        }
        if who_g {
            mask |= 0o2070;
        }
        if who_o {
            mask |= 0o1007;
        }
        let mut bits = 0u32;
        while idx < part.len() {
            match part[idx] {
                b'r' => {
                    if who_u {
                        bits |= 0o400;
                    }
                    if who_g {
                        bits |= 0o040;
                    }
                    if who_o {
                        bits |= 0o004;
                    }
                }
                b'w' => {
                    if who_u {
                        bits |= 0o200;
                    }
                    if who_g {
                        bits |= 0o020;
                    }
                    if who_o {
                        bits |= 0o002;
                    }
                }
                b'x' => {
                    if who_u {
                        bits |= 0o100;
                    }
                    if who_g {
                        bits |= 0o010;
                    }
                    if who_o {
                        bits |= 0o001;
                    }
                }
                b's' => {
                    if who_u {
                        bits |= 0o4000;
                    }
                    if who_g {
                        bits |= 0o2000;
                    }
                }
                b't' => bits |= 0o1000,
                _ => return None,
            }
            idx += 1;
        }
        clauses.push(ModeClause { mask, op, bits });
    }
    Some(clauses)
}

pub(super) fn parse_delimited_arg<'a>(bytes: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    let open = *bytes.get(*pos)?;
    if open.is_ascii_alphanumeric() {
        return None;
    }
    let close = match open {
        b'[' => b']',
        b'{' => b'}',
        b'<' => b'>',
        b'(' => b')',
        other => other,
    };
    *pos += 1;
    let start = *pos;
    while *pos < bytes.len() && bytes[*pos] != close {
        *pos += 1;
    }
    if *pos >= bytes.len() {
        return None;
    }
    let arg = &bytes[start..*pos];
    *pos += 1;
    Some(arg)
}

pub(super) fn apply_path_modifiers(matches: Vec<SmallBytes>, modifiers: &[u8]) -> Vec<SmallBytes> {
    if modifiers.is_empty() {
        return matches;
    }
    matches
        .into_iter()
        .map(|mut path| {
            for &m in modifiers {
                let b = path.as_bytes();
                let next = match m {
                    b't' => {
                        let trimmed = b.strip_suffix(b"/").unwrap_or(b);
                        match trimmed.iter().rposition(|&c| c == b'/') {
                            Some(pos) => &trimmed[pos + 1..],
                            None => trimmed,
                        }
                    }
                    b'h' => {
                        let trimmed = b.strip_suffix(b"/").unwrap_or(b);
                        match trimmed.iter().rposition(|&c| c == b'/') {
                            Some(0) => b"/",
                            Some(pos) => &trimmed[..pos],
                            None => b".",
                        }
                    }
                    b'r' => {
                        let base_start = b.iter().rposition(|&c| c == b'/').map_or(0, |p| p + 1);
                        match b[base_start..].iter().rposition(|&c| c == b'.') {
                            Some(dot) if dot > 0 => &b[..base_start + dot],
                            _ => b,
                        }
                    }
                    b'e' => {
                        let base_start = b.iter().rposition(|&c| c == b'/').map_or(0, |p| p + 1);
                        match b[base_start..].iter().rposition(|&c| c == b'.') {
                            Some(dot) if dot > 0 => &b[base_start + dot + 1..],
                            _ => b"",
                        }
                    }
                    _ => b,
                };
                path = SmallBytes::from_slice(next);
            }
            path
        })
        .collect()
}
