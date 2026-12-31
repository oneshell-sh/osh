//! Seam between the `zle` builtin and the live line editor while a user widget runs.
//!
//! `osh-zle` lends its editor to [`ShellState`] for the duration of a widget function, so
//! `zle <builtin-widget>` acts on the real buffer, history cursor, and kill ring.

use std::fmt::Debug;
use std::sync::{Arc, Mutex};

use osh_core::{ExitStatus, Fd, SmallBytes, Symbol};
use osh_hir::AssignScope;

use crate::{ShellState, Value};

/// Line editor operations reachable from inside a running user widget.
pub trait ZleEngine: Debug + Send {
    /// Runs built-in widget `name`; returns `None` when the editor does not implement it.
    fn run_widget(&mut self, name: &[u8], state: &mut ShellState) -> Option<ExitStatus>;

    /// Runs built-in widget `name` with optional arguments (e.g. `zle .bracketed-paste PASTED`).
    fn run_widget_args(
        &mut self,
        name: &[u8],
        _args: &[SmallBytes],
        state: &mut ShellState,
    ) -> Option<ExitStatus> {
        self.run_widget(name, state)
    }

    /// Moves cursor below the active display immediately on `zle -I`.
    /// Returns `Some((out_fd, bytes))` the first time per frame, or `None` if already trashed.
    fn begin_invalidate(&mut self) -> Option<(Fd, Vec<u8>)> {
        None
    }
}

fn char_to_byte_idx(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map_or(s.len(), |(byte_idx, _)| byte_idx)
}

/// Shared handle to the editor lent out while a user widget runs.
pub type SharedZleEngine = Arc<Mutex<dyn ZleEngine>>;

/// Values last published to `$BUFFER`, `$LBUFFER`, `$RBUFFER`, and `$CURSOR`.
///
/// The four parameters are stored independently, so this records which of them a widget changed.
#[derive(Clone, Debug)]
pub struct ZleLineVars {
    buffer: String,
    lbuffer: String,
    rbuffer: String,
    cursor: usize,
}

impl ZleLineVars {
    /// Captures a line split at the cursor.
    #[must_use]
    pub fn new(lbuffer: &str, rbuffer: &str) -> Self {
        Self {
            buffer: format!("{lbuffer}{rbuffer}"),
            lbuffer: lbuffer.to_owned(),
            rbuffer: rbuffer.to_owned(),
            cursor: lbuffer.chars().count(),
        }
    }
}

impl ShellState {
    /// Assigns a scalar variable in the active scope using default dynamic lookup rules.
    pub fn set_zle_scalar(&mut self, name: &[u8], bytes: &[u8]) {
        let sym = self.intern(name);
        let policy = self.core.options;
        let _ = self.core.scopes.set_var(
            sym,
            Value::Scalar(SmallBytes::from_slice(bytes)),
            AssignScope::Default,
            &policy,
        );
    }

    /// Writes a line split at the cursor to `$BUFFER`, `$LBUFFER`, `$RBUFFER`, and `$CURSOR`.
    pub fn publish_zle_line(&mut self, lbuffer: &str, rbuffer: &str) {
        let vars = ZleLineVars::new(lbuffer, rbuffer);
        let policy = self.core.options;
        for (name, val) in [
            (b"LBUFFER".as_slice(), Value::Scalar(lbuffer.into())),
            (b"RBUFFER".as_slice(), Value::Scalar(rbuffer.into())),
            (
                b"BUFFER".as_slice(),
                Value::Scalar(vars.buffer.as_str().into()),
            ),
            (b"CURSOR".as_slice(), Value::Integer(vars.cursor as i64)),
        ] {
            let sym = self.intern(name);
            let _ = self
                .core
                .scopes
                .set_var(sym, val, AssignScope::Default, &policy);
        }
        self.ensure_zle_mut().line = Some(vars);
    }

    /// Resolves the edited line as `(text, cursor in characters)` from whichever ZLE parameters
    /// changed since they were last published. A changed `$BUFFER` wins over `$LBUFFER` /
    /// `$RBUFFER`, and the cursor is clamped to the line.
    #[must_use]
    pub fn resolve_zle_line(&self) -> (String, usize) {
        let read = |name: &[u8]| {
            let sym = self.core.interner.lookup(name)?;
            self.core.scopes.get(sym)?.value.as_ref().cloned()
        };
        let text = |name: &[u8]| {
            read(name).map(|v| {
                let bytes: SmallBytes = v.to_scalar_bytes(b' ');
                String::from_utf8_lossy(bytes.as_bytes()).into_owned()
            })
        };
        let base = self
            .zle_ref()
            .and_then(|z| z.line.clone())
            .unwrap_or_else(|| ZleLineVars::new("", ""));
        let buffer = text(b"BUFFER").unwrap_or_else(|| base.buffer.clone());
        let lbuffer = text(b"LBUFFER").unwrap_or_else(|| base.lbuffer.clone());
        let rbuffer = text(b"RBUFFER").unwrap_or_else(|| base.rbuffer.clone());
        let cursor =
            read(b"CURSOR").map_or(base.cursor, |v| usize::try_from(v.to_int()).unwrap_or(0));

        let halves_changed = lbuffer != base.lbuffer || rbuffer != base.rbuffer;
        let (line, cursor) = if halves_changed && buffer == base.buffer {
            let cursor = if cursor == base.cursor {
                lbuffer.chars().count()
            } else {
                cursor
            };
            (lbuffer + &rbuffer, cursor)
        } else {
            (buffer, cursor)
        };
        let len = line.chars().count();
        (line, cursor.min(len))
    }

    /// Keeps `$BUFFER`, `$LBUFFER`, `$RBUFFER`, and `$CURSOR` mutually consistent immediately
    /// after any one of them is written or unset while a ZLE widget is active.
    pub fn sync_zle_line_var(&mut self, sym: Symbol) {
        if !self.core.options.dialect.caps().zsh_ext || !self.zle_ref().is_some_and(|z| z.active) {
            return;
        }
        let Some(name) = self.core.interner.try_resolve(sym) else {
            return;
        };
        if !matches!(name, b"LBUFFER" | b"RBUFFER" | b"BUFFER" | b"CURSOR") {
            return;
        }
        let base = self
            .zle_ref()
            .and_then(|z| z.line.clone())
            .unwrap_or_else(|| ZleLineVars::new("", ""));
        let read_str = |key: &[u8]| {
            let Some(k_sym) = self.core.interner.lookup(key) else {
                return String::new();
            };
            let Some(val) = self.core.scopes.get(k_sym).and_then(|s| s.value.as_ref()) else {
                return String::new();
            };
            let bytes = val.to_scalar_bytes(b' ');
            String::from_utf8_lossy(bytes.as_bytes()).into_owned()
        };
        let read_int = |key: &[u8]| {
            let Some(k_sym) = self.core.interner.lookup(key) else {
                return 0i64;
            };
            self.core
                .scopes
                .get(k_sym)
                .and_then(|s| s.value.as_ref())
                .map_or(0, Value::to_int)
        };
        let (l, r) = match name {
            b"LBUFFER" => (read_str(b"LBUFFER"), base.rbuffer),
            b"RBUFFER" => (base.lbuffer, read_str(b"RBUFFER")),
            b"BUFFER" => {
                let b = read_str(b"BUFFER");
                let c = base.cursor.min(b.chars().count());
                let split = char_to_byte_idx(&b, c);
                (b[..split].to_owned(), b[split..].to_owned())
            }
            b"CURSOR" => {
                let b = base.buffer;
                let raw = read_int(b"CURSOR");
                let c = usize::try_from(raw.max(0))
                    .unwrap_or(0)
                    .min(b.chars().count());
                let split = char_to_byte_idx(&b, c);
                (b[..split].to_owned(), b[split..].to_owned())
            }
            _ => return,
        };
        self.publish_zle_line(&l, &r);
    }

    /// Seeds Zsh `$zle_bracketed_paste` once per shell state so a subsequent `unset` persists.
    pub fn seed_zle_bracketed_paste(&mut self) {
        if !self.core.options.dialect.caps().zsh_ext {
            return;
        }
        if self.zle_ref().is_some_and(|z| z.bracketed_paste_seeded) {
            return;
        }
        self.ensure_zle_mut().bracketed_paste_seeded = true;
        let sym = self.intern(b"zle_bracketed_paste");
        if self.core.scopes.get(sym).is_some() {
            return;
        }
        let val = Value::DenseArray(vec![
            SmallBytes::from("\x1b[?2004h"),
            SmallBytes::from("\x1b[?2004l"),
        ]);
        let policy = self.core.options;
        let _ = self
            .core
            .scopes
            .set_var(sym, val, AssignScope::Global, &policy);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use osh_core::DialectId;

    fn read_str(state: &ShellState, name: &[u8]) -> String {
        let sym = state.core.interner.lookup(name).expect("interned");
        let val = state
            .core
            .scopes
            .get(sym)
            .and_then(|s| s.value.as_ref())
            .expect("value");
        String::from_utf8_lossy(val.to_scalar_bytes(b' ').as_bytes()).into_owned()
    }

    fn read_int(state: &ShellState, name: &[u8]) -> i64 {
        let sym = state.core.interner.lookup(name).expect("interned");
        state
            .core
            .scopes
            .get(sym)
            .and_then(|s| s.value.as_ref())
            .expect("value")
            .to_int()
    }

    fn assign_and_sync(state: &mut ShellState, name: &[u8], val: Value) {
        let sym = state.intern(name);
        let policy = state.core.options;
        state
            .core
            .scopes
            .set_var(sym, val, AssignScope::Default, &policy)
            .expect("set_var");
        state.sync_zle_line_var(sym);
    }

    #[test]
    fn sync_zle_line_var_keeps_buffer_halves_and_cursor_consistent() {
        let mut state = ShellState::new(DialectId::Zsh, true);
        state.ensure_zle_mut().active = true;
        state.publish_zle_line("echo ", "TAIL");

        assign_and_sync(&mut state, b"LBUFFER", Value::Scalar("你好".into()));
        assert_eq!(read_str(&state, b"BUFFER"), "你好TAIL");
        assert_eq!(read_int(&state, b"CURSOR"), 2);

        assign_and_sync(&mut state, b"RBUFFER", Value::Scalar("".into()));
        assert_eq!(read_str(&state, b"BUFFER"), "你好");
        assert_eq!(read_str(&state, b"LBUFFER"), "你好");
        assert_eq!(read_int(&state, b"CURSOR"), 2);

        assign_and_sync(&mut state, b"CURSOR", Value::Integer(1));
        assert_eq!(read_str(&state, b"LBUFFER"), "你");
        assert_eq!(read_str(&state, b"RBUFFER"), "好");

        assign_and_sync(&mut state, b"CURSOR", Value::Integer(-5));
        assert_eq!(read_str(&state, b"LBUFFER"), "");
        assert_eq!(read_str(&state, b"RBUFFER"), "你好");
        assert_eq!(read_int(&state, b"CURSOR"), 0);

        assign_and_sync(&mut state, b"CURSOR", Value::Integer(99));
        assert_eq!(read_str(&state, b"LBUFFER"), "你好");
        assert_eq!(read_str(&state, b"RBUFFER"), "");
        assert_eq!(read_int(&state, b"CURSOR"), 2);

        assign_and_sync(&mut state, b"CURSOR", Value::Integer(1));
        assign_and_sync(&mut state, b"BUFFER", Value::Scalar("abcdef".into()));
        assert_eq!(read_str(&state, b"LBUFFER"), "a");
        assert_eq!(read_str(&state, b"RBUFFER"), "bcdef");
        assert_eq!(read_int(&state, b"CURSOR"), 1);

        assign_and_sync(&mut state, b"BUFFER", Value::Scalar("".into()));
        assert_eq!(read_str(&state, b"LBUFFER"), "");
        assert_eq!(read_str(&state, b"RBUFFER"), "");
        assert_eq!(read_int(&state, b"CURSOR"), 0);
    }

    #[test]
    fn seed_zle_bracketed_paste_runs_once_and_respects_unset() {
        let mut state = ShellState::new(DialectId::Zsh, true);
        state.seed_zle_bracketed_paste();
        let sym = state
            .core
            .interner
            .lookup(b"zle_bracketed_paste")
            .expect("seeded");
        assert_eq!(
            state.core.scopes.get(sym).and_then(|s| s.value.clone()),
            Some(Value::DenseArray(vec![
                SmallBytes::from("\x1b[?2004h"),
                SmallBytes::from("\x1b[?2004l"),
            ]))
        );

        state.core.scopes.unset_var(sym).expect("unset");
        state.seed_zle_bracketed_paste();
        assert!(state.core.scopes.get(sym).is_none());
    }
}
