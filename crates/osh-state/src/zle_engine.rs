//! Seam between the `zle` builtin and the live line editor while a user widget runs.
//!
//! `osh-zle` lends its editor to [`ShellState`] for the duration of a widget function, so
//! `zle <builtin-widget>` acts on the real buffer, history cursor, and kill ring.

use std::fmt::Debug;
use std::sync::{Arc, Mutex};

use osh_core::{ExitStatus, SmallBytes};
use osh_hir::AssignScope;

use crate::{ShellState, Value};

/// Line editor operations reachable from inside a running user widget.
pub trait ZleEngine: Debug + Send {
    /// Runs built-in widget `name`; returns `None` when the editor does not implement it.
    fn run_widget(&mut self, name: &[u8], state: &mut ShellState) -> Option<ExitStatus>;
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
    /// Writes a line split at the cursor to `$BUFFER`, `$LBUFFER`, `$RBUFFER`, and `$CURSOR`.
    pub fn publish_zle_line(&mut self, lbuffer: &str, rbuffer: &str) {
        let vars = ZleLineVars::new(lbuffer, rbuffer);
        let policy = Arc::clone(&self.policy);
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
            let _ = self.scopes.set_var(sym, val, AssignScope::Default, &policy);
        }
        self.zle_mut().line = Some(vars);
    }

    /// Resolves the edited line as `(text, cursor in characters)` from whichever ZLE parameters
    /// changed since they were last published. A changed `$BUFFER` wins over `$LBUFFER` /
    /// `$RBUFFER`, and the cursor is clamped to the line.
    #[must_use]
    pub fn resolve_zle_line(&self) -> (String, usize) {
        let read = |name: &[u8]| {
            let sym = self.interner.lookup(name)?;
            self.scopes
                .get(sym, self.policy.scope_mode)?
                .value
                .as_ref()
                .cloned()
        };
        let text = |name: &[u8]| {
            read(name).map(|v| {
                let bytes: SmallBytes = v.to_scalar_bytes(b' ');
                String::from_utf8_lossy(bytes.as_bytes()).into_owned()
            })
        };
        let base = self
            .zle
            .line
            .clone()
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
}
