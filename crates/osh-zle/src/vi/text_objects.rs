//! Zsh ZLE Vi text objects: `select-a-word` (`aw`), `select-in-word` (`iw`),
//! `select-a-blank-word` (`aW`), `select-in-blank-word` (`iW`),
//! `select-a-shell-word` (`aa`), and `select-in-shell-word` (`ia`).

use crate::vi::lines::{clamp_boundary, next_char_byte, prev_char_byte};
use crate::vi::motions::{ViClass, classify_char};

/// Kind of Vi text object.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum TextObjectKind {
    Around,
    Inner,
    AroundBlank,
    InnerBlank,
    AroundShell,
    InnerShell,
}

/// Resulting inclusive selection `(mark_byte, cursor_byte)` where `mark_byte` and `cursor_byte`
/// are character start offsets (or `end_byte` when exclusive for operators).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) struct TextObjectSpan {
    /// New `$MARK` byte offset (character start).
    pub mark: usize,
    /// New `$CURSOR` byte offset (character start of inclusive endpoint).
    pub cursor: usize,
    /// Half-open byte range `[start..end)` for immediate operator application.
    pub range_start: usize,
    pub range_end: usize,
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum WordAtomClass {
    Blank,
    Newline,
    Word,
    Punct,
}

fn atom_class(ch: char, big_word: bool) -> WordAtomClass {
    match classify_char(ch) {
        ViClass::Blank => WordAtomClass::Blank,
        ViClass::Newline => WordAtomClass::Newline,
        ViClass::Word => WordAtomClass::Word,
        ViClass::Punct => {
            if big_word {
                WordAtomClass::Word
            } else {
                WordAtomClass::Punct
            }
        }
    }
}

/// Finds the half-open byte span `[start..end)` of the contiguous same-class run containing `pos`.
fn run_bounds(text: &str, pos: usize, big_word: bool) -> Option<(usize, usize, WordAtomClass)> {
    let pos = clamp_boundary(text, pos);
    let ch = text[pos..].chars().next()?;
    let cls = atom_class(ch, big_word);
    let mut start = pos;
    while start > 0 {
        let p = prev_char_byte(text, start);
        if let Some(pch) = text[p..].chars().next()
            && atom_class(pch, big_word) == cls
        {
            start = p;
        } else {
            break;
        }
    }
    let mut end = pos + ch.len_utf8();
    while end < text.len() {
        if let Some(nch) = text[end..].chars().next()
            && atom_class(nch, big_word) == cls
        {
            end += nch.len_utf8();
        } else {
            break;
        }
    }
    Some((start, end, cls))
}

/// Computes `aw`/`iw`/`aW`/`iW`/`aa`/`ia` either fresh (operator-pending / brand new)
/// or extending an existing visual selection (`existing_visual = Some((mark, cursor))`).
#[must_use]
pub(crate) fn select_text_object(
    text: &str,
    cursor: usize,
    kind: TextObjectKind,
    count: usize,
    existing_visual: Option<(usize, usize)>,
) -> Option<TextObjectSpan> {
    if text.is_empty() {
        return None;
    }
    let count = count.max(1);
    match kind {
        TextObjectKind::Around => {
            select_word_object(text, cursor, count, true, false, existing_visual)
        }
        TextObjectKind::Inner => {
            select_word_object(text, cursor, count, false, false, existing_visual)
        }
        TextObjectKind::AroundBlank => {
            select_word_object(text, cursor, count, true, true, existing_visual)
        }
        TextObjectKind::InnerBlank => {
            select_word_object(text, cursor, count, false, true, existing_visual)
        }
        TextObjectKind::AroundShell => {
            select_shell_word_object(text, cursor, count, true, existing_visual)
        }
        TextObjectKind::InnerShell => {
            select_shell_word_object(text, cursor, count, false, existing_visual)
        }
    }
}

fn select_word_object(
    text: &str,
    cursor: usize,
    count: usize,
    around: bool,
    big_word: bool,
    existing_visual: Option<(usize, usize)>,
) -> Option<TextObjectSpan> {
    if let Some((mark, cur)) = existing_visual {
        return extend_visual_word_object(text, mark, cur, count, around, big_word);
    }

    let pos = clamp_boundary(text, cursor).min(prev_char_byte(text, text.len()));
    let (mut start, mut end, first_cls) = run_bounds(text, pos, big_word)?;

    if around {
        let mut took_trailing_blank = false;
        for rep in 0..count {
            if rep == 0 {
                if first_cls == WordAtomClass::Blank {
                    // On blanks: include the word immediately following the blanks.
                    if end < text.len()
                        && let Some((_, next_end, next_cls)) = run_bounds(text, end, big_word)
                        && matches!(next_cls, WordAtomClass::Word | WordAtomClass::Punct)
                    {
                        end = next_end;
                    }
                } else {
                    // On word: prefer trailing horizontal blanks; if none, record so we check
                    // leading blanks after all `count` words (only if at end of line/buffer).
                    if end < text.len()
                        && let Some((_, blank_end, WordAtomClass::Blank)) =
                            run_bounds(text, end, big_word)
                    {
                        end = blank_end;
                        took_trailing_blank = true;
                    }
                }
            } else if end < text.len()
                && let Some((_, next_end, next_cls)) = run_bounds(text, end, big_word)
            {
                end = next_end;
                if next_cls == WordAtomClass::Blank && end < text.len() {
                    if let Some((_, w_end, _)) = run_bounds(text, end, big_word) {
                        end = w_end;
                    }
                    took_trailing_blank = false;
                } else if end < text.len()
                    && let Some((_, b_end, WordAtomClass::Blank)) = run_bounds(text, end, big_word)
                {
                    end = b_end;
                    took_trailing_blank = true;
                } else {
                    took_trailing_blank = false;
                }
            }
        }
        // Only grab leading blanks when starting on a word, no trailing blanks were found on the
        // last word, AND we reached end of line/buffer (not abutting another non-blank word).
        if first_cls != WordAtomClass::Blank
            && !took_trailing_blank
            && (end >= text.len() || text.as_bytes()[end] == b'\n')
            && start > 0
            && let Some((blank_start, _, WordAtomClass::Blank)) =
                run_bounds(text, prev_char_byte(text, start), big_word)
        {
            start = blank_start;
        }
    } else {
        // `iw` / `iW`: each additional count includes the next run (blanks or word).
        for _ in 1..count {
            if end < text.len()
                && let Some((_, next_end, _)) = run_bounds(text, end, big_word)
            {
                end = next_end;
            }
        }
    }

    let end_char = prev_char_byte(text, end);
    Some(TextObjectSpan {
        mark: start,
        cursor: end_char,
        range_start: start,
        range_end: end,
    })
}

/// Extends an active visual selection `(mark, cursor)` with `aw`/`iw`/`aW`/`iW`.
///
/// Mirrors Zsh `Src/Zle/textobjects.c::selectword` (verified against X02zlevi tests 85–88):
/// - If `mark == cursor` (fresh single-char visual selection): acts like fresh text object,
///   setting `mark = start`, `cursor = end_char`.
/// - If `cursor < mark` (extending backward): steps backward from `cursor` (skipping the
///   boundary already included at `cursor`) across the preceding run(s).
/// - If `cursor > mark` (extending forward): steps forward from `cursor` across the
///   following run(s).
fn extend_visual_word_object(
    text: &str,
    mark: usize,
    cursor: usize,
    count: usize,
    around: bool,
    big_word: bool,
) -> Option<TextObjectSpan> {
    let mark = clamp_boundary(text, mark);
    let cursor = clamp_boundary(text, cursor);

    if cursor == mark {
        return select_word_object(text, cursor, count, around, big_word, None);
    }

    if cursor < mark {
        let mut cur = cursor;
        for _ in 0..count {
            if cur == 0 {
                break;
            }
            if around {
                // Backward `aw`:
                // 1. If not at the start of the current run, finish moving to its start.
                // 2. Otherwise step backward into the previous token (crossing at most one `\n`).
                // 3. When landing on a word (alnum/punct), also include any horizontal blanks
                //    immediately preceding it on the same line.
                let (run_s, _, cls) = run_bounds(text, cur, big_word)?;
                if cur > run_s && cls != WordAtomClass::Newline {
                    cur = run_s;
                    if matches!(cls, WordAtomClass::Word | WordAtomClass::Punct)
                        && cur > 0
                        && let Some((bs, _, WordAtomClass::Blank)) =
                            run_bounds(text, prev_char_byte(text, cur), big_word)
                    {
                        cur = bs;
                    }
                } else {
                    let mut p = prev_char_byte(text, cur);
                    if text.as_bytes().get(p) == Some(&b'\n') && p > 0 {
                        p = prev_char_byte(text, p);
                    }
                    let (ps, _, pcls) = run_bounds(text, p, big_word)?;
                    cur = ps;
                    if matches!(pcls, WordAtomClass::Word | WordAtomClass::Punct)
                        && cur > 0
                        && let Some((bs, _, WordAtomClass::Blank)) =
                            run_bounds(text, prev_char_byte(text, cur), big_word)
                    {
                        cur = bs;
                    }
                }
            } else {
                // Backward `iw`: treat contiguous blanks/newlines as one whitespace run.
                let is_ws = |p: usize| {
                    text[p..].chars().next().is_some_and(|c| {
                        matches!(classify_char(c), ViClass::Blank | ViClass::Newline)
                    })
                };
                if is_ws(cur) {
                    let mut s = cur;
                    while s > 0 && is_ws(prev_char_byte(text, s)) {
                        s = prev_char_byte(text, s);
                    }
                    if s < cur {
                        cur = s;
                    } else if cur > 0 {
                        let p = prev_char_byte(text, cur);
                        let (ps, _, _) = run_bounds(text, p, big_word)?;
                        cur = ps;
                    }
                } else {
                    let (run_s, _, _) = run_bounds(text, cur, big_word)?;
                    if cur > run_s {
                        cur = run_s;
                    } else if cur > 0 {
                        let p = prev_char_byte(text, cur);
                        if is_ws(p) {
                            let mut s = p;
                            while s > 0 && is_ws(prev_char_byte(text, s)) {
                                s = prev_char_byte(text, s);
                            }
                            cur = s;
                        } else {
                            let (ps, _, _) = run_bounds(text, p, big_word)?;
                            cur = ps;
                        }
                    }
                }
            }
        }
        let range_end = next_char_byte(text, mark);
        Some(TextObjectSpan {
            mark,
            cursor: cur,
            range_start: cur,
            range_end,
        })
    } else {
        // `cursor > mark`: extending forward.
        let mut cur = cursor;
        for _ in 0..count {
            let next_after = next_char_byte(text, cur);
            if next_after >= text.len() {
                break;
            }
            if around {
                let (_, run_e, cls) = run_bounds(text, cur, big_word)?;
                if next_after < run_e {
                    // Finish current run forward; if current run is a word, also take trailing blanks!
                    let mut end = run_e;
                    if cls != WordAtomClass::Blank
                        && end < text.len()
                        && let Some((_, be, WordAtomClass::Blank)) = run_bounds(text, end, big_word)
                    {
                        end = be;
                    }
                    cur = prev_char_byte(text, end);
                } else {
                    // Already at end of a run: step into next run!
                    let (_, ns_end, ncls) = run_bounds(text, next_after, big_word)?;
                    let mut end = ns_end;
                    if ncls == WordAtomClass::Blank && end < text.len() {
                        if let Some((_, we, _)) = run_bounds(text, end, big_word) {
                            end = we;
                        }
                    } else if end < text.len()
                        && let Some((_, be, WordAtomClass::Blank)) = run_bounds(text, end, big_word)
                    {
                        end = be;
                    }
                    cur = prev_char_byte(text, end);
                }
            } else {
                // Forward `iw`: treat contiguous blanks/newlines as one whitespace run.
                let is_ws = |p: usize| {
                    text[p..].chars().next().is_some_and(|c| {
                        matches!(classify_char(c), ViClass::Blank | ViClass::Newline)
                    })
                };
                if is_ws(cur) {
                    let mut e = next_after;
                    while e < text.len() && is_ws(e) {
                        e = next_char_byte(text, e);
                    }
                    if e > next_after {
                        cur = prev_char_byte(text, e);
                    } else if next_after < text.len() {
                        let (_, ne, _) = run_bounds(text, next_after, big_word)?;
                        cur = prev_char_byte(text, ne);
                    }
                } else {
                    let (_, run_e, _) = run_bounds(text, cur, big_word)?;
                    if next_after < run_e {
                        cur = prev_char_byte(text, run_e);
                    } else if is_ws(next_after) {
                        let mut e = next_after;
                        while e < text.len() && is_ws(e) {
                            e = next_char_byte(text, e);
                        }
                        cur = prev_char_byte(text, e);
                    } else {
                        let (_, ne, _) = run_bounds(text, next_after, big_word)?;
                        cur = prev_char_byte(text, ne);
                    }
                }
            }
        }
        let range_end = next_char_byte(text, cur);
        Some(TextObjectSpan {
            mark,
            cursor: cur,
            range_start: mark,
            range_end,
        })
    }
}

/// One tokenized Zsh shell word span `[start..end)` plus optional inner span `[in_start..in_end)`.
#[derive(Copy, Clone, Debug)]
struct ShellWord {
    start: usize,
    end: usize,
    inner_start: usize,
    inner_end: usize,
}

/// Lightweight Zsh shell-word scanner for `select-a-shell-word` (`aa`) and
/// `select-in-shell-word` (`ia`), matching Zsh `textobjects.c::selectword` (`bufferwords`).
fn scan_shell_words(text: &str) -> Vec<ShellWord> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut words = Vec::new();
    let mut i = 0usize;
    let mut at_cmd_pos = true;

    while i < len {
        while i < len && matches!(bytes[i], b' ' | b'\t' | b'\n') {
            if bytes[i] == b'\n' {
                at_cmd_pos = true;
            }
            i += 1;
        }
        if i >= len {
            break;
        }
        // Single-char shell separator tokens (`{` at command position, `;`, `|`, `&`, `(`, `)`).
        if matches!(bytes[i], b';' | b'|' | b'&' | b'(' | b')') || (at_cmd_pos && bytes[i] == b'{')
        {
            let start = i;
            i += 1;
            words.push(ShellWord {
                start,
                end: i,
                inner_start: start,
                inner_end: i,
            });
            at_cmd_pos = true;
            continue;
        }
        at_cmd_pos = false;
        let start = i;
        while i < len && !matches!(bytes[i], b' ' | b'\t' | b'\n' | b';' | b'|' | b'&') {
            match bytes[i] {
                b'\\' if i + 1 < len => i += 2,
                b'\'' => {
                    i += 1;
                    while i < len && bytes[i] != b'\'' {
                        i += 1;
                    }
                    if i < len {
                        i += 1;
                    }
                }
                b'"' => {
                    i += 1;
                    while i < len && bytes[i] != b'"' {
                        if bytes[i] == b'\\' && i + 1 < len {
                            i += 2;
                        } else {
                            i += 1;
                        }
                    }
                    if i < len {
                        i += 1;
                    }
                }
                b'`' => {
                    i += 1;
                    while i < len && bytes[i] != b'`' {
                        if bytes[i] == b'\\' && i + 1 < len {
                            i += 2;
                        } else {
                            i += 1;
                        }
                    }
                    if i < len {
                        i += 1;
                    }
                }
                b'$' if i + 1 < len && bytes[i + 1] == b'\'' => {
                    i += 2;
                    while i < len && bytes[i] != b'\'' {
                        if bytes[i] == b'\\' && i + 1 < len {
                            i += 2;
                        } else {
                            i += 1;
                        }
                    }
                    if i < len {
                        i += 1;
                    }
                }
                b'$' if i + 1 < len && bytes[i + 1] == b'(' => {
                    i += 2;
                    let mut depth = 1usize;
                    while i < len && depth > 0 {
                        match bytes[i] {
                            b'(' => depth += 1,
                            b')' => depth -= 1,
                            b'\\' if i + 1 < len => i += 1,
                            _ => {}
                        }
                        i += 1;
                    }
                }
                b'$' if i + 1 < len && bytes[i + 1] == b'{' => {
                    i += 2;
                    let mut depth = 1usize;
                    while i < len && depth > 0 {
                        match bytes[i] {
                            b'{' => depth += 1,
                            b'}' => depth -= 1,
                            b'\\' if i + 1 < len => i += 1,
                            _ => {}
                        }
                        i += 1;
                    }
                }
                _ => i += 1,
            }
        }
        let end = i;
        let (inner_start, inner_end) = shell_word_inner_bounds(&text[start..end], start);
        words.push(ShellWord {
            start,
            end,
            inner_start,
            inner_end,
        });
    }
    words
}

/// Strips one outer delimiter pair (`'...'`, `"..."`, `` `...` ``, `$'...'`, `$(...)`, `${...}`).
fn shell_word_inner_bounds(word: &str, base: usize) -> (usize, usize) {
    let b = word.as_bytes();
    let len = b.len();
    if len >= 3
        && b[0] == b'$'
        && ((b[1] == b'\'' && b[len - 1] == b'\'')
            || (b[1] == b'(' && b[len - 1] == b')')
            || (b[1] == b'{' && b[len - 1] == b'}'))
    {
        return (base + 2, base + len - 1);
    }
    if len >= 2
        && ((b[0] == b'\'' && b[len - 1] == b'\'')
            || (b[0] == b'"' && b[len - 1] == b'"')
            || (b[0] == b'`' && b[len - 1] == b'`'))
    {
        return (base + 1, base + len - 1);
    }
    (base, base + len)
}

fn select_shell_word_object(
    text: &str,
    cursor: usize,
    count: usize,
    around: bool,
    existing_visual: Option<(usize, usize)>,
) -> Option<TextObjectSpan> {
    let words = scan_shell_words(text);
    if words.is_empty() {
        return None;
    }

    if let Some((mark, cur)) = existing_visual
        && cur != mark
    {
        let mark = clamp_boundary(text, mark);
        let cur = clamp_boundary(text, cur);
        if cur < mark {
            // Extending backward (`aa`/`ia` with cursor before mark, X02zlevi test 89).
            let mut target = cur;
            for _ in 0..count {
                // Find the last word ending at or before `target`.
                let Some(w_idx) = words.iter().rposition(|w| w.start < target) else {
                    target = 0;
                    break;
                };
                let w = words[w_idx];
                if around {
                    // Include preceding whitespace back to end of previous word (or 0).
                    target = if w_idx > 0 { words[w_idx - 1].end } else { 0 };
                } else {
                    target = w.inner_start;
                }
            }
            let range_end = next_char_byte(text, mark);
            return Some(TextObjectSpan {
                mark,
                cursor: target,
                range_start: target,
                range_end,
            });
        }
        // Extending forward (`cur > mark`).
        let mut target = cur;
        for _ in 0..count {
            let next = next_char_byte(text, target);
            let Some(w_idx) = words.iter().position(|w| w.end > next) else {
                target = prev_char_byte(text, text.len());
                break;
            };
            let w = words[w_idx];
            let end = if around {
                if w_idx + 1 < words.len() {
                    words[w_idx + 1].start
                } else {
                    w.end
                }
            } else {
                w.inner_end
            };
            target = prev_char_byte(text, end.max(1));
        }
        let range_end = next_char_byte(text, target);
        return Some(TextObjectSpan {
            mark,
            cursor: target,
            range_start: mark,
            range_end,
        });
    }

    // Fresh selection at `cursor`.
    let pos = clamp_boundary(text, cursor);
    let idx = words
        .iter()
        .position(|w| pos < w.end)
        .unwrap_or(words.len() - 1);
    let end_idx = (idx + count - 1).min(words.len() - 1);
    let first = words[idx];
    let last = words[end_idx];

    let (start, end) = if around {
        if pos < first.start {
            if idx > 0 {
                // Cursor sits on whitespace following `words[idx - 1]`: select that preceding
                // shell word plus its leading whitespace (X02zlevi test 89).
                let prev_w = words[idx - 1];
                let ws_start = if idx >= 2 { words[idx - 2].end } else { 0 };
                (ws_start, prev_w.end)
            } else {
                (0, last.end)
            }
        } else if end_idx + 1 < words.len() {
            // Trailing whitespace exists after `last`: include it.
            (first.start, words[end_idx + 1].start)
        } else if idx > 0 {
            // No trailing whitespace: include preceding whitespace before `first`.
            (words[idx - 1].end, last.end)
        } else {
            (0, last.end)
        }
    } else {
        (first.inner_start, last.inner_end)
    };

    let end_char = if end > start {
        prev_char_byte(text, end)
    } else {
        start
    };
    Some(TextObjectSpan {
        mark: start,
        cursor: end_char,
        range_start: start,
        range_end: end,
    })
}
