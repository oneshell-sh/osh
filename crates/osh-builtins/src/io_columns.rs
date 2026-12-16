//! Columnar formatting and IFS splitting helpers for `print` and `read` builtins.

use osh_core::SmallBytes;
use osh_state::ShellState;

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

fn is_ifs_ws(b: u8, ifs: &[u8]) -> bool {
    matches!(b, b' ' | b'\t' | b'\n') && ifs.contains(&b)
}

pub(crate) fn trim_ifs_ws<'a>(mut s: &'a [u8], ifs: &[u8]) -> &'a [u8] {
    while let Some(&first) = s.first() {
        if is_ifs_ws(first, ifs) {
            s = &s[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = s.last() {
        if is_ifs_ws(last, ifs) {
            s = &s[..s.len() - 1];
        } else {
            break;
        }
    }
    s
}

pub(crate) fn split_ifs_all(line: &[u8], ifs: &SmallBytes) -> Vec<SmallBytes> {
    let ifs_b = ifs.as_bytes();
    if ifs_b.is_empty() {
        return if line.is_empty() {
            Vec::new()
        } else {
            vec![SmallBytes::from_slice(line)]
        };
    }
    let mut fields = Vec::new();
    let mut i = 0;
    while i < line.len() && is_ifs_ws(line[i], ifs_b) {
        i += 1;
    }
    while i < line.len() {
        let start = i;
        while i < line.len() && !ifs_b.contains(&line[i]) {
            i += 1;
        }
        fields.push(SmallBytes::from_slice(&line[start..i]));
        let mut saw_non_ws = false;
        while i < line.len() && ifs_b.contains(&line[i]) {
            if !is_ifs_ws(line[i], ifs_b) {
                if saw_non_ws {
                    fields.push(SmallBytes::empty());
                }
                saw_non_ws = true;
            }
            i += 1;
        }
    }
    fields
}

pub(crate) fn split_ifs_n(line: &[u8], ifs: &SmallBytes, n: usize) -> Vec<SmallBytes> {
    let ifs_b = ifs.as_bytes();
    if ifs_b.is_empty() {
        return vec![SmallBytes::from_slice(line)];
    }
    let mut fields = Vec::with_capacity(n);
    let mut i = 0;
    while i < line.len() && is_ifs_ws(line[i], ifs_b) {
        i += 1;
    }
    while fields.len() + 1 < n && i < line.len() {
        let start = i;
        while i < line.len() && !ifs_b.contains(&line[i]) {
            i += 1;
        }
        fields.push(SmallBytes::from_slice(&line[start..i]));
        let mut consumed_non_ws = false;
        while i < line.len() && ifs_b.contains(&line[i]) {
            if !is_ifs_ws(line[i], ifs_b) {
                if consumed_non_ws {
                    break;
                }
                consumed_non_ws = true;
            }
            i += 1;
        }
    }
    if i < line.len() {
        let rest = trim_ifs_ws(&line[i..], ifs_b);
        fields.push(SmallBytes::from_slice(rest));
    }
    fields
}
