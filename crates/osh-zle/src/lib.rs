#![forbid(unsafe_code)]

//! Clean, modular Zsh Line Editor (ZLE) crate for `osh`.
//!
//! Interacts with the terminal strictly through [`osh_sys::OsWorld`] and decouples
//! prompt expansion, hooks, user widgets, completion, and line-completeness checks
//! via [`ZleHost`] so `osh-zle` stays free of circular crate dependencies and
//! runs deterministically against [`osh_sys::MockWorld`].
//!
//! # Examples
//!
//! ```
//! use osh_core::{DialectId, Fd, SmallBytes};
//! use osh_state::ShellState;
//! use osh_sys::MockWorld;
//! use osh_zle::{ReadLineResult, ZleEditor, ZleHost};
//!
//! struct SimpleHost;
//! impl ZleHost<MockWorld> for SimpleHost {
//!     fn expand_prompt(&mut self, _: &mut ShellState, _: &mut MockWorld, _: &[u8]) -> SmallBytes {
//!         SmallBytes::from("$ ")
//!     }
//!     fn run_hook_list(&mut self, _: &mut ShellState, _: &mut MockWorld, _: &[u8], _: &[SmallBytes]) {}
//!     fn invoke_widget_fn(&mut self, _: &mut ShellState, _: &mut MockWorld, _: &[u8], _: &[SmallBytes]) -> i32 {
//!         0
//!     }
//! }
//!
//! let mut state = ShellState::new(DialectId::Zsh, true);
//! let mut world = MockWorld::new();
//! world.set_tty(Fd::STDIN, "/dev/pts/0");
//! world.set_stdin(b"echo hello\r");
//! let mut editor = ZleEditor::new();
//! let mut host = SimpleHost;
//! assert_eq!(
//!     editor.read_line(&mut state, &mut world, &mut host),
//!     ReadLineResult::Line(SmallBytes::from("echo hello"))
//! );
//! assert!(!world.is_raw_mode(Fd::STDIN));
//! ```

mod bash_rl;
pub mod buffer;
pub mod completion;
pub mod editor;
mod engine;
mod fd_watch;
pub mod history_expand;
mod history_mods;
pub mod history_search;
pub mod input;
pub mod keymap;
mod raw_mode;
pub mod render;
mod sync;
pub mod trace;
mod vi;
mod widgets;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_ops;

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_state::ShellState;
use osh_sys::OsWorld;

pub use buffer::{DEFAULT_WORDCHARS, EditBuffer};
pub use completion::{CompletionItem, default_complete_word};
pub use editor::{ReadLineResult, ZleEditor};
pub use history_expand::{
    HistoryExpandError, HistoryExpandOutcome, expand_history_line, expand_history_line_mut,
};
pub use history_search::SearchDirection;
pub use input::{KeyDecoder, KeyEvent, KeyKind, ReadKeyOutcome};
pub use render::{
    Color, HighlightSpan, HighlightStyle, emit_osc133_cmd_end, emit_osc133_cmd_start,
    modern_tty_enabled, parse_region_highlight, term_supports_modern_ux, visible_width,
};
pub use trace::{ZleObserver, ZleTraceEvent};

/// Host seam implemented by the shell driver (`osh::ShellSession`) to connect
/// [`ZleEditor`] to prompt expansion, shell hooks, user widgets, completion, and
/// multiline syntax checks.
pub trait ZleHost<W: OsWorld> {
    /// Expands a Zsh prompt specification (`PROMPT`, `PS1`, `RPROMPT`, `PS2`).
    fn expand_prompt(&mut self, state: &mut ShellState, world: &mut W, spec: &[u8]) -> SmallBytes;

    /// Runs a Zsh hook list (`precmd`, `preexec`, `chpwd`) with optional arguments.
    fn run_hook_list(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        hook_name: &[u8],
        args: &[SmallBytes],
    );

    /// Runs `zshaddhistory` / `zshaddhistory_functions` for an accepted command line.
    ///
    /// Returns `0` to record and persist, `1` (or other non-zero) to skip recording,
    /// or `2` to keep in memory without persisting.
    fn run_zshaddhistory(
        &mut self,
        _state: &mut ShellState,
        _world: &mut W,
        _line: &SmallBytes,
    ) -> i32 {
        0
    }

    /// Invokes a user-defined ZLE widget shell function (for example
    /// `_zsh_highlight_zle_line_pre_redraw` or `_zsh_autosuggest_fetch`) and returns
    /// its integer exit status.
    fn invoke_widget_fn(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        fn_name: &[u8],
        args: &[SmallBytes],
    ) -> i32;

    /// Invokes a `zle -C` completion widget (such as `_main_complete`) with
    /// completion parameters initialized by the host, returning its integer exit status.
    fn invoke_completion_widget(
        &mut self,
        _state: &mut ShellState,
        _world: &mut W,
        _builtin: &[u8],
        _func_name: &[u8],
        _args: &[SmallBytes],
    ) -> i32 {
        1
    }

    /// Invokes a `zle -F` file-descriptor watcher callback with decimal `fd` as `$1`
    /// (and `"hup"` as `$2` when `is_hup` is `true`) and returns its exit status.
    fn invoke_fd_handler(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        handler: &[u8],
        fd: Fd,
        is_hup: bool,
    ) -> ExitStatus {
        let fd_arg = SmallBytes::from(fd.as_raw().to_string());
        let code = if is_hup {
            let args = [fd_arg, SmallBytes::from("hup")];
            self.invoke_widget_fn(state, world, handler, &args)
        } else {
            let args = [fd_arg];
            self.invoke_widget_fn(state, world, handler, &args)
        };
        ExitStatus(code)
    }

    /// Computes word completions at byte offset `cursor` in `line`.
    fn complete_word(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        line: &[u8],
        cursor: usize,
    ) -> Vec<CompletionItem> {
        default_complete_word(state, world, line, cursor)
    }

    /// Returns `true` when `line` is syntactically complete and ready to execute, or
    /// `false` when multiline continuation (`PS2` / `PREBUFFER`) is required.
    fn is_line_complete(&self, line: &[u8]) -> bool {
        let _ = line;
        true
    }

    /// Evaluates a Bash `bind -x` shell command string in the current shell environment.
    fn eval_bash_x_command(
        &mut self,
        _state: &mut ShellState,
        _world: &mut W,
        _command: &[u8],
    ) -> i32 {
        0
    }

    /// Invoked once per [`ZleEditor::read_line`] call immediately after the initial prompt
    /// frame has been written to the terminal and before waiting for keyboard or fd-watch input.
    fn on_prompt_rendered(&mut self, _state: &mut ShellState, _world: &mut W) {}
}
