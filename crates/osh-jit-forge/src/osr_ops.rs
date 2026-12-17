//! Pure-Rust pattern matching, trim range, and array indexing helpers for `osh-jit-forge`.

use osh_core::SmallBytes;
use osh_mir::CompiledPattern;

/// Resolves a signed shell array index against `len` under 1-based (Zsh) or 0-based (POSIX/Bash)
/// indexing, returning `None` when out of bounds.
#[inline]
#[must_use]
pub(crate) fn resolve_dense_read_index(idx: i64, len: usize, one_based: bool) -> Option<usize> {
    if len == 0 {
        return None;
    }
    if idx < 0 {
        let dist = usize::try_from(idx.unsigned_abs()).ok()?;
        len.checked_sub(dist)
    } else if one_based {
        if idx == 0 {
            return None;
        }
        let pos = usize::try_from(idx - 1).ok()?;
        (pos < len).then_some(pos)
    } else {
        let pos = usize::try_from(idx).ok()?;
        (pos < len).then_some(pos)
    }
}

/// Strips embedded NUL bytes when `NulPolicy::StripSilent` is active.
#[must_use]
pub(crate) fn strip_nul_bytes(input: SmallBytes) -> SmallBytes {
    let bytes = input.as_bytes();
    if !bytes.contains(&0) {
        return input;
    }
    let filtered: Vec<u8> = bytes.iter().copied().filter(|&b| b != 0).collect();
    SmallBytes::from(filtered)
}

/// Evaluates whether `bytes` matches `pat` (fast-path specialized patterns plus iterative glob).
#[must_use]
pub(crate) fn match_compiled_pattern(pat: &CompiledPattern, bytes: &[u8]) -> bool {
    match pat {
        CompiledPattern::Literal(lit) => bytes == lit.as_bytes(),
        CompiledPattern::PrefixWildcard { suffix } => bytes.ends_with(suffix.as_bytes()),
        CompiledPattern::SuffixWildcard { prefix } => bytes.starts_with(prefix.as_bytes()),
        CompiledPattern::Contains(mid) => find_subslice(bytes, mid.as_bytes()).is_some(),
        CompiledPattern::Glob(raw) => match_basic_glob(raw.as_bytes(), bytes),
    }
}

/// Iterative linear-backtracking glob matcher supporting `*`, `?`, `[...]` (ranges & negation),
/// and backslash escapes (used when no external `osh-pattern` callback is attached).
fn match_basic_glob(pat: &[u8], text: &[u8]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < text.len() {
        if pi < pat.len() {
            match pat[pi] {
                b'*' => {
                    while pi < pat.len() && pat[pi] == b'*' {
                        pi += 1;
                    }
                    star_pi = Some(pi);
                    star_ti = ti;
                    continue;
                }
                b'?' => {
                    pi += 1;
                    ti += 1;
                    continue;
                }
                b'\\' if pi + 1 < pat.len() => {
                    if text[ti] == pat[pi + 1] {
                        pi += 2;
                        ti += 1;
                        continue;
                    }
                }
                b'[' => {
                    if let Some((matched, next_pi)) = match_char_class(pat, pi, text[ti]) {
                        if matched {
                            pi = next_pi;
                            ti += 1;
                            continue;
                        }
                    } else if text[ti] == b'[' {
                        pi += 1;
                        ti += 1;
                        continue;
                    }
                }
                b => {
                    if text[ti] == b {
                        pi += 1;
                        ti += 1;
                        continue;
                    }
                }
            }
        }
        if let Some(sp) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = sp;
        } else {
            return false;
        }
    }

    while pi < pat.len() && pat[pi] == b'*' {
        pi += 1;
    }
    pi == pat.len()
}

fn match_char_class(pat: &[u8], open: usize, ch: u8) -> Option<(bool, usize)> {
    let mut i = open + 1;
    if i >= pat.len() {
        return None;
    }
    let negated = matches!(pat[i], b'!' | b'^');
    if negated {
        i += 1;
    }
    let start = i;
    let mut matched = false;
    while i < pat.len() {
        if pat[i] == b']' && i > start {
            return Some((if negated { !matched } else { matched }, i + 1));
        }
        let lo = if pat[i] == b'\\' && i + 1 < pat.len() {
            i += 1;
            pat[i]
        } else {
            pat[i]
        };
        if i + 2 < pat.len() && pat[i + 1] == b'-' && pat[i + 2] != b']' {
            i += 2;
            let hi = if pat[i] == b'\\' && i + 1 < pat.len() {
                i += 1;
                pat[i]
            } else {
                pat[i]
            };
            if lo <= ch && ch <= hi {
                matched = true;
            }
        } else if ch == lo {
            matched = true;
        }
        i += 1;
    }
    None
}

/// Returns `Some((start_offset, new_len))` within `bytes` if prefix trim modifies `bytes`,
/// or `None` when the pattern does not match (caller reuses `src` handle directly).
#[must_use]
pub(crate) fn trim_prefix_range(
    pat: &CompiledPattern,
    bytes: &[u8],
    longest: bool,
) -> Option<(usize, usize)> {
    match pat {
        CompiledPattern::Literal(lit) => {
            let l = lit.as_bytes();
            if bytes.starts_with(l) {
                Some((l.len(), bytes.len() - l.len()))
            } else {
                None
            }
        }
        CompiledPattern::PrefixWildcard { suffix } => {
            let suf = suffix.as_bytes();
            if suf.is_empty() {
                return longest.then_some((0, 0));
            }
            let idx = if longest {
                rfind_subslice(bytes, suf)?
            } else {
                find_subslice(bytes, suf)?
            };
            let start = idx + suf.len();
            Some((start, bytes.len() - start))
        }
        CompiledPattern::SuffixWildcard { prefix } => {
            let pre = prefix.as_bytes();
            if !bytes.starts_with(pre) {
                return None;
            }
            if longest {
                Some((0, 0))
            } else {
                Some((pre.len(), bytes.len() - pre.len()))
            }
        }
        CompiledPattern::Contains(mid) => {
            let m = mid.as_bytes();
            if m.is_empty() {
                return longest.then_some((0, 0));
            }
            let idx = find_subslice(bytes, m)?;
            if longest {
                Some((0, 0))
            } else {
                let start = idx + m.len();
                Some((start, bytes.len() - start))
            }
        }
        CompiledPattern::Glob(_) => None,
    }
}

/// Returns `Some((0, new_len))` within `bytes` if suffix trim modifies `bytes`,
/// or `None` when the pattern does not match.
#[must_use]
pub(crate) fn trim_suffix_range(
    pat: &CompiledPattern,
    bytes: &[u8],
    longest: bool,
) -> Option<(usize, usize)> {
    match pat {
        CompiledPattern::Literal(lit) => {
            let l = lit.as_bytes();
            if bytes.ends_with(l) {
                Some((0, bytes.len() - l.len()))
            } else {
                None
            }
        }
        CompiledPattern::PrefixWildcard { suffix } => {
            let suf = suffix.as_bytes();
            if suf.is_empty() {
                return longest.then_some((0, 0));
            }
            if !bytes.ends_with(suf) {
                return None;
            }
            if longest {
                Some((0, 0))
            } else {
                Some((0, bytes.len() - suf.len()))
            }
        }
        CompiledPattern::SuffixWildcard { prefix } => {
            let pre = prefix.as_bytes();
            if pre.is_empty() {
                return longest.then_some((0, 0));
            }
            let idx = if longest {
                find_subslice(bytes, pre)?
            } else {
                rfind_subslice(bytes, pre)?
            };
            Some((0, idx))
        }
        CompiledPattern::Contains(mid) => {
            let m = mid.as_bytes();
            if m.is_empty() {
                return longest.then_some((0, 0));
            }
            let idx = rfind_subslice(bytes, m)?;
            if longest {
                Some((0, 0))
            } else {
                Some((0, idx))
            }
        }
        CompiledPattern::Glob(_) => None,
    }
}

pub(crate) fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

pub(crate) fn rfind_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(haystack.len());
    }
    haystack.windows(needle.len()).rposition(|w| w == needle)
}
