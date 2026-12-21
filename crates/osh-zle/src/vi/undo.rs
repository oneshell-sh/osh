//! Zsh-faithful undo/redo change list with insert-group coalescing and `split-undo`.

use crate::vi::lines::clamp_vicmd_cursor;

/// Maximum undo entries retained per line editing session.
const MAX_UNDO_ENTRIES: usize = 512;

/// One recorded buffer state in the linear undo/redo history.
#[derive(Clone, Eq, PartialEq, Debug)]
pub(crate) struct UndoEntry {
    pub text: String,
    pub cursor_byte: usize,
}

/// Linear undo/redo history matching Zsh `zle_utils.c` change-list semantics:
///
/// - In insert mode (`viins`), each edit pushes an atomic state so `undo`/`redo`
///   bound in insert mode step one edit at a time (`undoc^_e`, `123^_^[ ^K`).
/// - Leaving insert mode (`vi-cmd-mode`) coalesces all edits since `insert_group_base`
///   (unless `split-undo` or an un-reapplied insert-mode undo moved the boundary) into
///   a single `vicmd` undo step, while keeping any redo states above `pos` intact.
#[derive(Clone, Default, Debug)]
pub(crate) struct ViUndoHistory {
    entries: Vec<UndoEntry>,
    /// Index of the current live state inside `entries`.
    pos: usize,
    /// Index of the state where the current insert-mode group started.
    /// `None` when not inside an un-coalesced insert group.
    insert_group_base: Option<usize>,
    /// Monotonic counter exposed as `$UNDO_CHANGE_NO`.
    change_no: i64,
}

impl ViUndoHistory {
    /// Returns the monotonic undo change counter (`$UNDO_CHANGE_NO`).
    #[inline]
    #[must_use]
    pub(crate) const fn change_no(&self) -> i64 {
        self.change_no
    }

    /// Initializes history with the line's starting buffer state.
    pub(crate) fn reset(&mut self, initial_text: &str, initial_cursor: usize, in_insert: bool) {
        self.entries.clear();
        self.entries.push(UndoEntry {
            text: initial_text.to_owned(),
            cursor_byte: initial_cursor,
        });
        self.pos = 0;
        self.insert_group_base = in_insert.then_some(0);
    }

    /// Marks the beginning of a new insert-mode session so edits made before leaving
    /// insert mode coalesce into one `vicmd` undo step.
    pub(crate) fn begin_insert_group(&mut self) {
        self.insert_group_base = Some(self.pos);
    }

    /// Explicitly splits the current undo group (`split-undo`), preserving the current
    /// state as an independent undo stop even inside insert mode.
    pub(crate) fn split_undo(&mut self) {
        self.coalesce_active_group();
        if self.insert_group_base.is_some() {
            self.insert_group_base = Some(self.pos);
        }
        self.change_no = self.change_no.wrapping_add(1);
    }

    /// Finalizes the active insert group when leaving insert mode for `vicmd`.
    ///
    /// Preserves any redo entries beyond `self.pos` (so `123\C-_\e\C-k` can still redo `3`)
    /// while collapsing intermediate states strictly between `base` and `self.pos`.
    pub(crate) fn end_insert_group(&mut self) {
        self.coalesce_active_group();
        self.insert_group_base = None;
    }

    fn coalesce_active_group(&mut self) {
        let Some(base) = self.insert_group_base else {
            return;
        };
        if self.pos > base + 1 && self.pos < self.entries.len() {
            let remove_count = self.pos - (base + 1);
            self.entries.drain((base + 1)..self.pos);
            self.pos -= remove_count;
        }
    }

    /// Records the new post-edit buffer state after a mutation, discarding any stale redo tail.
    pub(crate) fn record_state(&mut self, text: &str, cursor_byte: usize) {
        if let Some(cur) = self.entries.get(self.pos)
            && cur.text == text
            && cur.cursor_byte == cursor_byte
        {
            return;
        }
        if self.pos + 1 < self.entries.len() {
            self.entries.truncate(self.pos + 1);
        }
        self.entries.push(UndoEntry {
            text: text.to_owned(),
            cursor_byte,
        });
        self.pos = self.entries.len() - 1;
        self.change_no = self.change_no.wrapping_add(1);
        if self.entries.len() > MAX_UNDO_ENTRIES {
            let overflow = self.entries.len() - MAX_UNDO_ENTRIES;
            self.entries.drain(..overflow);
            self.pos = self.pos.saturating_sub(overflow);
            self.insert_group_base = self.insert_group_base.map(|b| b.saturating_sub(overflow));
        }
    }

    /// Updates the cursor recorded on the current head entry when leaving insert mode
    /// without changing text (so redo lands on the right cursor).
    pub(crate) fn update_current_cursor(&mut self, cursor_byte: usize) {
        if let Some(cur) = self.entries.get_mut(self.pos) {
            cur.cursor_byte = cursor_byte;
        }
    }

    /// Steps backward one undo entry. When `in_vicmd` is `true`, clamps the restored
    /// cursor to valid `vicmd` bounds and adjusts `insert_group_base`.
    pub(crate) fn undo(&mut self, in_vicmd: bool) -> Option<(String, usize)> {
        if self.pos == 0 {
            return None;
        }
        self.pos -= 1;
        self.change_no = self.change_no.wrapping_add(1);
        if let Some(base) = self.insert_group_base
            && self.pos < base
        {
            self.insert_group_base = Some(self.pos);
        }
        let entry = &self.entries[self.pos];
        let cursor = if in_vicmd {
            clamp_vicmd_cursor(&entry.text, entry.cursor_byte)
        } else {
            entry.cursor_byte
        };
        Some((entry.text.clone(), cursor))
    }

    /// Steps forward one redo entry.
    pub(crate) fn redo(&mut self, in_vicmd: bool) -> Option<(String, usize)> {
        if self.pos + 1 >= self.entries.len() {
            return None;
        }
        self.pos += 1;
        self.change_no = self.change_no.wrapping_add(1);
        let entry = &self.entries[self.pos];
        let cursor = if in_vicmd {
            clamp_vicmd_cursor(&entry.text, entry.cursor_byte)
        } else {
            entry.cursor_byte
        };
        Some((entry.text.clone(), cursor))
    }
}
