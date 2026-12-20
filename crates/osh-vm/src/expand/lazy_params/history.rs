//! Zsh `zsh/parameter` history views: `$HISTCMD`, `$history`, and `$historywords`.
//!
//! The *current event* is the line being edited (inside ZLE) or executed (outside ZLE); it is
//! numbered `$HISTCMD` and, as in Zsh, excluded from `$history` / `$historywords`, which list
//! older events newest-first (so `${history[(r)pat]}` returns the most recent match).

use osh_core::SmallBytes;
use osh_state::ShellState;

use crate::expand::zsh_flags::ParamVal;

/// Returns the current history event number (`$HISTCMD`).
pub(in crate::expand) fn current_event(state: &ShellState) -> u64 {
    let last = state.session.history.last_id();
    if state.zle_ref().is_some_and(|z| z.active) {
        last + 1
    } else {
        last
    }
}

fn past_entries(state: &ShellState) -> impl Iterator<Item = &osh_state::HistoryEntry> {
    let current = current_event(state);
    state
        .session
        .history
        .entries()
        .iter()
        .rev()
        .filter(move |e| e.id < current)
}

/// Builds `$history` (event number -> line), newest event first.
pub(super) fn build_history_assoc(state: &ShellState) -> ParamVal {
    ParamVal::Assoc(
        past_entries(state)
            .map(|e| (SmallBytes::from(e.id.to_string()), e.command.clone()))
            .collect(),
    )
}

/// Builds `$historywords`: whitespace-separated words of past events, newest word first.
pub(in crate::expand) fn build_historywords(state: &ShellState) -> ParamVal {
    let mut words = Vec::new();
    for entry in past_entries(state) {
        let line = entry.command.as_bytes();
        words.extend(
            line.split(u8::is_ascii_whitespace)
                .filter(|w| !w.is_empty())
                .rev()
                .map(SmallBytes::from_slice),
        );
    }
    ParamVal::Array(words)
}

/// Resolves `${history[N]}`; direct lookups (unlike iteration) also see the current event.
pub(super) fn lookup_history_entry(state: &ShellState, key: &[u8]) -> ParamVal {
    std::str::from_utf8(key)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .and_then(|id| state.session.history.get(id))
        .map_or(ParamVal::Unset, |e| ParamVal::Scalar(e.command.clone()))
}
