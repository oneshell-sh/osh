//! Terminal cell-width, tab-stop, and UTF-8 stepping helpers for screen rendering.

#[inline]
pub(super) fn advance_tab(cols: usize, row: &mut usize, col: &mut usize) {
    if *col >= cols {
        *row += 1;
        *col = 0;
    }
    let step = 8 - (*col % 8);
    *col = (*col + step).min(cols.saturating_sub(1));
}

#[inline]
pub(super) fn advance_cell_width(w: usize, cols: usize, row: &mut usize, col: &mut usize) {
    if w == 0 {
        return;
    }
    if *col >= cols || (*col > 0 && *col + w > cols) {
        *row += 1;
        *col = 0;
    }
    *col += w;
    if *col > cols {
        *row += (*col - 1) / cols;
        *col = ((*col - 1) % cols) + 1;
    }
}

pub(super) fn decode_one_utf8(bytes: &[u8]) -> (char, usize) {
    let max_len = bytes.len().min(4);
    for len in 1..=max_len {
        if let Ok(s) = std::str::from_utf8(&bytes[..len])
            && let Some(ch) = s.chars().next()
        {
            return (ch, len);
        }
    }
    ('\u{FFFD}', 1)
}

pub(super) fn char_display_width(ch: char) -> usize {
    let cp = ch as u32;
    if ch.is_control()
        || matches!(
            cp,
            0x0300..=0x036f
                | 0x1ab0..=0x1aff
                | 0x1dc0..=0x1dff
                | 0x200b..=0x200f
                | 0x202a..=0x202e
                | 0x2060..=0x206f
                | 0x20d0..=0x20ff
                | 0xfe00..=0xfe0f
                | 0xfe20..=0xfe2f
                | 0xfeff
                | 0x1f3fb..=0x1f3ff
                | 0xe0020..=0xe007f
                | 0xe0100..=0xe01ef
        )
    {
        return 0;
    }
    if matches!(
        cp,
        0x1100..=0x115f
            | 0x2329..=0x232a
            | 0x2614..=0x2615
            | 0x2648..=0x2653
            | 0x267f
            | 0x2693
            | 0x26a1
            | 0x26aa..=0x26ab
            | 0x26bd..=0x26be
            | 0x26c4..=0x26c5
            | 0x26ce
            | 0x26d4
            | 0x26ea
            | 0x26f2..=0x26f3
            | 0x26f5
            | 0x26fa
            | 0x26fd
            | 0x2705
            | 0x270a..=0x270b
            | 0x2728
            | 0x274c
            | 0x274e
            | 0x2753..=0x2755
            | 0x2757
            | 0x2795..=0x2797
            | 0x27b0
            | 0x27bf
            | 0x2e80..=0x303e
            | 0x3041..=0x33bf
            | 0x3400..=0x4dbf
            | 0x4e00..=0xa4cf
            | 0xac00..=0xd7a3
            | 0xf900..=0xfaff
            | 0xfe10..=0xfe19
            | 0xfe30..=0xfe6b
            | 0xff01..=0xff60
            | 0xffe0..=0xffe6
            | 0x1f300..=0x1faff
            | 0x20000..=0x3fffd
    ) {
        2
    } else {
        1
    }
}
