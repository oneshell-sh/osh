//! Word completion items, default filesystem/command/variable completer, and
//! Tab-cycling session state.

use std::collections::BTreeSet;

use osh_core::{NulFreeBytes, SmallBytes};
use osh_state::{ScopeCell, ShellState};
use osh_sys::OsWorld;

use crate::buffer::{EditBuffer, clamp_char_boundary};
use crate::render::visible_width;
use crate::sync::read_scalar_bytes;

/// Maximum completion menu rows displayed at once to prevent scrolling off small screens.
const MAX_MENU_ROWS: usize = 12;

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
    /// Whether trailing space insertion should be suppressed for a unique match (e.g. `-o nospace`).
    pub no_space: bool,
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
            no_space: false,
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
            no_space: false,
        }
    }

    /// Attaches a human-readable description to this completion item.
    #[must_use]
    pub fn with_description(mut self, description: impl Into<SmallBytes>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Configures whether trailing space insertion is suppressed for a unique match.
    #[must_use]
    pub const fn with_no_space(mut self, no_space: bool) -> Self {
        self.no_space = no_space;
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

/// Active Tab completion session supporting common-prefix insertion,
/// multi-column `zsh/complist` menu selection, and cancel/restore.
#[derive(Clone, Default, Debug)]
pub(crate) struct CompletionSession {
    word_start: usize,
    word_end: usize,
    original_text: String,
    original_cursor: usize,
    items: Vec<CompletionItem>,
    selected: Option<usize>,
    show_list: bool,
}

impl CompletionSession {
    pub(crate) fn clear(&mut self) {
        self.items.clear();
        self.selected = None;
        self.show_list = false;
        self.original_text.clear();
        self.original_cursor = 0;
    }

    #[must_use]
    pub(crate) fn is_active(&self) -> bool {
        !self.items.is_empty()
    }

    #[must_use]
    pub(crate) fn is_selecting(&self) -> bool {
        self.selected.is_some()
    }

    /// Accepts the currently highlighted menu candidate and closes the menu
    /// without executing the command line.
    pub(crate) fn accept(&mut self) {
        self.clear();
    }

    /// Cancels menu selection and restores the buffer and cursor from before
    /// completion started.
    pub(crate) fn cancel(&mut self, buf: &mut EditBuffer) {
        if !self.items.is_empty() {
            let text = std::mem::take(&mut self.original_text);
            let cursor = self.original_cursor;
            buf.set_text_and_cursor_byte(text, cursor);
        }
        self.clear();
    }

    /// Applies the initial completion step: inserts a unique match, extends to
    /// the longest common prefix, or enters menu selection immediately.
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
            if !item.is_dir && !item.no_space && !replacement.ends_with('/') {
                replacement.push(' ');
            }
            buf.replace_byte_range(word_start, cursor, &replacement);
            self.clear();
            return;
        }

        self.original_text = buf.text().to_owned();
        self.original_cursor = cursor;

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

    /// Cycles horizontally through active candidates (`delta = 1` forward, `-1` reverse).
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

    /// Moves menu selection vertically by one row (`row_delta = 1` down, `-1` up)
    /// across the multi-column layout for `term_cols`.
    pub(crate) fn move_vertical(
        &mut self,
        buf: &mut EditBuffer,
        row_delta: isize,
        term_cols: usize,
    ) -> bool {
        if self.items.is_empty() {
            return false;
        }
        let len = self.items.len();
        let (cols, _) = compute_menu_grid(&self.items, term_cols);
        let next = match self.selected {
            None => {
                if row_delta >= 0 {
                    0
                } else {
                    len - 1
                }
            }
            Some(idx) => {
                let col = idx % cols;
                let row = idx / cols;
                let col_rows = ((len - 1 - col) / cols) + 1;
                let next_row = if row_delta >= 0 {
                    (row + 1) % col_rows
                } else {
                    (row + col_rows - 1) % col_rows
                };
                next_row * cols + col
            }
        };
        self.selected = Some(next);
        self.show_list = true;
        self.apply_selected(buf);
        true
    }

    /// Formats the multi-column completion menu rows with reverse-video highlight
    /// (`\x1b[7m...\x1b[0m`) on the active candidate.
    #[must_use]
    pub(crate) fn render_rows(&self, term_cols: usize) -> Vec<String> {
        if !self.show_list || self.items.is_empty() {
            return Vec::new();
        }
        let (cols, col_width) = compute_menu_grid(&self.items, term_cols);
        let total_rows = self.items.len().div_ceil(cols);
        let (start_row, end_row) = visible_row_window(total_rows, self.selected.map(|i| i / cols));

        let mut rows = Vec::with_capacity(end_row - start_row + 1);
        for r in start_row..end_row {
            let row_start = r * cols;
            let row_end = (row_start + cols).min(self.items.len());
            let mut line = String::new();
            for global_idx in row_start..row_end {
                let item = &self.items[global_idx];
                let label = String::from_utf8_lossy(item.display.as_bytes());
                let label_width = visible_width(label.as_bytes());
                if self.selected == Some(global_idx) {
                    line.push_str("\x1b[7m");
                    line.push_str(&label);
                    line.push_str("\x1b[0m");
                } else {
                    line.push_str(&label);
                }
                if global_idx + 1 < row_end {
                    let pad = col_width.saturating_sub(label_width).max(1);
                    for _ in 0..pad {
                        line.push(' ');
                    }
                }
            }
            rows.push(line);
        }

        if total_rows > MAX_MENU_ROWS {
            let shown_start = start_row * cols + 1;
            let shown_end = (end_row * cols).min(self.items.len());
            rows.push(format!(
                "\x1b[2m[{shown_start}-{shown_end} of {}]\x1b[0m",
                self.items.len()
            ));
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

fn compute_menu_grid(items: &[CompletionItem], term_cols: usize) -> (usize, usize) {
    let max_width = items
        .iter()
        .map(|item| visible_width(item.display.as_bytes()))
        .max()
        .unwrap_or(1)
        .max(1);
    let usable_cols = term_cols.max(20);
    let col_width = (max_width + 2).min(usable_cols);
    let cols = (usable_cols / col_width).max(1);
    (cols, col_width)
}

fn visible_row_window(total_rows: usize, selected_row: Option<usize>) -> (usize, usize) {
    if total_rows <= MAX_MENU_ROWS {
        return (0, total_rows);
    }
    let focus = selected_row.unwrap_or(0);
    let half = MAX_MENU_ROWS / 2;
    let start = focus
        .saturating_sub(half)
        .min(total_rows.saturating_sub(MAX_MENU_ROWS));
    (start, start + MAX_MENU_ROWS)
}

/// Extracts `(word_start_byte, word_slice)` immediately preceding `cursor`,
/// respecting single/double quotes and backslash-escaped spaces.
#[must_use]
pub fn extract_word_at_cursor(line: &[u8], cursor: usize) -> (usize, &[u8]) {
    let head = &line[..cursor.min(line.len())];
    let mut start = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0usize;

    while i < head.len() {
        let b = head[i];
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if b == b'\\' {
            i = (i + 2).min(head.len());
            continue;
        }
        if b == b'\'' && !in_double {
            in_single = true;
            i += 1;
            continue;
        }
        if b == b'"' {
            in_double = !in_double;
            i += 1;
            continue;
        }
        if !in_double && matches!(b, b' ' | b'\t' | b'\n' | b';' | b'|' | b'&' | b'(' | b')') {
            start = i + 1;
        }
        i += 1;
    }
    (start, &head[start..])
}

/// Returns `true` if the word at `word_start` is the name of a command.
#[must_use]
pub fn is_command_position(line: &[u8], word_start: usize) -> bool {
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
    for frame in &state.core.scopes.frames {
        for cell in &frame.slots {
            if let ScopeCell::Slot(slot) = cell
                && slot.value.is_some()
                && let Some(raw) = state.core.interner.try_resolve(slot.name)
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
                    no_space: false,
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

    for alias_sym in state.core.aliases.normal.keys() {
        if let Some(raw) = state.core.interner.try_resolve(*alias_sym)
            && let Ok(s) = std::str::from_utf8(raw)
            && s.starts_with(prefix)
        {
            names.insert(s.to_owned());
        }
    }

    for (fn_sym, _) in state.core.functions.iter() {
        if let Some(raw) = state.core.interner.try_resolve(*fn_sym)
            && let Ok(s) = std::str::from_utf8(raw)
            && s.starts_with(prefix)
        {
            names.insert(s.to_owned());
        }
    }

    for &autoload_sym in state.session.autoloads.iter().map(|(sym, _)| sym) {
        if let Some(raw) = state.core.interner.try_resolve(autoload_sym)
            && let Ok(s) = std::str::from_utf8(raw)
            && s.starts_with(prefix)
        {
            names.insert(s.to_owned());
        }
    }

    for (cmd, _) in state
        .completion_ref()
        .into_iter()
        .flat_map(|c| c.defs.iter())
    {
        if !cmd.as_bytes().starts_with(b"-")
            && let Ok(s) = cmd.as_str()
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

fn complete_path<W: OsWorld>(state: &ShellState, world: &W, raw_word: &str) -> Vec<CompletionItem> {
    let (quote_char, unescaped) = unescape_shell_word(raw_word);
    let (typed_dir, file_prefix) = match unescaped.rfind('/') {
        Some(idx) => (&unescaped[..=idx], &unescaped[idx + 1..]),
        None => ("", unescaped.as_str()),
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
        let mut display = format!("{typed_dir}{name}");
        if entry.is_dir && !display.ends_with('/') {
            display.push('/');
        }
        let insertion = match quote_char {
            Some(q) => format!("{q}{display}"),
            None => escape_shell_path(&display),
        };
        items.push(CompletionItem {
            insertion: SmallBytes::from(insertion),
            display: SmallBytes::from(display),
            description: None,
            is_dir: entry.is_dir,
            no_space: false,
        });
    }
    items
}

fn unescape_shell_word(word: &str) -> (Option<char>, String) {
    let mut chars = word.chars();
    let quote = match chars.next() {
        Some(q @ ('\'' | '"')) => Some(q),
        Some(first) => {
            let mut out = String::with_capacity(word.len());
            let mut pending_bs = first == '\\';
            if !pending_bs {
                out.push(first);
            }
            for ch in chars {
                if pending_bs {
                    out.push(ch);
                    pending_bs = false;
                } else if ch == '\\' {
                    pending_bs = true;
                } else {
                    out.push(ch);
                }
            }
            return (None, out);
        }
        None => return (None, String::new()),
    };

    let mut out = String::with_capacity(word.len());
    let mut pending_bs = false;
    for ch in chars {
        if quote == Some('"') && pending_bs {
            out.push(ch);
            pending_bs = false;
        } else if quote == Some('"') && ch == '\\' {
            pending_bs = true;
        } else {
            out.push(ch);
        }
    }
    (quote, out)
}

/// Escapes whitespace and shell metacharacters in an unquoted filesystem path.
fn escape_shell_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len() + 4);
    for ch in path.chars() {
        if matches!(
            ch,
            ' ' | '\t'
                | '\\'
                | '\''
                | '"'
                | ';'
                | '&'
                | '|'
                | '('
                | ')'
                | '<'
                | '>'
                | '$'
                | '`'
                | '*'
                | '?'
                | '['
                | ']'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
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
