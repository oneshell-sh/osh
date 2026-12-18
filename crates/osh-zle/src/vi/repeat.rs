//! Pure Vi operator range resolution, linewise indent/unindent, `vi-join`, case transforms,
//! and `.` (`vi-repeat-change`) replay helpers.

use osh_state::ShellState;
use osh_sys::OsWorld;

use crate::ZleHost;
use crate::editor::ZleEditor;
use crate::vi::lines::{
    chars_remaining_on_line, clamp_boundary, clamp_vicmd_cursor, first_non_blank, line_bounds,
    next_char_byte, next_line_bounds, prev_char_byte,
};
use crate::vi::motions::{
    MotionKind, MotionOutcome, move_backward_word, move_backward_word_end, move_down_lines,
    move_find_char, move_first_non_blank, move_forward_word, move_forward_word_end,
    move_goto_column, move_left_on_line, move_line_end, move_line_start, move_match_bracket,
    move_right_on_line, move_up_lines,
};
use crate::vi::{
    InsertAction, MotionForce, RecordedMotion, ViChange, ViInsertEntry, ViOpKind, ViState,
};

/// Resolved half-open byte range `[start..end)` plus whether the operation is linewise.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) struct OpRange {
    pub start: usize,
    pub end: usize,
    pub linewise: bool,
}

/// Evaluates a [`RecordedMotion`] from `cursor` with `count`.
#[must_use]
pub(crate) fn eval_recorded_motion(
    text: &str,
    cursor: usize,
    motion: RecordedMotion,
    count: usize,
    vi: &ViState,
    for_operator: bool,
    for_change: bool,
) -> Option<MotionOutcome> {
    match motion {
        RecordedMotion::Left => move_left_on_line(text, cursor, count),
        RecordedMotion::Right => move_right_on_line(text, cursor, count, for_operator),
        RecordedMotion::LineStart => Some(move_line_start(text, cursor)),
        RecordedMotion::FirstNonBlank => Some(move_first_non_blank(text, cursor)),
        RecordedMotion::LineEnd => Some(move_line_end(text, cursor, count)),
        RecordedMotion::GotoColumn => Some(move_goto_column(text, cursor, count.max(1))),
        RecordedMotion::UpLines { first_non_blank } => {
            move_up_lines(text, cursor, count, vi.lastcol, first_non_blank)
        }
        RecordedMotion::DownLines { first_non_blank } => {
            move_down_lines(text, cursor, count, vi.lastcol, first_non_blank)
        }
        RecordedMotion::MatchBracket => move_match_bracket(text, cursor),
        RecordedMotion::FindChar { dir, ch } => move_find_char(text, cursor, dir, ch, count),
        RecordedMotion::ForwardWord { big } => {
            move_forward_word(text, cursor, count, big, for_operator, for_change)
        }
        RecordedMotion::ForwardWordEnd { big } => move_forward_word_end(text, cursor, count, big),
        RecordedMotion::BackwardWord { big } => move_backward_word(text, cursor, count, big),
        RecordedMotion::BackwardWordEnd { big } => move_backward_word_end(text, cursor, count, big),
        RecordedMotion::GotoMark { ch, linewise } => {
            let pos = clamp_boundary(text, vi.get_mark(ch)?);
            let target = if linewise {
                let (ls, le) = line_bounds(text, pos);
                first_non_blank(text, ls, le)
            } else {
                clamp_vicmd_cursor(text, pos)
            };
            Some(MotionOutcome {
                target,
                kind: if linewise {
                    MotionKind::Linewise
                } else {
                    MotionKind::CharExclusive
                },
                next_lastcol: None,
                force_first_non_blank: linewise,
            })
        }
        RecordedMotion::SameLine => {
            let (ls, mut le) = line_bounds(text, cursor);
            let mut cur_ls = ls;
            for _ in 1..count.max(1) {
                let Some((nls, nle)) = next_line_bounds(text, cur_ls) else {
                    break;
                };
                cur_ls = nls;
                le = nle;
            }
            Some(MotionOutcome {
                target: le,
                kind: MotionKind::Linewise,
                next_lastcol: None,
                force_first_non_blank: false,
            })
        }
    }
}

/// Converts a motion from `start` to `outcome.target` into an [`OpRange`], honoring
/// `force` (`v` / `V`), `always_linewise` (`>` / `<`), and Zsh's exclusive cross-line col-0 rule.
#[must_use]
pub(crate) fn compute_operator_range(
    text: &str,
    start: usize,
    outcome: MotionOutcome,
    force: Option<MotionForce>,
    always_linewise: bool,
) -> Option<OpRange> {
    let effective_kind = if always_linewise || force == Some(MotionForce::Line) {
        MotionKind::Linewise
    } else if force == Some(MotionForce::Char) {
        if outcome.kind == MotionKind::CharInclusive {
            MotionKind::CharInclusive
        } else {
            MotionKind::CharExclusive
        }
    } else {
        outcome.kind
    };

    match effective_kind {
        MotionKind::Linewise => {
            let lo = start.min(outcome.target);
            let hi = start.max(outcome.target);
            let (s1, _) = line_bounds(text, lo);
            let (_, e2) = line_bounds(text, hi);
            Some(OpRange {
                start: s1,
                end: e2,
                linewise: true,
            })
        }
        MotionKind::CharInclusive => {
            if text.is_empty() {
                return None;
            }
            let lo = start.min(outcome.target);
            let hi = start.max(outcome.target);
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
        MotionKind::CharExclusive => {
            let lo = start.min(outcome.target);
            let mut hi = start.max(outcome.target);
            if hi <= lo {
                return None;
            }
            // Zsh/Vim exclusive cross-line col-0 rule: when target lands at col 0 of a
            // later line, exclude the `\n` preceding target (X02zlevi test 51: `dvj`).
            if hi > 0 && text.as_bytes()[hi - 1] == b'\n' && line_bounds(text, lo).0 < hi {
                hi -= 1;
            }
            if hi <= lo {
                return None;
            }
            Some(OpRange {
                start: lo,
                end: hi,
                linewise: false,
            })
        }
    }
}

/// Applies linewise indent (`>` — insert `\t` on non-empty lines) or unindent (`<`)
/// over `[first_start..=last_end]`, returning `(new_text, new_cursor)`.
#[must_use]
pub(crate) fn apply_indent_lines(
    text: &str,
    first_start: usize,
    last_end: usize,
    indent: bool,
) -> (String, usize) {
    let mut out = String::with_capacity(text.len() + 16);
    out.push_str(&text[..first_start]);
    let segment = &text[first_start..last_end];
    let mut first = true;
    for line in segment.split('\n') {
        if !first {
            out.push('\n');
        }
        first = false;
        if indent {
            if !line.is_empty() {
                out.push('\t');
            }
            out.push_str(line);
        } else if let Some(stripped) = line.strip_prefix('\t') {
            out.push_str(stripped);
        } else {
            let spaces = line.bytes().take(8).take_while(|&b| b == b' ').count();
            out.push_str(&line[spaces..]);
        }
    }
    out.push_str(&text[last_end..]);
    let (_, le) = line_bounds(&out, first_start);
    let cursor = first_non_blank(&out, first_start, le);
    (out, cursor)
}

/// Applies `vi-join` (`J`) joining up to `max(1, count - 1)` following lines (clamped to available lines).
/// Returns `Some((new_text, new_cursor))` if at least one join occurred.
#[must_use]
pub(crate) fn apply_vi_join(text: &str, cursor: usize, count: usize) -> Option<(String, usize)> {
    let joins = if count <= 2 { 1 } else { count - 1 };
    let mut current = text.to_owned();
    let cur_line_start = line_bounds(&current, cursor).0;
    let mut last_join_pos = None;

    for _ in 0..joins {
        let (_, le) = line_bounds(&current, cur_line_start);
        if le >= current.len() {
            break;
        }
        let next_start = le + 1;
        let next_end = current[next_start..]
            .find('\n')
            .map_or(current.len(), |i| next_start + i);
        let next_line = &current[next_start..next_end];
        let trimmed_next = next_line.trim_start_matches([' ', '\t']);
        let prev_ends_blank = current[cur_line_start..le]
            .chars()
            .next_back()
            .is_some_and(|c| c == ' ' || c == '\t');
        let need_space = !prev_ends_blank && !trimmed_next.is_empty() && cur_line_start < le;

        let mut replacement = String::with_capacity(trimmed_next.len() + 1);
        if need_space {
            replacement.push(' ');
        }
        replacement.push_str(trimmed_next);
        let join_pos = le;
        current.replace_range(le..next_end, &replacement);
        last_join_pos = Some(join_pos);
    }

    let join_pos = last_join_pos?;
    let final_cursor = clamp_vicmd_cursor(&current, join_pos);
    Some((current, final_cursor))
}

/// Transforms case over `start..end` (`SwapCase` / `DownCase` / `UpCase`).
#[must_use]
pub(crate) fn apply_case_transform(text: &str, start: usize, end: usize, op: ViOpKind) -> String {
    let transformed: String = text[start..end]
        .chars()
        .map(|ch| match op {
            ViOpKind::SwapCase => swap_char_case(ch),
            ViOpKind::DownCase => ch.to_lowercase().next().unwrap_or(ch),
            ViOpKind::UpCase => ch.to_uppercase().next().unwrap_or(ch),
            _ => ch,
        })
        .collect();
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..start]);
    out.push_str(&transformed);
    out.push_str(&text[end..]);
    out
}

#[must_use]
pub(crate) fn swap_char_case(ch: char) -> char {
    if ch.is_lowercase() {
        ch.to_uppercase().next().unwrap_or(ch)
    } else if ch.is_uppercase() {
        ch.to_lowercase().next().unwrap_or(ch)
    } else {
        ch
    }
}

impl ZleEditor {
    /// Replays `self.vi.last_change` (`vi-repeat-change`, `.`).
    pub(crate) fn replay_vi_repeat<W: OsWorld, H: ZleHost<W>>(
        &mut self,
        override_count: Option<usize>,
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) {
        let Some(mut change) = self.vi.last_change.clone() else {
            return;
        };
        // Override saved count if a numeric prefix was provided to `.` (Tests 19, 20).
        if let Some(n) = override_count {
            match &mut change {
                ViChange::InsertEdit { count, .. }
                | ViChange::ReplaceChars { count, .. }
                | ViChange::DeleteChar { count, .. }
                | ViChange::BackwardDeleteChar { count, .. }
                | ViChange::KillEol { count, .. }
                | ViChange::SwapCase { count }
                | ViChange::Join { count }
                | ViChange::OperatorMotion { count, .. }
                | ViChange::OperatorTextObject { count, .. }
                | ViChange::Put { count, .. } => *count = n.max(1),
            }
        }

        // Advance numbered register `"1`..`"8` -> `"2`..`"9` on repeat (Test 29).
        if let ViChange::Put {
            register: Some(reg),
            ..
        } = &mut change
        {
            *reg = reg.advance_for_repeat();
        }
        self.vi.last_change = Some(change.clone());

        self.vi.replaying_repeat = true;
        match change {
            ViChange::ReplaceChars { ch, count } => {
                let rem = chars_remaining_on_line(self.buffer.text(), self.buffer.cursor_byte());
                if count <= rem && rem > 0 {
                    self.vi_replace_chars_now(ch, count);
                }
            }
            ViChange::DeleteChar { count, register } => {
                self.vi_delete_char_now(count, register);
            }
            ViChange::BackwardDeleteChar { count, register } => {
                self.vi_backward_delete_char_now(count, register);
            }
            ViChange::KillEol { count, register } => {
                self.vi_kill_eol_now(count, register);
            }
            ViChange::SwapCase { count } => {
                self.vi_swap_case_now(count);
            }
            ViChange::Join { count } => {
                self.vi_join_now(count);
            }
            ViChange::OperatorMotion {
                op,
                motion,
                force,
                count,
                register,
            } => {
                if let Some(outcome) = eval_recorded_motion(
                    self.buffer.text(),
                    self.buffer.cursor_byte(),
                    motion,
                    count,
                    &self.vi,
                    true,
                    op == ViOpKind::Change,
                ) {
                    let _ = self.apply_vi_motion_op(
                        op, motion, outcome, force, count, register, state, world, host,
                    );
                }
            }
            ViChange::OperatorTextObject {
                op,
                obj,
                force,
                count,
                register,
            } => {
                self.apply_vi_text_object_op(op, obj, force, count, register, state, world, host);
            }
            ViChange::Put {
                before,
                count,
                register,
            } => {
                self.vi_put_now(before, count, register);
            }
            ViChange::InsertEdit {
                entry,
                actions,
                count,
                register,
            } => {
                self.replay_insert_edit(entry, &actions, count, register, state, world, host);
            }
        }
        self.vi.replaying_repeat = false;
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "Insert replay threads entry metadata, actions, and ZLE host context explicitly"
    )]
    fn replay_insert_edit<W: OsWorld, H: ZleHost<W>>(
        &mut self,
        entry: ViInsertEntry,
        actions: &[InsertAction],
        count: usize,
        register: Option<crate::vi::registers::RegisterSpec>,
        state: &mut ShellState,
        world: &mut W,
        host: &mut H,
    ) {
        let entered = match entry {
            ViInsertEntry::Insert => {
                self.vi.begin_insert_session(entry, count, register, false);
                true
            }
            ViInsertEntry::AddNext => {
                let text = self.buffer.text();
                let cur = self.buffer.cursor_byte();
                let (_, le) = line_bounds(text, cur);
                if cur < le {
                    self.buffer.set_cursor_byte(next_char_byte(text, cur));
                }
                self.vi.begin_insert_session(entry, count, register, false);
                true
            }
            ViInsertEntry::InsertBol => {
                let (ls, le) = line_bounds(self.buffer.text(), self.buffer.cursor_byte());
                self.buffer
                    .set_cursor_byte(first_non_blank(self.buffer.text(), ls, le));
                self.vi.begin_insert_session(entry, count, register, false);
                true
            }
            ViInsertEntry::AddEol => {
                let (_, le) = line_bounds(self.buffer.text(), self.buffer.cursor_byte());
                self.buffer.set_cursor_byte(le);
                self.vi.begin_insert_session(entry, count, register, false);
                true
            }
            ViInsertEntry::OpenBelow => {
                self.vi_open_line_below_now(state, world, host);
                true
            }
            ViInsertEntry::OpenAbove => {
                self.vi_open_line_above_now(state, world, host);
                true
            }
            ViInsertEntry::Replace => {
                self.vi.begin_insert_session(entry, count, register, true);
                true
            }
            ViInsertEntry::Substitute => {
                self.vi_substitute_now(count, register, state, world, host);
                true
            }
            ViInsertEntry::ChangeWholeLine => {
                self.vi_change_whole_line_now(count, register, state, world, host);
                true
            }
            ViInsertEntry::ChangeEol => {
                self.vi_change_eol_now(count, register, state, world, host);
                true
            }
            ViInsertEntry::ChangeMotion { motion, force } => {
                if let Some(outcome) = eval_recorded_motion(
                    self.buffer.text(),
                    self.buffer.cursor_byte(),
                    motion,
                    count,
                    &self.vi,
                    true,
                    true,
                ) {
                    self.apply_vi_motion_op(
                        ViOpKind::Change,
                        motion,
                        outcome,
                        force,
                        count,
                        register,
                        state,
                        world,
                        host,
                    )
                } else {
                    false
                }
            }
            ViInsertEntry::ChangeTextObject { obj, force } => self.apply_vi_text_object_op(
                ViOpKind::Change,
                obj,
                force,
                count,
                register,
                state,
                world,
                host,
            ),
        };
        if !entered {
            return;
        }
        let overstrike = self.vi.replace_mode;
        for &act in actions {
            match act {
                InsertAction::Char(ch) => self.vi_insert_char_raw(ch, overstrike),
                InsertAction::Backspace => {
                    let cur = self.buffer.cursor_byte();
                    let (ls, _) = line_bounds(self.buffer.text(), cur);
                    if cur > ls {
                        let prev = prev_char_byte(self.buffer.text(), cur);
                        self.vi_replace_range_silent(prev, cur, "", prev);
                    }
                }
                InsertAction::KillWord => {
                    self.vi_backward_kill_word_ins();
                }
                InsertAction::KillLine => {
                    let cur = self.buffer.cursor_byte();
                    let (ls, _) = line_bounds(self.buffer.text(), cur);
                    if cur > ls {
                        self.vi_replace_range_silent(ls, cur, "", ls);
                    }
                }
            }
        }
        // Exit insert back to vicmd (move cursor left 1 if not at line start).
        let (ls, _) = line_bounds(self.buffer.text(), self.buffer.cursor_byte());
        if self.buffer.cursor_byte() > ls {
            let prev = prev_char_byte(self.buffer.text(), self.buffer.cursor_byte());
            self.buffer.set_cursor_byte(prev);
        }
        self.vi.finish_insert_session(self.buffer.cursor_byte());
        self.switch_keymap(b"vicmd", state, world, host);
    }
}
