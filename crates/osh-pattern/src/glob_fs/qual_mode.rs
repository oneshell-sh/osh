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

pub(super) fn parse_glob_modifier(bytes: &[u8], pos: &mut usize) -> Option<GlobPathMod> {
    let m = *bytes.get(*pos)?;
    *pos += 1;
    match m {
        b'h' => {
            let start = *pos;
            while bytes.get(*pos).is_some_and(u8::is_ascii_digit) {
                *pos += 1;
            }
            if *pos > start
                && let Ok(n) = std::str::from_utf8(&bytes[start..*pos])
                    .unwrap_or("0")
                    .parse::<u32>()
                && n > 0
            {
                return Some(GlobPathMod::HeadN(n));
            }
            Some(GlobPathMod::Head)
        }
        b't' => {
            let start = *pos;
            while bytes.get(*pos).is_some_and(u8::is_ascii_digit) {
                *pos += 1;
            }
            if *pos > start
                && let Ok(n) = std::str::from_utf8(&bytes[start..*pos])
                    .unwrap_or("0")
                    .parse::<u32>()
                && n > 0
            {
                return Some(GlobPathMod::TailN(n));
            }
            Some(GlobPathMod::Tail)
        }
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
            let global = if m == b'g' {
                if bytes.get(*pos) != Some(&b's') {
                    return None;
                }
                *pos += 1;
                true
            } else {
                false
            };
            let delim = *bytes.get(*pos)?;
            *pos += 1;
            let p_start = *pos;
            while *pos < bytes.len() && bytes[*pos] != delim {
                if bytes[*pos] == b'\\' && *pos + 1 < bytes.len() {
                    *pos += 2;
                } else {
                    *pos += 1;
                }
            }
            if *pos >= bytes.len() {
                return None;
            }
            let pat = unescape_glob_arg(&bytes[p_start..*pos]);
            *pos += 1;
            let r_start = *pos;
            while *pos < bytes.len() && bytes[*pos] != delim {
                if bytes[*pos] == b'\\' && *pos + 1 < bytes.len() {
                    *pos += 2;
                } else {
                    *pos += 1;
                }
            }
            let rep = unescape_glob_arg(&bytes[r_start..*pos]);
            if *pos < bytes.len() && bytes[*pos] == delim {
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
        .map(|mut path| {
            for m in modifiers {
                path = apply_one_glob_mod(path, m);
            }
            path
        })
        .collect()
}

fn apply_one_glob_mod(path: SmallBytes, m: &GlobPathMod) -> SmallBytes {
    let b = path.as_bytes();
    match m {
        GlobPathMod::Tail => {
            let trimmed = trim_slashes(b);
            match trimmed.iter().rposition(|&c| c == b'/') {
                Some(pos) => SmallBytes::from_slice(&trimmed[pos + 1..]),
                None => SmallBytes::from_slice(trimmed),
            }
        }
        GlobPathMod::TailN(n) => {
            let trimmed = trim_slashes(b);
            if trimmed.is_empty() {
                return path;
            }
            let is_abs = trimmed[0] == b'/';
            let parts: Vec<&[u8]> = trimmed
                .split(|&c| c == b'/')
                .filter(|p| !p.is_empty())
                .collect();
            let keep = *n as usize;
            if keep >= parts.len() + usize::from(is_abs) || (keep > parts.len() && is_abs) {
                return SmallBytes::from_slice(trimmed);
            }
            let start = parts.len().saturating_sub(keep);
            SmallBytes::from(parts[start..].join(&b'/'))
        }
        GlobPathMod::Head => {
            let trimmed = trim_slashes(b);
            match trimmed.iter().rposition(|&c| c == b'/') {
                Some(0) => SmallBytes::from_slice(b"/"),
                Some(pos) => SmallBytes::from_slice(&trimmed[..pos]),
                None => SmallBytes::from_slice(b"."),
            }
        }
        GlobPathMod::HeadN(n) => {
            let trimmed = trim_slashes(b);
            if trimmed.is_empty() {
                return path;
            }
            let is_abs = trimmed[0] == b'/';
            let mut parts: Vec<&[u8]> = trimmed
                .split(|&c| c == b'/')
                .filter(|p| !p.is_empty())
                .collect();
            let total = parts.len() + usize::from(is_abs);
            let keep = (*n as usize).min(total);
            if is_abs {
                if keep <= 1 {
                    return SmallBytes::from_slice(b"/");
                }
                parts.truncate(keep - 1);
                let mut out = Vec::new();
                for p in parts {
                    out.push(b'/');
                    out.extend_from_slice(p);
                }
                SmallBytes::from(out)
            } else {
                parts.truncate(keep);
                SmallBytes::from(parts.join(&b'/'))
            }
        }
        GlobPathMod::Root => {
            let base_start = b.iter().rposition(|&c| c == b'/').map_or(0, |p| p + 1);
            match b[base_start..].iter().rposition(|&c| c == b'.') {
                Some(dot) if dot > 0 => SmallBytes::from_slice(&b[..base_start + dot]),
                _ => path,
            }
        }
        GlobPathMod::Ext => {
            let base_start = b.iter().rposition(|&c| c == b'/').map_or(0, |p| p + 1);
            match b[base_start..].iter().rposition(|&c| c == b'.') {
                Some(dot) if dot > 0 => SmallBytes::from_slice(&b[base_start + dot + 1..]),
                _ => SmallBytes::empty(),
            }
        }
        GlobPathMod::Lower => SmallBytes::from(b.to_ascii_lowercase()),
        GlobPathMod::Upper => SmallBytes::from(b.to_ascii_uppercase()),
        GlobPathMod::Subst { pat, rep, global } => {
            if pat.is_empty() {
                return path;
            }
            let mut out = Vec::with_capacity(b.len());
            let mut i = 0usize;
            let mut done = false;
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

fn trim_slashes(bytes: &[u8]) -> &[u8] {
    let mut end = bytes.len();
    while end > 1 && bytes[end - 1] == b'/' {
        end -= 1;
    }
    &bytes[..end]
}

/// Compares two byte slices numerically on embedded ASCII digit runs (`NUMERIC_GLOB_SORT`).
pub(super) fn natural_cmp_bytes(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
    let mut ia = 0usize;
    let mut ib = 0usize;
    while ia < a.len() && ib < b.len() {
        if a[ia].is_ascii_digit() && b[ib].is_ascii_digit() {
            let sa = ia;
            while ia < a.len() && a[ia].is_ascii_digit() {
                ia += 1;
            }
            let sb = ib;
            while ib < b.len() && b[ib].is_ascii_digit() {
                ib += 1;
            }
            let na = std::str::from_utf8(&a[sa..ia])
                .ok()
                .and_then(|s| s.parse::<u128>().ok())
                .unwrap_or(0);
            let nb = std::str::from_utf8(&b[sb..ib])
                .ok()
                .and_then(|s| s.parse::<u128>().ok())
                .unwrap_or(0);
            let ord = na.cmp(&nb);
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        } else {
            let ord = a[ia].cmp(&b[ib]);
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
            ia += 1;
            ib += 1;
        }
    }
    a.len().cmp(&b.len())
}
