//! Pure ZLE Vi motions (horizontal, vertical with `lastcol`, bracket match, char find,
//! all 8 word motions with multibyte/blank-line semantics, and mark jumps).

use crate::vi::lines::{
    clamp_boundary, clamp_vicmd_cursor, first_non_blank, line_bounds, line_col_char,
    next_char_byte, next_line_bounds, prev_char_byte, prev_char_in_range, prev_line_bounds,
    vicmd_byte_at_col,
};

/// Motion inclusivity / linewise classification used by Vi operators (`d`, `c`, `y`, `>`, `<`).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum MotionKind {
    CharExclusive,
    CharInclusive,
    Linewise,
}

/// Direction and inclusivity of `f`/`F`/`t`/`T` character searches.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum FindDir {
    /// `f`: forward onto target character.
    Forward,
    /// `F`: backward onto target character.
    Backward,
    /// `t`: forward to character immediately before target.
    ForwardSkip,
    /// `T`: backward to character immediately after target.
    BackwardSkip,
}

impl FindDir {
    /// Reverses the search direction (for `,` / `vi-rev-repeat-find`).
    #[must_use]
    pub(crate) const fn reverse(self) -> Self {
        match self {
            Self::Forward => Self::Backward,
            Self::Backward => Self::Forward,
            Self::ForwardSkip => Self::BackwardSkip,
            Self::BackwardSkip => Self::ForwardSkip,
        }
    }

    #[must_use]
    pub(crate) const fn is_forward(self) -> bool {
        matches!(self, Self::Forward | Self::ForwardSkip)
    }
}

/// Result of computing a pure Vi motion.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) struct MotionOutcome {
    /// Destination byte offset in `BUFFER`.
    pub target: usize,
    /// Default operator range mode for this motion.
    pub kind: MotionKind,
    /// Updated `lastcol` value: `Some(col)` preserves/sets it, `None` clears it.
    pub next_lastcol: Option<usize>,
    /// True if motion was a vertical `-`/`+` that explicitly forces cursor to first non-blank.
    pub force_first_non_blank: bool,
}

#[derive(Copy, Clone, Eq, PartialEq)]
pub(crate) enum ViClass {
    Blank,
    Newline,
    Word,
    Punct,
}

#[inline]
#[must_use]
pub(crate) fn classify_char(ch: char) -> ViClass {
    if ch == '\n' {
        ViClass::Newline
    } else if ch == ' ' || ch == '\t' || ch.is_whitespace() {
        ViClass::Blank
    } else if ch.is_alphanumeric() || ch == '_' {
        ViClass::Word
    } else {
        ViClass::Punct
    }
}

#[inline]
#[must_use]
fn same_word_class(a: ViClass, b: ViClass, big_word: bool) -> bool {
    if big_word {
        !matches!(a, ViClass::Blank | ViClass::Newline)
            && !matches!(b, ViClass::Blank | ViClass::Newline)
    } else {
        a == b && matches!(a, ViClass::Word | ViClass::Punct)
    }
}

#[inline]
#[must_use]
fn is_empty_line_nl(text: &str, pos: usize) -> bool {
    text.as_bytes().get(pos) == Some(&b'\n') && (pos == 0 || text.as_bytes()[pos - 1] == b'\n')
}

/// Horizontal `h` (`vi-backward-char`): stays on the current line.
#[must_use]
pub(crate) fn move_left_on_line(text: &str, cursor: usize, count: usize) -> Option<MotionOutcome> {
    let (ls, _) = line_bounds(text, cursor);
    if cursor <= ls {
        return None;
    }
    let mut pos = cursor;
    for _ in 0..count.max(1) {
        if pos <= ls {
            break;
        }
        pos = prev_char_byte(text, pos);
    }
    Some(MotionOutcome {
        target: pos,
        kind: MotionKind::CharExclusive,
        next_lastcol: None,
        force_first_non_blank: false,
    })
}

/// Horizontal `l` (`vi-forward-char`): stays on the current line.
/// When `for_operator` is `true`, allows advancing to `line_end` so `cl`/`dl` at EOL work.
#[must_use]
pub(crate) fn move_right_on_line(
    text: &str,
    cursor: usize,
    count: usize,
    for_operator: bool,
) -> Option<MotionOutcome> {
    let (ls, le) = line_bounds(text, cursor);
    if ls == le || cursor >= le {
        return None;
    }
    let last_char = prev_char_in_range(text, ls, le);
    let mut pos = cursor;
    let mut moved = false;
    for _ in 0..count.max(1) {
        if for_operator {
            if pos >= le {
                break;
            }
            pos = next_char_byte(text, pos);
            moved = true;
        } else {
            if pos >= last_char {
                break;
            }
            pos = next_char_byte(text, pos);
            moved = true;
        }
    }
    if !moved {
        return None;
    }
    Some(MotionOutcome {
        target: pos,
        kind: MotionKind::CharExclusive,
        next_lastcol: None,
        force_first_non_blank: false,
    })
}

/// `0` (`vi-beginning-of-line`): start of current line.
#[must_use]
pub(crate) fn move_line_start(text: &str, cursor: usize) -> MotionOutcome {
    let (ls, _) = line_bounds(text, cursor);
    MotionOutcome {
        target: ls,
        kind: MotionKind::CharExclusive,
        next_lastcol: None,
        force_first_non_blank: false,
    }
}

/// `^` (`vi-first-non-blank`): first non-blank character on current line.
#[must_use]
pub(crate) fn move_first_non_blank(text: &str, cursor: usize) -> MotionOutcome {
    let (ls, le) = line_bounds(text, cursor);
    MotionOutcome {
        target: first_non_blank(text, ls, le),
        kind: MotionKind::CharExclusive,
        next_lastcol: None,
        force_first_non_blank: false,
    }
}

/// `$` (`vi-end-of-line`): end of current line (or `count - 1` lines down).
#[must_use]
pub(crate) fn move_line_end(text: &str, cursor: usize, count: usize) -> MotionOutcome {
    let (mut ls, mut le) = line_bounds(text, cursor);
    for _ in 1..count.max(1) {
        let Some(next) = next_line_bounds(text, ls) else {
            break;
        };
        ls = next.0;
        le = next.1;
    }
    let target = if ls == le {
        ls
    } else {
        prev_char_in_range(text, ls, le)
    };
    MotionOutcome {
        target,
        kind: MotionKind::CharInclusive,
        next_lastcol: None,
        force_first_non_blank: false,
    }
}

/// `|` (`vi-goto-column`): 1-based column on the current line.
#[must_use]
pub(crate) fn move_goto_column(text: &str, cursor: usize, col_1based: usize) -> MotionOutcome {
    let (ls, le) = line_bounds(text, cursor);
    let col0 = col_1based.saturating_sub(1);
    let target = vicmd_byte_at_col(text, ls, le, col0);
    MotionOutcome {
        target,
        kind: MotionKind::CharExclusive,
        next_lastcol: None,
        force_first_non_blank: false,
    }
}

/// Vertical `k` / `-` (`up-line` / `vi-up-line-or-history`) within multiline `BUFFER`.
#[must_use]
pub(crate) fn move_up_lines(
    text: &str,
    cursor: usize,
    count: usize,
    lastcol: Option<usize>,
    to_first_non_blank: bool,
) -> Option<MotionOutcome> {
    let preferred = lastcol.unwrap_or_else(|| line_col_char(text, cursor));
    let (mut ls, mut le) = line_bounds(text, cursor);
    let mut moved = false;
    for _ in 0..count.max(1) {
        let Some(prev) = prev_line_bounds(text, ls) else {
            break;
        };
        ls = prev.0;
        le = prev.1;
        moved = true;
    }
    if !moved {
        return None;
    }
    let target = if to_first_non_blank {
        first_non_blank(text, ls, le)
    } else {
        vicmd_byte_at_col(text, ls, le, preferred)
    };
    Some(MotionOutcome {
        target,
        kind: MotionKind::Linewise,
        next_lastcol: (!to_first_non_blank).then_some(preferred),
        force_first_non_blank: to_first_non_blank,
    })
}

/// Vertical `j` / `+` (`down-line` / `vi-down-line-or-history`) within multiline `BUFFER`.
#[must_use]
pub(crate) fn move_down_lines(
    text: &str,
    cursor: usize,
    count: usize,
    lastcol: Option<usize>,
    to_first_non_blank: bool,
) -> Option<MotionOutcome> {
    let preferred = lastcol.unwrap_or_else(|| line_col_char(text, cursor));
    let (mut ls, mut le) = line_bounds(text, cursor);
    let mut moved = false;
    for _ in 0..count.max(1) {
        let Some(next) = next_line_bounds(text, ls) else {
            break;
        };
        ls = next.0;
        le = next.1;
        moved = true;
    }
    if !moved {
        return None;
    }
    let target = if to_first_non_blank {
        first_non_blank(text, ls, le)
    } else {
        vicmd_byte_at_col(text, ls, le, preferred)
    };
    Some(MotionOutcome {
        target,
        kind: MotionKind::Linewise,
        next_lastcol: (!to_first_non_blank).then_some(preferred),
        force_first_non_blank: to_first_non_blank,
    })
}

/// `%` (`vi-match-bracket`): matches `()`, `[]`, `{}` with nesting depth across `BUFFER`.
#[must_use]
pub(crate) fn move_match_bracket(text: &str, cursor: usize) -> Option<MotionOutcome> {
    let cursor = clamp_boundary(text, cursor);
    let (_, le) = line_bounds(text, cursor);
    let mut start_pos = None;
    for (rel, ch) in text[cursor..le].char_indices() {
        if matches!(ch, '(' | ')' | '[' | ']' | '{' | '}') {
            start_pos = Some((cursor + rel, ch));
            break;
        }
    }
    let (bpos, ch) = start_pos?;
    let (mate, forward) = match ch {
        '(' => (')', true),
        '[' => (']', true),
        '{' => ('}', true),
        ')' => ('(', false),
        ']' => ('[', false),
        '}' => ('{', false),
        _ => return None,
    };
    let mut depth = 0usize;
    if forward {
        for (rel, c) in text[bpos..].char_indices() {
            if c == ch {
                depth += 1;
            } else if c == mate {
                depth -= 1;
                if depth == 0 {
                    return Some(MotionOutcome {
                        target: bpos + rel,
                        kind: MotionKind::CharInclusive,
                        next_lastcol: None,
                        force_first_non_blank: false,
                    });
                }
            }
        }
    } else {
        let end = bpos + ch.len_utf8();
        for (idx, c) in text[..end].char_indices().rev() {
            if c == ch {
                depth += 1;
            } else if c == mate {
                depth -= 1;
                if depth == 0 {
                    return Some(MotionOutcome {
                        target: idx,
                        kind: MotionKind::CharInclusive,
                        next_lastcol: None,
                        force_first_non_blank: false,
                    });
                }
            }
        }
    }
    None
}

/// `f`/`F`/`t`/`T` character find on the current line.
#[must_use]
pub(crate) fn move_find_char(
    text: &str,
    cursor: usize,
    dir: FindDir,
    needle: char,
    count: usize,
) -> Option<MotionOutcome> {
    let cursor = clamp_boundary(text, cursor);
    let (ls, le) = line_bounds(text, cursor);
    let count = count.max(1);
    let mut found = None;
    let mut seen = 0usize;

    if dir.is_forward() {
        let start = if dir == FindDir::ForwardSkip {
            let after_cur = next_char_byte(text, cursor);
            if after_cur < le {
                next_char_byte(text, after_cur)
            } else {
                le
            }
        } else {
            next_char_byte(text, cursor)
        };
        if start < le {
            for (rel, ch) in text[start..le].char_indices() {
                if ch == needle {
                    seen += 1;
                    if seen == count {
                        let hit = start + rel;
                        found = Some(if dir == FindDir::ForwardSkip {
                            prev_char_byte(text, hit)
                        } else {
                            hit
                        });
                        break;
                    }
                }
            }
        }
    } else {
        let end = if dir == FindDir::BackwardSkip {
            if cursor > ls {
                prev_char_byte(text, cursor)
            } else {
                ls
            }
        } else {
            cursor
        };
        if end > ls {
            for (rel, ch) in text[ls..end].char_indices().rev() {
                if ch == needle {
                    seen += 1;
                    if seen == count {
                        let hit = ls + rel;
                        found = Some(if dir == FindDir::BackwardSkip {
                            next_char_byte(text, hit)
                        } else {
                            hit
                        });
                        break;
                    }
                }
            }
        }
    }

    let target = found?;
    let kind = if dir.is_forward() {
        MotionKind::CharInclusive
    } else {
        MotionKind::CharExclusive
    };
    Some(MotionOutcome {
        target,
        kind,
        next_lastcol: None,
        force_first_non_blank: false,
    })
}

/// `w` (`big_word = false`) and `W` (`big_word = true`) matching Zsh `vi-forward[-blank]-word`.
#[must_use]
pub(crate) fn move_forward_word(
    text: &str,
    cursor: usize,
    count: usize,
    big_word: bool,
    for_operator: bool,
    for_change: bool,
) -> Option<MotionOutcome> {
    let mut pos = clamp_boundary(text, cursor);
    if pos >= text.len() {
        return None;
    }
    let count = count.max(1);
    for step in 0..count {
        let is_last = step + 1 == count;
        let Some(first_ch) = text[pos..].chars().next() else {
            break;
        };
        let first_cls = classify_char(first_ch);

        // Special case for `cw` on the final repetition when starting on non-whitespace:
        // stop at the end of the current word without consuming trailing whitespace.
        if for_change && is_last && !matches!(first_cls, ViClass::Blank | ViClass::Newline) {
            while let Some(ch) = text[pos..].chars().next() {
                if !same_word_class(first_cls, classify_char(ch), big_word) {
                    break;
                }
                pos += ch.len_utf8();
            }
            return Some(MotionOutcome {
                target: pos,
                kind: MotionKind::CharExclusive,
                next_lastcol: None,
                force_first_non_blank: false,
            });
        }

        if !matches!(first_cls, ViClass::Blank | ViClass::Newline) {
            while let Some(ch) = text[pos..].chars().next() {
                if !same_word_class(first_cls, classify_char(ch), big_word) {
                    break;
                }
                pos += ch.len_utf8();
            }
        } else if first_cls == ViClass::Newline {
            pos += 1;
        }

        // Skip blanks and newlines, stopping at any empty line (`\n` after `\n`).
        while let Some(ch) = text[pos..].chars().next() {
            match classify_char(ch) {
                ViClass::Blank => pos += ch.len_utf8(),
                ViClass::Newline => {
                    if is_empty_line_nl(text, pos) {
                        break;
                    }
                    pos += 1;
                }
                ViClass::Word | ViClass::Punct => break,
            }
        }
    }

    let target = if for_operator {
        pos
    } else {
        clamp_vicmd_cursor(text, pos)
    };
    Some(MotionOutcome {
        target,
        kind: MotionKind::CharExclusive,
        next_lastcol: None,
        force_first_non_blank: false,
    })
}

/// `e` (`big_word = false`) and `E` (`big_word = true`) matching Zsh `vi-forward[-blank]-word-end`.
#[must_use]
pub(crate) fn move_forward_word_end(
    text: &str,
    cursor: usize,
    count: usize,
    big_word: bool,
) -> Option<MotionOutcome> {
    let mut pos = clamp_boundary(text, cursor);
    if pos >= text.len() {
        return None;
    }
    let mut moved = false;
    for _ in 0..count.max(1) {
        let next = next_char_byte(text, pos);
        if next >= text.len() {
            break;
        }
        pos = next;
        // Skip all whitespace including newlines / empty lines.
        while let Some(ch) = text[pos..].chars().next() {
            if !matches!(classify_char(ch), ViClass::Blank | ViClass::Newline) {
                break;
            }
            pos += ch.len_utf8();
        }
        let Some(first_ch) = text[pos..].chars().next() else {
            break;
        };
        let cls = classify_char(first_ch);
        let mut last = pos;
        while let Some(ch) = text[pos..].chars().next() {
            if !same_word_class(cls, classify_char(ch), big_word) {
                break;
            }
            last = pos;
            pos += ch.len_utf8();
        }
        pos = last;
        moved = true;
    }
    if !moved && pos == cursor {
        return None;
    }
    Some(MotionOutcome {
        target: pos,
        kind: MotionKind::CharInclusive,
        next_lastcol: None,
        force_first_non_blank: false,
    })
}

/// `b` (`big_word = false`) and `B` (`big_word = true`) matching Zsh `vi-backward[-blank]-word`.
#[must_use]
pub(crate) fn move_backward_word(
    text: &str,
    cursor: usize,
    count: usize,
    big_word: bool,
) -> Option<MotionOutcome> {
    let mut pos = clamp_boundary(text, cursor);
    if pos == 0 {
        return None;
    }
    for _ in 0..count.max(1) {
        if pos == 0 {
            break;
        }
        pos = prev_char_byte(text, pos);
        // Skip whitespace backward, stopping on empty lines.
        while let Some(ch) = text[pos..].chars().next() {
            match classify_char(ch) {
                ViClass::Newline if is_empty_line_nl(text, pos) => break,
                ViClass::Blank | ViClass::Newline => {
                    if pos == 0 {
                        break;
                    }
                    pos = prev_char_byte(text, pos);
                }
                ViClass::Word | ViClass::Punct => break,
            }
        }
        let Some(ch) = text[pos..].chars().next() else {
            break;
        };
        let cls = classify_char(ch);
        if matches!(cls, ViClass::Word | ViClass::Punct) {
            while pos > 0 {
                let p = prev_char_byte(text, pos);
                if let Some(pch) = text[p..].chars().next()
                    && same_word_class(cls, classify_char(pch), big_word)
                {
                    pos = p;
                } else {
                    break;
                }
            }
        }
    }
    Some(MotionOutcome {
        target: pos,
        kind: MotionKind::CharExclusive,
        next_lastcol: None,
        force_first_non_blank: false,
    })
}

/// `ge` (`big_word = false`) and `gE` (`big_word = true`) matching Zsh `vi-backward[-blank]-word-end`.
#[must_use]
pub(crate) fn move_backward_word_end(
    text: &str,
    cursor: usize,
    count: usize,
    big_word: bool,
) -> Option<MotionOutcome> {
    let mut pos = clamp_boundary(text, cursor);
    if pos == 0 {
        return None;
    }
    for _ in 0..count.max(1) {
        if pos == 0 {
            break;
        }
        // Step out of the current word if currently on a non-whitespace char.
        if let Some(cur_ch) = text[pos..].chars().next() {
            let cur_cls = classify_char(cur_ch);
            if matches!(cur_cls, ViClass::Word | ViClass::Punct) {
                let mut p = pos;
                loop {
                    if p == 0 {
                        pos = 0;
                        break;
                    }
                    let prev = prev_char_byte(text, p);
                    let pch = text[prev..].chars().next().unwrap_or(' ');
                    if same_word_class(cur_cls, classify_char(pch), big_word) {
                        p = prev;
                    } else {
                        pos = prev;
                        break;
                    }
                }
            } else {
                pos = prev_char_byte(text, pos);
            }
        } else {
            pos = prev_char_byte(text, pos);
        }

        // Skip whitespace backward; `ge` stops on empty lines, `gE` skips them.
        while let Some(ch) = text[pos..].chars().next() {
            match classify_char(ch) {
                ViClass::Newline if !big_word && is_empty_line_nl(text, pos) => break,
                ViClass::Blank | ViClass::Newline => {
                    if pos == 0 {
                        break;
                    }
                    pos = prev_char_byte(text, pos);
                }
                ViClass::Word | ViClass::Punct => break,
            }
        }
    }
    Some(MotionOutcome {
        target: pos,
        kind: MotionKind::CharInclusive,
        next_lastcol: None,
        force_first_non_blank: false,
    })
}
