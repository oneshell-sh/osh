//! How Bash writes a trace: the prompt in front of a line and the quoting of words.

use osh_core::SmallBytes;
use osh_state::{OptId, ShellState};
use osh_sys::OsWorld;

use crate::expand::bash_ops::transform::expand_bash_prompt_escapes;
use crate::traits::EvalHost;

/// Expands `$PS4` and repeats its first character for every level of nesting.
pub(super) fn prompt<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Vec<u8> {
    let Some(raw) = state
        .core
        .interner
        .lookup(b"PS4")
        .and_then(|sym| state.core.scopes.get(sym))
        .and_then(|slot| slot.value.as_ref())
        .map(|val| val.to_scalar_bytes(b' '))
    else {
        return Vec::new();
    };
    let text = expand_prompt(state, world, host, raw);
    let Some((first, rest)) = text.as_bytes().split_first() else {
        return Vec::new();
    };
    let mut out = vec![*first; 1 + nesting(state)];
    out.extend_from_slice(rest);
    out
}

fn expand_prompt<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
    raw: SmallBytes,
) -> SmallBytes {
    if !raw.as_bytes().iter().any(|b| b"$`\\".contains(b)) {
        return raw;
    }
    let text = expand_bash_prompt_escapes(state, world, raw.as_bytes());
    let status = state.core.last_status;
    state.core.options.set(OptId::Xtrace, false);
    let expanded = host.expand_text(state, world, text.clone());
    state.core.options.set(OptId::Xtrace, true);
    state.core.last_status = status;
    expanded.unwrap_or(text)
}

/// How many substitutions, `eval`s, sourced files and nested traps surround the current command.
///
/// A top-level trap runs at index 0 with no surrounding command, so it does not add a nesting level.
fn nesting(state: &ShellState) -> usize {
    state
        .core
        .eval_context
        .iter()
        .enumerate()
        .filter(|(idx, level)| {
            matches!(
                level.as_bytes(),
                b"cmdsubst" | b"insubst" | b"outsubst" | b"eval" | b"file"
            ) || (*idx > 0 && level.as_bytes() == b"trap")
        })
        .count()
}
