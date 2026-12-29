//! Keymap resolution and widget lookup bridging [`osh_state::KeymapTable`] and
//! [`osh_state::WidgetTable`] with complete Zsh emacs/vi default bindings.

use osh_core::SmallBytes;
use osh_state::{KeyBinding, ShellState, WidgetKind};

use crate::input::{KeyEvent, KeyKind};

/// Looks up a key binding checking `overlay_keymap` (such as `viopp` or `visual`) first,
/// then falling back to `active_keymap`.
#[must_use]
pub(crate) fn lookup_binding_with_overlay<'a>(
    state: &'a ShellState,
    active_keymap: &[u8],
    overlay_keymap: Option<&[u8]>,
    seq: &[u8],
) -> Option<&'a KeyBinding> {
    let zle = state.zle_ref()?;
    if let Some(ov) = overlay_keymap
        && let Some(binding) = zle.keymaps.lookup_binding(ov, seq)
    {
        return Some(binding);
    }
    zle.keymaps.lookup_binding(active_keymap, seq)
}

/// Returns `true` if `prefix` has a longer binding in `overlay_keymap` or `active_keymap`.
#[must_use]
pub(crate) fn has_longer_prefix_with_overlay(
    state: &ShellState,
    active_keymap: &[u8],
    overlay_keymap: Option<&[u8]>,
    prefix: &[u8],
) -> bool {
    let Some(zle) = state.zle_ref() else {
        return false;
    };
    overlay_keymap.is_some_and(|ov| zle.keymaps.has_longer_prefix(ov, prefix))
        || zle.keymaps.has_longer_prefix(active_keymap, prefix)
}

/// Returns `true` if `seq` has an exact binding in ZLE keymaps or Bash Readline state.
#[must_use]
pub(crate) fn has_binding_or_bash_rl(
    state: &ShellState,
    active_keymap: &[u8],
    overlay_keymap: Option<&[u8]>,
    seq: &[u8],
) -> bool {
    lookup_binding_with_overlay(state, active_keymap, overlay_keymap, seq).is_some()
        || crate::bash_rl::has_exact_binding(state, active_keymap, seq)
}

/// Returns `true` if `prefix` has a longer binding in ZLE keymaps or Bash Readline state.
#[must_use]
pub(crate) fn has_prefix_or_bash_rl(
    state: &ShellState,
    active_keymap: &[u8],
    overlay_keymap: Option<&[u8]>,
    prefix: &[u8],
) -> bool {
    has_longer_prefix_with_overlay(state, active_keymap, overlay_keymap, prefix)
        || crate::bash_rl::has_longer_prefix(state, active_keymap, prefix)
}

/// Resolves the widget name bound to `event` in `overlay_keymap` / `active_keymap`,
/// checking user `bindkey` definitions in `state.zle.keymaps` first and falling back to defaults.
#[must_use]
pub(crate) fn resolve_widget_name_with_overlay(
    state: &ShellState,
    active_keymap: &[u8],
    overlay_keymap: Option<&[u8]>,
    event: &KeyEvent,
) -> Option<SmallBytes> {
    if matches!(event.kind, KeyKind::Paste(_)) {
        return Some(SmallBytes::from("bracketed-paste"));
    }

    if let Some(zle) = state.zle_ref() {
        if let Some(ov) = overlay_keymap
            && let Some(bound) = zle.keymaps.lookup(ov, event.raw.as_bytes())
        {
            return Some(bound.clone());
        }

        if let Some(bound) = zle.keymaps.lookup(active_keymap, event.raw.as_bytes()) {
            return Some(bound.clone());
        }
    }

    let fallback = match active_keymap {
        b"viins" => default_viins_widget(&event.kind),
        b"vicmd" => default_vicmd_widget(&event.kind),
        _ => default_emacs_widget(&event.kind),
    };
    fallback.map(SmallBytes::from)
}

/// Resolves `widget_name` into a [`WidgetKind`] via `state.zle.widgets`, supporting
/// dot-prefixed built-in widgets (such as `.self-insert`) and built-ins not seeded
/// in the lazy default table.
#[must_use]
pub(crate) fn resolve_widget_kind(state: &ShellState, widget_name: &[u8]) -> WidgetKind {
    if let Some(kind) = state.zle_ref().and_then(|z| z.widgets.get(widget_name)) {
        if let WidgetKind::User(func) = kind
            && func.as_bytes() == b"bracketed-paste-magic"
        {
            return WidgetKind::Builtin(SmallBytes::from("bracketed-paste"));
        }
        return kind.clone();
    }
    let stripped = widget_name.strip_prefix(b".").unwrap_or(widget_name);
    WidgetKind::Builtin(SmallBytes::from_slice(stripped))
}

/// Returns `$KEYTIMEOUT` in milliseconds (Zsh units are hundredths of a second; default 400ms).
#[must_use]
pub(crate) fn read_keytimeout_ms(state: &ShellState) -> i32 {
    let cs = state
        .core
        .interner
        .lookup(b"KEYTIMEOUT")
        .and_then(|s| state.core.scopes.get(s))
        .and_then(|slot| slot.value.as_ref())
        .map(|v| v.to_int())
        .unwrap_or(40);
    (cs.clamp(1, 500) * 10) as i32
}

/// Returns `true` when `active_keymap` treats bare `ESC` (`\x1b`) as a standalone
/// widget trigger (such as `vi-cmd-mode` in `viins`).
#[must_use]
pub(crate) fn keymap_uses_standalone_esc(state: &ShellState, active_keymap: &[u8]) -> bool {
    if let Some(bound) = state
        .zle_ref()
        .and_then(|z| z.keymaps.lookup(active_keymap, b"\x1b"))
    {
        return bound.as_bytes() == b"vi-cmd-mode";
    }
    active_keymap == b"viins"
}

fn default_emacs_widget(kind: &KeyKind) -> Option<&'static str> {
    Some(match kind {
        KeyKind::Char(_) => "self-insert",
        KeyKind::Ctrl(b'A') | KeyKind::Home => "beginning-of-line",
        KeyKind::Ctrl(b'E') | KeyKind::End => "end-of-line",
        KeyKind::Ctrl(b'F') | KeyKind::Right => "forward-char",
        KeyKind::Ctrl(b'B') | KeyKind::Left => "backward-char",
        KeyKind::Ctrl(b'P') | KeyKind::Up => "up-line-or-history",
        KeyKind::Ctrl(b'N') | KeyKind::Down => "down-line-or-history",
        KeyKind::Ctrl(b'H') | KeyKind::Backspace => "backward-delete-char",
        KeyKind::Ctrl(b'D') => "delete-char-or-list",
        KeyKind::Delete => "delete-char",
        KeyKind::Ctrl(b'W') | KeyKind::AltBackspace => "backward-kill-word",
        KeyKind::Alt('d' | 'D') => "kill-word",
        KeyKind::Alt('f' | 'F') | KeyKind::CtrlRight => "forward-word",
        KeyKind::Alt('b' | 'B') | KeyKind::CtrlLeft => "backward-word",
        KeyKind::Alt('<') => "beginning-of-history",
        KeyKind::Alt('>') => "end-of-history",
        KeyKind::Ctrl(b'K') => "kill-line",
        KeyKind::Ctrl(b'U') => "backward-kill-line",
        KeyKind::Ctrl(b'Y') => "yank",
        KeyKind::Ctrl(b'T') => "transpose-chars",
        KeyKind::Alt('t' | 'T') => "transpose-words",
        KeyKind::Ctrl(b'_') => "undo",
        KeyKind::Ctrl(b'L') => "clear-screen",
        KeyKind::Ctrl(b'R') => "history-incremental-search-backward",
        KeyKind::Ctrl(b'S') => "history-incremental-search-forward",
        KeyKind::Ctrl(b'C' | b'G') => "send-break",
        KeyKind::Ctrl(b'V') => "quoted-insert",
        KeyKind::Ctrl(b'I') => "expand-or-complete",
        KeyKind::Backtab => "reverse-menu-complete",
        KeyKind::ShiftEnter => "self-insert-unmeta",
        KeyKind::Ctrl(b'M' | b'J') => "accept-line",
        KeyKind::Alt('0'..='9') => "digit-argument",
        KeyKind::Escape | KeyKind::Alt(_) | KeyKind::Ctrl(_) | KeyKind::Sequence => {
            return None;
        }
        KeyKind::Paste(_) => "bracketed-paste",
    })
}

fn default_viins_widget(kind: &KeyKind) -> Option<&'static str> {
    Some(match kind {
        KeyKind::Escape => "vi-cmd-mode",
        KeyKind::Char(_) => "self-insert",
        KeyKind::Ctrl(b'M' | b'J') => "accept-line",
        KeyKind::Backspace | KeyKind::Ctrl(b'H') => "backward-delete-char",
        KeyKind::Delete => "delete-char",
        KeyKind::Ctrl(b'D') => "delete-char-or-list",
        KeyKind::Ctrl(b'W') | KeyKind::AltBackspace => "backward-kill-word",
        KeyKind::Ctrl(b'U') => "backward-kill-line",
        KeyKind::Ctrl(b'C' | b'G') => "send-break",
        KeyKind::Ctrl(b'L') => "clear-screen",
        KeyKind::Ctrl(b'R') => "history-incremental-search-backward",
        KeyKind::Ctrl(b'S') => "history-incremental-search-forward",
        KeyKind::Ctrl(b'V') => "quoted-insert",
        KeyKind::Ctrl(b'I') => "expand-or-complete",
        KeyKind::Backtab => "reverse-menu-complete",
        KeyKind::ShiftEnter => "self-insert-unmeta",
        KeyKind::Up => "up-line-or-history",
        KeyKind::Down => "down-line-or-history",
        KeyKind::Left => "backward-char",
        KeyKind::Right => "forward-char",
        KeyKind::Home => "beginning-of-line",
        KeyKind::End => "end-of-line",
        KeyKind::CtrlLeft => "backward-word",
        KeyKind::CtrlRight => "forward-word",
        KeyKind::Alt(_) | KeyKind::Ctrl(_) | KeyKind::Sequence => return None,
        KeyKind::Paste(_) => "bracketed-paste",
    })
}

fn default_vicmd_widget(kind: &KeyKind) -> Option<&'static str> {
    Some(match kind {
        KeyKind::Char('i') => "vi-insert",
        KeyKind::Char('a') => "vi-add-next",
        KeyKind::Char('A') => "vi-add-eol",
        KeyKind::Char('I') => "vi-insert-bol",
        KeyKind::Char('h') | KeyKind::Left | KeyKind::Backspace => "vi-backward-char",
        KeyKind::Char('l' | ' ') | KeyKind::Right => "vi-forward-char",
        KeyKind::Char('k') | KeyKind::Up => "up-line-or-history",
        KeyKind::Char('j') | KeyKind::Down => "down-line-or-history",
        KeyKind::Char('w') => "vi-forward-word",
        KeyKind::Char('b') => "vi-backward-word",
        KeyKind::Char('0' | '^') | KeyKind::Home => "beginning-of-line",
        KeyKind::Char('$') | KeyKind::End => "end-of-line",
        KeyKind::Char('x') | KeyKind::Delete => "delete-char",
        KeyKind::Char('X') => "backward-delete-char",
        KeyKind::Char('D') => "kill-line",
        KeyKind::Char('C') => "vi-change-eol",
        KeyKind::Char('d') => "vi-delete",
        KeyKind::Char('c') => "vi-change",
        KeyKind::Char('u') => "undo",
        KeyKind::Char('p') => "yank",
        KeyKind::Char('/') => "history-incremental-search-backward",
        KeyKind::Ctrl(b'R') => "redo",
        KeyKind::Ctrl(b'M' | b'J') => "accept-line",
        KeyKind::Ctrl(b'C' | b'G') => "send-break",
        KeyKind::Ctrl(b'L') => "clear-screen",
        KeyKind::Ctrl(b'D') => "delete-char-or-list",
        _ => return None,
    })
}
