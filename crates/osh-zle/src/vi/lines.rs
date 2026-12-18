//! Pure multiline buffer geometry helpers for ZLE Vi mode.

/// Returns `(line_start, line_end)` byte offsets for the line containing `pos`,
/// where `line_end` is the byte offset of the terminating `\n` or `text.len()`.
#[must_use]
pub(crate) fn line_bounds(text: &str, pos: usize) -> (usize, usize) {
    let pos = clamp_boundary(text, pos);
    let start = text[..pos].rfind('\n').map_or(0, |i| i + 1);
    let end = text[pos..].find('\n').map_or(text.len(), |i| pos + i);
    (start, end)
}

/// Returns `(prev_start, prev_end)` for the line immediately above the line containing `pos`.
#[must_use]
pub(crate) fn prev_line_bounds(text: &str, pos: usize) -> Option<(usize, usize)> {
    let (start, _) = line_bounds(text, pos);
    if start == 0 {
        return None;
    }
    let prev_end = start - 1;
    let prev_start = text[..prev_end].rfind('\n').map_or(0, |i| i + 1);
    Some((prev_start, prev_end))
}

/// Returns `(next_start, next_end)` for the line immediately below the line containing `pos`.
#[must_use]
pub(crate) fn next_line_bounds(text: &str, pos: usize) -> Option<(usize, usize)> {
    let (_, end) = line_bounds(text, pos);
    if end >= text.len() {
        return None;
    }
    let next_start = end + 1;
    let next_end = text[next_start..]
        .find('\n')
        .map_or(text.len(), |i| next_start + i);
    Some((next_start, next_end))
}

/// Returns the 0-based Unicode character column of `pos` within its line.
#[must_use]
pub(crate) fn line_col_char(text: &str, pos: usize) -> usize {
    let pos = clamp_boundary(text, pos);
    let (start, _) = line_bounds(text, pos);
    text[start..pos].chars().count()
}

/// Returns the byte offset for 0-based `col_char` within `line_start..line_end`,
/// clamped to the last character of the line (or `line_start` for an empty line) in `vicmd`.
#[must_use]
pub(crate) fn vicmd_byte_at_col(
    text: &str,
    line_start: usize,
    line_end: usize,
    col: usize,
) -> usize {
    if line_start >= line_end {
        return line_start;
    }
    let line = &text[line_start..line_end];
    match line.char_indices().nth(col) {
        Some((rel, _)) => line_start + rel,
        None => prev_char_in_range(text, line_start, line_end),
    }
}

/// Returns the byte offset of the first non-blank (`' '` or `'\t'`) character in `line_start..line_end`,
/// or the last character / `line_start` if the line is all blanks or empty.
#[must_use]
pub(crate) fn first_non_blank(text: &str, line_start: usize, line_end: usize) -> usize {
    if line_start >= line_end {
        return line_start;
    }
    let line = &text[line_start..line_end];
    for (rel, ch) in line.char_indices() {
        if ch != ' ' && ch != '\t' {
            return line_start + rel;
        }
    }
    prev_char_in_range(text, line_start, line_end)
}

/// Clamps `pos` to a valid `vicmd` cursor position on its line: never lands on `\n` or EOF
/// when the line has at least one character.
#[must_use]
pub(crate) fn clamp_vicmd_cursor(text: &str, pos: usize) -> usize {
    let pos = clamp_boundary(text, pos);
    let (start, end) = line_bounds(text, pos);
    if start == end {
        return start;
    }
    if pos >= end {
        prev_char_in_range(text, start, end)
    } else {
        pos
    }
}

/// Returns the byte offset of the character immediately before `end` within `start..end`,
/// or `start` if `start >= end`.
#[must_use]
pub(crate) fn prev_char_in_range(text: &str, start: usize, end: usize) -> usize {
    if start >= end {
        return start;
    }
    text[start..end]
        .char_indices()
        .next_back()
        .map_or(start, |(rel, _)| start + rel)
}

/// Returns the byte offset immediately after the character at `pos` (clamped to `text.len()`).
#[must_use]
pub(crate) fn next_char_byte(text: &str, pos: usize) -> usize {
    let pos = clamp_boundary(text, pos);
    text[pos..]
        .chars()
        .next()
        .map_or(pos, |ch| pos + ch.len_utf8())
}

/// Returns the byte offset of the character immediately before `pos` (or `0` at start).
#[must_use]
pub(crate) fn prev_char_byte(text: &str, pos: usize) -> usize {
    let pos = clamp_boundary(text, pos);
    text[..pos]
        .char_indices()
        .next_back()
        .map_or(0, |(idx, _)| idx)
}

/// Computes the byte range to remove when deleting whole lines `first_start..=last_end`
/// (where `first_start` is the start of the first deleted line and `last_end` is the end
/// before `\n`/EOF of the last deleted line), plus the resulting cursor byte offset
/// (at the first non-blank of the surviving line).
///
/// Returns `(del_start, del_end, yanked_lines, post_cursor)`.
#[must_use]
pub(crate) fn delete_lines_geometry(
    text: &str,
    first_start: usize,
    last_end: usize,
) -> (usize, usize, String, usize) {
    let yanked = text[first_start..last_end].to_owned();
    let (del_start, del_end) = if last_end < text.len() && text.as_bytes()[last_end] == b'\n' {
        (first_start, last_end + 1)
    } else if first_start > 0 && text.as_bytes()[first_start - 1] == b'\n' {
        (first_start - 1, last_end)
    } else {
        (first_start, last_end)
    };
    let mut remaining = String::with_capacity(text.len().saturating_sub(del_end - del_start));
    remaining.push_str(&text[..del_start]);
    remaining.push_str(&text[del_end..]);
    let target_pos = if del_start < remaining.len() {
        del_start
    } else if !remaining.is_empty() {
        prev_char_byte(&remaining, remaining.len())
    } else {
        0
    };
    let (ls, le) = line_bounds(&remaining, target_pos);
    let post_cursor = first_non_blank(&remaining, ls, le);
    (del_start, del_end, yanked, post_cursor)
}

/// Counts characters remaining on the current line from `pos` (inclusive) up to `\n`/EOF.
#[must_use]
pub(crate) fn chars_remaining_on_line(text: &str, pos: usize) -> usize {
    let pos = clamp_boundary(text, pos);
    let (_, end) = line_bounds(text, pos);
    if pos >= end {
        return 0;
    }
    text[pos..end].chars().count()
}

/// Clamps `idx` downward to a valid UTF-8 character boundary within `text`.
#[must_use]
pub(crate) fn clamp_boundary(text: &str, idx: usize) -> usize {
    let mut i = idx.min(text.len());
    while i > 0 && !text.is_char_boundary(i) {
        i -= 1;
    }
    i
}
