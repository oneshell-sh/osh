//! Built-in ZLE widget dispatch, Vi operator handling, and incremental search
//! key handling for [`ZleEditor`].

use osh_state::ShellState;
use osh_sys::OsWorld;

use crate::ZleHost;
use crate::editor::{LoopAction, ZleEditor};
use crate::history_search::{ISearchState, SearchDirection};
use crate::input::{KeyEvent, KeyKind};
use crate::sync::read_wordchars;

/// Normalizes `\r\n` and lone `\r` paste line endings to `\n`, matching Zsh `bracketed-paste`.
pub(crate) fn normalize_paste_newlines(text: &str) -> String {
    if !text.contains('\r') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                let _ = chars.next();
            }
            out.push('\n');
        } else {
            out.push(ch);
        }
    }
    out
}

/// Widgets that call back into the host for completion, history expansion, or prompt expansion.
pub(crate) const HOST_WIDGETS: &[&[u8]] = &[
    b"complete-word",
    b"expand-or-complete",
    b"list-choices",
    b"menu-complete",
    b"reset-prompt",
    b"reverse-menu-complete",
];

impl ZleEditor {
    /// Implements Zsh `iremovesuffix`: removes an auto-inserted trailing completion suffix
    /// (space or `-qS<c>` such as `=` / `/`) when the user types a separator or moves away.
    pub(crate) fn maybe_remove_comp_auto_suffix(
        &mut self,
        widget_name: &[u8],
        event: &KeyEvent,
        state: &mut ShellState,
    ) {
        let (suf_len, suf_ch) = state
            .completion_ref()
            .map_or((0, None), |c| (c.auto_suffix_len, c.auto_suffix_char));
        if suf_len == 0 {
            return;
        }
        let remove = match widget_name {
            b"self-insert" | b"self-insert-unmeta" => match (event.kind.clone(), suf_ch) {
                (KeyKind::Char(ch), Some(b' ')) => {
                    matches!(ch, ' ' | '\t' | '\n' | '\r' | ';' | '&' | '|' | ')')
                }
                (KeyKind::Char(ch), Some(sc)) => {
                    u32::from(ch) == u32::from(sc)
                        || matches!(ch, ' ' | '\t' | '\n' | '\r' | ';' | '&' | '|')
                }
                _ => false,
            },
            b"magic-space" => suf_ch == Some(b' '),
            b"backward-delete-char" => false,
            b"backward-word"
            | b"forward-word"
            | b"backward-char"
            | b"forward-char"
            | b"beginning-of-line"
            | b"end-of-line"
            | b"vi-backward-word"
            | b"vi-forward-word"
            | b"vi-backward-char"
            | b"vi-forward-char"
            | b"vi-beginning-of-line"
            | b"vi-end-of-line"
            | b"backward-kill-word"
            | b"backward-delete-word"
            | b"transpose-words"
            | b"accept-line" => suf_ch == Some(b' '),
            _ => false,
        };
        if remove {
            let lbuf = self.buffer.lbuffer();
            if lbuf.len() >= suf_len && suf_ch.is_none_or(|sc| lbuf.as_bytes().ends_with(&[sc])) {
                for _ in 0..suf_len {
                    self.buffer.backward_delete_char();
                }
            }
        }
        state.ensure_completion_mut().clear_auto_suffix();
    }

    pub(crate) fn run_builtin_widget<W: OsWorld, H: ZleHost<W>>(
        &mut self,
        name: &[u8],
        event: &KeyEvent,
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) -> LoopAction {
        if let Some(action) = self.run_line_widget(name, event, state) {
            self.run_keymap_hook(state, world, host);
            return action;
        }
        match name {
            b"expand-or-complete" | b"complete-word" | b"menu-complete" | b"list-choices" => {
                if self.completion.is_active() {
                    self.completion.cycle(&mut self.buffer, 1);
                } else {
                    let candidates = host.complete_word(
                        state,
                        world,
                        self.buffer.text().as_bytes(),
                        self.buffer.cursor_byte(),
                    );
                    self.completion.trigger(&mut self.buffer, candidates);
                }
            }
            b"reverse-menu-complete" => {
                if self.completion.is_active() {
                    self.completion.cycle(&mut self.buffer, -1);
                }
            }
            b"reset-prompt" => {
                self.expand_primary_prompts(state, world, host);
                self.renderer.reclaim_trashed_for_reset();
                state.ensure_zle_mut().display.reset_prompt = true;
            }
            _ => {}
        }
        LoopAction::Continue
    }

    /// Runs a widget that needs only the editor and shell state; returns `None` for any other.
    pub(crate) fn run_line_widget(
        &mut self,
        name: &[u8],
        event: &KeyEvent,
        state: &mut ShellState,
    ) -> Option<LoopAction> {
        if let Some(action) = self.try_run_vi_widget(name, event, state) {
            return Some(action);
        }
        if name == b"digit-argument" && self.active_keymap.as_bytes() != b"vicmd" {
            let digit = match event.kind {
                KeyKind::Alt(c) | KeyKind::Char(c) => c.to_digit(10),
                _ => None,
            };
            if let Some(d) = digit {
                self.vi.push_digit(d as u8);
            }
            return Some(LoopAction::Continue);
        }
        if HOST_WIDGETS.contains(&name) {
            return None;
        }
        let repeat_count = self.vi.take_numeric().unwrap_or(1);
        let wordchars = read_wordchars(state);
        match name {
            b"self-insert" | b"self-insert-unmeta" => {
                let insert_ch = match event.kind {
                    KeyKind::Char(ch) => Some(ch),
                    KeyKind::ShiftEnter if name == b"self-insert-unmeta" => Some('\n'),
                    _ => None,
                };
                if let Some(ch) = insert_ch {
                    if self.active_keymap.as_bytes() == b"viins" {
                        self.vi_insert_char_raw(ch, self.vi.replace_mode);
                    } else {
                        self.buffer.insert_char(ch);
                        self.history_nav.reset();
                    }
                }
            }
            b"magic-space" => {
                if state.get_zsh_option("bang_hist").unwrap_or(true)
                    && self.buffer.lbuffer().contains('!')
                {
                    let cwd = crate::sync::read_scalar_bytes(state, "PWD").map_or_else(
                        || std::path::PathBuf::from("/"),
                        |c| {
                            std::path::PathBuf::from(
                                String::from_utf8_lossy(c.as_bytes()).into_owned(),
                            )
                        },
                    );
                    if let Ok(outcome) = crate::history_expand::expand_history_line_mut(
                        self.buffer.lbuffer().as_bytes(),
                        &mut state.session.history,
                        &cwd,
                    ) && outcome.expanded
                    {
                        let rbuf = self.buffer.rbuffer().to_owned();
                        let expanded =
                            String::from_utf8_lossy(outcome.line.as_bytes()).into_owned();
                        let cursor = expanded.chars().count();
                        self.buffer
                            .set_text_and_cursor_char(expanded + &rbuf, cursor);
                    }
                }
                self.buffer.insert_char(' ');
                self.history_nav.reset();
            }
            b"bracketed-paste" => {
                if let KeyKind::Paste(ref text) = event.kind {
                    let normalized = normalize_paste_newlines(text);
                    self.buffer.insert_str(&normalized);
                    self.history_nav.reset();
                }
            }
            b"quoted-insert" => {
                self.quote_next = true;
            }
            b"accept-line" => return Some(LoopAction::Accept),
            b"send-break" => return Some(LoopAction::Interrupt),
            b"delete-char-or-list" => {
                if self.buffer.is_completely_empty() {
                    if state.get_zsh_option("ignore_eof").unwrap_or(false) {
                        let msg = if state.core.options.dialect == osh_core::DialectId::Bash {
                            "Use \"exit\" to leave the shell."
                        } else {
                            "zsh: use 'exit' to exit."
                        };
                        state.ensure_zle_mut().status_msg = Some(osh_core::SmallBytes::from(msg));
                        return Some(LoopAction::Continue);
                    }
                    return Some(LoopAction::Eof);
                }
                self.buffer.delete_char();
            }
            b"beginning-of-line" | b"vi-beginning-of-line" => self.buffer.move_bol(),
            b"end-of-line" | b"vi-end-of-line" => self.buffer.move_eol(),
            b"forward-char" | b"vi-forward-char" => {
                for _ in 0..repeat_count {
                    self.buffer.move_right();
                }
            }
            b"backward-char" | b"vi-backward-char" => {
                for _ in 0..repeat_count {
                    self.buffer.move_left();
                }
            }
            // Zsh stops at the start of the next word, Bash at the end of the current one.
            b"forward-word" if !state.core.options.dialect.caps().bash_ext => {
                self.buffer.move_to_next_word(&wordchars);
            }
            b"forward-word" | b"emacs-forward-word" => self.buffer.move_forward_word(&wordchars),
            b"backward-word" | b"emacs-backward-word" => self.buffer.move_backward_word(&wordchars),
            b"vi-forward-word" => self.buffer.move_vi_forward_word(),
            b"vi-backward-word" => self.buffer.move_vi_backward_word(),
            b"backward-delete-char" => {
                self.buffer.backward_delete_char();
            }
            b"delete-char" | b"vi-delete-char" => {
                self.buffer.delete_char();
            }
            b"backward-kill-word" | b"backward-delete-word" => {
                self.buffer.backward_kill_word(&wordchars);
            }
            b"kill-word" => {
                self.buffer.kill_word(&wordchars);
            }
            b"kill-line" | b"vi-kill-eol" => {
                self.buffer.kill_line();
            }
            b"backward-kill-line" => {
                self.buffer.backward_kill_line();
            }
            b"kill-whole-line" | b"kill-buffer" => {
                self.buffer.kill_whole_line();
            }
            b"yank" => {
                self.buffer.yank();
            }
            b"transpose-chars" => {
                self.buffer.transpose_chars();
            }
            b"transpose-words" => {
                self.buffer.transpose_words(&wordchars);
            }
            b"undo" => {
                self.buffer.undo();
            }
            b"redo" => {
                self.buffer.redo();
            }
            b"clear-screen" => {
                self.clear_next_frame = true;
            }
            b"redisplay" => {
                self.renderer.invalidate_prompt();
            }
            b"up-line" => {
                self.move_emacs_vertical(-1, repeat_count);
            }
            b"down-line" => {
                self.move_emacs_vertical(1, repeat_count);
            }
            b"up-line-or-history"
            | b"up-history"
            | b"up-line-or-search"
            | b"up-line-or-beginning-search"
            | b"history-beginning-search-backward" => {
                if name == b"up-line-or-history" && self.move_emacs_vertical(-1, repeat_count) {
                    return Some(LoopAction::Continue);
                }
                self.history_nav
                    .up(&mut self.buffer, &state.session.history);
            }
            b"down-line-or-history"
            | b"down-history"
            | b"down-line-or-search"
            | b"down-line-or-beginning-search"
            | b"history-beginning-search-forward" => {
                if name == b"down-line-or-history" && self.move_emacs_vertical(1, repeat_count) {
                    return Some(LoopAction::Continue);
                }
                self.history_nav
                    .down(&mut self.buffer, &state.session.history);
            }
            b"beginning-of-history" | b"beginning-of-buffer-or-history" => {
                self.history_nav
                    .beginning(&mut self.buffer, &state.session.history);
            }
            b"end-of-history" | b"end-of-buffer-or-history" => {
                if !self.history_nav.end(&mut self.buffer) {
                    self.buffer.move_eol();
                }
            }
            b"history-incremental-search-backward" => {
                self.isearch = Some(ISearchState::start(SearchDirection::Backward, &self.buffer));
            }
            b"history-incremental-search-forward" => {
                self.isearch = Some(ISearchState::start(SearchDirection::Forward, &self.buffer));
            }
            _ => return None,
        }
        Some(LoopAction::Continue)
    }

    fn move_emacs_vertical(&mut self, dir: isize, count: usize) -> bool {
        let text = self.buffer.text();
        if !text.contains('\n') {
            return false;
        }
        let cursor = self.buffer.cursor_byte();
        let col = crate::vi::lines::line_col_char(text, cursor);
        let (mut ls, mut le) = crate::vi::lines::line_bounds(text, cursor);
        let mut moved = false;
        for _ in 0..count.max(1) {
            let next = if dir < 0 {
                crate::vi::lines::prev_line_bounds(text, ls)
            } else {
                crate::vi::lines::next_line_bounds(text, ls)
            };
            let Some((nls, nle)) = next else {
                break;
            };
            ls = nls;
            le = nle;
            moved = true;
        }
        if !moved {
            return false;
        }
        let target = text[ls..le]
            .char_indices()
            .nth(col)
            .map_or(le, |(rel, _)| ls + rel);
        self.buffer.set_cursor_byte(target);
        true
    }

    pub(crate) fn handle_completion_menu_key(
        &mut self,
        event: &KeyEvent,
        term_cols: usize,
        state: &mut ShellState,
    ) -> Option<LoopAction> {
        let reset_comp_menu = |state: &mut ShellState| {
            if state.completion_ref().is_some_and(|c| c.menu.active) {
                state.ensure_completion_mut().reset_menu();
            }
        };
        if !self.completion.has_items() {
            self.completion.clear();
            reset_comp_menu(state);
            return None;
        }
        match &event.kind {
            KeyKind::Ctrl(b'I') | KeyKind::Right => {
                self.completion.cycle(&mut self.buffer, 1);
                Some(LoopAction::Continue)
            }
            KeyKind::Backtab | KeyKind::Left => {
                self.completion.cycle(&mut self.buffer, -1);
                Some(LoopAction::Continue)
            }
            KeyKind::Down => {
                self.completion
                    .move_vertical(&mut self.buffer, 1, term_cols);
                Some(LoopAction::Continue)
            }
            KeyKind::Up => {
                self.completion
                    .move_vertical(&mut self.buffer, -1, term_cols);
                Some(LoopAction::Continue)
            }
            KeyKind::Ctrl(b'M' | b'J') => {
                reset_comp_menu(state);
                if self.completion.is_selecting() {
                    self.completion.accept();
                    Some(LoopAction::Continue)
                } else {
                    self.completion.clear();
                    Some(LoopAction::Accept)
                }
            }
            KeyKind::Escape | KeyKind::Ctrl(b'G') => {
                reset_comp_menu(state);
                self.completion.cancel(&mut self.buffer);
                Some(LoopAction::Continue)
            }
            KeyKind::Ctrl(b'C') => {
                reset_comp_menu(state);
                self.completion.clear();
                Some(LoopAction::Interrupt)
            }
            _ => {
                reset_comp_menu(state);
                self.completion.clear();
                None
            }
        }
    }

    pub(crate) fn handle_isearch_key(
        &mut self,
        event: &KeyEvent,
        state: &ShellState,
    ) -> LoopAction {
        match &event.kind {
            KeyKind::Ctrl(b'C') => {
                if let Some(search) = self.isearch.take() {
                    search.cancel(&mut self.buffer);
                }
                LoopAction::Interrupt
            }
            KeyKind::Ctrl(b'G') => {
                if let Some(search) = self.isearch.take() {
                    search.cancel(&mut self.buffer);
                }
                LoopAction::Continue
            }
            KeyKind::Ctrl(b'M' | b'J') => {
                self.isearch = None;
                LoopAction::Accept
            }
            KeyKind::Ctrl(b'R') => {
                if let Some(search) = self.isearch.as_mut() {
                    search.step(
                        SearchDirection::Backward,
                        &mut self.buffer,
                        &state.session.history,
                    );
                }
                LoopAction::Continue
            }
            KeyKind::Ctrl(b'S') => {
                if let Some(search) = self.isearch.as_mut() {
                    search.step(
                        SearchDirection::Forward,
                        &mut self.buffer,
                        &state.session.history,
                    );
                }
                LoopAction::Continue
            }
            KeyKind::Backspace | KeyKind::Ctrl(b'H') => {
                if let Some(search) = self.isearch.as_mut() {
                    search.pop_char(&mut self.buffer, &state.session.history);
                }
                LoopAction::Continue
            }
            KeyKind::Char(ch) => {
                if let Some(search) = self.isearch.as_mut() {
                    search.push_char(*ch, &mut self.buffer, &state.session.history);
                }
                LoopAction::Continue
            }
            _ => {
                self.isearch = None;
                LoopAction::Continue
            }
        }
    }
}
