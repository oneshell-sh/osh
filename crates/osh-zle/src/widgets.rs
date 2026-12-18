//! Built-in ZLE widget dispatch, Vi operator handling, and incremental search
//! key handling for [`ZleEditor`].

use osh_state::ShellState;
use osh_sys::OsWorld;

use crate::ZleHost;
use crate::editor::{LoopAction, ZleEditor};
use crate::history_search::{ISearchState, SearchDirection};
use crate::input::{KeyEvent, KeyKind};
use crate::sync::read_wordchars;

impl ZleEditor {
    pub(crate) fn run_builtin_widget<W: OsWorld, H: ZleHost<W>>(
        &mut self,
        name: &[u8],
        event: &KeyEvent,
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) -> LoopAction {
        if let Some(act) = self.try_run_vi_widget(name, event, state, world, host) {
            return act;
        }
        if name == b"digit-argument" && self.active_keymap.as_bytes() != b"vicmd" {
            let digit = match event.kind {
                KeyKind::Alt(c) | KeyKind::Char(c) => c.to_digit(10),
                _ => None,
            };
            if let Some(d) = digit {
                self.vi.push_digit(d as u8);
            }
            return LoopAction::Continue;
        }
        let repeat_count = self.vi.take_numeric().unwrap_or(1);
        let wordchars = read_wordchars(state);
        match name {
            b"self-insert" | b"self-insert-unmeta" => {
                if let KeyKind::Char(ch) = event.kind {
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
                    let cwd = world.getcwd().map_or_else(
                        |_| std::path::PathBuf::from("/"),
                        |c| {
                            std::path::PathBuf::from(
                                String::from_utf8_lossy(c.as_bytes()).into_owned(),
                            )
                        },
                    );
                    if let Ok(outcome) = crate::history_expand::expand_history_line_mut(
                        self.buffer.lbuffer().as_bytes(),
                        &mut state.history,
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
                    self.buffer.insert_str(text);
                    self.history_nav.reset();
                }
            }
            b"quoted-insert" => {
                self.quote_next = true;
            }
            b"accept-line" => return LoopAction::Accept,
            b"send-break" => return LoopAction::Interrupt,
            b"delete-char-or-list" => {
                if self.buffer.is_completely_empty() {
                    return LoopAction::Eof;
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
            b"forward-word" => self.buffer.move_forward_word(&wordchars),
            b"backward-word" => self.buffer.move_backward_word(&wordchars),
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
            b"kill-whole-line" => {
                self.buffer.kill_whole_line();
            }
            b"yank" => {
                self.buffer.yank();
            }
            b"transpose-chars" => {
                self.buffer.transpose_chars();
            }
            b"undo" => {
                self.buffer.undo();
            }
            b"redo" => {
                self.buffer.redo();
            }
            b"clear-screen" | b"redisplay" => {
                self.clear_next_frame = true;
            }
            b"up-line-or-history"
            | b"up-history"
            | b"up-line-or-search"
            | b"up-line-or-beginning-search"
            | b"history-beginning-search-backward" => {
                self.history_nav.up(&mut self.buffer, &state.history);
            }
            b"down-line-or-history"
            | b"down-history"
            | b"down-line-or-search"
            | b"down-line-or-beginning-search"
            | b"history-beginning-search-forward" => {
                self.history_nav.down(&mut self.buffer, &state.history);
            }
            b"beginning-of-history" | b"beginning-of-buffer-or-history" => {
                self.history_nav.beginning(&mut self.buffer, &state.history);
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
            }
            _ => {}
        }
        LoopAction::Continue
    }

    pub(crate) fn handle_completion_menu_key(
        &mut self,
        event: &KeyEvent,
        term_cols: usize,
    ) -> Option<LoopAction> {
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
                if self.completion.is_selecting() {
                    self.completion.accept();
                    Some(LoopAction::Continue)
                } else {
                    self.completion.clear();
                    Some(LoopAction::Accept)
                }
            }
            KeyKind::Escape | KeyKind::Ctrl(b'G') => {
                self.completion.cancel(&mut self.buffer);
                Some(LoopAction::Continue)
            }
            KeyKind::Ctrl(b'C') => {
                self.completion.clear();
                Some(LoopAction::Interrupt)
            }
            _ => {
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
                    search.step(SearchDirection::Backward, &mut self.buffer, &state.history);
                }
                LoopAction::Continue
            }
            KeyKind::Ctrl(b'S') => {
                if let Some(search) = self.isearch.as_mut() {
                    search.step(SearchDirection::Forward, &mut self.buffer, &state.history);
                }
                LoopAction::Continue
            }
            KeyKind::Backspace | KeyKind::Ctrl(b'H') => {
                if let Some(search) = self.isearch.as_mut() {
                    search.pop_char(&mut self.buffer, &state.history);
                }
                LoopAction::Continue
            }
            KeyKind::Char(ch) => {
                if let Some(search) = self.isearch.as_mut() {
                    search.push_char(*ch, &mut self.buffer, &state.history);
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
