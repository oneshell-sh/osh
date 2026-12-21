//! UTF-8-aware ZLE editing buffer with kill ring, undo/redo stacks, mark/region,
//! and multiline prebuffer support.

use osh_core::SmallBytes;

/// Default Zsh `WORDCHARS` treated as part of a word in emacs word-motion widgets.
pub const DEFAULT_WORDCHARS: &str = "*?_-.[]~=/&;!#$%^(){}<>";

/// Maximum number of undo snapshots retained per editor buffer.
const MAX_UNDO_HISTORY: usize = 256;

/// Maximum number of kill-ring entries retained per editor buffer.
const MAX_KILL_RING: usize = 64;

#[derive(Clone, Eq, PartialEq, Debug)]
struct UndoSnapshot {
    text: String,
    cursor_byte: usize,
}

/// UTF-8 line editing buffer mirroring Zsh ZLE special buffer state.
///
/// Maintains the invariant that `cursor_byte` and `mark_byte` always lie on valid
/// UTF-8 character boundaries within `text`.
#[derive(Clone, Default, Debug)]
pub struct EditBuffer {
    text: String,
    cursor_byte: usize,
    prebuffer: String,
    predisplay: String,
    postdisplay: String,
    mark_byte: usize,
    region_active_mode: u8,
    region_highlight: Vec<SmallBytes>,
    numeric: Option<i64>,
    pub(crate) kill_ring: Vec<String>,
    undo_stack: Vec<UndoSnapshot>,
    redo_stack: Vec<UndoSnapshot>,
    change_no: i64,
}

impl EditBuffer {
    /// Creates an empty editing buffer.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Resets transient per-line state while preserving the kill ring across lines.
    pub fn reset_for_new_line(&mut self) {
        self.text.clear();
        self.cursor_byte = 0;
        self.prebuffer.clear();
        self.predisplay.clear();
        self.postdisplay.clear();
        self.mark_byte = 0;
        self.region_active_mode = 0;
        self.region_highlight.clear();
        self.numeric = None;
        self.undo_stack.clear();
        self.redo_stack.clear();
    }

    /// Returns the active line text (`BUFFER`).
    #[inline]
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Returns `true` when `BUFFER` is empty.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Returns `true` when both `PREBUFFER` and `BUFFER` are empty.
    #[inline]
    #[must_use]
    pub fn is_completely_empty(&self) -> bool {
        self.prebuffer.is_empty() && self.text.is_empty()
    }

    /// Returns the cursor byte offset inside [`Self::text`].
    #[inline]
    #[must_use]
    pub const fn cursor_byte(&self) -> usize {
        self.cursor_byte
    }

    /// Returns the 0-based Unicode scalar offset of the cursor (Zsh `$CURSOR`).
    #[must_use]
    pub fn cursor_char(&self) -> usize {
        self.text[..self.cursor_byte].chars().count()
    }

    /// Returns the total Unicode scalar count of `BUFFER`.
    #[must_use]
    pub fn char_len(&self) -> usize {
        self.text.chars().count()
    }

    /// Sets the cursor by 0-based Unicode scalar index, clamping to `self.char_len()`.
    pub fn set_cursor_char(&mut self, char_idx: usize) {
        self.cursor_byte = char_to_byte_offset(&self.text, char_idx);
    }

    /// Sets the cursor by byte offset, clamping to the nearest valid UTF-8 boundary `<= byte_idx`.
    pub fn set_cursor_byte(&mut self, byte_idx: usize) {
        self.cursor_byte = clamp_char_boundary(&self.text, byte_idx);
    }

    /// Returns text strictly before the cursor (`LBUFFER`).
    #[inline]
    #[must_use]
    pub fn lbuffer(&self) -> &str {
        &self.text[..self.cursor_byte]
    }

    /// Returns text at and after the cursor (`RBUFFER`).
    #[inline]
    #[must_use]
    pub fn rbuffer(&self) -> &str {
        &self.text[self.cursor_byte..]
    }

    /// Returns multiline text already accumulated before the current line (`PREBUFFER`).
    #[inline]
    #[must_use]
    pub fn prebuffer(&self) -> &str {
        &self.prebuffer
    }

    /// Sets `PREBUFFER`.
    pub fn set_prebuffer(&mut self, prebuffer: String) {
        self.prebuffer = prebuffer;
    }

    /// Appends the current line plus a newline to `PREBUFFER` and clears the active line.
    pub fn commit_line_to_prebuffer(&mut self) {
        self.prebuffer.push_str(&self.text);
        self.prebuffer.push('\n');
        self.text.clear();
        self.cursor_byte = 0;
        self.mark_byte = 0;
        self.region_active_mode = 0;
        self.postdisplay.clear();
        self.region_highlight.clear();
        self.undo_stack.clear();
        self.redo_stack.clear();
    }

    /// Combines `PREBUFFER` and `BUFFER` into the complete command line.
    #[must_use]
    pub fn full_line(&self) -> SmallBytes {
        if self.prebuffer.is_empty() {
            SmallBytes::from(self.text.as_str())
        } else {
            let mut out = String::with_capacity(self.prebuffer.len() + self.text.len());
            out.push_str(&self.prebuffer);
            out.push_str(&self.text);
            SmallBytes::from(out)
        }
    }

    /// Returns `PREDISPLAY` text rendered ahead of `BUFFER`.
    #[inline]
    #[must_use]
    pub fn predisplay(&self) -> &str {
        &self.predisplay
    }

    /// Updates `PREDISPLAY`.
    pub fn set_predisplay(&mut self, predisplay: String) {
        self.predisplay = predisplay;
    }

    /// Returns `POSTDISPLAY` ghost text rendered after `BUFFER`.
    #[inline]
    #[must_use]
    pub fn postdisplay(&self) -> &str {
        &self.postdisplay
    }

    /// Updates `POSTDISPLAY`.
    pub fn set_postdisplay(&mut self, postdisplay: String) {
        self.postdisplay = postdisplay;
    }

    /// Clears `POSTDISPLAY`.
    pub fn clear_postdisplay(&mut self) {
        self.postdisplay.clear();
    }

    /// Returns the 0-based character offset of `$MARK`.
    #[must_use]
    pub fn mark_char(&self) -> usize {
        let clamped = clamp_char_boundary(&self.text, self.mark_byte);
        self.text[..clamped].chars().count()
    }

    /// Returns the raw mark byte offset inside [`Self::text`].
    #[must_use]
    pub const fn mark_byte(&self) -> usize {
        self.mark_byte
    }

    /// Sets `$MARK` from a 0-based character index, clamped to `BUFFER`.
    pub fn set_mark_char(&mut self, char_idx: usize) {
        self.mark_byte = char_to_byte_offset(&self.text, char_idx);
    }

    /// Sets `$MARK` directly by byte offset, clamped to a valid UTF-8 boundary.
    pub fn set_mark_byte(&mut self, byte_idx: usize) {
        self.mark_byte = clamp_char_boundary(&self.text, byte_idx);
    }

    /// Returns whether the active selection region (`$REGION_ACTIVE`) is enabled.
    #[must_use]
    pub const fn region_active(&self) -> bool {
        self.region_active_mode != 0
    }

    /// Returns the Zsh integer `$REGION_ACTIVE` mode (`0` = none, `1` = charwise, `2` = linewise).
    #[inline]
    #[must_use]
    pub const fn region_active_mode(&self) -> u8 {
        self.region_active_mode
    }

    /// Sets `$REGION_ACTIVE` as a boolean (`false` -> `0`, `true` -> `1`).
    pub fn set_region_active(&mut self, active: bool) {
        self.region_active_mode = u8::from(active);
    }

    /// Sets `$REGION_ACTIVE` directly (`0` = inactive, `1` = charwise, `2` = linewise).
    pub fn set_region_active_mode(&mut self, mode: u8) {
        self.region_active_mode = mode.min(2);
    }

    /// Returns raw Zsh `$region_highlight` specifications.
    #[must_use]
    pub fn region_highlight(&self) -> &[SmallBytes] {
        &self.region_highlight
    }

    /// Replaces `$region_highlight` specifications.
    pub fn set_region_highlight(&mut self, specs: Vec<SmallBytes>) {
        self.region_highlight = specs;
    }

    /// Returns the optional numeric prefix argument (`$NUMERIC`).
    #[inline]
    #[must_use]
    pub const fn numeric(&self) -> Option<i64> {
        self.numeric
    }

    /// Sets or clears `$NUMERIC`.
    pub fn set_numeric(&mut self, numeric: Option<i64>) {
        self.numeric = numeric;
    }

    /// Replaces `BUFFER` and places the cursor at the end, recording an undo snapshot.
    pub fn replace_with(&mut self, text: &str) {
        if self.text == text && self.cursor_byte == text.len() {
            return;
        }
        self.push_undo();
        self.text.clear();
        self.text.push_str(text);
        self.cursor_byte = self.text.len();
        self.mark_byte = clamp_char_boundary(&self.text, self.mark_byte);
    }

    /// Replaces `BUFFER` and `cursor_byte` directly (used by widget state synchronization).
    pub fn set_text_and_cursor_char(&mut self, text: String, cursor_char: usize) {
        self.text = text;
        self.cursor_byte = char_to_byte_offset(&self.text, cursor_char);
        self.mark_byte = clamp_char_boundary(&self.text, self.mark_byte);
    }

    /// Replaces `BUFFER` and `cursor_byte` directly, clamping `cursor_byte` to a char boundary.
    pub fn set_text_and_cursor_byte(&mut self, text: String, cursor_byte: usize) {
        self.text = text;
        self.cursor_byte = clamp_char_boundary(&self.text, cursor_byte);
        self.mark_byte = clamp_char_boundary(&self.text, self.mark_byte);
    }

    /// Inserts `s` at the cursor and advances the cursor past the inserted text.
    pub fn insert_str(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        self.push_undo();
        let insert_pos = self.cursor_byte;
        self.text.insert_str(insert_pos, s);
        self.cursor_byte += s.len();
        if self.mark_byte > insert_pos {
            self.mark_byte += s.len();
        }
        self.mark_byte = clamp_char_boundary(&self.text, self.mark_byte);
    }

    /// Inserts a single character at the cursor.
    pub fn insert_char(&mut self, ch: char) {
        let mut buf = [0u8; 4];
        self.insert_str(ch.encode_utf8(&mut buf));
    }

    /// Replaces byte range `start..end` with `replacement` and moves the cursor to the end
    /// of the replacement.
    pub fn replace_byte_range(&mut self, start: usize, end: usize, replacement: &str) {
        let start = clamp_char_boundary(&self.text, start);
        let end = clamp_char_boundary(&self.text, end).max(start);
        self.push_undo();
        self.text.replace_range(start..end, replacement);
        self.cursor_byte = start + replacement.len();
        self.mark_byte = clamp_char_boundary(&self.text, self.mark_byte);
    }

    /// Moves the cursor left by one character. Returns `true` if moved.
    pub fn move_left(&mut self) -> bool {
        if let Some((prev, _)) = self.text[..self.cursor_byte].char_indices().next_back() {
            self.cursor_byte = prev;
            true
        } else {
            false
        }
    }

    /// Moves the cursor right by one character. Returns `true` if moved.
    pub fn move_right(&mut self) -> bool {
        if let Some(ch) = self.text[self.cursor_byte..].chars().next() {
            self.cursor_byte += ch.len_utf8();
            true
        } else {
            false
        }
    }

    /// Moves the cursor to the beginning of the buffer (`^A` / Home).
    pub fn move_bol(&mut self) {
        self.cursor_byte = 0;
    }

    /// Moves the cursor to the end of the buffer (`^E` / End).
    pub fn move_eol(&mut self) {
        self.cursor_byte = self.text.len();
    }

    /// Moves the cursor forward to the end of the next word (`M-f` / `C-Right`).
    pub fn move_forward_word(&mut self, wordchars: &str) {
        let tail = &self.text[self.cursor_byte..];
        let mut iter = tail.char_indices().peekable();
        while let Some(&(_, ch)) = iter.peek() {
            if is_zsh_word_char(ch, wordchars) {
                break;
            }
            iter.next();
        }
        let mut advance = tail.len();
        for (idx, ch) in iter {
            if !is_zsh_word_char(ch, wordchars) {
                advance = idx;
                break;
            }
        }
        self.cursor_byte += advance;
    }

    /// Moves the cursor to the start of the next word (Zsh `forward-word`).
    pub fn move_to_next_word(&mut self, wordchars: &str) {
        let tail = &self.text[self.cursor_byte..];
        let advance = tail
            .char_indices()
            .skip_while(|&(_, ch)| is_zsh_word_char(ch, wordchars))
            .find(|&(_, ch)| is_zsh_word_char(ch, wordchars))
            .map_or(tail.len(), |(idx, _)| idx);
        self.cursor_byte += advance;
    }

    /// Moves the cursor backward to the start of the previous word (`M-b` / `C-Left`).
    pub fn move_backward_word(&mut self, wordchars: &str) {
        let head = &self.text[..self.cursor_byte];
        let mut iter = head.char_indices().rev().peekable();
        while let Some(&(_, ch)) = iter.peek() {
            if is_zsh_word_char(ch, wordchars) {
                break;
            }
            iter.next();
        }
        let mut target = 0usize;
        for (idx, ch) in iter {
            if !is_zsh_word_char(ch, wordchars) {
                target = idx + ch.len_utf8();
                break;
            }
        }
        self.cursor_byte = target;
    }

    /// Vi `w` motion: advances to the beginning of the next word.
    pub fn move_vi_forward_word(&mut self) {
        let tail = &self.text[self.cursor_byte..];
        let mut iter = tail.char_indices().peekable();
        let Some(&(_, first)) = iter.peek() else {
            return;
        };
        let first_class = vi_char_class(first);
        if first_class != ViCharClass::Space {
            while let Some(&(_, ch)) = iter.peek() {
                if vi_char_class(ch) != first_class {
                    break;
                }
                iter.next();
            }
        }
        while let Some(&(_, ch)) = iter.peek() {
            if vi_char_class(ch) != ViCharClass::Space {
                break;
            }
            iter.next();
        }
        self.cursor_byte = match iter.peek() {
            Some(&(idx, _)) => self.cursor_byte + idx,
            None => self.text.len(),
        };
    }

    /// Vi `b` motion: moves backward to the beginning of the previous word.
    pub fn move_vi_backward_word(&mut self) {
        let head = &self.text[..self.cursor_byte];
        let mut iter = head.char_indices().rev().peekable();
        while let Some(&(_, ch)) = iter.peek() {
            if vi_char_class(ch) != ViCharClass::Space {
                break;
            }
            iter.next();
        }
        let Some(&(_, first)) = iter.peek() else {
            self.cursor_byte = 0;
            return;
        };
        let target_class = vi_char_class(first);
        let mut pos = 0usize;
        for (idx, ch) in iter {
            if vi_char_class(ch) != target_class {
                pos = idx + ch.len_utf8();
                break;
            }
        }
        self.cursor_byte = pos;
    }

    /// Deletes the character immediately before the cursor (`^?` / `^H`).
    pub fn backward_delete_char(&mut self) -> bool {
        let Some((prev, _)) = self.text[..self.cursor_byte].char_indices().next_back() else {
            return false;
        };
        self.push_undo();
        self.text.drain(prev..self.cursor_byte);
        self.cursor_byte = prev;
        self.mark_byte = clamp_char_boundary(&self.text, self.mark_byte);
        true
    }

    /// Deletes the character under the cursor (`Del` / `x`).
    pub fn delete_char(&mut self) -> bool {
        let Some(ch) = self.text[self.cursor_byte..].chars().next() else {
            return false;
        };
        self.push_undo();
        self.text
            .drain(self.cursor_byte..self.cursor_byte + ch.len_utf8());
        self.mark_byte = clamp_char_boundary(&self.text, self.mark_byte);
        true
    }

    /// Kills from the cursor to the end of the line (`^K` / `D`), pushing killed text to the kill ring.
    pub fn kill_line(&mut self) -> bool {
        if self.cursor_byte >= self.text.len() {
            return false;
        }
        self.push_undo();
        let killed: String = self.text.drain(self.cursor_byte..).collect();
        self.push_kill(killed);
        self.mark_byte = clamp_char_boundary(&self.text, self.mark_byte);
        true
    }

    /// Kills from the beginning of the line up to the cursor (`^U`), pushing to the kill ring.
    pub fn backward_kill_line(&mut self) -> bool {
        if self.cursor_byte == 0 {
            return false;
        }
        self.push_undo();
        let killed: String = self.text.drain(..self.cursor_byte).collect();
        self.cursor_byte = 0;
        self.push_kill(killed);
        self.mark_byte = clamp_char_boundary(&self.text, self.mark_byte);
        true
    }

    /// Kills the entire active buffer (`dd`), pushing to the kill ring.
    pub fn kill_whole_line(&mut self) -> bool {
        if self.text.is_empty() {
            return false;
        }
        self.push_undo();
        let killed = std::mem::take(&mut self.text);
        self.cursor_byte = 0;
        self.mark_byte = 0;
        self.push_kill(killed);
        true
    }

    /// Kills from the cursor to the end of the next word (`M-d`).
    pub fn kill_word(&mut self, wordchars: &str) -> bool {
        let start = self.cursor_byte;
        self.move_forward_word(wordchars);
        let end = self.cursor_byte;
        self.cursor_byte = start;
        if end <= start {
            return false;
        }
        self.push_undo();
        let killed: String = self.text.drain(start..end).collect();
        self.push_kill(killed);
        self.mark_byte = clamp_char_boundary(&self.text, self.mark_byte);
        true
    }

    /// Kills from the start of the previous word up to the cursor (`^W` / `M-^?`).
    pub fn backward_kill_word(&mut self, wordchars: &str) -> bool {
        let end = self.cursor_byte;
        self.move_backward_word(wordchars);
        let start = self.cursor_byte;
        self.cursor_byte = end;
        if start >= end {
            return false;
        }
        self.push_undo();
        let killed: String = self.text.drain(start..end).collect();
        self.cursor_byte = start;
        self.push_kill(killed);
        self.mark_byte = clamp_char_boundary(&self.text, self.mark_byte);
        true
    }

    /// Inserts the most recent kill-ring entry at the cursor (`^Y`).
    pub fn yank(&mut self) -> bool {
        let Some(latest) = self.kill_ring.last().cloned() else {
            return false;
        };
        self.insert_str(&latest);
        true
    }

    /// Transposes the two characters around the cursor (`^T`).
    pub fn transpose_chars(&mut self) -> bool {
        let total_chars = self.char_len();
        if total_chars < 2 || self.cursor_byte == 0 {
            return false;
        }
        // At end of line, transpose the last two characters; otherwise transpose
        // the character before the cursor with the one under the cursor.
        let (first_start, second_start, second_end) = if self.cursor_byte == self.text.len() {
            let mut rev = self.text.char_indices().rev();
            let Some((s_start, _)) = rev.next() else {
                return false;
            };
            let Some((f_start, _)) = rev.next() else {
                return false;
            };
            (f_start, s_start, self.text.len())
        } else {
            let Some((f_start, _)) = self.text[..self.cursor_byte].char_indices().next_back()
            else {
                return false;
            };
            let Some(s_ch) = self.text[self.cursor_byte..].chars().next() else {
                return false;
            };
            (
                f_start,
                self.cursor_byte,
                self.cursor_byte + s_ch.len_utf8(),
            )
        };
        self.push_undo();
        let first_len = second_start - first_start;
        let second_len = second_end - second_start;
        let mut swapped = [0u8; 8];
        swapped[..second_len].copy_from_slice(&self.text.as_bytes()[second_start..second_end]);
        swapped[second_len..second_len + first_len]
            .copy_from_slice(&self.text.as_bytes()[first_start..second_start]);
        let swapped_str = std::str::from_utf8(&swapped[..first_len + second_len])
            .expect("swapped UTF-8 characters remain valid UTF-8");
        self.text
            .replace_range(first_start..second_end, swapped_str);
        self.cursor_byte = second_end;
        if self.mark_byte == second_start {
            self.mark_byte = first_start + second_len;
        } else {
            self.mark_byte = clamp_char_boundary(&self.text, self.mark_byte);
        }
        true
    }

    /// Transposes the word before the cursor with the word at/after the cursor (`M-t`).
    pub fn transpose_words(&mut self, wordchars: &str) -> bool {
        let is_w = |c: char| c.is_alphanumeric() || wordchars.contains(c);
        let mut spans: Vec<(usize, usize)> = Vec::new();
        let mut cur_start: Option<usize> = None;
        for (idx, ch) in self.text.char_indices() {
            if is_w(ch) {
                if cur_start.is_none() {
                    cur_start = Some(idx);
                }
            } else if let Some(s) = cur_start.take() {
                spans.push((s, idx));
            }
        }
        if let Some(s) = cur_start {
            spans.push((s, self.text.len()));
        }
        if spans.len() < 2 {
            return false;
        }
        let second_idx = spans
            .iter()
            .position(|&(s, e)| e > self.cursor_byte && s >= self.cursor_byte)
            .or_else(|| {
                spans
                    .iter()
                    .position(|&(s, e)| s <= self.cursor_byte && self.cursor_byte < e)
            })
            .unwrap_or(spans.len() - 1)
            .max(1);
        let (s1, e1) = spans[second_idx - 1];
        let (s2, e2) = spans[second_idx];
        self.push_undo();
        let repl = format!(
            "{}{}{}",
            &self.text[s2..e2],
            &self.text[e1..s2],
            &self.text[s1..e1]
        );
        self.text.replace_range(s1..e2, &repl);
        self.cursor_byte = s1 + repl.len();
        self.mark_byte = clamp_char_boundary(&self.text, self.mark_byte);
        true
    }

    /// Returns the monotonic undo change counter (`$UNDO_CHANGE_NO`).
    #[must_use]
    pub const fn change_no(&self) -> i64 {
        self.change_no
    }

    /// Restores the previous undo snapshot (`^_` / `u`).
    pub fn undo(&mut self) -> bool {
        let Some(prev) = self.undo_stack.pop() else {
            return false;
        };
        self.redo_stack.push(UndoSnapshot {
            text: std::mem::replace(&mut self.text, prev.text),
            cursor_byte: std::mem::replace(&mut self.cursor_byte, prev.cursor_byte),
        });
        self.mark_byte = clamp_char_boundary(&self.text, self.mark_byte);
        self.change_no = self.change_no.wrapping_add(1);
        true
    }

    /// Re-applies the last undone snapshot.
    pub fn redo(&mut self) -> bool {
        let Some(next) = self.redo_stack.pop() else {
            return false;
        };
        self.undo_stack.push(UndoSnapshot {
            text: std::mem::replace(&mut self.text, next.text),
            cursor_byte: std::mem::replace(&mut self.cursor_byte, next.cursor_byte),
        });
        self.mark_byte = clamp_char_boundary(&self.text, self.mark_byte);
        self.change_no = self.change_no.wrapping_add(1);
        true
    }

    fn push_undo(&mut self) {
        if self.undo_stack.len() >= MAX_UNDO_HISTORY {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(UndoSnapshot {
            text: self.text.clone(),
            cursor_byte: self.cursor_byte,
        });
        self.redo_stack.clear();
        self.change_no = self.change_no.wrapping_add(1);
    }

    fn push_kill(&mut self, text: String) {
        if text.is_empty() {
            return;
        }
        if self.kill_ring.len() >= MAX_KILL_RING {
            self.kill_ring.remove(0);
        }
        self.kill_ring.push(text);
    }
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum ViCharClass {
    Space,
    Word,
    Punct,
}

fn vi_char_class(ch: char) -> ViCharClass {
    if ch.is_whitespace() {
        ViCharClass::Space
    } else if ch.is_alphanumeric() || ch == '_' {
        ViCharClass::Word
    } else {
        ViCharClass::Punct
    }
}

fn is_zsh_word_char(ch: char, wordchars: &str) -> bool {
    ch.is_alphanumeric() || wordchars.contains(ch)
}

/// Converts a 0-based Unicode scalar index into a byte offset inside `s`, clamped to `s.len()`.
pub(crate) fn char_to_byte_offset(s: &str, char_idx: usize) -> usize {
    match s.char_indices().nth(char_idx) {
        Some((byte_idx, _)) => byte_idx,
        None => s.len(),
    }
}

/// Clamps `byte_idx` downward to a valid UTF-8 character boundary within `s`.
pub(crate) fn clamp_char_boundary(s: &str, byte_idx: usize) -> usize {
    let mut idx = byte_idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}
