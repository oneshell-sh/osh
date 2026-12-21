//! Shared runtime locale resolution helpers (`LC_ALL` > `LC_CTYPE`/`LC_COLLATE` > `LANG`)
//! and UTF-8 character decoding shared by expansion, regex, arithmetic, and `IFS` validation.

use osh_core::SmallBytes;
use osh_state::{OptId, ShellState};
use osh_sys::OsWorld;

use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Controls whether string length, indexing, slicing, case conversion, and quoting
/// operate on single bytes, UTF-8 scalar values, or a non-UTF-8 multibyte `LC_CTYPE` encoding.
#[derive(Clone, Debug)]
pub(crate) enum StrIndexing {
    Bytes,
    Utf8Chars,
    Multibyte(std::sync::Arc<osh_sys::CtypeLocale>),
}

impl StrIndexing {
    #[inline]
    pub(crate) const fn is_utf8(&self) -> bool {
        matches!(self, Self::Utf8Chars)
    }

    /// Returns the byte length (`>= 1`) of the first character in non-empty `bytes`.
    pub(crate) fn first_char_len(&self, bytes: &[u8]) -> usize {
        if bytes.is_empty() {
            return 0;
        }
        match self {
            Self::Bytes => 1,
            Self::Utf8Chars => {
                if bytes[0] < 0x80 {
                    1
                } else {
                    decode_first_utf8_char(bytes).map_or(1, char::len_utf8)
                }
            }
            Self::Multibyte(loc) => loc.char_len(bytes).max(1),
        }
    }

    /// Returns byte offsets `[0, ..., bytes.len()]` for every character boundary in `bytes`.
    pub(crate) fn char_boundaries(&self, bytes: &[u8]) -> Vec<usize> {
        match self {
            Self::Bytes => (0..=bytes.len()).collect(),
            Self::Utf8Chars => utf8_char_boundaries(bytes),
            Self::Multibyte(loc) => multibyte_char_boundaries(loc, bytes),
        }
    }

    /// Returns character-boundary offsets `[0, ..., bytes.len()]` for slicing, or `None` when
    /// raw byte offsets should be used (`Bytes` or invalid UTF-8 under `Utf8Chars`).
    pub(crate) fn char_offsets(&self, bytes: &[u8]) -> Option<Vec<usize>> {
        match self {
            Self::Bytes => None,
            Self::Utf8Chars => {
                let text = std::str::from_utf8(bytes).ok()?;
                let mut out: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
                out.push(text.len());
                Some(out)
            }
            Self::Multibyte(loc) => Some(multibyte_char_boundaries(loc, bytes)),
        }
    }

    /// Counts characters in `bytes` (`Bytes` and invalid UTF-8 fall back to byte length).
    pub(crate) fn char_count(&self, bytes: &[u8]) -> usize {
        match self {
            Self::Bytes => bytes.len(),
            Self::Utf8Chars => {
                if bytes.is_ascii() {
                    bytes.len()
                } else {
                    std::str::from_utf8(bytes).map_or_else(|_| bytes.len(), |t| t.chars().count())
                }
            }
            Self::Multibyte(loc) => {
                let mut count = 0usize;
                let mut i = 0usize;
                while i < bytes.len() {
                    i += loc.char_len(&bytes[i..]).max(1);
                    count += 1;
                }
                count
            }
        }
    }
}

fn multibyte_char_boundaries(loc: &osh_sys::CtypeLocale, bytes: &[u8]) -> Vec<usize> {
    let mut out = Vec::with_capacity(bytes.len() + 1);
    let mut i = 0usize;
    while i < bytes.len() {
        out.push(i);
        i += loc.char_len(&bytes[i..]).max(1);
    }
    out.push(bytes.len());
    out
}

/// Returns [`StrIndexing`] for the active `MULTIBYTE` option and `LC_ALL` > `LC_CTYPE` > `LANG`.
pub(crate) fn active_str_indexing<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
) -> StrIndexing {
    if !ctx.state.core.options.get(OptId::Multibyte) {
        return StrIndexing::Bytes;
    }
    if ctx.state.is_utf8_locale() {
        return StrIndexing::Utf8Chars;
    }
    let Some(lc_ctype) = effective_lc_ctype(ctx.state) else {
        return StrIndexing::Bytes;
    };
    let raw = lc_ctype.as_bytes();
    if raw.is_empty() || raw == b"C" || raw == b"POSIX" {
        return StrIndexing::Bytes;
    }
    let loc = osh_sys::CtypeLocale::from_name(true, Some(raw));
    if loc.is_utf8() {
        StrIndexing::Utf8Chars
    } else if loc.is_multibyte_non_utf8() {
        StrIndexing::Multibyte(std::sync::Arc::new(loc))
    } else {
        StrIndexing::Bytes
    }
}

/// Resolves the effective `LC_COLLATE` locale name from shell state (`LC_ALL` > `LC_COLLATE` > `LANG`).
///
/// Returns `None` when none is set/non-empty (caller falls back to `"C"` byte order).
#[must_use]
pub(crate) fn effective_lc_collate(state: &ShellState) -> Option<SmallBytes> {
    for name in [b"LC_ALL".as_slice(), b"LC_COLLATE", b"LANG"] {
        if let Some(raw) = lookup_nonempty_locale_var(state, name) {
            return Some(raw);
        }
    }
    None
}

/// Resolves the effective `LC_CTYPE` locale name from shell state (`LC_ALL` > `LC_CTYPE` > `LANG`).
#[must_use]
pub(crate) fn effective_lc_ctype(state: &ShellState) -> Option<SmallBytes> {
    for sym in state
        .core
        .interner
        .locale_ctype_syms()
        .into_iter()
        .flatten()
    {
        if let Some(raw) = lookup_nonempty_locale_sym(state, sym) {
            return Some(raw);
        }
    }
    None
}

/// Expands a deferred [`osh_hir::WordPart::UnicodeEscape`] according to the active locale.
pub(crate) fn expand_unicode_escape<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    ch: char,
) -> Result<crate::expand::WordFragment, crate::error::VmError> {
    if ctx.state.core.options.dialect == osh_core::DialectId::Zsh {
        if !ctx.state.is_utf8_locale() {
            return Err(crate::error::VmError::Runtime(
                "character not in range".to_owned(),
            ));
        }
        let mut buf = [0u8; 4];
        return Ok(crate::expand::WordFragment::Single(vec![
            crate::expand::Segment {
                bytes: SmallBytes::from_slice(ch.encode_utf8(&mut buf).as_bytes()),
                quoted: true,
                split_eligible: false,
                glob_eligible: false,
            },
        ]));
    }
    let lc_ctype = effective_lc_ctype(ctx.state);
    let bytes = osh_sys::encode_unicode_for_locale(
        u32::from(ch),
        lc_ctype.as_ref().map(SmallBytes::as_bytes),
    );
    Ok(crate::expand::WordFragment::Single(vec![
        crate::expand::Segment {
            bytes: SmallBytes::from(bytes),
            quoted: true,
            split_eligible: false,
            glob_eligible: false,
        },
    ]))
}

/// Decodes the first valid UTF-8 scalar value at the start of `bytes`, ignoring any trailing invalid bytes.
#[must_use]
pub(crate) fn decode_first_utf8_char(bytes: &[u8]) -> Option<char> {
    let max = bytes.len().min(4);
    for len in 1..=max {
        if let Ok(s) = std::str::from_utf8(&bytes[..len])
            && let Some(ch) = s.chars().next()
        {
            return Some(ch);
        }
    }
    None
}

/// Returns byte offsets of every UTF-8 character boundary in `bytes` (treating invalid bytes
/// as single-byte characters), always starting with `0` and ending with `bytes.len()`.
#[must_use]
pub(crate) fn utf8_char_boundaries(bytes: &[u8]) -> Vec<usize> {
    let mut out = Vec::with_capacity(bytes.len() + 1);
    let mut i = 0usize;
    while i < bytes.len() {
        out.push(i);
        let step = if bytes[i] < 0x80 {
            1
        } else {
            decode_first_utf8_char(&bytes[i..]).map_or(1, char::len_utf8)
        };
        i += step;
    }
    out.push(bytes.len());
    out
}

/// Counts UTF-8 characters (with invalid bytes counted as 1 each) in `bytes[..byte_end]`.
#[must_use]
pub(crate) fn utf8_char_count(bytes: &[u8]) -> usize {
    let mut count = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let step = if bytes[i] < 0x80 {
            1
        } else {
            decode_first_utf8_char(&bytes[i..]).map_or(1, char::len_utf8)
        };
        i += step;
        count += 1;
    }
    count
}

fn lookup_nonempty_locale_var(state: &ShellState, name: &[u8]) -> Option<SmallBytes> {
    let sym = state.core.interner.lookup(name)?;
    lookup_nonempty_locale_sym(state, sym)
}

#[inline]
fn lookup_nonempty_locale_sym(state: &ShellState, sym: osh_core::Symbol) -> Option<SmallBytes> {
    let slot = state.core.scopes.get(sym)?;
    let val = slot.value.as_ref()?;
    let scalar = val.to_scalar_bytes(b' ');
    if scalar.is_empty() {
        None
    } else {
        Some(scalar)
    }
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum Utf8SplitState {
    Start,
    InField,
    AfterSpace,
    AfterDelimiter,
}

#[inline]
fn next_utf8_unit(bytes: &[u8], i: usize) -> usize {
    if bytes[i] < 0x80 {
        1
    } else {
        decode_first_utf8_char(&bytes[i..]).map_or(1, char::len_utf8)
    }
}

pub(crate) fn split_field_by_ifs_utf8(
    field: Vec<crate::expand::Segment>,
    ifs_bytes: &[u8],
    out: &mut Vec<Vec<crate::expand::Segment>>,
) {
    let mut ifs_chars: Vec<&[u8]> = Vec::new();
    let mut j = 0usize;
    while j < ifs_bytes.len() {
        let step = next_utf8_unit(ifs_bytes, j);
        let ch = &ifs_bytes[j..j + step];
        if !ifs_chars.contains(&ch) {
            ifs_chars.push(ch);
        }
        j += step;
    }

    let mut cur: Vec<crate::expand::Segment> = Vec::new();
    let mut state = Utf8SplitState::Start;

    for seg in field {
        if !seg.split_eligible {
            state = Utf8SplitState::InField;
            cur.push(seg);
            continue;
        }
        let bytes = seg.bytes.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            let step = next_utf8_unit(bytes, i);
            let ch = &bytes[i..i + step];
            let is_ifs = ifs_chars.contains(&ch);
            let is_ws = is_ifs && step == 1 && matches!(ch[0], b' ' | b'\t' | b'\n');
            if is_ws {
                if state == Utf8SplitState::InField {
                    out.push(std::mem::take(&mut cur));
                    state = Utf8SplitState::AfterSpace;
                }
                i += step;
            } else if is_ifs {
                if state != Utf8SplitState::AfterSpace {
                    out.push(std::mem::take(&mut cur));
                }
                state = Utf8SplitState::AfterDelimiter;
                i += step;
            } else {
                let start = i;
                i += step;
                while i < bytes.len() {
                    let s2 = next_utf8_unit(bytes, i);
                    if ifs_chars.contains(&&bytes[i..i + s2]) {
                        break;
                    }
                    i += s2;
                }
                cur.push(crate::expand::Segment {
                    bytes: seg.bytes.slice(start..i),
                    quoted: false,
                    split_eligible: false,
                    glob_eligible: seg.glob_eligible,
                });
                state = Utf8SplitState::InField;
            }
        }
    }

    if state == Utf8SplitState::InField {
        out.push(cur);
    }
}

/// Returns the active `LC_COLLATE` locale for Bash bracket ranges when `globasciiranges` is off.
#[inline]
pub(crate) fn bash_range_collate_locale(state: &ShellState) -> Option<SmallBytes> {
    if state.core.options.dialect == osh_core::DialectId::Bash
        && state.get_bash_shopt("globasciiranges") == Some(false)
    {
        effective_lc_collate(state)
    } else {
        None
    }
}

/// Compiles a shell pattern honoring Bash `shopt -u globasciiranges` locale-collated ranges.
pub(crate) fn compile_shell_pattern(
    state: &ShellState,
    pat: &[u8],
    opts: osh_pattern::PatternOpts,
) -> osh_pattern::Pattern {
    let loc = bash_range_collate_locale(state);
    let env = osh_pattern::PatternEnv {
        collate_locale: loc.as_ref().map(SmallBytes::as_bytes),
        ..osh_pattern::PatternEnv::default()
    };
    osh_pattern::compile_pattern_bytes_full(
        pat,
        opts,
        env,
        osh_pattern::PatternCompileFlags::default(),
    )
}

/// Compiles a pattern with explicit `extended_glob` and `nocase` overrides.
pub(crate) fn compile_shell_pattern_ext(
    state: &ShellState,
    pat: &[u8],
    extended_glob: bool,
    nocase: bool,
) -> osh_pattern::Pattern {
    let opts = osh_pattern::PatternOpts {
        extended_glob,
        ..osh_pattern::PatternOpts::of(&state.syntax_view(), nocase)
    };
    compile_shell_pattern(state, pat, opts)
}
