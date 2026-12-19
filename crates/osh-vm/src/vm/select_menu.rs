//! The menu that `select` prints.

use osh_core::{DialectId, SmallBytes};
use osh_state::{HotOptions, ShellState};

use crate::expand::locale::{decode_first_utf8_char, is_utf8_locale_state};

struct Screen {
    columns: usize,
    lines: usize,
    utf8: bool,
}

/// Lays out the menu of `items` as the dialect does.
pub(super) fn format_select_menu(state: &ShellState, items: &[SmallBytes]) -> Vec<u8> {
    let dimension = |name: &[u8]| {
        let sym = state.interner.lookup(name)?;
        let slot = state.scopes.get(sym, state.policy.scope_mode)?;
        let text = slot.value.as_ref()?.to_scalar_bytes(b' ');
        let number = std::str::from_utf8(text.as_bytes()).ok()?.trim();
        number.parse().ok().filter(|&n| n > 0)
    };
    let screen = Screen {
        columns: dimension(b"COLUMNS").unwrap_or(80),
        lines: dimension(b"LINES").unwrap_or(24),
        utf8: state.hot_opt(HotOptions::MULTIBYTE) && is_utf8_locale_state(state),
    };
    if state.policy.dialect == DialectId::Zsh {
        zsh_menu(&screen, items)
    } else {
        bash_menu(&screen, items)
    }
}

/// Follows `selectlist` in `Src/loop.c` of Zsh.
fn zsh_menu(screen: &Screen, items: &[SmallBytes]) -> Vec<u8> {
    let ndigits = items.len().max(1).to_string().len();
    let longest = items
        .iter()
        .map(|it| display_width(it.as_bytes(), screen.utf8))
        .max()
        .unwrap_or(0);
    let fw = ndigits + 2 + longest + 2;
    let avail = screen.columns.saturating_sub(1);
    let ncols = avail / fw.max(1);
    let mut out = Vec::new();
    if ncols == 0 {
        let max_rows = if screen.lines > 2 {
            (screen.lines - 2).min(items.len())
        } else {
            items.len()
        };
        for (i, item) in items.iter().take(max_rows).enumerate() {
            out.extend_from_slice(format!("{}) ", i + 1).as_bytes());
            out.extend_from_slice(item.as_bytes());
            out.push(b'\n');
        }
        return out;
    }
    let colw = avail / ncols;
    let nrows = items.len().div_ceil(ncols);
    let page_rows = if screen.lines > 2 {
        (screen.lines - 2).min(nrows)
    } else {
        nrows
    };
    for row in 0..page_rows {
        for col in 0..ncols {
            let idx = col * nrows + row;
            if idx >= items.len() {
                break;
            }
            let num = format!("{}) ", idx + 1);
            let item = items[idx].as_bytes();
            let used = num.len() + display_width(item, screen.utf8);
            out.extend_from_slice(num.as_bytes());
            out.extend_from_slice(item);
            let pad = colw.saturating_sub(used);
            out.resize(out.len() + pad, b' ');
        }
        out.push(b'\n');
    }
    out
}

/// Follows `print_select_list` in `execute_cmd.c` of Bash.
fn bash_menu(screen: &Screen, items: &[SmallBytes]) -> Vec<u8> {
    const TAB: usize = 8;
    let digits = |number: usize| number.max(1).to_string().len();
    let widths: Vec<usize> = items
        .iter()
        .map(|item| display_width(item.as_bytes(), screen.utf8))
        .collect();
    let longest = widths.iter().copied().max().unwrap_or(0);
    let cell = longest + digits(items.len()) + 2 + 2;
    let mut columns = (screen.columns / cell).max(1);
    let mut rows = items.len().div_ceil(columns);
    if rows == 1 {
        rows = items.len().div_ceil(rows);
        columns = 1;
    }
    let mut out = Vec::new();
    for row in 0..rows {
        let mut start = 0;
        let mut end = 0;
        for idx in (row..items.len()).step_by(rows).take(columns) {
            while end < start {
                let next_stop = (end / TAB + 1) * TAB;
                let (byte, reached) = if next_stop <= start {
                    (b'\t', next_stop)
                } else {
                    (b' ', end + 1)
                };
                out.push(byte);
                end = reached;
            }
            let width = digits(if start == 0 { rows } else { items.len() });
            out.extend_from_slice(format!("{:width$}) ", idx + 1).as_bytes());
            out.extend_from_slice(items[idx].as_bytes());
            end += width + 2 + widths[idx];
            start += cell;
        }
        out.push(b'\n');
    }
    out
}

fn display_width(bytes: &[u8], utf8: bool) -> usize {
    if !utf8 {
        return bytes.len();
    }
    let mut width = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] < 0x80 {
            if bytes[i] >= 0x20 && bytes[i] != 0x7f {
                width += 1;
            }
            i += 1;
        } else if let Some(ch) = decode_first_utf8_char(&bytes[i..]) {
            width += char_width(ch);
            i += ch.len_utf8();
        } else {
            width += 1;
            i += 1;
        }
    }
    width
}

fn char_width(ch: char) -> usize {
    let cp = ch as u32;
    if matches!(
        cp,
        0x0300..=0x036F
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x200B..=0x200F
            | 0x20D0..=0x20FF
            | 0xFE20..=0xFE2F
            | 0xFEFF
    ) {
        return 0;
    }
    if matches!(
        cp,
        0x1100..=0x115F
            | 0x2329..=0x232A
            | 0x2E80..=0x303E
            | 0x3040..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF01..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x20000..=0x3FFFD
    ) {
        return 2;
    }
    1
}
