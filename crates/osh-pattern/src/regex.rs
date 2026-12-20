//! Unified regular expression facade backing POSIX ERE (`regex`) and PCRE (`fancy-regex`),
//! plus bounded per-session compilation caching for `osh-state::SessionState`.

use std::borrow::Cow;
use std::sync::Arc;

use fancy_regex::{BytesMode, Regex as FancyRegex, RegexBuilder as FancyRegexBuilder, RegexInput};
use regex::bytes::{Regex as LinearRegex, RegexBuilder as LinearRegexBuilder};

/// Byte-range captures returned by both glob `(#b)`/`(#m)` and regex/PCRE matching.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct MatchCaptures {
    /// Byte range `(start, end)` of the full match (group 0) within the haystack.
    pub whole: (usize, usize),
    /// Byte ranges `(start, end)` for capture groups `1..=N` (`None` if unmatched).
    pub groups: Vec<Option<(usize, usize)>>,
}

/// Compilation and matching flags for PCRE (`zsh/pcre` and `REMATCH_PCRE`).
#[derive(Copy, Clone, Eq, PartialEq, Hash, Default, Debug)]
pub struct PcreFlags(u8);

impl PcreFlags {
    pub const ANCHORED: Self = Self(1 << 0);
    pub const CASELESS: Self = Self(1 << 1);
    pub const MULTILINE: Self = Self(1 << 2);
    pub const EXTENDED: Self = Self(1 << 3);
    pub const DOTALL: Self = Self(1 << 4);

    #[inline]
    #[must_use]
    pub const fn empty() -> Self {
        Self(0)
    }

    #[inline]
    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }

    #[inline]
    #[must_use]
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits)
    }

    #[inline]
    #[must_use]
    pub const fn contains(self, flag: Self) -> bool {
        (self.0 & flag.0) != 0
    }

    #[inline]
    pub fn insert(&mut self, flag: Self) {
        self.0 |= flag.0;
    }

    #[inline]
    #[must_use]
    pub const fn without_anchored(self) -> Self {
        Self(self.0 & !Self::ANCHORED.0)
    }
}

/// Compiled regular expression backed by either linear-time `regex::bytes::Regex`
/// (POSIX ERE / non-PCRE `[[ =~ ]]`) or `fancy_regex::Regex` (`REMATCH_PCRE` / `zsh/pcre`).
#[derive(Clone, Debug)]
pub enum CompiledRegex {
    Linear(Arc<LinearRegex>),
    Fancy(Arc<FancyRegex>),
}

impl CompiledRegex {
    /// Compiles a linear-time byte regex for POSIX ERE or non-PCRE `[[ =~ ]]`.
    pub fn compile_linear(pattern: &str, unicode: bool, nocase: bool) -> Result<Self, String> {
        let re = LinearRegexBuilder::new(pattern)
            .unicode(unicode)
            .case_insensitive(nocase)
            .build()
            .map_err(|err| format!("invalid regex `{pattern}`: {err}"))?;
        Ok(Self::Linear(Arc::new(re)))
    }

    /// Compiles a PCRE-compatible regex via `fancy-regex` (supporting lookarounds and
    /// backreferences for `REMATCH_PCRE` and `zsh/pcre`).
    pub fn compile_pcre(pattern: &str, flags: PcreFlags, unicode: bool) -> Result<Self, String> {
        let translated = translate_pcre_escapes(pattern);
        let bytes_mode = if unicode {
            BytesMode::Unicode
        } else {
            BytesMode::Ascii
        };
        let re = FancyRegexBuilder::new(&translated)
            .bytes_mode(bytes_mode)
            .case_insensitive(flags.contains(PcreFlags::CASELESS))
            .multi_line(flags.contains(PcreFlags::MULTILINE))
            .ignore_whitespace(flags.contains(PcreFlags::EXTENDED))
            .dot_matches_new_line(flags.contains(PcreFlags::DOTALL))
            .build()
            .map_err(|e| format!("failed to compile PCRE: {e}"))?;
        Ok(Self::Fancy(Arc::new(re)))
    }

    /// Runs capture matching from offset 0 (unanchored).
    pub fn captures(
        &self,
        haystack: &[u8],
        unicode: bool,
    ) -> Result<Option<MatchCaptures>, String> {
        self.captures_at(haystack, 0, false, unicode)
    }

    /// Runs capture matching starting at `offset` with optional start-anchoring.
    pub fn captures_at(
        &self,
        haystack: &[u8],
        offset: usize,
        anchored: bool,
        unicode: bool,
    ) -> Result<Option<MatchCaptures>, String> {
        match self {
            Self::Linear(re) => {
                if anchored {
                    let Some(m0) = re.find_at(haystack, offset) else {
                        return Ok(None);
                    };
                    if m0.start() != offset {
                        return Ok(None);
                    }
                }
                let Some(caps) = re.captures_at(haystack, offset) else {
                    return Ok(None);
                };
                let Some(whole) = caps.get(0) else {
                    return Ok(None);
                };
                if anchored && whole.start() != offset {
                    return Ok(None);
                }
                let groups = (1..caps.len())
                    .map(|idx| caps.get(idx).map(|m| (m.start(), m.end())))
                    .collect();
                Ok(Some(MatchCaptures {
                    whole: (whole.start(), whole.end()),
                    groups,
                }))
            }
            Self::Fancy(re) => {
                if unicode {
                    let subject_str = std::str::from_utf8(haystack)
                        .map_err(|_| "invalid UTF-8 in subject".to_owned())?;
                    if !subject_str.is_char_boundary(offset) {
                        return Err("invalid UTF-8 offset".to_owned());
                    }
                    let input = RegexInput::new(subject_str)
                        .from_pos(offset)
                        .anchored(anchored);
                    let caps = re
                        .captures_input(input)
                        .map_err(|e| format!("error in pcre_match: {e}"))?;
                    Ok(caps.and_then(|c| {
                        let whole = c.get(0)?;
                        let groups = (1..c.len())
                            .map(|idx| c.get(idx).map(|m| (m.start(), m.end())))
                            .collect();
                        Some(MatchCaptures {
                            whole: (whole.start(), whole.end()),
                            groups,
                        })
                    }))
                } else {
                    let input = RegexInput::new(haystack)
                        .from_pos(offset)
                        .anchored(anchored);
                    let caps = re
                        .captures_input(input)
                        .map_err(|e| format!("error in pcre_match: {e}"))?;
                    Ok(caps.and_then(|c| {
                        let whole = c.get(0)?;
                        let groups = (1..c.len())
                            .map(|idx| c.get(idx).map(|m| (m.start(), m.end())))
                            .collect();
                        Some(MatchCaptures {
                            whole: (whole.start(), whole.end()),
                            groups,
                        })
                    }))
                }
            }
        }
    }
}

/// Rewrites `\0` escapes to `\x00` for `fancy-regex` while preserving escaped backslashes.
#[must_use]
pub fn translate_pcre_escapes(pat: &str) -> Cow<'_, str> {
    if !pat.contains("\\0") {
        return Cow::Borrowed(pat);
    }
    let bytes = pat.as_bytes();
    let mut out = String::with_capacity(pat.len() + 8);
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'\\' => {
                    out.push_str("\\\\");
                    i += 2;
                    continue;
                }
                b'0' => {
                    out.push_str("\\x00");
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        let Some(ch) = pat[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    Cow::Owned(out)
}

/// Rewrites `\z`/`\A` to literal `z`/`A` for POSIX ERE / non-PCRE `[[ =~ ]]`.
#[must_use]
pub fn translate_ere_anchors(pat: &str) -> Cow<'_, str> {
    if !pat.contains("\\z") && !pat.contains("\\A") {
        return Cow::Borrowed(pat);
    }
    let bytes = pat.as_bytes();
    let mut out = String::with_capacity(pat.len() + 4);
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'\\' => {
                    out.push_str("\\\\");
                    i += 2;
                    continue;
                }
                b'z' => {
                    out.push('z');
                    i += 2;
                    continue;
                }
                b'A' => {
                    out.push('A');
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        let Some(ch) = pat[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    Cow::Owned(out)
}

/// Per-session compiled `zsh/pcre` state stored on `osh-state::SessionState`.
#[derive(Clone, Debug)]
pub struct PcreSpec {
    pub flags: PcreFlags,
    pub unicode: bool,
    pub pattern: Vec<u8>,
    pub regex: CompiledRegex,
}

#[derive(Clone, Eq, PartialEq, Hash, Debug)]
enum RegexCacheKey {
    Linear {
        pattern: String,
        unicode: bool,
        nocase: bool,
    },
    Pcre {
        pattern: String,
        compile_flags: u8,
        unicode: bool,
    },
}

/// Default capacity for the per-session compiled regex LRU cache.
const DEFAULT_CACHE_CAPACITY: usize = 64;

/// Small bounded per-session LRU cache for compiled regular expressions.
///
/// Allocates no heap memory until the first regex is inserted.
#[derive(Clone, Debug)]
pub struct RegexCache {
    entries: Vec<(RegexCacheKey, CompiledRegex)>,
    max_entries: usize,
}

impl Default for RegexCache {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            max_entries: DEFAULT_CACHE_CAPACITY,
        }
    }
}

impl RegexCache {
    /// Creates an empty cache with the default entry bound.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a cached linear regex or compiles and inserts it.
    pub fn get_or_compile_linear(
        &mut self,
        pattern: &str,
        unicode: bool,
        nocase: bool,
    ) -> Result<CompiledRegex, String> {
        let key = RegexCacheKey::Linear {
            pattern: pattern.to_owned(),
            unicode,
            nocase,
        };
        if let Some(re) = self.get_lru(&key) {
            return Ok(re);
        }
        let re = CompiledRegex::compile_linear(pattern, unicode, nocase)?;
        self.insert_lru(key, re.clone());
        Ok(re)
    }

    /// Returns a cached PCRE regex or compiles and inserts it.
    pub fn get_or_compile_pcre(
        &mut self,
        pattern: &str,
        flags: PcreFlags,
        unicode: bool,
    ) -> Result<CompiledRegex, String> {
        let compile_flags = flags.without_anchored();
        let key = RegexCacheKey::Pcre {
            pattern: pattern.to_owned(),
            compile_flags: compile_flags.bits(),
            unicode,
        };
        if let Some(re) = self.get_lru(&key) {
            return Ok(re);
        }
        let re = CompiledRegex::compile_pcre(pattern, compile_flags, unicode)?;
        self.insert_lru(key, re.clone());
        Ok(re)
    }

    fn get_lru(&mut self, key: &RegexCacheKey) -> Option<CompiledRegex> {
        let idx = self.entries.iter().position(|(k, _)| k == key)?;
        let last = self.entries.len() - 1;
        if idx != last {
            let entry = self.entries.remove(idx);
            let re = entry.1.clone();
            self.entries.push(entry);
            Some(re)
        } else {
            Some(self.entries[last].1.clone())
        }
    }

    fn insert_lru(&mut self, key: RegexCacheKey, re: CompiledRegex) {
        if self.max_entries == 0 {
            return;
        }
        if self.entries.len() >= self.max_entries {
            self.entries.remove(0);
        }
        self.entries.push((key, re));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcre_lookaround_and_backref_work() {
        let re = CompiledRegex::compile_pcre("(?<=foo)bar", PcreFlags::empty(), true)
            .expect("compile lookbehind");
        let caps = re
            .captures(b"foobar", true)
            .expect("match ok")
            .expect("should match");
        assert_eq!(caps.whole, (3, 6));
        assert!(caps.groups.is_empty());

        let br = CompiledRegex::compile_pcre(r"(a)\1", PcreFlags::empty(), true)
            .expect("compile backref");
        let caps = br
            .captures(b"xaa", true)
            .expect("match ok")
            .expect("should match");
        assert_eq!(caps.whole, (1, 3));
        assert_eq!(caps.groups, vec![Some((1, 2))]);
    }

    #[test]
    fn lru_cache_evicts_oldest() {
        let mut cache = RegexCache {
            entries: Vec::new(),
            max_entries: 2,
        };
        let _ = cache.get_or_compile_linear("a", true, false).expect("a");
        let _ = cache.get_or_compile_linear("b", true, false).expect("b");
        let _ = cache
            .get_or_compile_linear("a", true, false)
            .expect("a hit");
        let _ = cache.get_or_compile_linear("c", true, false).expect("c");
        assert_eq!(cache.entries.len(), 2);
        assert!(matches!(
            &cache.entries[0].0,
            RegexCacheKey::Linear { pattern, .. } if pattern == "a"
        ));
        assert!(matches!(
            &cache.entries[1].0,
            RegexCacheKey::Linear { pattern, .. } if pattern == "c"
        ));
    }
}
