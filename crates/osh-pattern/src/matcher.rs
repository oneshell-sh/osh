//! Pattern matching, zero-copy prefix/suffix trimming, and substitution APIs.

mod engine;

use osh_core::SmallBytes;
use osh_hir::ReplaceMode;

use crate::compiled::{GlobProgram, Pattern};

impl Pattern {
    /// Returns `true` if the entire `text` matches this compiled pattern.
    #[must_use]
    pub fn is_match(&self, text: &[u8]) -> bool {
        match self {
            Self::Literal(lit) => text == lit.as_bytes(),
            Self::PrefixWildcard { suffix } => text.ends_with(suffix.as_bytes()),
            Self::SuffixWildcard { prefix } => text.starts_with(prefix.as_bytes()),
            Self::Contains(mid) => find_subslice(text, mid.as_bytes()).is_some(),
            Self::Glob(prog) => prog.is_match(text),
        }
    }

    /// Removes a matching prefix (`${var#pat}` when `longest == false`, `${var##pat}` when `true`).
    ///
    /// On literal and simple wildcard fast paths over heap-backed [`SmallBytes`],
    /// this adjusts offsets in O(1) without allocating or copying bytes.
    #[must_use]
    pub fn trim_prefix(&self, text: &SmallBytes, longest: bool) -> SmallBytes {
        let bytes = text.as_bytes();
        match self {
            Self::Literal(lit) => text
                .strip_prefix_bytes(lit.as_bytes())
                .unwrap_or_else(|| text.clone()),
            Self::PrefixWildcard { suffix } => {
                let suf = suffix.as_bytes();
                if suf.is_empty() {
                    return if longest {
                        SmallBytes::empty()
                    } else {
                        text.clone()
                    };
                }
                let found = if longest {
                    rfind_subslice(bytes, suf)
                } else {
                    find_subslice(bytes, suf)
                };
                match found {
                    Some(idx) => text.slice(idx + suf.len()..),
                    None => text.clone(),
                }
            }
            Self::SuffixWildcard { prefix } => {
                let pre = prefix.as_bytes();
                if !bytes.starts_with(pre) {
                    return text.clone();
                }
                if longest {
                    SmallBytes::empty()
                } else {
                    text.strip_prefix_bytes(pre).unwrap_or_else(|| text.clone())
                }
            }
            Self::Contains(mid) => {
                let m = mid.as_bytes();
                if m.is_empty() {
                    return if longest {
                        SmallBytes::empty()
                    } else {
                        text.clone()
                    };
                }
                match find_subslice(bytes, m) {
                    Some(_) if longest => SmallBytes::empty(),
                    Some(idx) => text.slice(idx + m.len()..),
                    None => text.clone(),
                }
            }
            Self::Glob(prog) => match prog.find_prefix_end(bytes, longest) {
                Some(end) => text.slice(end..),
                None => text.clone(),
            },
        }
    }

    /// Removes a matching suffix (`${var%pat}` when `longest == false`, `${var%%pat}` when `true`).
    ///
    /// On literal and simple wildcard fast paths over heap-backed [`SmallBytes`],
    /// this adjusts offsets in O(1) without allocating or copying bytes.
    #[must_use]
    pub fn trim_suffix(&self, text: &SmallBytes, longest: bool) -> SmallBytes {
        let bytes = text.as_bytes();
        match self {
            Self::Literal(lit) => text
                .strip_suffix_bytes(lit.as_bytes())
                .unwrap_or_else(|| text.clone()),
            Self::PrefixWildcard { suffix } => {
                let suf = suffix.as_bytes();
                if suf.is_empty() {
                    return if longest {
                        SmallBytes::empty()
                    } else {
                        text.clone()
                    };
                }
                if !bytes.ends_with(suf) {
                    return text.clone();
                }
                if longest {
                    SmallBytes::empty()
                } else {
                    text.strip_suffix_bytes(suf).unwrap_or_else(|| text.clone())
                }
            }
            Self::SuffixWildcard { prefix } => {
                let pre = prefix.as_bytes();
                if pre.is_empty() {
                    return if longest {
                        SmallBytes::empty()
                    } else {
                        text.clone()
                    };
                }
                let found = if longest {
                    find_subslice(bytes, pre)
                } else {
                    rfind_subslice(bytes, pre)
                };
                match found {
                    Some(idx) => text.slice(..idx),
                    None => text.clone(),
                }
            }
            Self::Contains(mid) => {
                let m = mid.as_bytes();
                if m.is_empty() {
                    return if longest {
                        SmallBytes::empty()
                    } else {
                        text.clone()
                    };
                }
                match rfind_subslice(bytes, m) {
                    Some(_) if longest => SmallBytes::empty(),
                    Some(idx) => text.slice(..idx),
                    None => text.clone(),
                }
            }
            Self::Glob(prog) => match prog.find_suffix_start(bytes, longest) {
                Some(start) => text.slice(..start),
                None => text.clone(),
            },
        }
    }

    /// Performs shell parameter substitution (`${var/pat/rep}`, `//`, `/#`, `/%`).
    #[must_use]
    pub fn replace(&self, text: &[u8], replacement: &[u8], mode: ReplaceMode) -> SmallBytes {
        if matches!(mode, ReplaceMode::Whole) {
            return if self.is_match(text) {
                SmallBytes::from_slice(replacement)
            } else {
                SmallBytes::from_slice(text)
            };
        }
        match self {
            Self::Literal(lit) => replace_literal(text, lit.as_bytes(), replacement, mode),
            Self::PrefixWildcard { suffix } => {
                replace_prefix_wildcard(text, suffix.as_bytes(), replacement, mode)
            }
            Self::SuffixWildcard { prefix } => {
                replace_suffix_wildcard(text, prefix.as_bytes(), replacement, mode)
            }
            Self::Contains(mid) => {
                if find_subslice(text, mid.as_bytes()).is_some() {
                    SmallBytes::from_slice(replacement)
                } else {
                    SmallBytes::from_slice(text)
                }
            }
            Self::Glob(prog) => prog.replace(text, replacement, mode),
        }
    }
}

impl GlobProgram {
    /// Returns `true` if this compiled glob program matches all of `text`.
    #[must_use]
    pub fn is_match(&self, text: &[u8]) -> bool {
        if let Some(atoms) = &self.linear {
            return engine::match_linear(atoms, text, self.nocase);
        }
        engine::match_node(&self.root, text, self.nocase)
    }

    fn find_prefix_end(&self, text: &[u8], longest: bool) -> Option<usize> {
        if longest {
            (0..=text.len())
                .rev()
                .find(|&end| self.is_match(&text[..end]))
        } else {
            (0..=text.len()).find(|&end| self.is_match(&text[..end]))
        }
    }

    fn find_suffix_start(&self, text: &[u8], longest: bool) -> Option<usize> {
        if longest {
            (0..=text.len()).find(|&start| self.is_match(&text[start..]))
        } else {
            (0..=text.len())
                .rev()
                .find(|&start| self.is_match(&text[start..]))
        }
    }

    fn longest_match_at(&self, text: &[u8], start: usize) -> Option<usize> {
        (start..=text.len())
            .rev()
            .find(|&end| self.is_match(&text[start..end]))
    }

    fn replace(&self, text: &[u8], replacement: &[u8], mode: ReplaceMode) -> SmallBytes {
        match mode {
            ReplaceMode::Whole => {
                if self.is_match(text) {
                    SmallBytes::from_slice(replacement)
                } else {
                    SmallBytes::from_slice(text)
                }
            }
            ReplaceMode::Prefix => match self.find_prefix_end(text, true) {
                Some(end) => splice_once(b"", replacement, &text[end..]),
                None => SmallBytes::from_slice(text),
            },
            ReplaceMode::Suffix => match self.find_suffix_start(text, true) {
                Some(start) => splice_once(&text[..start], replacement, b""),
                None => SmallBytes::from_slice(text),
            },
            ReplaceMode::First => {
                for start in 0..=text.len() {
                    if let Some(end) = self.longest_match_at(text, start) {
                        return splice_once(&text[..start], replacement, &text[end..]);
                    }
                }
                SmallBytes::from_slice(text)
            }
            ReplaceMode::All => {
                if text.is_empty() {
                    return if self.is_match(b"") {
                        SmallBytes::from_slice(replacement)
                    } else {
                        SmallBytes::empty()
                    };
                }
                let mut out = Vec::with_capacity(text.len());
                let mut pos = 0usize;
                let mut matched = false;
                while pos < text.len() {
                    if let Some(end) = self.longest_match_at(text, pos) {
                        matched = true;
                        out.extend_from_slice(replacement);
                        if end > pos {
                            pos = end;
                        } else {
                            out.push(text[pos]);
                            pos += 1;
                        }
                    } else {
                        out.push(text[pos]);
                        pos += 1;
                    }
                }
                if matched {
                    SmallBytes::from(out)
                } else {
                    SmallBytes::from_slice(text)
                }
            }
        }
    }
}

fn replace_literal(text: &[u8], lit: &[u8], rep: &[u8], mode: ReplaceMode) -> SmallBytes {
    match mode {
        ReplaceMode::Whole => {
            if text == lit {
                SmallBytes::from_slice(rep)
            } else {
                SmallBytes::from_slice(text)
            }
        }
        ReplaceMode::Prefix => match text.strip_prefix(lit) {
            Some(rest) => splice_once(b"", rep, rest),
            None => SmallBytes::from_slice(text),
        },
        ReplaceMode::Suffix => match text.strip_suffix(lit) {
            Some(head) => splice_once(head, rep, b""),
            None => SmallBytes::from_slice(text),
        },
        ReplaceMode::First => {
            if lit.is_empty() {
                return splice_once(b"", rep, text);
            }
            match find_subslice(text, lit) {
                Some(idx) => splice_once(&text[..idx], rep, &text[idx + lit.len()..]),
                None => SmallBytes::from_slice(text),
            }
        }
        ReplaceMode::All => {
            if text.is_empty() {
                return if lit.is_empty() {
                    SmallBytes::from_slice(rep)
                } else {
                    SmallBytes::empty()
                };
            }
            if lit.is_empty() {
                let mut out = Vec::with_capacity(text.len() * (rep.len() + 1));
                for &b in text {
                    out.extend_from_slice(rep);
                    out.push(b);
                }
                return SmallBytes::from(out);
            }
            let Some(first) = find_subslice(text, lit) else {
                return SmallBytes::from_slice(text);
            };
            let mut out = Vec::with_capacity(text.len());
            out.extend_from_slice(&text[..first]);
            out.extend_from_slice(rep);
            let mut pos = first + lit.len();
            while let Some(rel) = find_subslice(&text[pos..], lit) {
                out.extend_from_slice(&text[pos..pos + rel]);
                out.extend_from_slice(rep);
                pos += rel + lit.len();
            }
            out.extend_from_slice(&text[pos..]);
            SmallBytes::from(out)
        }
    }
}

fn replace_prefix_wildcard(
    text: &[u8],
    suffix: &[u8],
    rep: &[u8],
    mode: ReplaceMode,
) -> SmallBytes {
    if suffix.is_empty() {
        return SmallBytes::from_slice(rep);
    }
    match mode {
        ReplaceMode::Suffix | ReplaceMode::Whole => {
            if text.ends_with(suffix) {
                SmallBytes::from_slice(rep)
            } else {
                SmallBytes::from_slice(text)
            }
        }
        ReplaceMode::Prefix | ReplaceMode::First | ReplaceMode::All => {
            match rfind_subslice(text, suffix) {
                Some(idx) => splice_once(b"", rep, &text[idx + suffix.len()..]),
                None => SmallBytes::from_slice(text),
            }
        }
    }
}

fn replace_suffix_wildcard(
    text: &[u8],
    prefix: &[u8],
    rep: &[u8],
    mode: ReplaceMode,
) -> SmallBytes {
    if prefix.is_empty() {
        return SmallBytes::from_slice(rep);
    }
    match mode {
        ReplaceMode::Prefix | ReplaceMode::Whole => {
            if text.starts_with(prefix) {
                SmallBytes::from_slice(rep)
            } else {
                SmallBytes::from_slice(text)
            }
        }
        ReplaceMode::Suffix | ReplaceMode::First | ReplaceMode::All => {
            match find_subslice(text, prefix) {
                Some(idx) => splice_once(&text[..idx], rep, b""),
                None => SmallBytes::from_slice(text),
            }
        }
    }
}

fn splice_once(head: &[u8], mid: &[u8], tail: &[u8]) -> SmallBytes {
    let mut out = Vec::with_capacity(head.len() + mid.len() + tail.len());
    out.extend_from_slice(head);
    out.extend_from_slice(mid);
    out.extend_from_slice(tail);
    SmallBytes::from(out)
}

#[inline]
pub(crate) fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    if needle.len() > haystack.len() {
        return None;
    }
    if needle.len() == 1 {
        let target = needle[0];
        return haystack.iter().position(|&b| b == target);
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[inline]
pub(crate) fn rfind_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(haystack.len());
    }
    if needle.len() > haystack.len() {
        return None;
    }
    if needle.len() == 1 {
        let target = needle[0];
        return haystack.iter().rposition(|&b| b == target);
    }
    haystack.windows(needle.len()).rposition(|w| w == needle)
}
