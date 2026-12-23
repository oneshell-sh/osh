//! Active completion menu session supporting multi-group headers/messages,
//! multi-column layout, `ZLS_COLORS` styling, 2D arrow navigation, and cancel/restore.

use osh_state::comp_state::{CompOverlay, CompOverlayGroup, CompOverlayItem};

use crate::buffer::{EditBuffer, clamp_char_boundary};
use crate::completion::{CompletionItem, extract_word_at_cursor, longest_common_prefix};
use crate::render::visible_width;

/// Maximum completion menu rows displayed at once to prevent scrolling off small screens.
const MAX_MENU_ROWS: usize = 12;

enum VisualRow {
    Text(String),
    Items {
        col_width: usize,
        indices: Vec<usize>,
    },
}

/// Active Tab completion session supporting common-prefix insertion,
/// multi-column `zsh/complist` menu selection, grouped headers/messages, and cancel/restore.
#[derive(Clone, Default, Debug)]
pub(crate) struct CompletionSession {
    word_start: usize,
    word_end: usize,
    original_text: String,
    original_cursor: usize,
    groups: Vec<CompOverlayGroup>,
    flat_items: Vec<CompOverlayItem>,
    selected: Option<usize>,
    show_list: bool,
}

impl CompletionSession {
    pub(crate) fn clear(&mut self) {
        self.groups.clear();
        self.flat_items.clear();
        self.selected = None;
        self.show_list = false;
        self.original_text.clear();
        self.original_cursor = 0;
    }

    #[must_use]
    pub(crate) fn is_active(&self) -> bool {
        self.show_list && (!self.flat_items.is_empty() || self.has_text_rows())
    }

    #[must_use]
    pub(crate) fn has_items(&self) -> bool {
        !self.flat_items.is_empty()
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
        if !self.flat_items.is_empty() {
            let text = std::mem::take(&mut self.original_text);
            let cursor = self.original_cursor;
            buf.set_text_and_cursor_byte(text, cursor);
        }
        self.clear();
    }

    /// Installs a structured [`CompOverlay`] produced by `osh-builtins`.
    pub(crate) fn install_overlay(&mut self, overlay: CompOverlay) {
        self.word_start = overlay.word_start;
        self.word_end = overlay.word_end;
        self.original_text = String::from_utf8_lossy(overlay.orig_buffer.as_bytes()).into_owned();
        self.original_cursor = overlay.orig_cursor_byte;
        self.flat_items = overlay
            .groups
            .iter()
            .flat_map(|g| g.items.iter().cloned())
            .collect();
        self.selected = overlay.selected.filter(|&i| i < self.flat_items.len());
        self.groups = overlay.groups;
        self.show_list = !self.flat_items.is_empty() || self.has_text_rows();
    }

    /// Applies the initial completion step for built-in/Bash completion: inserts a unique match,
    /// extends to the longest common prefix, or enters menu selection immediately.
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
        let flat: Vec<CompOverlayItem> = candidates
            .into_iter()
            .map(|item| {
                let len = item.insertion.len();
                CompOverlayItem {
                    insertion: item.insertion,
                    cursor_offset: len,
                    display: item.display,
                    styled_display: None,
                }
            })
            .collect();
        self.groups = vec![CompOverlayGroup {
            headers: Vec::new(),
            messages: Vec::new(),
            one_per_line: false,
            items: flat.clone(),
        }];
        self.flat_items = flat;

        if prefix.len() > current_word.len() && prefix.starts_with(current_word) {
            buf.replace_byte_range(word_start, cursor, &prefix);
            self.word_start = word_start;
            self.word_end = word_start + prefix.len();
            self.selected = None;
            self.show_list = true;
            return;
        }

        self.word_start = word_start;
        self.word_end = cursor;
        self.selected = Some(0);
        self.show_list = true;
        self.apply_selected(buf);
    }

    /// Cycles horizontally through active candidates (`delta = 1` forward, `-1` reverse).
    pub(crate) fn cycle(&mut self, buf: &mut EditBuffer, delta: isize) -> bool {
        if self.flat_items.is_empty() {
            return false;
        }
        let len = self.flat_items.len();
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
    /// across the grouped multi-column layout for `term_cols`.
    pub(crate) fn move_vertical(
        &mut self,
        buf: &mut EditBuffer,
        row_delta: isize,
        term_cols: usize,
    ) -> bool {
        if self.flat_items.is_empty() {
            return false;
        }
        let visual_rows = self.build_visual_rows(term_cols);
        let item_rows: Vec<&Vec<usize>> = visual_rows
            .iter()
            .filter_map(|row| match row {
                VisualRow::Items { indices, .. } => Some(indices),
                VisualRow::Text(_) => None,
            })
            .collect();
        if item_rows.is_empty() {
            return false;
        }
        let next = match self.selected {
            None => {
                if row_delta >= 0 {
                    item_rows[0][0]
                } else {
                    self.flat_items.len() - 1
                }
            }
            Some(idx) => {
                let mut cur_pos = (0usize, 0usize);
                for (r_idx, cols) in item_rows.iter().enumerate() {
                    if let Some(c_idx) = cols.iter().position(|&item_idx| item_idx == idx) {
                        cur_pos = (r_idx, c_idx);
                        break;
                    }
                }
                let row_count = item_rows.len();
                let target_row = if row_delta >= 0 {
                    (cur_pos.0 + 1) % row_count
                } else {
                    (cur_pos.0 + row_count - 1) % row_count
                };
                let row_items = item_rows[target_row];
                row_items[cur_pos.1.min(row_items.len() - 1)]
            }
        };
        self.selected = Some(next);
        self.show_list = true;
        self.apply_selected(buf);
        true
    }

    /// Formats the grouped multi-column completion menu rows with reverse-video highlight
    /// (`\x1b[7m...\x1b[0m`) on the active candidate.
    #[must_use]
    pub(crate) fn render_rows(&self, term_cols: usize) -> Vec<String> {
        if !self.show_list || (self.flat_items.is_empty() && !self.has_text_rows()) {
            return Vec::new();
        }
        let visual_rows = self.build_visual_rows(term_cols);
        let selected_vrow = self.selected.and_then(|sel| {
            visual_rows.iter().position(|row| match row {
                VisualRow::Items { indices, .. } => indices.contains(&sel),
                VisualRow::Text(_) => false,
            })
        });
        let total_rows = visual_rows.len();
        let (start_row, end_row) = visible_row_window(total_rows, selected_vrow);

        let mut rows = Vec::with_capacity(end_row - start_row + 1);
        for vrow in &visual_rows[start_row..end_row] {
            match vrow {
                VisualRow::Text(text) => rows.push(text.clone()),
                VisualRow::Items { col_width, indices } => {
                    let mut line = String::new();
                    for (pos, &global_idx) in indices.iter().enumerate() {
                        let item = &self.flat_items[global_idx];
                        let plain = String::from_utf8_lossy(item.display.as_bytes());
                        let label_width = visible_width(plain.as_bytes());
                        if self.selected == Some(global_idx) {
                            line.push_str("\x1b[7m");
                            line.push_str(&plain);
                            line.push_str("\x1b[0m");
                        } else if let Some(styled) = &item.styled_display {
                            line.push_str(&String::from_utf8_lossy(styled.as_bytes()));
                        } else {
                            line.push_str(&plain);
                        }
                        if pos + 1 < indices.len() {
                            let pad = col_width.saturating_sub(label_width).max(1);
                            for _ in 0..pad {
                                line.push(' ');
                            }
                        }
                    }
                    rows.push(line);
                }
            }
        }

        if total_rows > MAX_MENU_ROWS {
            let is_simple_single_group = self.groups.len() == 1
                && self.groups[0].headers.is_empty()
                && self.groups[0].messages.is_empty();
            if is_simple_single_group {
                let (cols, _) = compute_menu_grid(&self.groups[0].items, term_cols);
                let shown_start = start_row * cols + 1;
                let shown_end = (end_row * cols).min(self.flat_items.len());
                rows.push(format!(
                    "\x1b[2m[{shown_start}-{shown_end} of {}]\x1b[0m",
                    self.flat_items.len()
                ));
            } else {
                rows.push(format!(
                    "\x1b[2m[rows {}-{end_row} of {total_rows}]\x1b[0m",
                    start_row + 1
                ));
            }
        }
        rows
    }

    fn has_text_rows(&self) -> bool {
        self.groups
            .iter()
            .any(|g| !g.headers.is_empty() || !g.messages.is_empty())
    }

    fn build_visual_rows(&self, term_cols: usize) -> Vec<VisualRow> {
        let mut rows = Vec::new();
        let mut flat_offset = 0usize;
        for g in &self.groups {
            if !g.items.is_empty() {
                for h in &g.headers {
                    rows.push(VisualRow::Text(
                        String::from_utf8_lossy(h.as_bytes()).into_owned(),
                    ));
                }
                let (cols, col_width) = if g.one_per_line {
                    (1, term_cols.max(20))
                } else {
                    compute_menu_grid(&g.items, term_cols)
                };
                let mut idx = 0usize;
                while idx < g.items.len() {
                    let end = (idx + cols).min(g.items.len());
                    let indices: Vec<usize> = (flat_offset + idx..flat_offset + end).collect();
                    rows.push(VisualRow::Items { col_width, indices });
                    idx = end;
                }
                flat_offset += g.items.len();
            }
            for m in &g.messages {
                rows.push(VisualRow::Text(
                    String::from_utf8_lossy(m.as_bytes()).into_owned(),
                ));
            }
        }
        rows
    }

    fn apply_selected(&mut self, buf: &mut EditBuffer) {
        let Some(idx) = self.selected else {
            return;
        };
        let Some(item) = self.flat_items.get(idx) else {
            return;
        };
        let replacement = String::from_utf8_lossy(item.insertion.as_bytes()).into_owned();
        let start = clamp_char_boundary(buf.text(), self.word_start);
        let end = clamp_char_boundary(buf.text(), self.word_end.min(buf.text().len())).max(start);
        buf.replace_byte_range(start, end, &replacement);
        if item.cursor_offset < replacement.len() {
            buf.set_cursor_byte(start + item.cursor_offset);
        }
        self.word_start = start;
        self.word_end = start + replacement.len();
    }
}

fn compute_menu_grid(items: &[CompOverlayItem], term_cols: usize) -> (usize, usize) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use osh_core::SmallBytes;

    fn item(ins: &str, disp: &str, styled: Option<&str>) -> CompOverlayItem {
        CompOverlayItem {
            insertion: SmallBytes::from(ins),
            cursor_offset: ins.len(),
            display: SmallBytes::from(disp),
            styled_display: styled.map(SmallBytes::from),
        }
    }

    #[test]
    fn multi_group_headers_one_per_line_and_zls_colors_render() {
        let mut session = CompletionSession::default();
        session.install_overlay(CompOverlay {
            orig_buffer: SmallBytes::from("cmd "),
            orig_cursor_byte: 4,
            word_start: 4,
            word_end: 4,
            selected: Some(0),
            groups: vec![
                CompOverlayGroup {
                    headers: vec![SmallBytes::from("commands")],
                    messages: Vec::new(),
                    one_per_line: true,
                    items: vec![
                        item("run", "run  -- run task", None),
                        item("rm", "rm   -- remove", None),
                    ],
                },
                CompOverlayGroup {
                    headers: vec![SmallBytes::from("files")],
                    messages: vec![SmallBytes::from("tip: tab")],
                    one_per_line: false,
                    items: vec![
                        item("dir1/", "dir1/", Some("\x1b[01;34mdir1\x1b[0m/")),
                        item("dir2/", "dir2/", Some("\x1b[01;34mdir2\x1b[0m/")),
                    ],
                },
            ],
        });

        let rows = session.render_rows(80);
        assert_eq!(rows[0], "commands");
        assert_eq!(rows[1], "\x1b[7mrun  -- run task\x1b[0m");
        assert_eq!(rows[2], "rm   -- remove");
        assert_eq!(rows[3], "files");
        assert!(rows[4].contains("\x1b[01;34mdir1\x1b[0m/"));
        assert!(rows[4].contains("\x1b[01;34mdir2\x1b[0m/"));
        assert_eq!(rows[5], "tip: tab");

        let mut buf = EditBuffer::new();
        buf.set_text_and_cursor_byte("cmd ".to_owned(), 4);
        assert!(session.move_vertical(&mut buf, 1, 80));
        assert_eq!(buf.text(), "cmd rm");
        assert!(session.move_vertical(&mut buf, 1, 80));
        assert_eq!(buf.text(), "cmd dir1/");
        assert!(session.move_vertical(&mut buf, -1, 80));
        assert_eq!(buf.text(), "cmd rm");
    }

    #[test]
    fn apply_selected_honors_cursor_offset_for_isuf() {
        let mut session = CompletionSession::default();
        session.install_overlay(CompOverlay {
            orig_buffer: SmallBytes::from("cmd "),
            orig_cursor_byte: 4,
            word_start: 4,
            word_end: 4,
            selected: Some(0),
            groups: vec![CompOverlayGroup {
                headers: Vec::new(),
                messages: Vec::new(),
                one_per_line: false,
                items: vec![CompOverlayItem {
                    insertion: SmallBytes::from("foo.bar"),
                    cursor_offset: 3,
                    display: SmallBytes::from("foo"),
                    styled_display: None,
                }],
            }],
        });

        let mut buf = EditBuffer::new();
        buf.set_text_and_cursor_byte("cmd ".to_owned(), 4);
        session.apply_selected(&mut buf);
        assert_eq!(buf.text(), "cmd foo.bar");
        assert_eq!(buf.cursor_byte(), 7);
    }

    #[test]
    fn message_only_overlay_is_active_without_items() {
        let mut session = CompletionSession::default();
        session.install_overlay(CompOverlay {
            orig_buffer: SmallBytes::from("empty "),
            orig_cursor_byte: 6,
            word_start: 6,
            word_end: 6,
            selected: None,
            groups: vec![CompOverlayGroup {
                headers: Vec::new(),
                messages: vec![SmallBytes::from("nothing here")],
                one_per_line: false,
                items: Vec::new(),
            }],
        });

        assert!(session.is_active());
        assert!(!session.has_items());
        assert_eq!(session.render_rows(80), vec!["nothing here"]);
    }
}
