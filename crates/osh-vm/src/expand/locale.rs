//! Shared runtime locale resolution helpers (`LC_ALL` > `LC_CTYPE`/`LC_COLLATE` > `LANG`)
//! and UTF-8 character decoding shared by expansion, regex, arithmetic, and `IFS` validation.

use osh_core::SmallBytes;
use osh_state::{HotOptions, ShellState};
use osh_sys::OsWorld;

use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Controls whether string length, indexing, slicing, case conversion, and quoting
/// operate on UTF-8 scalar values or single bytes (per `MULTIBYTE` + `LC_ALL`/`LC_CTYPE`/`LANG`).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum StrIndexing {
    Bytes,
    Utf8Chars,
}

impl StrIndexing {
    #[inline]
    pub(crate) const fn is_utf8(self) -> bool {
        matches!(self, Self::Utf8Chars)
    }
}

/// Pure predicate checking whether a locale string (e.g. `C`, `POSIX`, `en_US.UTF-8`) uses UTF-8.
#[must_use]
pub(crate) fn locale_is_utf8(raw: &[u8]) -> bool {
    if raw.eq_ignore_ascii_case(b"C") || raw.eq_ignore_ascii_case(b"POSIX") {
        return false;
    }
    raw.windows(5)
        .any(|w| w.eq_ignore_ascii_case(b"UTF-8") || w.eq_ignore_ascii_case(b"UTF8"))
        || raw.windows(4).any(|w| w.eq_ignore_ascii_case(b"UTF8"))
}

/// Returns `true` when the active `LC_ALL` > `LC_CTYPE` > `LANG` locale in `state` is UTF-8.
#[must_use]
pub(crate) fn is_utf8_locale_state(state: &ShellState) -> bool {
    for name in [b"LC_ALL".as_slice(), b"LC_CTYPE", b"LANG"] {
        if let Some(raw) = lookup_nonempty_locale_var(state, name) {
            return locale_is_utf8(raw.as_bytes());
        }
    }
    true
}

/// Returns [`StrIndexing::Utf8Chars`] when `MULTIBYTE` is enabled and the active locale
/// (`LC_ALL` > `LC_CTYPE` > `LANG`) uses UTF-8; otherwise [`StrIndexing::Bytes`].
pub(crate) fn active_str_indexing<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
) -> StrIndexing {
    if !ctx.state.hot_opt(HotOptions::MULTIBYTE) {
        return StrIndexing::Bytes;
    }
    if is_utf8_locale_state(ctx.state) {
        StrIndexing::Utf8Chars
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
    let sym = state.interner.lookup(name)?;
    let slot = state.scopes.get(sym, state.policy.scope_mode)?;
    let val = slot.value.as_ref()?;
    let scalar = val.to_scalar_bytes(b' ');
    if scalar.is_empty() {
        None
    } else {
        Some(scalar)
    }
}
