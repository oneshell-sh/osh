//! ZLE Vi mode widget execution: motions, operators, visual selections, marks,
//! registers, direct edits, undo/redo, and single-char argument dispatch.

use osh_state::ShellState;
use osh_sys::OsWorld;

use crate::ZleHost;
use crate::editor::{LoopAction, ZleEditor};
use crate::input::{KeyEvent, KeyKind};
use crate::vi::lines::{
    chars_remaining_on_line, clamp_boundary, first_non_blank, line_bounds, next_char_byte,
    prev_char_byte,
};
use crate::vi::motions::{FindDir, move_backward_word};
use crate::vi::registers::RegisterSpec;
use crate::vi::repeat::eval_recorded_motion;
use crate::vi::text_objects::TextObjectKind;
use crate::vi::{
    InsertAction, MotionForce, PendingCharArg, PendingViOp, RecordedMotion, ViChange,
    ViInsertEntry, ViOpKind,
};

impl ZleEditor {
    /// Replaces `start..end` in `self.buffer` with `replacement`, adjusting marks and setting cursor.
    pub(crate) fn vi_replace_range_silent(
        &mut self,
        start: usize,
        end: usize,
        replacement: &str,
        new_cursor: usize,
    ) {
        let mut text = self.buffer.text().to_owned();
        let start = clamp_boundary(&text, start);
        let end = clamp_boundary(&text, end).max(start);
        text.replace_range(start..end, replacement);
        self.vi.adjust_marks(start, end, replacement.len());
        self.buffer.set_text_and_cursor_byte(text, new_cursor);
    }

    /// Replaces `self.buffer` with `(new_text, new_cursor)` and records an undo snapshot.
    pub(crate) fn vi_commit_edit(&mut self, new_text: String, new_cursor: usize) {
        self.buffer.set_text_and_cursor_byte(new_text, new_cursor);
        self.vi
            .undo
            .record_state(self.buffer.text(), self.buffer.cursor_byte());
        self.history_nav.reset();
    }

    /// Inserts or overstrikes one character in `viins` (overstrike stops at `\n`/EOF).
    pub(crate) fn vi_insert_char_raw(&mut self, ch: char, overstrike: bool) {
        let mut buf = [0u8; 4];
        let s = ch.encode_utf8(&mut buf);
        let cur = self.buffer.cursor_byte();
        let (_, le) = line_bounds(self.buffer.text(), cur);
        if overstrike && cur < le {
            let next = next_char_byte(self.buffer.text(), cur);
            self.vi_replace_range_silent(cur, next, s, cur + s.len());
        } else {
            self.vi_replace_range_silent(cur, cur, s, cur + s.len());
        }
        self.vi.record_insert_action(
            InsertAction::Char(ch),
            self.buffer.text(),
            self.buffer.cursor_byte(),
        );
        self.history_nav.reset();
    }

    /// `vi-backward-kill-word` (`^W` in `viins`): kills trailing blanks + preceding vi word
    /// and pushes killed text to the vi killring/cutbuffer.
    pub(crate) fn vi_backward_kill_word_ins(&mut self) {
        let cur = self.buffer.cursor_byte();
        if cur == 0 {
            return;
        }
        let target = move_backward_word(self.buffer.text(), cur, 1, false).map_or(0, |m| m.target);
        if target >= cur {
            return;
        }
        let killed = self.buffer.text()[target..cur].to_owned();
        self.vi_replace_range_silent(target, cur, "", target);
        self.vi.registers.save_delete(None, killed, false);
        self.vi.record_insert_action(
            InsertAction::KillWord,
            self.buffer.text(),
            self.buffer.cursor_byte(),
        );
        self.history_nav.reset();
    }

    /// Handles a single raw character argument for `r`, `f`/`F`/`t`/`T`, `m`, `` ` ``, `'`, `"`.
    pub(crate) fn handle_vi_char_arg<W: OsWorld, H: ZleHost<W>>(
        &mut self,
        arg: PendingCharArg,
        event: &KeyEvent,
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) -> LoopAction {
        let ch = match event.kind {
            KeyKind::Char(c) if c != '\x1b' => c,
            KeyKind::Ctrl(b'C' | b'G') => {
                self.vi.pending_op = None;
                self.vi.numeric = None;
                return LoopAction::Interrupt;
            }
            _ => {
                self.vi.pending_op = None;
                self.vi.numeric = None;
                return LoopAction::Continue;
            }
        };

        match arg {
            PendingCharArg::SelectRegister => {
                if let Some(spec) = RegisterSpec::from_char(ch) {
                    if let Some(op) = self.vi.pending_op.as_mut() {
                        op.register = Some(spec);
                    } else {
                        self.vi.pending_register = Some(spec);
                    }
                }
            }
            PendingCharArg::ReplaceChar { count } => {
                self.vi_replace_chars_now(ch, count);
                self.vi.last_change = Some(ViChange::ReplaceChars { ch, count });
            }
            PendingCharArg::ReplaceSelection => {
                self.vi_replace_selection_now(ch);
            }
            PendingCharArg::FindChar(dir) => {
                self.vi.last_find = Some((dir, ch));
                self.execute_vi_motion(RecordedMotion::FindChar { dir, ch }, state, world, host);
            }
            PendingCharArg::SetMark => {
                self.vi.set_mark(ch, self.buffer.cursor_byte());
            }
            PendingCharArg::GotoMark { linewise } => {
                let prev_pos = self.buffer.cursor_byte();
                if self.vi.get_mark(ch).is_some() {
                    self.execute_vi_motion(
                        RecordedMotion::GotoMark { ch, linewise },
                        state,
                        world,
                        host,
                    );
                    if self.vi.pending_op.is_none() {
                        self.vi.set_mark('`', prev_pos);
                    }
                } else {
                    self.vi.pending_op = None;
                    self.vi.numeric = None;
                }
            }
        }
        LoopAction::Continue
    }

    /// Dispatches a Vi built-in widget. Returns `Some(action)` if handled by the Vi engine,
    /// or `None` to fall back to general built-in widget dispatch.
    pub(crate) fn try_run_vi_widget<W: OsWorld, H: ZleHost<W>>(
        &mut self,
        name: &[u8],
        event: &KeyEvent,
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) -> Option<LoopAction> {
        // Numeric prefix accumulation in vicmd/viopp/visual.
        if self.active_keymap.as_bytes() == b"vicmd" {
            if name == b"digit-argument"
                && let KeyKind::Char(c) = event.kind
                && let Some(d) = c.to_digit(10)
            {
                self.vi.push_digit(d as u8);
                return Some(LoopAction::Continue);
            }
            if name == b"vi-digit-or-beginning-of-line" {
                if self.vi.numeric.is_some() {
                    self.vi.push_digit(0);
                    return Some(LoopAction::Continue);
                }
                self.execute_vi_motion(RecordedMotion::LineStart, state, world, host);
                return Some(LoopAction::Continue);
            }
        }

        // Operator-pending (`viopp`) special keys: `v`/`V` force motion mode, same-op doubles,
        // `vi-set-buffer` selects register, `vi-repeat-change` cancels without recursing!
        if let Some(pending) = self.vi.pending_op {
            match name {
                b"visual-mode" => {
                    let mut p = pending;
                    p.force = Some(MotionForce::Char);
                    self.vi.pending_op = Some(p);
                    return Some(LoopAction::Continue);
                }
                b"visual-line-mode" => {
                    let mut p = pending;
                    p.force = Some(MotionForce::Line);
                    self.vi.pending_op = Some(p);
                    return Some(LoopAction::Continue);
                }
                b"vi-set-buffer" => {
                    self.vi.pending_arg = Some(PendingCharArg::SelectRegister);
                    return Some(LoopAction::Continue);
                }
                b"vi-cmd-mode" | b"beep" | b"vi-repeat-change" => {
                    self.vi.pending_op = None;
                    self.vi.numeric = None;
                    return Some(LoopAction::Continue);
                }
                _ => {
                    if let Some(op_kind) = widget_to_op_kind(name) {
                        if op_kind == pending.kind {
                            self.execute_vi_motion(RecordedMotion::SameLine, state, world, host);
                        } else {
                            self.vi.pending_op = None;
                            self.vi.numeric = None;
                        }
                        return Some(LoopAction::Continue);
                    }
                }
            }
        }

        match name {
            b"beep" | b"undefined-key" => return Some(LoopAction::Continue),
            b"vi-cmd-mode" => {
                if self.active_keymap.as_bytes() == b"viins" {
                    let (ls, _) = line_bounds(self.buffer.text(), self.buffer.cursor_byte());
                    if self.buffer.cursor_byte() > ls {
                        let prev = prev_char_byte(self.buffer.text(), self.buffer.cursor_byte());
                        self.buffer.set_cursor_byte(prev);
                    }
                    self.vi.finish_insert_session(self.buffer.cursor_byte());
                }
                self.vi.pending_op = None;
                self.vi.pending_register = None;
                self.vi.numeric = None;
                self.buffer.set_region_active_mode(0);
                self.switch_keymap(b"vicmd", state, world, host);
                return Some(LoopAction::Continue);
            }
            b"deactivate-region" => {
                self.buffer.set_region_active_mode(0);
                self.vi.numeric = None;
                return Some(LoopAction::Continue);
            }
            b"visual-mode" => {
                self.vi.numeric = None;
                if self.buffer.region_active_mode() == 1 {
                    self.buffer.set_region_active_mode(0);
                } else {
                    if self.buffer.region_active_mode() == 0 {
                        self.buffer.set_mark_byte(self.buffer.cursor_byte());
                    }
                    self.buffer.set_region_active_mode(1);
                }
                return Some(LoopAction::Continue);
            }
            b"visual-line-mode" => {
                self.vi.numeric = None;
                if self.buffer.region_active_mode() == 2 {
                    self.buffer.set_region_active_mode(0);
                } else {
                    if self.buffer.region_active_mode() == 0 {
                        self.buffer.set_mark_byte(self.buffer.cursor_byte());
                    }
                    self.buffer.set_region_active_mode(2);
                }
                return Some(LoopAction::Continue);
            }
            b"exchange-point-and-mark" => {
                let cur = self.buffer.cursor_byte();
                let mk = self.buffer.mark_byte();
                self.buffer.set_cursor_byte(mk);
                self.buffer.set_mark_byte(cur);
                self.vi.lastcol = None;
                return Some(LoopAction::Continue);
            }
            b"vi-set-buffer" => {
                self.vi.pending_arg = Some(PendingCharArg::SelectRegister);
                return Some(LoopAction::Continue);
            }
            b"vi-set-mark" => {
                self.vi.pending_arg = Some(PendingCharArg::SetMark);
                return Some(LoopAction::Continue);
            }
            b"vi-goto-mark" => {
                self.vi.pending_arg = Some(PendingCharArg::GotoMark { linewise: false });
                return Some(LoopAction::Continue);
            }
            b"vi-goto-mark-line" => {
                self.vi.pending_arg = Some(PendingCharArg::GotoMark { linewise: true });
                return Some(LoopAction::Continue);
            }
            b"vi-find-next-char" => {
                self.vi.pending_arg = Some(PendingCharArg::FindChar(FindDir::Forward));
                return Some(LoopAction::Continue);
            }
            b"vi-find-prev-char" => {
                self.vi.pending_arg = Some(PendingCharArg::FindChar(FindDir::Backward));
                return Some(LoopAction::Continue);
            }
            b"vi-find-next-char-skip" => {
                self.vi.pending_arg = Some(PendingCharArg::FindChar(FindDir::ForwardSkip));
                return Some(LoopAction::Continue);
            }
            b"vi-find-prev-char-skip" => {
                self.vi.pending_arg = Some(PendingCharArg::FindChar(FindDir::BackwardSkip));
                return Some(LoopAction::Continue);
            }
            b"vi-repeat-find" => {
                if let Some((dir, ch)) = self.vi.last_find {
                    self.execute_vi_motion(
                        RecordedMotion::FindChar { dir, ch },
                        state,
                        world,
                        host,
                    );
                }
                return Some(LoopAction::Continue);
            }
            b"vi-rev-repeat-find" => {
                if let Some((dir, ch)) = self.vi.last_find {
                    self.execute_vi_motion(
                        RecordedMotion::FindChar {
                            dir: dir.reverse(),
                            ch,
                        },
                        state,
                        world,
                        host,
                    );
                }
                return Some(LoopAction::Continue);
            }
            b"vi-insert" => {
                let count = self.vi.take_numeric().unwrap_or(1);
                self.vi.lastcol = None;
                self.vi
                    .begin_insert_session(ViInsertEntry::Insert, count, None, false);
                self.switch_keymap(b"viins", state, world, host);
                return Some(LoopAction::Continue);
            }
            b"vi-add-next" => {
                let count = self.vi.take_numeric().unwrap_or(1);
                self.vi.lastcol = None;
                let cur = self.buffer.cursor_byte();
                let (_, le) = line_bounds(self.buffer.text(), cur);
                if cur < le {
                    self.buffer
                        .set_cursor_byte(next_char_byte(self.buffer.text(), cur));
                }
                self.vi
                    .begin_insert_session(ViInsertEntry::AddNext, count, None, false);
                self.switch_keymap(b"viins", state, world, host);
                return Some(LoopAction::Continue);
            }
            b"vi-insert-bol" => {
                let count = self.vi.take_numeric().unwrap_or(1);
                self.vi.lastcol = None;
                let (ls, le) = line_bounds(self.buffer.text(), self.buffer.cursor_byte());
                self.buffer
                    .set_cursor_byte(first_non_blank(self.buffer.text(), ls, le));
                self.vi
                    .begin_insert_session(ViInsertEntry::InsertBol, count, None, false);
                self.switch_keymap(b"viins", state, world, host);
                return Some(LoopAction::Continue);
            }
            b"vi-add-eol" => {
                let count = self.vi.take_numeric().unwrap_or(1);
                self.vi.lastcol = None;
                let (_, le) = line_bounds(self.buffer.text(), self.buffer.cursor_byte());
                self.buffer.set_cursor_byte(le);
                self.vi
                    .begin_insert_session(ViInsertEntry::AddEol, count, None, false);
                self.switch_keymap(b"viins", state, world, host);
                return Some(LoopAction::Continue);
            }
            b"vi-open-line-below" => {
                self.vi.take_numeric();
                self.vi_open_line_below_now(state, world, host);
                return Some(LoopAction::Continue);
            }
            b"vi-open-line-above" => {
                self.vi.take_numeric();
                self.vi_open_line_above_now(state, world, host);
                return Some(LoopAction::Continue);
            }
            b"vi-replace" => {
                let count = self.vi.take_numeric().unwrap_or(1);
                self.vi.lastcol = None;
                self.vi
                    .begin_insert_session(ViInsertEntry::Replace, count, None, true);
                self.switch_keymap(b"viins", state, world, host);
                return Some(LoopAction::Continue);
            }
            b"vi-replace-chars" => {
                if self.buffer.region_active_mode() != 0 {
                    self.vi.pending_arg = Some(PendingCharArg::ReplaceSelection);
                    return Some(LoopAction::Continue);
                }
                let count = self.vi.take_numeric().unwrap_or(1);
                let rem = chars_remaining_on_line(self.buffer.text(), self.buffer.cursor_byte());
                // Match Zsh: if fewer than `count` chars remain on line (including empty line),
                // fail immediately without waiting for the replacement character!
                if rem == 0 || count > rem {
                    return Some(LoopAction::Continue);
                }
                self.vi.pending_arg = Some(PendingCharArg::ReplaceChar { count });
                return Some(LoopAction::Continue);
            }
            b"vi-substitute" => {
                let count = self.vi.take_numeric().unwrap_or(1);
                let reg = self.vi.pending_register.take();
                self.vi_substitute_now(count, reg, state, world, host);
                return Some(LoopAction::Continue);
            }
            b"vi-change-whole-line" => {
                let count = self.vi.take_numeric().unwrap_or(1);
                let reg = self.vi.pending_register.take();
                self.vi_change_whole_line_now(count, reg, state, world, host);
                return Some(LoopAction::Continue);
            }
            b"vi-change-eol" => {
                let count = self.vi.take_numeric().unwrap_or(1);
                let reg = self.vi.pending_register.take();
                if self.buffer.region_active_mode() != 0 {
                    // Test 55: `C` in char-visual acts linewise!
                    self.apply_visual_op(ViOpKind::Change, true, reg, state, world, host);
                } else {
                    self.vi_change_eol_now(count, reg, state, world, host);
                }
                return Some(LoopAction::Continue);
            }
            b"vi-delete-char" => {
                let count = self.vi.take_numeric().unwrap_or(1);
                let reg = self.vi.pending_register.take();
                self.vi_delete_char_now(count, reg);
                return Some(LoopAction::Continue);
            }
            b"vi-backward-delete-char" => {
                if self.active_keymap.as_bytes() == b"viins" {
                    let cur = self.buffer.cursor_byte();
                    let (ls, _) = line_bounds(self.buffer.text(), cur);
                    if cur > ls {
                        let prev = prev_char_byte(self.buffer.text(), cur);
                        self.vi_replace_range_silent(prev, cur, "", prev);
                        self.vi.record_insert_action(
                            InsertAction::Backspace,
                            self.buffer.text(),
                            self.buffer.cursor_byte(),
                        );
                    }
                    return Some(LoopAction::Continue);
                }
                let count = self.vi.take_numeric().unwrap_or(1);
                let reg = self.vi.pending_register.take();
                self.vi_backward_delete_char_now(count, reg);
                return Some(LoopAction::Continue);
            }
            b"vi-backward-kill-word" => {
                self.vi_backward_kill_word_ins();
                return Some(LoopAction::Continue);
            }
            b"vi-kill-line" => {
                let cur = self.buffer.cursor_byte();
                let (ls, _) = line_bounds(self.buffer.text(), cur);
                if cur > ls {
                    let killed = self.buffer.text()[ls..cur].to_owned();
                    self.vi_replace_range_silent(ls, cur, "", ls);
                    self.vi.registers.save_delete(None, killed, false);
                    self.vi.record_insert_action(
                        InsertAction::KillLine,
                        self.buffer.text(),
                        self.buffer.cursor_byte(),
                    );
                }
                return Some(LoopAction::Continue);
            }
            b"vi-kill-eol" => {
                let count = self.vi.take_numeric().unwrap_or(1);
                let reg = self.vi.pending_register.take();
                self.vi_kill_eol_now(count, reg);
                return Some(LoopAction::Continue);
            }
            b"vi-yank-whole-line" => {
                let count = self.vi.take_numeric().unwrap_or(1);
                let reg = self.vi.pending_register.take();
                let cur = self.buffer.cursor_byte();
                if let Some(outcome) = eval_recorded_motion(
                    self.buffer.text(),
                    cur,
                    RecordedMotion::SameLine,
                    count,
                    &self.vi,
                    true,
                    false,
                ) {
                    let _ = self.apply_vi_motion_op(
                        ViOpKind::Yank,
                        RecordedMotion::SameLine,
                        outcome,
                        None,
                        count,
                        reg,
                        state,
                        world,
                        host,
                    );
                }
                return Some(LoopAction::Continue);
            }
            b"vi-swap-case" => {
                let count = self.vi.take_numeric().unwrap_or(1);
                self.vi_swap_case_now(count);
                return Some(LoopAction::Continue);
            }
            b"vi-join" => {
                let count = self.vi.take_numeric().unwrap_or(1);
                self.vi_join_now(count);
                return Some(LoopAction::Continue);
            }
            b"vi-put-before" => {
                let count = self.vi.take_numeric().unwrap_or(1);
                let reg = self.vi.pending_register.take();
                self.vi_put_now(true, count, reg);
                return Some(LoopAction::Continue);
            }
            b"vi-put-after" => {
                let count = self.vi.take_numeric().unwrap_or(1);
                let reg = self.vi.pending_register.take();
                self.vi_put_now(false, count, reg);
                return Some(LoopAction::Continue);
            }
            b"put-replace-selection" => {
                let count = self.vi.take_numeric().unwrap_or(1);
                let reg = self.vi.pending_register.take();
                self.vi_put_replace_selection_now(count, reg);
                return Some(LoopAction::Continue);
            }
            b"yank-pop" => {
                if let Some((new_text, new_cursor)) = self.vi.registers.yank_pop() {
                    self.vi_commit_edit(new_text, new_cursor);
                }
                return Some(LoopAction::Continue);
            }
            b"vi-quoted-insert" => {
                self.quote_next = true;
                return Some(LoopAction::Continue);
            }
            b"split-undo" => {
                self.vi.undo.split_undo();
                return Some(LoopAction::Continue);
            }
            b"undo" | b"vi-undo-change" => {
                let km = self.active_keymap.as_bytes();
                if km == b"vicmd" || km == b"viins" {
                    if let Some((text, cursor)) = self.vi.undo.undo(km == b"vicmd") {
                        self.buffer.set_text_and_cursor_byte(text, cursor);
                        self.vi.lastcol = None;
                        self.vi.registers.clear_last_yank();
                    }
                    return Some(LoopAction::Continue);
                }
                return None;
            }
            b"redo" => {
                let km = self.active_keymap.as_bytes();
                if km == b"vicmd" || km == b"viins" {
                    if let Some((text, cursor)) = self.vi.undo.redo(km == b"vicmd") {
                        self.buffer.set_text_and_cursor_byte(text, cursor);
                        self.vi.lastcol = None;
                        self.vi.registers.clear_last_yank();
                    }
                    return Some(LoopAction::Continue);
                }
                return None;
            }
            b"vi-repeat-change" => {
                let count = self.vi.take_numeric();
                self.replay_vi_repeat(count, state, world, host);
                return Some(LoopAction::Continue);
            }
            // Operators (`d`, `c`, `y`, `>`, `<`, `g~`, `gu`, `gU`).
            _ if widget_to_op_kind(name).is_some() => {
                let op = widget_to_op_kind(name).unwrap_or(ViOpKind::Delete);
                let reg = self.vi.pending_register.take();
                if self.buffer.region_active_mode() != 0 {
                    self.vi.take_numeric();
                    self.apply_visual_op(op, false, reg, state, world, host);
                } else {
                    let op_count = self.vi.take_numeric();
                    self.vi.pending_op = Some(PendingViOp {
                        kind: op,
                        op_count,
                        register: reg,
                        force: None,
                    });
                }
                return Some(LoopAction::Continue);
            }
            // Text objects (`aw`, `iw`, `aW`, `iW`, `aa`, `ia`).
            _ if widget_to_text_object(name).is_some() => {
                let obj = widget_to_text_object(name).unwrap_or(TextObjectKind::Around);
                self.execute_text_object(obj, state, world, host);
                return Some(LoopAction::Continue);
            }
            // Pure Vi motions.
            _ => {
                if self.active_keymap.as_bytes() == b"vicmd"
                    && let Some(motion) = widget_to_motion(name, true)
                {
                    self.execute_vi_motion(motion, state, world, host);
                    return Some(LoopAction::Continue);
                }
            }
        }
        None
    }
}

#[must_use]
fn widget_to_op_kind(name: &[u8]) -> Option<ViOpKind> {
    Some(match name {
        b"vi-delete" => ViOpKind::Delete,
        b"vi-change" => ViOpKind::Change,
        b"vi-yank" => ViOpKind::Yank,
        b"vi-indent" => ViOpKind::Indent,
        b"vi-unindent" => ViOpKind::Unindent,
        b"vi-oper-swap-case" => ViOpKind::SwapCase,
        b"vi-down-case" => ViOpKind::DownCase,
        b"vi-up-case" => ViOpKind::UpCase,
        _ => return None,
    })
}

#[must_use]
fn widget_to_text_object(name: &[u8]) -> Option<TextObjectKind> {
    Some(match name {
        b"select-a-word" => TextObjectKind::Around,
        b"select-in-word" => TextObjectKind::Inner,
        b"select-a-blank-word" => TextObjectKind::AroundBlank,
        b"select-in-blank-word" => TextObjectKind::InnerBlank,
        b"select-a-shell-word" => TextObjectKind::AroundShell,
        b"select-in-shell-word" => TextObjectKind::InnerShell,
        _ => return None,
    })
}

#[must_use]
fn widget_to_motion(name: &[u8], in_vicmd: bool) -> Option<RecordedMotion> {
    Some(match name {
        b"vi-backward-char" => RecordedMotion::Left,
        b"vi-forward-char" => RecordedMotion::Right,
        b"vi-beginning-of-line" => RecordedMotion::LineStart,
        b"vi-first-non-blank" => RecordedMotion::FirstNonBlank,
        b"vi-end-of-line" => RecordedMotion::LineEnd,
        b"vi-goto-column" => RecordedMotion::GotoColumn,
        b"up-line" | b"up-line-or-history" if in_vicmd => RecordedMotion::UpLines {
            first_non_blank: false,
        },
        b"down-line" | b"down-line-or-history" if in_vicmd => RecordedMotion::DownLines {
            first_non_blank: false,
        },
        b"vi-up-line-or-history" => RecordedMotion::UpLines {
            first_non_blank: true,
        },
        b"vi-down-line-or-history" => RecordedMotion::DownLines {
            first_non_blank: true,
        },
        b"vi-match-bracket" => RecordedMotion::MatchBracket,
        b"vi-forward-word" => RecordedMotion::ForwardWord { big: false },
        b"vi-forward-blank-word" => RecordedMotion::ForwardWord { big: true },
        b"vi-forward-word-end" => RecordedMotion::ForwardWordEnd { big: false },
        b"vi-forward-blank-word-end" => RecordedMotion::ForwardWordEnd { big: true },
        b"vi-backward-word" => RecordedMotion::BackwardWord { big: false },
        b"vi-backward-blank-word" => RecordedMotion::BackwardWord { big: true },
        b"vi-backward-word-end" => RecordedMotion::BackwardWordEnd { big: false },
        b"vi-backward-blank-word-end" => RecordedMotion::BackwardWordEnd { big: true },
        _ => return None,
    })
}
