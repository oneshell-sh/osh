//! History navigation (`up`/`down`/`beginning`/`end`) and incremental reverse/forward
//! search (`^R` / `^S`).

use osh_state::HistoryStore;

use crate::buffer::EditBuffer;

/// Direction for incremental history search.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum SearchDirection {
    Backward,
    Forward,
}

/// Line-history cursor tracking scratch text while navigating [`HistoryStore`].
#[derive(Clone, Default, Debug)]
pub(crate) struct HistoryNavigator {
    index: Option<usize>,
    saved_scratch: String,
}

impl HistoryNavigator {
    /// Returns the 1-based history event number (`$HISTNO`) for the current line.
    #[must_use]
    pub(crate) fn histno(&self, history: &HistoryStore) -> i64 {
        let entries = history.entries();
        match self.index.and_then(|i| entries.get(i)) {
            Some(entry) => i64::try_from(entry.id).unwrap_or(i64::MAX),
            None => entries
                .last()
                .and_then(|e| e.id.checked_add(1))
                .and_then(|n| i64::try_from(n).ok())
                .unwrap_or(1),
        }
    }

    pub(crate) fn reset(&mut self) {
        self.index = None;
        self.saved_scratch.clear();
    }

    pub(crate) fn up(&mut self, buf: &mut EditBuffer, history: &HistoryStore) -> bool {
        let entries = history.entries();
        if entries.is_empty() {
            return false;
        }
        let next_idx = match self.index {
            None => {
                self.saved_scratch = buf.text().to_owned();
                entries.len() - 1
            }
            Some(0) => return false,
            Some(idx) => idx - 1,
        };
        self.index = Some(next_idx);
        let cmd = String::from_utf8_lossy(entries[next_idx].command.as_bytes());
        buf.replace_with(&cmd);
        true
    }

    pub(crate) fn down(&mut self, buf: &mut EditBuffer, history: &HistoryStore) -> bool {
        let Some(curr) = self.index else {
            return false;
        };
        let entries = history.entries();
        if curr + 1 < entries.len() {
            let next_idx = curr + 1;
            self.index = Some(next_idx);
            let cmd = String::from_utf8_lossy(entries[next_idx].command.as_bytes());
            buf.replace_with(&cmd);
        } else {
            self.index = None;
            let scratch = std::mem::take(&mut self.saved_scratch);
            buf.replace_with(&scratch);
        }
        true
    }

    pub(crate) fn beginning(&mut self, buf: &mut EditBuffer, history: &HistoryStore) -> bool {
        let entries = history.entries();
        if entries.is_empty() {
            return false;
        }
        if self.index.is_none() {
            self.saved_scratch = buf.text().to_owned();
        }
        self.index = Some(0);
        let cmd = String::from_utf8_lossy(entries[0].command.as_bytes());
        buf.replace_with(&cmd);
        true
    }

    pub(crate) fn end(&mut self, buf: &mut EditBuffer) -> bool {
        if self.index.is_none() {
            return false;
        }
        self.index = None;
        let scratch = std::mem::take(&mut self.saved_scratch);
        buf.replace_with(&scratch);
        true
    }
}

/// Active incremental search session (`^R` / `^S`).
#[derive(Clone, Debug)]
pub(crate) struct ISearchState {
    direction: SearchDirection,
    query: String,
    match_index: Option<usize>,
    saved_line: String,
    saved_cursor: usize,
}

impl ISearchState {
    pub(crate) fn start(direction: SearchDirection, buf: &EditBuffer) -> Self {
        Self {
            direction,
            query: String::new(),
            match_index: None,
            saved_line: buf.text().to_owned(),
            saved_cursor: buf.cursor_byte(),
        }
    }

    /// Appends a character to the search query and updates `buf` to the best match.
    pub(crate) fn push_char(&mut self, ch: char, buf: &mut EditBuffer, history: &HistoryStore) {
        self.query.push(ch);
        let start = match self.direction {
            SearchDirection::Backward => self
                .match_index
                .or_else(|| history.entries().len().checked_sub(1)),
            SearchDirection::Forward => self.match_index.or(Some(0)),
        };
        self.search_from(start, buf, history);
    }

    /// Deletes the last query character and re-runs the search from the edge.
    pub(crate) fn pop_char(&mut self, buf: &mut EditBuffer, history: &HistoryStore) {
        if self.query.pop().is_none() {
            return;
        }
        if self.query.is_empty() {
            self.match_index = None;
            buf.set_text_and_cursor_byte(self.saved_line.clone(), self.saved_cursor);
            return;
        }
        let start = match self.direction {
            SearchDirection::Backward => history.entries().len().checked_sub(1),
            SearchDirection::Forward => Some(0),
        };
        self.search_from(start, buf, history);
    }

    /// Steps to the next older (`Backward`) or newer (`Forward`) match.
    pub(crate) fn step(
        &mut self,
        direction: SearchDirection,
        buf: &mut EditBuffer,
        history: &HistoryStore,
    ) {
        self.direction = direction;
        let len = history.entries().len();
        if len == 0 {
            self.match_index = None;
            return;
        }
        let start = match (direction, self.match_index) {
            (SearchDirection::Backward, Some(idx)) => idx.checked_sub(1),
            (SearchDirection::Backward, None) => Some(len - 1),
            (SearchDirection::Forward, Some(idx)) => (idx + 1 < len).then_some(idx + 1),
            (SearchDirection::Forward, None) => Some(0),
        };
        self.search_from(start, buf, history);
    }

    /// Aborts incremental search and restores the pre-search buffer and cursor.
    pub(crate) fn cancel(self, buf: &mut EditBuffer) {
        buf.set_text_and_cursor_byte(self.saved_line, self.saved_cursor);
    }

    /// Formats the Zsh-compatible status prompt rendered below the input line.
    #[must_use]
    pub(crate) fn status_line(&self) -> String {
        let failing = !self.query.is_empty() && self.match_index.is_none();
        let dir = match self.direction {
            SearchDirection::Backward => "bck-i-search",
            SearchDirection::Forward => "fwd-i-search",
        };
        if failing {
            format!("failing {dir}: {}_", self.query)
        } else {
            format!("{dir}: {}_", self.query)
        }
    }

    fn search_from(&mut self, start: Option<usize>, buf: &mut EditBuffer, history: &HistoryStore) {
        let entries = history.entries();
        if entries.is_empty() {
            self.match_index = None;
            return;
        }
        let Some(start_idx) = start else {
            self.match_index = None;
            return;
        };
        if start_idx >= entries.len() {
            self.match_index = None;
            return;
        }

        let needle = self.query.as_bytes();
        let found = match self.direction {
            SearchDirection::Backward => (0..=start_idx).rev().find(|&i| {
                needle.is_empty() || contains_subslice(entries[i].command.as_bytes(), needle)
            }),
            SearchDirection::Forward => (start_idx..entries.len()).find(|&i| {
                needle.is_empty() || contains_subslice(entries[i].command.as_bytes(), needle)
            }),
        };

        self.match_index = found;
        if let Some(idx) = found {
            let cmd = String::from_utf8_lossy(entries[idx].command.as_bytes()).into_owned();
            let cursor_pos = find_subslice_pos(cmd.as_bytes(), needle).unwrap_or(cmd.len());
            buf.set_text_and_cursor_byte(cmd, cursor_pos);
        }
    }
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    find_subslice_pos(haystack, needle).is_some()
}

fn find_subslice_pos(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(haystack.len());
    }
    if haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}
