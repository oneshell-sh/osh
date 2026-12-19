//! How Bash writes a trace: the prompt in front of a line and the quoting of words.

use osh_core::SmallBytes;
use osh_state::{HotOptions, ShellState};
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
        .interner
        .lookup(b"PS4")
        .and_then(|sym| state.scopes.get(sym, state.policy.scope_mode))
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
    let status = state.last_status;
    state.hot_opts.remove(HotOptions::XTRACE);
    let expanded = host.expand_text(state, world, text.clone());
    state.hot_opts.insert(HotOptions::XTRACE);
    state.last_status = status;
    expanded.unwrap_or(text)
}

/// How many substitutions, `eval`s, sourced files and traps surround the current command.
///
/// A trap may run when no other command does, so it can be the first level.
fn nesting(state: &ShellState) -> usize {
    state
        .eval_context
        .iter()
        .filter(|level| {
            matches!(
                level.as_bytes(),
                b"cmdsubst" | b"insubst" | b"outsubst" | b"eval" | b"file" | b"trap"
            )
        })
        .count()
}

/// Quotes a word if a shell would not read it back as it is.
pub(super) fn quote_word(word: &[u8], out: &mut Vec<u8>) {
    if word.is_empty() {
        out.extend_from_slice(b"''");
    } else if word.iter().any(|b| b.is_ascii_control() || !b.is_ascii()) {
        quote_ansi(word, out);
    } else if has_special_characters(word) {
        quote_single(word, out);
    } else {
        out.extend_from_slice(word);
    }
}

pub(super) fn quote_single(word: &[u8], out: &mut Vec<u8>) {
    out.push(b'\'');
    for &b in word {
        match b {
            b'\'' => out.extend_from_slice(b"'\\''"),
            _ => out.push(b),
        }
    }
    out.push(b'\'');
}

fn has_special_characters(word: &[u8]) -> bool {
    word.iter().enumerate().any(|(i, b)| match b {
        b'~' => i == 0 || matches!(word[i - 1], b'=' | b':'),
        b'#' => i == 0,
        _ => b" '\"\\|&;()<>!{}*[?]^$`".contains(b),
    })
}

fn quote_ansi(word: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(b"$'");
    for &b in word {
        match b {
            0x07 => out.extend_from_slice(b"\\a"),
            0x08 => out.extend_from_slice(b"\\b"),
            0x0b => out.extend_from_slice(b"\\v"),
            0x0c => out.extend_from_slice(b"\\f"),
            0x1b => out.extend_from_slice(b"\\E"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'\'' => out.extend_from_slice(b"\\'"),
            b' '..=b'~' => out.push(b),
            _ => out.extend_from_slice(format!("\\{b:03o}").as_bytes()),
        }
    }
    out.push(b'\'');
}
