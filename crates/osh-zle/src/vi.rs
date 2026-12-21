//! Modular Zsh ZLE Vi mode engine: multiline geometry, motions, text objects,
//! registers/killring, coalesced undo/redo, visual mode, operators, and `.` repeat.

pub(crate) mod edit_cmds;
pub(crate) mod lines;
pub(crate) mod motions;
pub(crate) mod ops;
pub(crate) mod registers;
pub(crate) mod repeat;
pub(crate) mod text_objects;
pub(crate) mod undo;

use crate::vi::motions::FindDir;
use crate::vi::registers::{RegisterSpec, ViRegisters};
use crate::vi::text_objects::TextObjectKind;
use crate::vi::undo::ViUndoHistory;

/// Operator waiting for a motion or text object in `viopp`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum ViOpKind {
    Delete,
    Change,
    Yank,
    Indent,
    Unindent,
    SwapCase,
    DownCase,
    UpCase,
}

impl ViOpKind {
    /// Returns `true` when the operator mutates the buffer (and should be recorded for `.`).
    #[must_use]
    pub(crate) const fn is_change(self) -> bool {
        !matches!(self, Self::Yank)
    }

    /// Returns `true` when this operator always acts linewise (`>`, `<`).
    #[must_use]
    pub(crate) const fn always_linewise(self) -> bool {
        matches!(self, Self::Indent | Self::Unindent)
    }
}

/// Explicit characterwise (`v`) or linewise (`V`) motion override inside `viopp`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum MotionForce {
    Char,
    Line,
}

/// Active operator-pending (`viopp`) state.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) struct PendingViOp {
    pub kind: ViOpKind,
    pub op_count: Option<usize>,
    pub register: Option<RegisterSpec>,
    pub force: Option<MotionForce>,
}

/// Single-character argument wait state (`r`, `f`/`F`/`t`/`T`, `m`, `` ` ``, `'`, `"`).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum PendingCharArg {
    ReplaceChar { count: usize },
    ReplaceSelection,
    FindChar(FindDir),
    SetMark,
    GotoMark { linewise: bool },
    SelectRegister,
}

/// Replayable motion specification stored inside a [`ViChange`] for `.`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum RecordedMotion {
    Left,
    Right,
    LineStart,
    FirstNonBlank,
    LineEnd,
    GotoColumn,
    UpLines { first_non_blank: bool },
    DownLines { first_non_blank: bool },
    MatchBracket,
    FindChar { dir: FindDir, ch: char },
    ForwardWord { big: bool },
    ForwardWordEnd { big: bool },
    BackwardWord { big: bool },
    BackwardWordEnd { big: bool },
    GotoMark { ch: char, linewise: bool },
    SameLine,
}

/// How an insert session was entered (used to replay `.`).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum ViInsertEntry {
    Insert,
    AddNext,
    InsertBol,
    AddEol,
    OpenBelow,
    OpenAbove,
    Replace,
    Substitute,
    ChangeWholeLine,
    ChangeEol,
    ChangeMotion {
        motion: RecordedMotion,
        force: Option<MotionForce>,
    },
    ChangeTextObject {
        obj: TextObjectKind,
        force: Option<MotionForce>,
    },
}

/// One keystroke action recorded during a `viins` session for `.` replay.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum InsertAction {
    Char(char),
    Backspace,
    KillWord,
    KillLine,
}

/// Completed Vi change record replayed by `.` (`vi-repeat-change`).
#[derive(Clone, Eq, PartialEq, Debug)]
pub(crate) enum ViChange {
    InsertEdit {
        entry: ViInsertEntry,
        actions: Vec<InsertAction>,
        count: usize,
        register: Option<RegisterSpec>,
    },
    ReplaceChars {
        ch: char,
        count: usize,
    },
    DeleteChar {
        count: usize,
        register: Option<RegisterSpec>,
    },
    BackwardDeleteChar {
        count: usize,
        register: Option<RegisterSpec>,
    },
    KillEol {
        count: usize,
        register: Option<RegisterSpec>,
    },
    SwapCase {
        count: usize,
    },
    Join {
        count: usize,
    },
    OperatorMotion {
        op: ViOpKind,
        motion: RecordedMotion,
        force: Option<MotionForce>,
        count: usize,
        register: Option<RegisterSpec>,
    },
    OperatorTextObject {
        op: ViOpKind,
        obj: TextObjectKind,
        force: Option<MotionForce>,
        count: usize,
        register: Option<RegisterSpec>,
    },
    Put {
        before: bool,
        count: usize,
        register: Option<RegisterSpec>,
    },
}

/// In-progress insert session being recorded until leaving `viins`.
#[derive(Clone, Eq, PartialEq, Debug)]
pub(crate) struct ActiveInsertRecording {
    pub entry: ViInsertEntry,
    pub actions: Vec<InsertAction>,
    pub count: usize,
    pub register: Option<RegisterSpec>,
    pub has_edits: bool,
    pub initial_session: bool,
}

/// Complete per-editor ZLE Vi state (registers persist across lines; per-line state resets).
#[derive(Clone, Default, Debug)]
pub(crate) struct ViState {
    pub lastcol: Option<usize>,
    pub replace_mode: bool,
    pub pending_op: Option<PendingViOp>,
    pub pending_register: Option<RegisterSpec>,
    pub pending_arg: Option<PendingCharArg>,
    pub last_find: Option<(FindDir, char)>,
    /// Named marks `'a'..='z'` (0..26) plus previous jump mark ``'`'`` (26).
    pub marks: [Option<usize>; 27],
    pub numeric: Option<usize>,
    pub registers: ViRegisters,
    pub undo: ViUndoHistory,
    pub last_change: Option<ViChange>,
    pub active_insert: Option<ActiveInsertRecording>,
    pub replaying_repeat: bool,
}

impl ViState {
    /// Resets transient per-line state at the start of `ZleEditor::read_line`, preserving
    /// cross-line registers / killring and `last_change` unless an initial edit starts.
    pub(crate) fn reset_for_new_line(
        &mut self,
        initial_text: &str,
        initial_cursor: usize,
        in_viins: bool,
        overstrike: bool,
    ) {
        self.lastcol = None;
        self.replace_mode = in_viins && overstrike;
        self.pending_op = None;
        self.pending_register = None;
        self.pending_arg = None;
        self.marks = [None; 27];
        self.numeric = None;
        self.replaying_repeat = false;
        self.registers.clear_last_yank();
        self.undo.reset(initial_text, initial_cursor, in_viins);
        self.active_insert = if in_viins {
            let entry = if initial_text.is_empty() {
                ViInsertEntry::OpenBelow
            } else if overstrike {
                ViInsertEntry::Replace
            } else {
                ViInsertEntry::AddNext
            };
            Some(ActiveInsertRecording {
                entry,
                actions: Vec::new(),
                count: 1,
                register: None,
                has_edits: false,
                initial_session: true,
            })
        } else {
            None
        };
    }

    /// Returns the active local overlay keymap (`viopp` or `visual`) when in `vicmd`.
    #[must_use]
    pub(crate) fn overlay_keymap(
        &self,
        active_keymap: &[u8],
        region_active_mode: u8,
    ) -> Option<&'static [u8]> {
        if active_keymap != b"vicmd" {
            return None;
        }
        if self.pending_op.is_some() {
            Some(b"viopp")
        } else if region_active_mode != 0 {
            Some(b"visual")
        } else {
            None
        }
    }

    /// Consumes the accumulated numeric prefix argument (if any).
    pub(crate) fn take_numeric(&mut self) -> Option<usize> {
        self.numeric.take()
    }

    /// Appends a decimal digit to the active numeric prefix argument.
    pub(crate) fn push_digit(&mut self, digit: u8) {
        let cur = self.numeric.unwrap_or(0);
        let next = cur.saturating_mul(10).saturating_add(usize::from(digit));
        self.numeric = Some(next.min(100_000));
    }

    /// Starts recording a new insert-mode edit session.
    pub(crate) fn begin_insert_session(
        &mut self,
        entry: ViInsertEntry,
        count: usize,
        register: Option<RegisterSpec>,
        replace_mode: bool,
    ) {
        self.replace_mode = replace_mode;
        self.undo.begin_insert_group();
        if !self.replaying_repeat {
            self.active_insert = Some(ActiveInsertRecording {
                entry,
                actions: Vec::new(),
                count: count.max(1),
                register,
                has_edits: !matches!(entry, ViInsertEntry::Insert | ViInsertEntry::AddNext),
                initial_session: false,
            });
        }
    }

    /// Records an insert-mode action and updates undo history.
    pub(crate) fn record_insert_action(
        &mut self,
        action: InsertAction,
        text: &str,
        cursor_byte: usize,
    ) {
        self.registers.clear_last_yank();
        self.undo.record_state(text, cursor_byte);
        if !self.replaying_repeat
            && let Some(rec) = self.active_insert.as_mut()
        {
            rec.actions.push(action);
            rec.has_edits = true;
        }
    }

    /// Finalizes the active insert session when leaving `viins` -> `vicmd`.
    pub(crate) fn finish_insert_session(&mut self, cursor_byte: usize) {
        self.replace_mode = false;
        self.undo.end_insert_group();
        self.undo.update_current_cursor(cursor_byte);
        if !self.replaying_repeat
            && let Some(rec) = self.active_insert.take()
            && (rec.has_edits || !rec.initial_session)
            && !(rec.initial_session && rec.actions.is_empty())
        {
            self.last_change = Some(ViChange::InsertEdit {
                entry: rec.entry,
                actions: rec.actions,
                count: rec.count,
                register: rec.register,
            });
        }
    }

    /// Adjusts all stored marks after replacing byte range `start..end` with `new_len` bytes.
    pub(crate) fn adjust_marks(&mut self, start: usize, end: usize, new_len: usize) {
        let old_len = end.saturating_sub(start);
        for slot in &mut self.marks {
            if let Some(pos) = *slot {
                if pos >= end {
                    *slot = Some(pos - old_len + new_len);
                } else if pos > start {
                    *slot = Some(start);
                }
            }
        }
    }

    /// Sets mark `ch` (`'a'..='z'` or ``'`'``) to `byte_pos`.
    pub(crate) fn set_mark(&mut self, ch: char, byte_pos: usize) -> bool {
        if let Some(idx) = mark_index(ch) {
            self.marks[idx] = Some(byte_pos);
            true
        } else {
            false
        }
    }

    /// Reads mark `ch` (`'a'..='z'`, ``'`'``, or `'\''`).
    #[must_use]
    pub(crate) fn get_mark(&self, ch: char) -> Option<usize> {
        let idx = mark_index(ch)?;
        self.marks[idx]
    }
}

#[must_use]
fn mark_index(ch: char) -> Option<usize> {
    match ch {
        'a'..='z' => Some(usize::from((ch as u8) - b'a')),
        '`' | '\'' => Some(26),
        _ => None,
    }
}
