//! Columnar formatting and IFS splitting helpers for `print` and `read` builtins.

use osh_core::SmallBytes;
use osh_state::ShellState;
use osh_sys::CtypeLocale;

/// Formats `entries` into `cols` columns, either column-major (`across == false`)
/// or row-major (`across == true`), matching Zsh `print -C` padding semantics.
pub(crate) fn format_print_columns(
    entries: &[Vec<u8>],
    cols: usize,
    across: bool,
    out: &mut Vec<u8>,
) {
    if entries.is_empty() || cols == 0 {
        return;
    }
    let rows = entries.len().div_ceil(cols);
    let mut col_widths = vec![0usize; cols];
    for r in 0..rows {
        for (c, col_w) in col_widths.iter_mut().enumerate().take(cols) {
            let idx = if across { r * cols + c } else { c * rows + r };
            if let Some(item) = entries.get(idx) {
                let w = display_width(item);
                if w > *col_w {
                    *col_w = w;
                }
            }
        }
    }
    for r in 0..rows {
        let mut last_col = None;
        for c in (0..cols).rev() {
            let idx = if across { r * cols + c } else { c * rows + r };
            if idx < entries.len() {
                last_col = Some(c);
                break;
            }
        }
        let Some(last) = last_col else {
            continue;
        };
        for (c, &col_w) in col_widths.iter().enumerate().take(last + 1) {
            let idx = if across { r * cols + c } else { c * rows + r };
            if let Some(item) = entries.get(idx) {
                out.extend_from_slice(item);
                if c < last {
                    let pad = col_w.saturating_sub(display_width(item)) + 2;
                    out.resize(out.len() + pad, b' ');
                }
            }
        }
        out.push(b'\n');
    }
}

fn display_width(bytes: &[u8]) -> usize {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.chars().count(),
        Err(_) => bytes.len(),
    }
}

pub(crate) fn get_ifs(state: &ShellState) -> SmallBytes {
    match state
        .interner
        .lookup(b"IFS")
        .and_then(|s| state.scopes.get(s, state.policy.scope_mode))
    {
        Some(slot) => match slot.value.as_ref() {
            Some(v) => v.to_scalar_bytes(b' '),
            None => SmallBytes::from(" \t\n\0"),
        },
        None => SmallBytes::from(" \t\n\0"),
    }
}

fn is_ifs_ws_byte(b: u8, bash_ws: bool) -> bool {
    matches!(b, b' ' | b'\t' | b'\n') || (bash_ws && matches!(b, b'\r' | 0x0b | 0x0c))
}

fn is_ifs_ws(b: u8, ifs: &[u8], bash_ws: bool) -> bool {
    is_ifs_ws_byte(b, bash_ws) && ifs.contains(&b)
}

pub(crate) fn trim_ifs_ws<'a>(mut s: &'a [u8], ifs: &[u8]) -> &'a [u8] {
    while let Some(&first) = s.first() {
        if is_ifs_ws(first, ifs, false) {
            s = &s[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = s.last() {
        if is_ifs_ws(last, ifs, false) {
            s = &s[..s.len() - 1];
        } else {
            break;
        }
    }
    s
}

fn trim_ifs_ws_opts<'a>(
    s: &'a [u8],
    ifs: &[u8],
    bash_ws: bool,
    escaped: &[bool],
    base: usize,
) -> &'a [u8] {
    let mut start = 0usize;
    while start < s.len() {
        let is_esc = escaped.get(base + start).copied().unwrap_or(false);
        if !is_esc && is_ifs_ws(s[start], ifs, bash_ws) {
            start += 1;
        } else {
            break;
        }
    }
    let mut end = s.len();
    while end > start {
        let is_esc = escaped.get(base + end - 1).copied().unwrap_or(false);
        if !is_esc && is_ifs_ws(s[end - 1], ifs, bash_ws) {
            end -= 1;
        } else {
            break;
        }
    }
    &s[start..end]
}

fn next_ifs_match(
    slice: &[u8],
    ifs: &[u8],
    locale: &CtypeLocale,
    bash_ws: bool,
) -> Option<(usize, bool)> {
    let &first = slice.first()?;
    if locale.is_single_byte() {
        if ifs.contains(&first) {
            return Some((1, is_ifs_ws(first, ifs, bash_ws)));
        }
        return None;
    }
    if locale.is_utf8() {
        let ch = std::str::from_utf8(slice)
            .ok()
            .and_then(|s| s.chars().next());
        if let Some(c) = ch
            && let Ok(ifs_str) = std::str::from_utf8(ifs)
        {
            if ifs_str.contains(c) {
                let ws = matches!(c, ' ' | '\t' | '\n')
                    || (bash_ws && matches!(c, '\r' | '\x0b' | '\x0c'));
                return Some((c.len_utf8(), ws));
            }
            return None;
        }
        return if ifs.contains(&first) {
            Some((1, is_ifs_ws(first, ifs, bash_ws)))
        } else {
            None
        };
    }
    let clen = locale.char_len(slice);
    let ch = &slice[..clen];
    let mut j = 0;
    while j < ifs.len() {
        let ilen = locale.char_len(&ifs[j..]);
        if &ifs[j..j + ilen] == ch {
            let ws = clen == 1 && is_ifs_ws_byte(first, bash_ws);
            return Some((clen, ws));
        }
        j += ilen;
    }
    None
}

pub(crate) fn split_ifs_all_escaped(
    line: &[u8],
    ifs: &SmallBytes,
    locale: &CtypeLocale,
    bash_ws: bool,
    escaped: &[bool],
) -> Vec<SmallBytes> {
    let ifs_b = ifs.as_bytes();
    if ifs_b.is_empty() {
        return if line.is_empty() {
            Vec::new()
        } else {
            vec![SmallBytes::from_slice(line)]
        };
    }
    let is_esc = |idx: usize| escaped.get(idx).copied().unwrap_or(false);
    let mut fields = Vec::new();
    let mut i = 0;
    while i < line.len() {
        if !is_esc(i)
            && let Some((len, true)) = next_ifs_match(&line[i..], ifs_b, locale, bash_ws)
        {
            i += len;
        } else {
            break;
        }
    }
    while i < line.len() {
        let start = i;
        while i < line.len()
            && (is_esc(i) || next_ifs_match(&line[i..], ifs_b, locale, bash_ws).is_none())
        {
            i += locale.char_len(&line[i..]).max(1);
        }
        fields.push(SmallBytes::from_slice(&line[start..i]));
        let mut saw_non_ws = false;
        while i < line.len() {
            if is_esc(i) {
                break;
            }
            let Some((len, ws)) = next_ifs_match(&line[i..], ifs_b, locale, bash_ws) else {
                break;
            };
            if !ws {
                if saw_non_ws {
                    fields.push(SmallBytes::empty());
                }
                saw_non_ws = true;
            }
            i += len;
        }
    }
    fields
}

/// Splits `line` into at most `n` fields for `read`. The last one gets the rest of the line.
///
/// Bash drops the delimiter after the last field when the rest is one field (`lone_rest`), so
/// `a:b:` gives `a` and `b`, but `a:b:c:` gives `a` and `b:c:`. Zsh keeps it.
pub(crate) fn split_ifs_n_escaped(
    line: &[u8],
    ifs: &SmallBytes,
    n: usize,
    locale: &CtypeLocale,
    lone_rest: bool,
    escaped: &[bool],
) -> Vec<SmallBytes> {
    let ifs_b = ifs.as_bytes();
    if ifs_b.is_empty() {
        return vec![SmallBytes::from_slice(line)];
    }
    let bash_ws = lone_rest;
    let is_esc = |idx: usize| escaped.get(idx).copied().unwrap_or(false);
    let mut fields = Vec::with_capacity(n);
    let mut i = 0;
    while i < line.len()
        && !is_esc(i)
        && let Some((len, true)) = next_ifs_match(&line[i..], ifs_b, locale, bash_ws)
    {
        i += len;
    }
    while fields.len() + 1 < n && i < line.len() {
        let (field, next) = next_ifs_field(line, i, ifs_b, locale, bash_ws, escaped);
        fields.push(SmallBytes::from_slice(field));
        i = next;
    }
    if i < line.len() {
        let (field, next) = next_ifs_field(line, i, ifs_b, locale, bash_ws, escaped);
        let rest = if lone_rest && next == line.len() {
            field
        } else if lone_rest {
            trim_ifs_ws_opts(&line[i..], ifs_b, bash_ws, &[], 0)
        } else {
            trim_ifs_ws_opts(&line[i..], ifs_b, bash_ws, escaped, i)
        };
        fields.push(SmallBytes::from_slice(rest));
    }
    fields
}

/// The field of `line` at `start`, and where the one after its delimiter begins.
fn next_ifs_field<'a>(
    line: &'a [u8],
    start: usize,
    ifs: &[u8],
    locale: &CtypeLocale,
    bash_ws: bool,
    escaped: &[bool],
) -> (&'a [u8], usize) {
    let is_esc = |idx: usize| escaped.get(idx).copied().unwrap_or(false);
    let mut i = start;
    while i < line.len()
        && (is_esc(i) || next_ifs_match(&line[i..], ifs, locale, bash_ws).is_none())
    {
        i += locale.char_len(&line[i..]).max(1);
    }
    let field = &line[start..i];
    let mut saw_delimiter = false;
    while i < line.len()
        && !is_esc(i)
        && let Some((len, space)) = next_ifs_match(&line[i..], ifs, locale, bash_ws)
    {
        if !space {
            if saw_delimiter {
                break;
            }
            saw_delimiter = true;
        }
        i += len;
    }
    (field, i)
}
