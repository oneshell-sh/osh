//! Zsh glob qualifier mode-spec (`f:g+w:`, `f+020`), delimited-arg, and path-modifier helpers.

use std::cmp::Ordering;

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
    clauses.iter().all(|c| match c.op {
        ModeOp::Plus => (perms & c.bits) == c.bits,
        ModeOp::Minus => (perms & c.bits) == 0,
        ModeOp::Equal => (perms & c.mask) == c.bits,
    })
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
    parse_symbolic_mode_spec(parse_delimited_arg(bytes, pos)?)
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
        let mut mask = 0u32;
        while let Some(&b) = part.get(idx) {
            mask |= match b {
                b'u' => 0o4700,
                b'g' => 0o2070,
                b'o' => 0o1007,
                b'a' => 0o7777,
                _ => break,
            };
            idx += 1;
        }
        if mask == 0 {
            mask = 0o7777;
        }
        let op = match *part.get(idx)? {
            b'+' => ModeOp::Plus,
            b'-' => ModeOp::Minus,
            b'=' => ModeOp::Equal,
            _ => return None,
        };
        idx += 1;
        let mut bits = 0u32;
        for &ch in &part[idx..] {
            bits |= match ch {
                b'r' => 0o0444 & mask,
                b'w' => 0o0222 & mask,
                b'x' => 0o0111 & mask,
                b's' => 0o6000 & mask,
                b't' => 0o1000,
                _ => return None,
            };
        }
        clauses.push(ModeClause { mask, op, bits });
    }
    Some(clauses)
}

pub(super) fn parse_delimited_arg<'a>(bytes: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    let (open, delim_quoted) = if bytes.get(*pos) == Some(&b'\\') {
        let ch = *bytes.get(*pos + 1)?;
        *pos += 2;
        (ch, true)
    } else {
        let ch = *bytes.get(*pos)?;
        *pos += 1;
        (ch, false)
    };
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
    let start = *pos;
    let mut i = start;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            if delim_quoted && bytes[i + 1] == close {
                *pos = i + 2;
                return Some(&bytes[start..i]);
            }
            i += 2;
            continue;
        }
        if !delim_quoted && bytes[i] == close {
            *pos = i + 1;
            return Some(&bytes[start..i]);
        }
        i += 1;
    }
    None
}

#[derive(Clone, Debug)]
pub(super) enum GlobPathMod {
    Head,
    HeadN(u32),
    Tail,
    TailN(u32),
    Root,
    Ext,
    Lower,
    Upper,
    Subst {
        pat: Vec<u8>,
        rep: Vec<u8>,
        global: bool,
    },
}

pub(super) fn unescape_glob_arg(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        if raw[i] == b'\\' && i + 1 < raw.len() {
            out.push(raw[i + 1]);
            i += 2;
        } else {
            out.push(raw[i]);
            i += 1;
        }
    }
    out
}

fn read_pos_u32(bytes: &[u8], pos: &mut usize) -> Option<u32> {
    let start = *pos;
    while bytes.get(*pos).is_some_and(u8::is_ascii_digit) {
        *pos += 1;
    }
    (*pos > start)
        .then(|| {
            std::str::from_utf8(&bytes[start..*pos])
                .ok()
                .and_then(|s| s.parse::<u32>().ok())
                .filter(|&n| n > 0)
        })
        .flatten()
}

fn scan_escaped_until(bytes: &[u8], pos: &mut usize, delim: u8) -> Vec<u8> {
    let start = *pos;
    while *pos < bytes.len() && bytes[*pos] != delim {
        *pos += if bytes[*pos] == b'\\' && *pos + 1 < bytes.len() {
            2
        } else {
            1
        };
    }
    unescape_glob_arg(&bytes[start..*pos])
}

pub(super) fn parse_glob_modifier(bytes: &[u8], pos: &mut usize) -> Option<GlobPathMod> {
    let m = *bytes.get(*pos)?;
    *pos += 1;
    match m {
        b'h' => Some(read_pos_u32(bytes, pos).map_or(GlobPathMod::Head, GlobPathMod::HeadN)),
        b't' => Some(read_pos_u32(bytes, pos).map_or(GlobPathMod::Tail, GlobPathMod::TailN)),
        b'r' => Some(GlobPathMod::Root),
        b'e' => Some(GlobPathMod::Ext),
        b'l' => Some(GlobPathMod::Lower),
        b'u' => Some(GlobPathMod::Upper),
        b'A' | b'P' | b'a' | b'q' | b'Q' => Some(GlobPathMod::Subst {
            pat: Vec::new(),
            rep: Vec::new(),
            global: false,
        }),
        b's' | b'g' => {
            let global = m == b'g';
            if global {
                if bytes.get(*pos) != Some(&b's') {
                    return None;
                }
                *pos += 1;
            }
            let delim = *bytes.get(*pos)?;
            *pos += 1;
            let pat = scan_escaped_until(bytes, pos, delim);
            if *pos >= bytes.len() {
                return None;
            }
            *pos += 1;
            let rep = scan_escaped_until(bytes, pos, delim);
            if bytes.get(*pos) == Some(&delim) {
                *pos += 1;
            }
            Some(GlobPathMod::Subst { pat, rep, global })
        }
        _ => None,
    }
}

pub(super) fn apply_path_modifiers(
    matches: Vec<SmallBytes>,
    modifiers: &[GlobPathMod],
) -> Vec<SmallBytes> {
    if modifiers.is_empty() {
        return matches;
    }
    matches
        .into_iter()
        .map(|p| modifiers.iter().fold(p, apply_one_glob_mod))
        .collect()
}

fn trim_slashes(s: &[u8]) -> &[u8] {
    let mut end = s.len();
    while end > 1 && s[end - 1] == b'/' {
        end -= 1;
    }
    &s[..end]
}

fn apply_one_glob_mod(path: SmallBytes, m: &GlobPathMod) -> SmallBytes {
    let b = path.as_bytes();
    let split_ext = |s: &[u8]| {
        let base = s.iter().rposition(|&c| c == b'/').map_or(0, |p| p + 1);
        s[base..]
            .iter()
            .rposition(|&c| c == b'.')
            .filter(|&dot| dot > 0)
            .map(|dot| base + dot)
    };
    match m {
        GlobPathMod::Tail => {
            let t = trim_slashes(b);
            SmallBytes::from_slice(
                t.iter()
                    .rposition(|&c| c == b'/')
                    .map_or(t, |p| &t[p + 1..]),
            )
        }
        GlobPathMod::Head => {
            let t = trim_slashes(b);
            match t.iter().rposition(|&c| c == b'/') {
                Some(0) => SmallBytes::from_slice(b"/"),
                Some(pos) => SmallBytes::from_slice(&t[..pos]),
                None => SmallBytes::from_slice(b"."),
            }
        }
        GlobPathMod::TailN(n) => {
            let t = trim_slashes(b);
            if t.is_empty() {
                return path;
            }
            let is_abs = t[0] == b'/';
            let parts: Vec<&[u8]> = t.split(|&c| c == b'/').filter(|p| !p.is_empty()).collect();
            let keep = *n as usize;
            if keep >= parts.len() + usize::from(is_abs) || (keep > parts.len() && is_abs) {
                return SmallBytes::from_slice(t);
            }
            SmallBytes::from(parts[parts.len().saturating_sub(keep)..].join(&b'/'))
        }
        GlobPathMod::HeadN(n) => {
            let t = trim_slashes(b);
            if t.is_empty() {
                return path;
            }
            let is_abs = t[0] == b'/';
            let mut parts: Vec<&[u8]> = t.split(|&c| c == b'/').filter(|p| !p.is_empty()).collect();
            let keep = (*n as usize).min(parts.len() + usize::from(is_abs));
            if is_abs {
                if keep <= 1 {
                    return SmallBytes::from_slice(b"/");
                }
                parts.truncate(keep - 1);
                let mut out = vec![b'/'];
                out.extend_from_slice(&parts.join(&b'/'));
                SmallBytes::from(out)
            } else {
                parts.truncate(keep);
                SmallBytes::from(parts.join(&b'/'))
            }
        }
        GlobPathMod::Root => match split_ext(b) {
            Some(dot) => SmallBytes::from_slice(&b[..dot]),
            None => path,
        },
        GlobPathMod::Ext => split_ext(b).map_or_else(SmallBytes::empty, |dot| {
            SmallBytes::from_slice(&b[dot + 1..])
        }),
        GlobPathMod::Lower => SmallBytes::from(b.to_ascii_lowercase()),
        GlobPathMod::Upper => SmallBytes::from(b.to_ascii_uppercase()),
        GlobPathMod::Subst { pat, rep, global } => {
            if pat.is_empty() {
                return path;
            }
            let (mut out, mut i, mut done) = (Vec::with_capacity(b.len()), 0usize, false);
            while i < b.len() {
                if (!done || *global) && b[i..].starts_with(pat) {
                    out.extend_from_slice(rep);
                    i += pat.len();
                    done = true;
                } else {
                    out.push(b[i]);
                    i += 1;
                }
            }
            SmallBytes::from(out)
        }
    }
}

/// Compares two byte slices numerically on embedded ASCII digit runs (`NUMERIC_GLOB_SORT`).
pub(super) fn natural_cmp_bytes(a: &[u8], b: &[u8]) -> Ordering {
    let (mut ia, mut ib) = (0usize, 0usize);
    while ia < a.len() && ib < b.len() {
        if a[ia].is_ascii_digit() && b[ib].is_ascii_digit() {
            let (sa, sb) = (ia, ib);
            while ia < a.len() && a[ia].is_ascii_digit() {
                ia += 1;
            }
            while ib < b.len() && b[ib].is_ascii_digit() {
                ib += 1;
            }
            let parse = |s: &[u8]| {
                std::str::from_utf8(s)
                    .ok()
                    .and_then(|t| t.parse::<u128>().ok())
                    .unwrap_or(0)
            };
            let ord = parse(&a[sa..ia]).cmp(&parse(&b[sb..ib]));
            if ord != Ordering::Equal {
                return ord;
            }
        } else {
            let ord = a[ia].cmp(&b[ib]);
            if ord != Ordering::Equal {
                return ord;
            }
            ia += 1;
            ib += 1;
        }
    }
    a.len().cmp(&b.len())
}
