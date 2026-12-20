//! Zsh history modifier engine (`:s/old/new/`, `:gs`, `:&`, `:h[N]`, `:t[N]`, `:P`, `:r`, `:e`,
//! `:l`, `:u`) shared across ZLE and non-ZLE interactive bang-history expansion.

use std::path::{Component, Path, PathBuf};

use osh_core::SmallBytes;
use osh_state::HistoryStore;

use crate::history_expand::HistoryExpandError;

/// Applies a single Zsh modifier starting at `input[pos]` (right after `:`) to `words`.
///
/// Returns `Ok(Some(next_pos))` when a recognized modifier was consumed, `Ok(None)` when
/// `input[pos..]` is not a history modifier, or `Err` on modifier failure.
pub(crate) fn apply_modifier(
    history: &mut HistoryStore,
    cwd: &Path,
    words: &mut [Vec<u8>],
    input: &[u8],
    mut i: usize,
) -> Result<Option<usize>, HistoryExpandError> {
    let mut global = false;
    if input.get(i) == Some(&b'g') {
        global = true;
        i += 1;
    }
    let Some(&op) = input.get(i) else {
        return Ok(None);
    };
    i += 1;

    match op {
        b's' => {
            let Some(&delim) = input.get(i) else {
                return Err(mod_err("missing substitution delimiter"));
            };
            i += 1;
            let (lhs, next_i) = read_subst_part(input, i, delim);
            i = next_i;
            let (rhs, next_i) = read_subst_part(input, i, delim);
            i = next_i;
            let (eff_lhs, eff_rhs) = if lhs.is_empty() {
                let Some((prev_l, _)) = history.last_subst() else {
                    return Err(mod_err("no previous substitution"));
                };
                (prev_l.to_vec(), rhs)
            } else {
                (lhs, rhs)
            };
            history.set_last_subst(
                SmallBytes::from_slice(&eff_lhs),
                SmallBytes::from_slice(&eff_rhs),
            );
            apply_subst_to_words(words, &eff_lhs, &eff_rhs, global)?;
            Ok(Some(i))
        }
        b'&' => {
            let Some((lhs, rhs)) = history.last_subst() else {
                return Err(mod_err("no previous substitution"));
            };
            let (l, r) = (lhs.to_vec(), rhs.to_vec());
            apply_subst_to_words(words, &l, &r, global)?;
            Ok(Some(i))
        }
        b'h' => {
            let count = parse_opt_count(input, &mut i);
            for w in words.iter_mut() {
                *w = mod_head(w, count);
            }
            Ok(Some(i))
        }
        b't' => {
            let count = parse_opt_count(input, &mut i);
            for w in words.iter_mut() {
                *w = mod_tail(w, count);
            }
            Ok(Some(i))
        }
        b'P' => {
            for w in words.iter_mut() {
                *w = mod_realpath(w, cwd);
            }
            Ok(Some(i))
        }
        b'r' => {
            for w in words.iter_mut() {
                if let Some(dot) = w.iter().rposition(|&b| b == b'.')
                    && w[dot..].iter().all(|&b| b != b'/')
                    && dot > 0
                {
                    w.truncate(dot);
                }
            }
            Ok(Some(i))
        }
        b'e' => {
            for w in words.iter_mut() {
                if let Some(dot) = w.iter().rposition(|&b| b == b'.')
                    && w[dot..].iter().all(|&b| b != b'/')
                {
                    *w = w[dot + 1..].to_vec();
                } else {
                    w.clear();
                }
            }
            Ok(Some(i))
        }
        b'l' => {
            for w in words.iter_mut() {
                w.make_ascii_lowercase();
            }
            Ok(Some(i))
        }
        b'u' => {
            for w in words.iter_mut() {
                w.make_ascii_uppercase();
            }
            Ok(Some(i))
        }
        _ => Ok(None),
    }
}

fn mod_err(msg: impl Into<String>) -> HistoryExpandError {
    HistoryExpandError {
        message: msg.into(),
    }
}

fn read_subst_part(input: &[u8], mut i: usize, delim: u8) -> (Vec<u8>, usize) {
    let mut part = Vec::new();
    while i < input.len() {
        let b = input[i];
        if b == delim {
            return (part, i + 1);
        }
        if b == b'\n' {
            return (part, i);
        }
        if b == b'\\' && i + 1 < input.len() {
            part.push(input[i + 1]);
            i += 2;
            continue;
        }
        part.push(b);
        i += 1;
    }
    (part, i)
}

fn expand_subst_rhs(rhs: &[u8], matched: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rhs.len());
    let mut i = 0usize;
    while i < rhs.len() {
        let b = rhs[i];
        if b == b'\\' && i + 1 < rhs.len() {
            out.push(rhs[i + 1]);
            i += 2;
            continue;
        }
        if b == b'&' {
            out.extend_from_slice(matched);
            i += 1;
            continue;
        }
        out.push(b);
        i += 1;
    }
    out
}

fn apply_subst_to_words(
    words: &mut [Vec<u8>],
    lhs: &[u8],
    rhs: &[u8],
    global: bool,
) -> Result<(), HistoryExpandError> {
    if lhs.is_empty() {
        return Err(mod_err("substitution failed"));
    }
    let expanded_rhs = expand_subst_rhs(rhs, lhs);
    let mut any_replaced = false;
    for w in words.iter_mut() {
        if global {
            let mut next = Vec::with_capacity(w.len());
            let mut pos = 0usize;
            while pos < w.len() {
                if w[pos..].starts_with(lhs) {
                    next.extend_from_slice(&expanded_rhs);
                    pos += lhs.len();
                    any_replaced = true;
                } else {
                    next.push(w[pos]);
                    pos += 1;
                }
            }
            *w = next;
        } else if !any_replaced && let Some(idx) = w.windows(lhs.len()).position(|win| win == lhs) {
            let mut next = Vec::with_capacity(w.len() + expanded_rhs.len());
            next.extend_from_slice(&w[..idx]);
            next.extend_from_slice(&expanded_rhs);
            next.extend_from_slice(&w[idx + lhs.len()..]);
            *w = next;
            any_replaced = true;
            break;
        }
    }
    if !any_replaced {
        return Err(mod_err("modifier failed: s"));
    }
    Ok(())
}

fn parse_opt_count(input: &[u8], i: &mut usize) -> Option<usize> {
    let start = *i;
    while *i < input.len() && input[*i].is_ascii_digit() {
        *i += 1;
    }
    if *i == start {
        None
    } else {
        std::str::from_utf8(&input[start..*i]).ok()?.parse().ok()
    }
}

fn split_path_parts(bytes: &[u8]) -> (bool, Vec<&[u8]>) {
    let abs = bytes.starts_with(b"/");
    let parts: Vec<&[u8]> = bytes
        .split(|&b| b == b'/')
        .filter(|p| !p.is_empty())
        .collect();
    (abs, parts)
}

fn mod_head(word: &[u8], count: Option<usize>) -> Vec<u8> {
    let Some(n) = count else {
        if let Some(slash) = word.iter().rposition(|&b| b == b'/') {
            return if slash == 0 {
                b"/".to_vec()
            } else {
                word[..slash].to_vec()
            };
        }
        return b".".to_vec();
    };
    let (abs, parts) = split_path_parts(word);
    let total = parts.len() + usize::from(abs);
    if n == 0 {
        return Vec::new();
    }
    if n >= total {
        return word.to_vec();
    }
    let mut out = Vec::new();
    if abs {
        out.push(b'/');
        let take = n.saturating_sub(1);
        for (idx, p) in parts.iter().take(take).enumerate() {
            if idx > 0 {
                out.push(b'/');
            }
            out.extend_from_slice(p);
        }
    } else {
        for (idx, p) in parts.iter().take(n).enumerate() {
            if idx > 0 {
                out.push(b'/');
            }
            out.extend_from_slice(p);
        }
    }
    out
}

fn mod_tail(word: &[u8], count: Option<usize>) -> Vec<u8> {
    let Some(n) = count else {
        let trimmed = word.strip_suffix(b"/").unwrap_or(word);
        return match trimmed.iter().rposition(|&b| b == b'/') {
            Some(slash) => trimmed[slash + 1..].to_vec(),
            None => trimmed.to_vec(),
        };
    };
    let (abs, parts) = split_path_parts(word);
    let total = parts.len() + usize::from(abs);
    if n == 0 {
        return Vec::new();
    }
    if n >= total {
        return word.to_vec();
    }
    let start = parts.len().saturating_sub(n);
    let mut out = Vec::new();
    for (idx, p) in parts[start..].iter().enumerate() {
        if idx > 0 {
            out.push(b'/');
        }
        out.extend_from_slice(p);
    }
    out
}

fn mod_realpath(word: &[u8], cwd: &Path) -> Vec<u8> {
    let raw = String::from_utf8_lossy(word);
    let candidate = if Path::new(raw.as_ref()).is_absolute() {
        PathBuf::from(raw.as_ref())
    } else {
        cwd.join(raw.as_ref())
    };
    if let Ok(canon) = std::fs::canonicalize(&candidate) {
        return canon.to_string_lossy().into_owned().into_bytes();
    }
    let mut resolved = PathBuf::new();
    for comp in candidate.components() {
        match comp {
            Component::RootDir => resolved.push("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                let _ = resolved.pop();
            }
            Component::Normal(seg) => {
                resolved.push(seg);
                if let Ok(canon) = std::fs::canonicalize(&resolved) {
                    resolved = canon;
                }
            }
            Component::Prefix(p) => resolved.push(p.as_os_str()),
        }
    }
    if resolved.as_os_str().is_empty() {
        b"/".to_vec()
    } else {
        resolved.to_string_lossy().into_owned().into_bytes()
    }
}

/// Splits a history command into quote-, substitution-, and redirection-aware shell words
/// for `!$`, `!*`, `!^`, and `:N`.
pub(crate) fn split_history_words(cmd: &[u8]) -> Vec<&[u8]> {
    let mut words = Vec::new();
    let mut i = 0usize;
    while i < cmd.len() {
        while i < cmd.len() && matches!(cmd[i], b' ' | b'\t' | b'\n' | b'\r') {
            i += 1;
        }
        if i >= cmd.len() {
            break;
        }
        let start = i;
        let mut in_single = false;
        let mut in_double = false;
        let mut paren_depth = 0usize;
        while i < cmd.len() {
            let b = cmd[i];
            if in_single {
                if b == b'\'' {
                    in_single = false;
                }
                i += 1;
                continue;
            }
            if b == b'\\' && i + 1 < cmd.len() {
                i += 2;
                continue;
            }
            if b == b'\'' && !in_double {
                in_single = true;
                i += 1;
                continue;
            }
            if b == b'"' {
                in_double = !in_double;
                i += 1;
                continue;
            }
            if !in_double {
                if paren_depth > 0 {
                    if b == b'(' {
                        paren_depth += 1;
                    } else if b == b')' {
                        paren_depth -= 1;
                    }
                    i += 1;
                    continue;
                }
                if matches!(b, b'$' | b'<' | b'>' | b'+' | b'*' | b'?' | b'@' | b'!')
                    && cmd.get(i + 1) == Some(&b'(')
                {
                    paren_depth = 1;
                    i += 2;
                    continue;
                }
                if matches!(b, b'<' | b'>') || (b == b'&' && cmd.get(i + 1) == Some(&b'>')) {
                    if i > start && !cmd[start..i].iter().all(u8::is_ascii_digit) {
                        break;
                    }
                    let op = b;
                    i += 1;
                    if op == b'&' && cmd.get(i) == Some(&b'>') {
                        i += 1;
                        if cmd.get(i) == Some(&b'>') {
                            i += 1;
                        }
                    } else if cmd.get(i) == Some(&op) {
                        i += 1;
                        if (op == b'<' && matches!(cmd.get(i), Some(&b'<') | Some(&b'-')))
                            || (op == b'>' && cmd.get(i) == Some(&b'&'))
                        {
                            i += 1;
                        }
                    } else if (op == b'>' && matches!(cmd.get(i), Some(&b'|') | Some(&b'&')))
                        || (op == b'<' && matches!(cmd.get(i), Some(&b'>') | Some(&b'&')))
                    {
                        let dup = cmd.get(i) == Some(&b'&');
                        i += 1;
                        if dup {
                            if cmd.get(i) == Some(&b'-') {
                                i += 1;
                            } else {
                                while i < cmd.len() && cmd[i].is_ascii_digit() {
                                    i += 1;
                                }
                            }
                        }
                    }
                    break;
                }
                if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                    break;
                }
            }
            i += 1;
        }
        words.push(&cmd[start..i]);
    }
    words
}
