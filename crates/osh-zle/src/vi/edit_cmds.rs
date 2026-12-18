//! ZLE Vi motion/operator execution, visual selection operations, and direct edit commands.

use osh_state::ShellState;
use osh_sys::OsWorld;

use crate::ZleHost;
use crate::editor::ZleEditor;
use crate::vi::lines::{
    chars_remaining_on_line, clamp_boundary, clamp_vicmd_cursor, delete_lines_geometry,
    line_bounds, next_char_byte, prev_char_byte, prev_char_in_range,
};
use crate::vi::motions::MotionOutcome;
use crate::vi::registers::RegisterSpec;
use crate::vi::repeat::{
    OpRange, apply_case_transform, apply_indent_lines, apply_vi_join, compute_operator_range,
    eval_recorded_motion, swap_char_case,
};
use crate::vi::text_objects::{TextObjectKind, select_text_object};
use crate::vi::{MotionForce, RecordedMotion, ViChange, ViInsertEntry, ViOpKind};

impl ZleEditor {
    pub(crate) fn execute_vi_motion<W: OsWorld, H: ZleHost<W>>(
        &mut self,
        motion: RecordedMotion,
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) {
        if let Some(pending) = self.vi.pending_op.take() {
            let m_count = self.vi.take_numeric();
            let total_count = match (pending.op_count, m_count) {
                (Some(a), Some(b)) => a.saturating_mul(b).max(1),
                (Some(a), None) => a.max(1),
                (None, Some(b)) => b.max(1),
                (None, None) => 1,
            };
            let cur = self.buffer.cursor_byte();
            if let Some(outcome) = eval_recorded_motion(
                self.buffer.text(),
                cur,
                motion,
                total_count,
                &self.vi,
                true,
                pending.kind == ViOpKind::Change,
            ) {
                let _ = self.apply_vi_motion_op(
                    pending.kind,
                    motion,
                    outcome,
                    pending.force,
                    total_count,
                    pending.register,
                    state,
                    world,
                    host,
                );
            }
            return;
        }

        let count = self.vi.take_numeric().unwrap_or(1);
        let cur = self.buffer.cursor_byte();
        let outcome = eval_recorded_motion(
            self.buffer.text(),
            cur,
            motion,
            count,
            &self.vi,
            false,
            false,
        );
        if let Some(out) = outcome {
            self.buffer
                .set_cursor_byte(clamp_vicmd_cursor(self.buffer.text(), out.target));
            self.vi.lastcol = out.next_lastcol;
        } else {
            // Fall back to history navigation for up/down at top/bottom line of buffer.
            match motion {
                RecordedMotion::UpLines { .. } => {
                    self.history_nav.up(&mut self.buffer, &state.history);
                    self.vi.lastcol = None;
                }
                RecordedMotion::DownLines { .. } => {
                    self.history_nav.down(&mut self.buffer, &state.history);
                    self.vi.lastcol = None;
                }
                _ => {}
            }
        }
    }

    pub(crate) fn execute_text_object<W: OsWorld, H: ZleHost<W>>(
        &mut self,
        obj: TextObjectKind,
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) {
        if let Some(pending) = self.vi.pending_op.take() {
            let m_count = self.vi.take_numeric();
            let total_count = match (pending.op_count, m_count) {
                (Some(a), Some(b)) => a.saturating_mul(b).max(1),
                (Some(a), None) => a.max(1),
                (None, Some(b)) => b.max(1),
                (None, None) => 1,
            };
            self.apply_vi_text_object_op(
                pending.kind,
                obj,
                pending.force,
                total_count,
                pending.register,
                state,
                world,
                host,
            );
            return;
        }

        let count = self.vi.take_numeric().unwrap_or(1);
        let existing = (self.buffer.region_active_mode() != 0)
            .then_some((self.buffer.mark_byte(), self.buffer.cursor_byte()));
        if let Some(span) = select_text_object(
            self.buffer.text(),
            self.buffer.cursor_byte(),
            obj,
            count,
            existing,
        ) {
            self.buffer.set_mark_byte(span.mark);
            self.buffer.set_cursor_byte(span.cursor);
            if self.buffer.region_active_mode() == 0 {
                self.buffer.set_region_active_mode(1);
            }
            self.vi.lastcol = None;
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "Vi operator dispatch passes explicit operator metadata alongside ZLE host context"
    )]
    pub(crate) fn apply_vi_motion_op<W: OsWorld, H: ZleHost<W>>(
        &mut self,
        op: ViOpKind,
        motion: RecordedMotion,
        outcome: MotionOutcome,
        force: Option<MotionForce>,
        count: usize,
        reg: Option<RegisterSpec>,
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) -> bool {
        let start = self.buffer.cursor_byte();
        let Some(range) = compute_operator_range(
            self.buffer.text(),
            start,
            outcome,
            force,
            op.always_linewise(),
        ) else {
            return false;
        };

        if op == ViOpKind::Yank {
            let text = self.buffer.text()[range.start..range.end].to_owned();
            self.vi.registers.save_yank(reg, text, range.linewise);
            if outcome.target < start {
                self.buffer
                    .set_cursor_byte(clamp_vicmd_cursor(self.buffer.text(), outcome.target));
            }
            self.vi.lastcol = outcome.next_lastcol;
            return true;
        }

        let entry = ViInsertEntry::ChangeMotion { motion, force };
        self.apply_op_range(op, range, reg, entry, count, state, world, host);
        if !self.vi.replaying_repeat && op.is_change() && op != ViOpKind::Change {
            self.vi.last_change = Some(ViChange::OperatorMotion {
                op,
                motion,
                force,
                count,
                register: reg,
            });
        }
        true
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "Vi operator dispatch passes explicit operator metadata alongside ZLE host context"
    )]
    pub(crate) fn apply_vi_text_object_op<W: OsWorld, H: ZleHost<W>>(
        &mut self,
        op: ViOpKind,
        obj: TextObjectKind,
        force: Option<MotionForce>,
        count: usize,
        reg: Option<RegisterSpec>,
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) -> bool {
        let Some(span) = select_text_object(
            self.buffer.text(),
            self.buffer.cursor_byte(),
            obj,
            count,
            None,
        ) else {
            return false;
        };
        let linewise = op.always_linewise() || force == Some(MotionForce::Line);
        let range = if linewise {
            let (s1, _) = line_bounds(self.buffer.text(), span.range_start);
            let (_, e2) = line_bounds(
                self.buffer.text(),
                prev_char_byte(self.buffer.text(), span.range_end),
            );
            OpRange {
                start: s1,
                end: e2,
                linewise: true,
            }
        } else {
            OpRange {
                start: span.range_start,
                end: span.range_end,
                linewise: false,
            }
        };

        if op == ViOpKind::Yank {
            let text = self.buffer.text()[range.start..range.end].to_owned();
            self.vi.registers.save_yank(reg, text, range.linewise);
            self.buffer
                .set_cursor_byte(clamp_vicmd_cursor(self.buffer.text(), range.start));
            self.vi.lastcol = None;
            return true;
        }

        let entry = ViInsertEntry::ChangeTextObject { obj, force };
        self.apply_op_range(op, range, reg, entry, count, state, world, host);
        if !self.vi.replaying_repeat && op.is_change() && op != ViOpKind::Change {
            self.vi.last_change = Some(ViChange::OperatorTextObject {
                op,
                obj,
                force,
                count,
                register: reg,
            });
        }
        true
    }

    pub(crate) fn visual_range(&self, force_linewise: bool) -> Option<OpRange> {
        let mode = self.buffer.region_active_mode();
        if mode == 0 {
            return None;
        }
        let text = self.buffer.text();
        if text.is_empty() {
            return None;
        }
        let linewise = force_linewise || mode == 2;
        let a = clamp_boundary(text, self.buffer.mark_byte());
        let b = clamp_boundary(text, self.buffer.cursor_byte());
        let lo = a.min(b);
        let hi = a.max(b);
        if linewise {
            let (s1, _) = line_bounds(text, lo);
            let (_, e2) = line_bounds(text, hi);
            Some(OpRange {
                start: s1,
                end: e2,
                linewise: true,
            })
        } else {
            let end = if hi < text.len() {
                next_char_byte(text, hi)
            } else {
                hi
            };
            if end <= lo {
                return None;
            }
            Some(OpRange {
                start: lo,
                end,
                linewise: false,
            })
        }
    }

    pub(crate) fn apply_visual_op<W: OsWorld, H: ZleHost<W>>(
        &mut self,
        op: ViOpKind,
        force_linewise: bool,
        reg: Option<RegisterSpec>,
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) {
        let range = self.visual_range(force_linewise || op.always_linewise());
        self.buffer.set_region_active_mode(0);
        let Some(range) = range else {
            return;
        };
        if op == ViOpKind::Yank {
            let text = self.buffer.text()[range.start..range.end].to_owned();
            self.vi.registers.save_yank(reg, text, range.linewise);
            self.buffer
                .set_cursor_byte(clamp_vicmd_cursor(self.buffer.text(), range.start));
            self.vi.lastcol = None;
            return;
        }
        self.apply_op_range(op, range, reg, ViInsertEntry::Insert, 1, state, world, host);
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "Vi operator dispatch passes explicit operator metadata alongside ZLE host context"
    )]
    fn apply_op_range<W: OsWorld, H: ZleHost<W>>(
        &mut self,
        op: ViOpKind,
        range: OpRange,
        reg: Option<RegisterSpec>,
        change_entry: ViInsertEntry,
        count: usize,
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) {
        self.vi.lastcol = None;
        match op {
            ViOpKind::Delete => {
                if range.linewise {
                    let (ds, de, yanked, post_cursor) =
                        delete_lines_geometry(self.buffer.text(), range.start, range.end);
                    self.vi.registers.save_delete(reg, yanked, true);
                    self.vi_replace_range_silent(ds, de, "", post_cursor);
                    self.vi
                        .undo
                        .record_state(self.buffer.text(), self.buffer.cursor_byte());
                } else {
                    let deleted = self.buffer.text()[range.start..range.end].to_owned();
                    self.vi.registers.save_delete(reg, deleted, false);
                    let mut text = self.buffer.text().to_owned();
                    text.replace_range(range.start..range.end, "");
                    self.vi.adjust_marks(range.start, range.end, 0);
                    let new_cur = clamp_vicmd_cursor(&text, range.start);
                    self.vi_commit_edit(text, new_cur);
                }
            }
            ViOpKind::Change => {
                let deleted = self.buffer.text()[range.start..range.end].to_owned();
                self.vi.registers.save_delete(reg, deleted, range.linewise);
                self.vi_replace_range_silent(range.start, range.end, "", range.start);
                self.vi
                    .begin_insert_session(change_entry, count, reg, false);
                self.vi
                    .undo
                    .record_state(self.buffer.text(), self.buffer.cursor_byte());
                self.switch_keymap(b"viins", state, world, host);
            }
            ViOpKind::Indent | ViOpKind::Unindent => {
                let (new_text, new_cur) = apply_indent_lines(
                    self.buffer.text(),
                    range.start,
                    range.end,
                    op == ViOpKind::Indent,
                );
                self.vi_commit_edit(new_text, new_cur);
            }
            ViOpKind::SwapCase | ViOpKind::DownCase | ViOpKind::UpCase => {
                let new_text = apply_case_transform(self.buffer.text(), range.start, range.end, op);
                let new_cur = clamp_vicmd_cursor(&new_text, range.start);
                self.vi_commit_edit(new_text, new_cur);
            }
            ViOpKind::Yank => {}
        }
    }

    pub(crate) fn vi_open_line_below_now<W: OsWorld, H: ZleHost<W>>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) {
        self.vi.lastcol = None;
        let (_, le) = line_bounds(self.buffer.text(), self.buffer.cursor_byte());
        self.vi
            .begin_insert_session(ViInsertEntry::OpenBelow, 1, None, false);
        self.vi_replace_range_silent(le, le, "\n", le + 1);
        self.vi
            .undo
            .record_state(self.buffer.text(), self.buffer.cursor_byte());
        self.switch_keymap(b"viins", state, world, host);
    }

    pub(crate) fn vi_open_line_above_now<W: OsWorld, H: ZleHost<W>>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) {
        self.vi.lastcol = None;
        let (ls, _) = line_bounds(self.buffer.text(), self.buffer.cursor_byte());
        self.vi
            .begin_insert_session(ViInsertEntry::OpenAbove, 1, None, false);
        self.vi_replace_range_silent(ls, ls, "\n", ls);
        self.vi
            .undo
            .record_state(self.buffer.text(), self.buffer.cursor_byte());
        self.switch_keymap(b"viins", state, world, host);
    }

    pub(crate) fn vi_replace_chars_now(&mut self, ch: char, count: usize) {
        let cur = self.buffer.cursor_byte();
        let rem = chars_remaining_on_line(self.buffer.text(), cur);
        if rem == 0 || count > rem {
            return;
        }
        let mut end = cur;
        for _ in 0..count {
            end = next_char_byte(self.buffer.text(), end);
        }
        let replacement: String = std::iter::repeat_n(ch, count).collect();
        let new_end = cur + replacement.len();
        self.vi_replace_range_silent(cur, end, &replacement, cur);
        let final_cur = prev_char_byte(self.buffer.text(), new_end);
        self.buffer.set_cursor_byte(final_cur);
        self.vi
            .undo
            .record_state(self.buffer.text(), self.buffer.cursor_byte());
        self.vi.lastcol = None;
    }

    pub(crate) fn vi_replace_selection_now(&mut self, ch: char) {
        let Some(range) = self.visual_range(false) else {
            self.buffer.set_region_active_mode(0);
            return;
        };
        self.buffer.set_region_active_mode(0);
        // Zsh replaces every character in the visual selection (including `\n`) and
        // places the cursor on the last replaced character (X02zlevi test 57).
        let char_count = self.buffer.text()[range.start..range.end].chars().count();
        let replacement: String = std::iter::repeat_n(ch, char_count).collect();
        let new_end = range.start + replacement.len();
        self.vi_replace_range_silent(range.start, range.end, &replacement, range.start);
        let final_cur = if new_end > range.start {
            clamp_vicmd_cursor(
                self.buffer.text(),
                prev_char_byte(self.buffer.text(), new_end),
            )
        } else {
            clamp_vicmd_cursor(self.buffer.text(), range.start)
        };
        self.buffer.set_cursor_byte(final_cur);
        self.vi
            .undo
            .record_state(self.buffer.text(), self.buffer.cursor_byte());
        self.vi.lastcol = None;
    }

    pub(crate) fn vi_delete_char_now(&mut self, count: usize, reg: Option<RegisterSpec>) {
        let cur = self.buffer.cursor_byte();
        let (_, le) = line_bounds(self.buffer.text(), cur);
        if cur >= le {
            return;
        }
        let mut end = cur;
        for _ in 0..count.max(1) {
            if end >= le {
                break;
            }
            end = next_char_byte(self.buffer.text(), end);
        }
        let deleted = self.buffer.text()[cur..end].to_owned();
        self.vi.registers.save_delete(reg, deleted, false);
        let mut text = self.buffer.text().to_owned();
        text.replace_range(cur..end, "");
        self.vi.adjust_marks(cur, end, 0);
        let new_cur = clamp_vicmd_cursor(&text, cur);
        self.vi_commit_edit(text, new_cur);
        self.vi.lastcol = None;
        if !self.vi.replaying_repeat {
            self.vi.last_change = Some(ViChange::DeleteChar {
                count: count.max(1),
                register: reg,
            });
        }
    }

    pub(crate) fn vi_backward_delete_char_now(&mut self, count: usize, reg: Option<RegisterSpec>) {
        let cur = self.buffer.cursor_byte();
        let (ls, _) = line_bounds(self.buffer.text(), cur);
        if cur <= ls {
            return;
        }
        let mut start = cur;
        for _ in 0..count.max(1) {
            if start <= ls {
                break;
            }
            start = prev_char_byte(self.buffer.text(), start);
        }
        let deleted = self.buffer.text()[start..cur].to_owned();
        self.vi.registers.save_delete(reg, deleted, false);
        let mut text = self.buffer.text().to_owned();
        text.replace_range(start..cur, "");
        self.vi.adjust_marks(start, cur, 0);
        let new_cur = clamp_vicmd_cursor(&text, start);
        self.vi_commit_edit(text, new_cur);
        self.vi.lastcol = None;
        if !self.vi.replaying_repeat {
            self.vi.last_change = Some(ViChange::BackwardDeleteChar {
                count: count.max(1),
                register: reg,
            });
        }
    }

    pub(crate) fn vi_kill_eol_now(&mut self, count: usize, reg: Option<RegisterSpec>) {
        let cur = self.buffer.cursor_byte();
        let (_, le) = line_bounds(self.buffer.text(), cur);
        if cur >= le {
            return;
        }
        let deleted = self.buffer.text()[cur..le].to_owned();
        self.vi.registers.save_delete(reg, deleted, false);
        let mut text = self.buffer.text().to_owned();
        text.replace_range(cur..le, "");
        self.vi.adjust_marks(cur, le, 0);
        let new_cur = clamp_vicmd_cursor(&text, cur);
        self.vi_commit_edit(text, new_cur);
        self.vi.lastcol = None;
        if !self.vi.replaying_repeat {
            self.vi.last_change = Some(ViChange::KillEol {
                count: count.max(1),
                register: reg,
            });
        }
    }

    pub(crate) fn vi_substitute_now<W: OsWorld, H: ZleHost<W>>(
        &mut self,
        count: usize,
        reg: Option<RegisterSpec>,
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) {
        let cur = self.buffer.cursor_byte();
        let (_, le) = line_bounds(self.buffer.text(), cur);
        let mut end = cur;
        for _ in 0..count.max(1) {
            if end >= le {
                break;
            }
            end = next_char_byte(self.buffer.text(), end);
        }
        let deleted = self.buffer.text()[cur..end].to_owned();
        if !deleted.is_empty() {
            self.vi.registers.save_delete(reg, deleted, false);
        }
        self.vi
            .begin_insert_session(ViInsertEntry::Substitute, count.max(1), reg, false);
        if end > cur {
            self.vi_replace_range_silent(cur, end, "", cur);
            self.vi
                .undo
                .record_state(self.buffer.text(), self.buffer.cursor_byte());
        }
        self.vi.lastcol = None;
        self.switch_keymap(b"viins", state, world, host);
    }

    pub(crate) fn vi_change_whole_line_now<W: OsWorld, H: ZleHost<W>>(
        &mut self,
        count: usize,
        reg: Option<RegisterSpec>,
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) {
        let cur = self.buffer.cursor_byte();
        if let Some(outcome) = eval_recorded_motion(
            self.buffer.text(),
            cur,
            RecordedMotion::SameLine,
            count,
            &self.vi,
            true,
            true,
        ) && let Some(range) =
            compute_operator_range(self.buffer.text(), cur, outcome, None, true)
        {
            self.apply_op_range(
                ViOpKind::Change,
                range,
                reg,
                ViInsertEntry::ChangeWholeLine,
                count.max(1),
                state,
                world,
                host,
            );
        }
    }

    pub(crate) fn vi_change_eol_now<W: OsWorld, H: ZleHost<W>>(
        &mut self,
        count: usize,
        reg: Option<RegisterSpec>,
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) {
        let cur = self.buffer.cursor_byte();
        let (_, le) = line_bounds(self.buffer.text(), cur);
        let deleted = self.buffer.text()[cur..le].to_owned();
        if !deleted.is_empty() {
            self.vi.registers.save_delete(reg, deleted, false);
        }
        self.vi
            .begin_insert_session(ViInsertEntry::ChangeEol, count.max(1), reg, false);
        if le > cur {
            self.vi_replace_range_silent(cur, le, "", cur);
            self.vi
                .undo
                .record_state(self.buffer.text(), self.buffer.cursor_byte());
        }
        self.vi.lastcol = None;
        self.switch_keymap(b"viins", state, world, host);
    }

    pub(crate) fn vi_swap_case_now(&mut self, count: usize) {
        let cur = self.buffer.cursor_byte();
        let (ls, le) = line_bounds(self.buffer.text(), cur);
        if ls == le || cur >= le {
            return;
        }
        let mut end = cur;
        for _ in 0..count.max(1) {
            if end >= le {
                break;
            }
            end = next_char_byte(self.buffer.text(), end);
        }
        let swapped: String = self.buffer.text()[cur..end]
            .chars()
            .map(swap_char_case)
            .collect();
        let new_end = cur + swapped.len();
        self.vi_replace_range_silent(cur, end, &swapped, cur);
        let (_, new_le) = line_bounds(self.buffer.text(), cur);
        let next_cur = if new_end < new_le {
            new_end
        } else {
            prev_char_in_range(self.buffer.text(), ls, new_le)
        };
        self.buffer.set_cursor_byte(next_cur);
        self.vi
            .undo
            .record_state(self.buffer.text(), self.buffer.cursor_byte());
        self.vi.lastcol = None;
        if !self.vi.replaying_repeat {
            self.vi.last_change = Some(ViChange::SwapCase {
                count: count.max(1),
            });
        }
    }

    pub(crate) fn vi_join_now(&mut self, count: usize) {
        if let Some((new_text, new_cur)) =
            apply_vi_join(self.buffer.text(), self.buffer.cursor_byte(), count)
        {
            self.vi_commit_edit(new_text, new_cur);
            self.vi.lastcol = None;
            if !self.vi.replaying_repeat {
                self.vi.last_change = Some(ViChange::Join {
                    count: count.max(1),
                });
            }
        }
    }

    pub(crate) fn vi_put_now(&mut self, before: bool, count: usize, reg: Option<RegisterSpec>) {
        if !self.vi.replaying_repeat {
            self.vi.last_change = Some(ViChange::Put {
                before,
                count: count.max(1),
                register: reg,
            });
        }
        if let Some((new_text, new_cur)) = self.vi.registers.put(
            self.buffer.text(),
            self.buffer.cursor_byte(),
            reg,
            count,
            before,
        ) {
            self.vi_commit_edit(new_text, new_cur);
            self.vi.lastcol = None;
        }
    }

    pub(crate) fn vi_put_replace_selection_now(&mut self, count: usize, reg: Option<RegisterSpec>) {
        let Some(range) = self.visual_range(false) else {
            self.buffer.set_region_active_mode(0);
            return;
        };
        self.buffer.set_region_active_mode(0);
        if let Some((new_text, new_cur)) = self.vi.registers.put_replace_selection(
            self.buffer.text(),
            range.start,
            range.end,
            range.linewise,
            reg,
            count,
        ) {
            self.vi_commit_edit(new_text, new_cur);
            self.vi.lastcol = None;
        }
    }
}
