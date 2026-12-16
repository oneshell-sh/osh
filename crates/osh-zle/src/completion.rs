//! Word completion items, default filesystem/command/variable completer, and
//! Tab-cycling session state.

use std::collections::BTreeSet;

use osh_core::{NulFreeBytes, SmallBytes};
use osh_state::{ScopeCell, ShellState};
use osh_sys::OsWorld;

use crate::buffer::{EditBuffer, clamp_char_boundary};
use crate::sync::read_scalar_bytes;

/// Single completion candidate returned by [`crate::ZleHost::complete_word`] or
/// [`default_complete_word`].
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct CompletionItem {
    /// Text inserted into the line buffer to replace the active word.
    pub insertion: SmallBytes,
    /// Display label rendered in completion menus.
    pub display: SmallBytes,
    /// Optional short description shown alongside the candidate.
    pub description: Option<SmallBytes>,
    /// Whether this candidate denotes a directory (suppresses trailing space insertion).
    pub is_dir: bool,
}

impl CompletionItem {
    /// Constructs a completion item whose display label matches its insertion text.
    #[must_use]
    pub fn new(insertion: impl Into<SmallBytes>) -> Self {
        let insertion = insertion.into();
        Self {
            display: insertion.clone(),
            insertion,
            description: None,
            is_dir: false,
        }
    }

    /// Constructs a directory completion item (automatically appends `/` if missing).
    #[must_use]
    pub fn dir(insertion: impl Into<SmallBytes>) -> Self {
        let raw = insertion.into();
        let with_slash = if raw.as_bytes().ends_with(b"/") {
            raw
        } else {
            let mut bytes = Vec::with_capacity(raw.len() + 1);
            bytes.extend_from_slice(raw.as_bytes());
            bytes.push(b'/');
            SmallBytes::from(bytes)
        };
        Self {
            display: with_slash.clone(),
            insertion: with_slash,
            description: None,
            is_dir: true,
        }
    }

    /// Attaches a human-readable description to this completion item.
    #[must_use]
    pub fn with_description(mut self, description: impl Into<SmallBytes>) -> Self {
        self.description = Some(description.into());
        self
    }
}

/// Default completion helper covering shell variables (`$VAR`), command names
/// (aliases, functions, `$PATH` executables), and filesystem paths via [`OsWorld`].
#[must_use]
pub fn default_complete_word<W: OsWorld>(
    state: &ShellState,
    world: &W,
    line: &[u8],
    cursor: usize,
) -> Vec<CompletionItem> {
    let cursor = cursor.min(line.len());
    let (word_start, word_bytes) = extract_word_at_cursor(line, cursor);
    let word = String::from_utf8_lossy(word_bytes);

    if let Some(var_items) = complete_variable(state, &word) {
        return var_items;
    }

    if is_command_position(line, word_start) && !word.contains('/') {
        let mut items = complete_command(state, world, &word);
        if !items.is_empty() {
            return items;
        }
        items.extend(complete_path(state, world, &word));
        return items;
    }

    complete_path(state, world, &word)
}

/// Active Tab completion session supporting common-prefix insertion and cycling.
#[derive(Clone, Default, Debug)]
pub(crate) struct CompletionSession {
    word_start: usize,
    word_end: usize,
    items: Vec<CompletionItem>,
    selected: Option<usize>,
    show_list: bool,
}

impl CompletionSession {
    pub(crate) fn clear(&mut self) {
        self.items.clear();
        self.selected = None;
        self.show_list = false;
    }

    #[must_use]
    pub(crate) fn is_active(&self) -> bool {
        !self.items.is_empty()
    }

    /// Applies one completion step (`forward = true` for Tab, `false` for Shift-Tab).
    pub(crate) fn trigger(&mut self, buf: &mut EditBuffer, candidates: Vec<CompletionItem>) {
        if candidates.is_empty() {
            self.clear();
            return;
        }
        let cursor = buf.cursor_byte();
        let (word_start, _) = extract_word_at_cursor(buf.text().as_bytes(), cursor);
        let word_start = clamp_char_boundary(buf.text(), word_start);
        let current_word = &buf.text()[word_start..cursor];

        if candidates.len() == 1 {
            let item = &candidates[0];
            let mut replacement = String::from_utf8_lossy(item.insertion.as_bytes()).into_owned();
            if !item.is_dir && !replacement.ends_with('/') {
                replacement.push(' ');
            }
            buf.replace_byte_range(word_start, cursor, &replacement);
            self.clear();
            return;
        }

        let prefix = longest_common_prefix(&candidates);
        if prefix.len() > current_word.len() && prefix.starts_with(current_word) {
            buf.replace_byte_range(word_start, cursor, &prefix);
            self.word_start = word_start;
            self.word_end = word_start + prefix.len();
            self.items = candidates;
            self.selected = None;
            self.show_list = true;
            return;
        }

        self.word_start = word_start;
        self.word_end = cursor;
        self.items = candidates;
        self.selected = Some(0);
        self.show_list = true;
        self.apply_selected(buf);
    }

    /// Cycles through active candidates (`delta = 1` for forward, `-1` for reverse).
    pub(crate) fn cycle(&mut self, buf: &mut EditBuffer, delta: isize) -> bool {
        if self.items.is_empty() {
            return false;
        }
        let len = self.items.len();
        let next = match self.selected {
            Some(idx) => {
                if delta >= 0 {
                    (idx + delta as usize) % len
                } else {
                    let step = delta.unsigned_abs() % len;
                    (idx + len - step) % len
                }
            }
            None => {
                if delta >= 0 {
                    0
                } else {
                    len - 1
                }
            }
        };
        self.selected = Some(next);
        self.show_list = true;
        self.apply_selected(buf);
        true
    }

    /// Formats the completion candidate menu rows for display below the prompt.
    #[must_use]
    pub(crate) fn render_rows(&self, term_cols: usize) -> Vec<String> {
        if !self.show_list || self.items.is_empty() {
            return Vec::new();
        }
        let max_width = self
            .items
            .iter()
            .map(|item| {
                String::from_utf8_lossy(item.display.as_bytes())
                    .chars()
                    .count()
            })
            .max()
            .unwrap_or(1)
            .max(1);
        let col_width = max_width + 2;
        let usable_cols = term_cols.max(20);
        let cols = (usable_cols / col_width).max(1);

        let mut rows = Vec::new();
        for chunk in self.items.chunks(cols) {
            let mut row = String::new();
            for (offset, item) in chunk.iter().enumerate() {
                let label = String::from_utf8_lossy(item.display.as_bytes());
                row.push_str(&label);
                if offset + 1 < chunk.len() {
                    let pad = col_width.saturating_sub(label.chars().count());
                    for _ in 0..pad {
                        row.push(' ');
                    }
                }
            }
            rows.push(row);
        }
        rows
    }

    fn apply_selected(&mut self, buf: &mut EditBuffer) {
        let Some(idx) = self.selected else {
            return;
        };
        let Some(item) = self.items.get(idx) else {
            return;
        };
        let replacement = String::from_utf8_lossy(item.insertion.as_bytes()).into_owned();
        let end = self.word_end.min(buf.text().len());
        buf.replace_byte_range(self.word_start, end, &replacement);
        self.word_end = self.word_start + replacement.len();
    }
}

/// Extracts `(word_start_byte, word_slice)` immediately preceding `cursor`.
pub(crate) fn extract_word_at_cursor(line: &[u8], cursor: usize) -> (usize, &[u8]) {
    let head = &line[..cursor.min(line.len())];
    let start = head
        .iter()
        .rposition(|&b| matches!(b, b' ' | b'\t' | b'\n' | b';' | b'|' | b'&' | b'(' | b')'))
        .map_or(0, |idx| idx + 1);
    (start, &head[start..])
}

fn is_command_position(line: &[u8], word_start: usize) -> bool {
    let prefix = &line[..word_start];
    let trimmed = trim_ascii_end(prefix);
    trimmed.is_empty() || matches!(trimmed.last(), Some(b';' | b'|' | b'&' | b'(' | b'\n'))
}

fn trim_ascii_end(mut bytes: &[u8]) -> &[u8] {
    while let Some(&last) = bytes.last() {
        if last.is_ascii_whitespace() {
            bytes = &bytes[..bytes.len() - 1];
        } else {
            break;
        }
    }
    bytes
}

fn complete_variable(state: &ShellState, word: &str) -> Option<Vec<CompletionItem>> {
    let (prefix_marker, var_prefix) = if let Some(rest) = word.strip_prefix("${") {
        ("${", rest)
    } else {
        ("$", word.strip_prefix('$')?)
    };

    let mut names = BTreeSet::new();
    for frame in &state.scopes.frames {
        for cell in &frame.slots {
            if let ScopeCell::Slot(slot) = cell
                && slot.value.is_some()
                && let Some(raw) = state.interner.try_resolve(slot.name)
                && let Ok(name) = std::str::from_utf8(raw)
                && name.starts_with(var_prefix)
            {
                names.insert(name.to_owned());
            }
        }
    }

    let suffix = if prefix_marker == "${" { "}" } else { "" };
    Some(
        names
            .into_iter()
            .map(|name| {
                let insertion = format!("{prefix_marker}{name}{suffix}");
                CompletionItem {
                    insertion: SmallBytes::from(insertion),
                    display: SmallBytes::from(name),
                    description: None,
                    is_dir: false,
                }
            })
            .collect(),
    )
}

fn complete_command<W: OsWorld>(
    state: &ShellState,
    world: &W,
    prefix: &str,
) -> Vec<CompletionItem> {
    let mut names = BTreeSet::new();

    for alias_sym in state.aliases.normal.keys() {
        if let Some(raw) = state.interner.try_resolve(*alias_sym)
            && let Ok(s) = std::str::from_utf8(raw)
            && s.starts_with(prefix)
        {
            names.insert(s.to_owned());
        }
    }

    for (fn_sym, _) in state.functions.iter() {
        if let Some(raw) = state.interner.try_resolve(*fn_sym)
            && let Ok(s) = std::str::from_utf8(raw)
            && s.starts_with(prefix)
        {
            names.insert(s.to_owned());
        }
    }

    if let Some(path_val) = read_scalar_bytes(state, "PATH") {
        for dir in path_val.as_bytes().split(|&b| b == b':') {
            if dir.is_empty() {
                continue;
            }
            let Ok(dir_nfb) = NulFreeBytes::new(dir) else {
                continue;
            };
            let Ok(entries) = world.read_dir(&dir_nfb) else {
                continue;
            };
            for entry in entries {
                if entry.is_dir {
                    continue;
                }
                if let Ok(name) = entry.name.as_str()
                    && name.starts_with(prefix)
                {
                    names.insert(name.to_owned());
                }
            }
        }
    }

    names.into_iter().map(CompletionItem::new).collect()
}

fn complete_path<W: OsWorld>(state: &ShellState, world: &W, word: &str) -> Vec<CompletionItem> {
    let (typed_dir, file_prefix) = match word.rfind('/') {
        Some(idx) => (&word[..=idx], &word[idx + 1..]),
        None => ("", word),
    };

    let search_dir = if typed_dir.is_empty() {
        world
            .getcwd()
            .ok()
            .and_then(|p| String::from_utf8(p.as_bytes().to_vec()).ok())
            .unwrap_or_else(|| ".".to_owned())
    } else if let Some(rest) = typed_dir.strip_prefix("~/") {
        let home = read_scalar_bytes(state, "HOME")
            .and_then(|h| h.as_str().ok().map(str::to_owned))
            .unwrap_or_default();
        format!("{home}/{rest}")
    } else {
        typed_dir.to_owned()
    };

    let Ok(dir_nfb) = NulFreeBytes::new(search_dir.as_bytes()) else {
        return Vec::new();
    };
    let Ok(mut entries) = world.read_dir(&dir_nfb) else {
        return Vec::new();
    };
    entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));

    let show_hidden = file_prefix.starts_with('.');
    let mut items = Vec::new();
    for entry in entries {
        let Ok(name) = entry.name.as_str() else {
            continue;
        };
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        if !name.starts_with(file_prefix) {
            continue;
        }
        let full = format!("{typed_dir}{name}");
        if entry.is_dir {
            items.push(CompletionItem::dir(full));
        } else {
            items.push(CompletionItem::new(full));
        }
    }
    items
}

/// Computes the longest UTF-8-aligned common prefix across completion insertions.
#[must_use]
pub(crate) fn longest_common_prefix(items: &[CompletionItem]) -> String {
    let Some(first) = items.first() else {
        return String::new();
    };
    let first_str = String::from_utf8_lossy(first.insertion.as_bytes());
    let mut prefix: Vec<char> = first_str.chars().collect();
    for item in &items[1..] {
        let candidate = String::from_utf8_lossy(item.insertion.as_bytes());
        let mut matched = 0usize;
        for (a, b) in prefix.iter().zip(candidate.chars()) {
            if *a == b {
                matched += 1;
            } else {
                break;
            }
        }
        prefix.truncate(matched);
        if prefix.is_empty() {
            break;
        }
    }
    prefix.into_iter().collect()
}
