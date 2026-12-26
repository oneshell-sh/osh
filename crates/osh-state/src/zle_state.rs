//! State of the Zsh line editor that outlives one line or that builtins share with the editor.

use std::collections::{BTreeMap, VecDeque};

use osh_core::SmallBytes;

use crate::zle_engine::{SharedZleEngine, ZleLineVars};
use crate::zsh_zle::{KeymapTable, WidgetTable};

/// How a widget asked for the line to end.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum LineEnd {
    Accept,
    Interrupt,
}

/// What a widget asked the display to do at the next redraw.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct DisplayRequest {
    /// `zle -I`: other output follows the prompt, so draw everything anew.
    pub invalidate: bool,
    pub redraw: bool,
    pub clear_list: bool,
    /// `zle -I` already moved below the active display immediately.
    pub trashed: bool,
    /// `zle reset-prompt` ran during the current widget turn.
    pub reset_prompt: bool,
}

/// Lazily initialized Bash GNU Readline state backing the `bind` builtin.
#[derive(Clone, Debug, Default)]
pub struct BashReadlineState {
    pub initialized: bool,
    pub active_keymap: SmallBytes,
    /// `keymap -> (keyseq -> readline-function-name)`
    pub bindings: BTreeMap<SmallBytes, BTreeMap<SmallBytes, SmallBytes>>,
    /// `keymap -> (keyseq -> macro-string)`
    pub macros: BTreeMap<SmallBytes, BTreeMap<SmallBytes, SmallBytes>>,
    /// `keymap -> (keyseq -> shell-command)` (`bind -x`)
    pub x_bindings: BTreeMap<SmallBytes, BTreeMap<SmallBytes, SmallBytes>>,
    /// Readline variable name -> value (`bind -v` / `bind -V` / `bind 'set var val'`).
    pub vars: BTreeMap<SmallBytes, SmallBytes>,
}

/// Widgets, key bindings and the requests that builtins leave for the editor.
///
/// [`crate::ShellState`] shares it with logical subshells until one of them writes to it.
#[derive(Clone, Debug, Default)]
pub struct ZleState {
    pub widgets: WidgetTable,
    pub keymaps: KeymapTable,
    /// `zle -F` handlers by file descriptor.
    pub fd_handlers: BTreeMap<i32, SmallBytes>,
    /// Termcap output transformation registered by `zle -T tc <func>`.
    pub tc_transform: Option<SmallBytes>,
    /// Bash readline bindings, macros, `-x` commands and variables (allocated on first `bind`).
    pub bash_rl: Option<Box<BashReadlineState>>,
    /// A widget function is running.
    pub active: bool,
    /// Editor lent by `osh-zle` while a user widget runs.
    pub engine: Option<SharedZleEngine>,
    pub line: Option<ZleLineVars>,
    pub unread_keys: VecDeque<u8>,
    pub status_msg: Option<SmallBytes>,
    pub display: DisplayRequest,
    /// `zle -f nolast`: keep the previous `LASTWIDGET` when the running widget ends.
    pub nolast: bool,
    /// Ensures `$zle_bracketed_paste` is seeded at most once so `unset` persists.
    pub bracketed_paste_seeded: bool,
    line_end: Option<LineEnd>,
}

impl ZleState {
    /// Lazily allocates and returns mutable Bash readline state.
    pub fn ensure_bash_rl_mut(&mut self) -> &mut BashReadlineState {
        self.bash_rl.get_or_insert_with(Default::default)
    }

    /// Asks the editor to end the line. An interrupt is not undone by a later accept.
    pub fn end_line(&mut self, end: LineEnd) {
        if self.line_end != Some(LineEnd::Interrupt) {
            self.line_end = Some(end);
        }
    }

    /// Returns the request to end the line, if there is one, and clears it.
    pub fn take_line_end(&mut self) -> Option<LineEnd> {
        self.line_end.take()
    }

    /// Drops what an earlier line left behind.
    pub(crate) fn start_line(&mut self) {
        self.line_end = None;
        self.status_msg = None;
        self.display = DisplayRequest::default();
        self.nolast = false;
    }
}

#[cfg(test)]
mod tests {
    use super::{LineEnd, ZleState};

    #[test]
    fn an_interrupt_wins_over_an_accept_in_either_order() {
        for order in [
            [LineEnd::Accept, LineEnd::Interrupt],
            [LineEnd::Interrupt, LineEnd::Accept],
        ] {
            let mut zle = ZleState::default();
            order.into_iter().for_each(|end| zle.end_line(end));
            assert_eq!(zle.take_line_end(), Some(LineEnd::Interrupt));
            assert_eq!(zle.take_line_end(), None);
        }
    }
}
