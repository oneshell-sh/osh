//! Bidirectional synchronization between [`EditBuffer`] and Zsh ZLE special
//! variables in [`osh_state::ShellState`].

use osh_core::{Fd, SmallBytes};
use osh_state::{ShellState, Value, VarFlags};
use osh_sys::OsWorld;

use crate::buffer::EditBuffer;

/// Editor metadata exposed to ZLE widgets via special shell variables.
#[derive(Copy, Clone, Debug)]
pub(crate) struct WidgetContext<'a> {
    pub widget: &'a [u8],
    pub last_widget: &'a [u8],
    pub keys: &'a [u8],
    pub keymap: &'a [u8],
    pub pending: usize,
    pub keys_queued: usize,
}

/// Pre-invocation snapshot used to reconcile mutually dependent ZLE variables
/// (`BUFFER` vs `LBUFFER`/`RBUFFER` vs `CURSOR`, and `PREDISPLAY` vs `PREDOT`).
#[derive(Clone, Debug)]
pub(crate) struct SyncSnapshot {
    text: String,
    lbuffer: String,
    rbuffer: String,
    cursor_char: usize,
    predisplay: String,
}

/// Writes ZLE special variables from `buf` and `ctx` into `state` prior to invoking
/// a user-defined widget function.
pub(crate) fn push_to_state(
    buf: &EditBuffer,
    ctx: &WidgetContext<'_>,
    state: &mut ShellState,
) -> SyncSnapshot {
    let cursor_char = buf.cursor_char();
    let snap = SyncSnapshot {
        text: buf.text().to_owned(),
        lbuffer: buf.lbuffer().to_owned(),
        rbuffer: buf.rbuffer().to_owned(),
        cursor_char,
        predisplay: buf.predisplay().to_owned(),
    };

    set_scalar(state, "BUFFER", buf.text().as_bytes());
    set_scalar(state, "LBUFFER", buf.lbuffer().as_bytes());
    set_scalar(state, "RBUFFER", buf.rbuffer().as_bytes());
    set_int(state, "CURSOR", cursor_char as i64);
    set_scalar(state, "PREBUFFER", buf.prebuffer().as_bytes());
    set_scalar(state, "POSTDISPLAY", buf.postdisplay().as_bytes());
    set_scalar(state, "PREDISPLAY", buf.predisplay().as_bytes());
    set_scalar(state, "PREDOT", buf.predisplay().as_bytes());
    set_int(state, "REGION_ACTIVE", i64::from(buf.region_active_mode()));
    set_int(state, "MARK", buf.mark_char() as i64);
    set_scalar(state, "WIDGET", ctx.widget);
    set_scalar(state, "LASTWIDGET", ctx.last_widget);
    set_scalar(state, "KEYS", ctx.keys);
    set_scalar(state, "KEYMAP", ctx.keymap);
    set_int(state, "PENDING", ctx.pending as i64);
    set_int(state, "KEYS_QUEUED_COUNT", ctx.keys_queued as i64);
    set_array(state, "region_highlight", buf.region_highlight().to_vec());

    match buf.numeric() {
        Some(n) => set_int(state, "NUMERIC", n),
        None => unset_var(state, "NUMERIC"),
    }

    snap
}

/// Reads ZLE special variables back from `state` into `buf` after a user-defined
/// widget finishes executing.
pub(crate) fn pull_from_state(buf: &mut EditBuffer, snap: &SyncSnapshot, state: &ShellState) {
    let new_buf = read_string(state, "BUFFER").unwrap_or_else(|| snap.text.clone());
    let new_lbuf = read_string(state, "LBUFFER").unwrap_or_else(|| snap.lbuffer.clone());
    let new_rbuf = read_string(state, "RBUFFER").unwrap_or_else(|| snap.rbuffer.clone());
    let new_cursor = read_int(state, "CURSOR")
        .map(|n| usize::try_from(n).unwrap_or(0))
        .unwrap_or(snap.cursor_char);

    let lr_changed = new_lbuf != snap.lbuffer || new_rbuf != snap.rbuffer;
    let buf_changed = new_buf != snap.text;
    let cursor_changed = new_cursor != snap.cursor_char;

    if lr_changed && !buf_changed {
        let mut combined = String::with_capacity(new_lbuf.len() + new_rbuf.len());
        combined.push_str(&new_lbuf);
        combined.push_str(&new_rbuf);
        if cursor_changed {
            buf.set_text_and_cursor_char(combined, new_cursor);
        } else {
            buf.set_text_and_cursor_byte(combined, new_lbuf.len());
        }
    } else if buf_changed {
        let target_cursor = if cursor_changed {
            new_cursor
        } else {
            snap.cursor_char
        };
        buf.set_text_and_cursor_char(new_buf, target_cursor);
    } else if cursor_changed {
        buf.set_cursor_char(new_cursor);
    }

    if let Some(prebuf) = read_string(state, "PREBUFFER") {
        buf.set_prebuffer(prebuf);
    }
    if let Some(postdisp) = read_string(state, "POSTDISPLAY") {
        buf.set_postdisplay(postdisp);
    } else {
        buf.clear_postdisplay();
    }

    let predisplay = read_string(state, "PREDISPLAY");
    let predot = read_string(state, "PREDOT");
    match (predisplay, predot) {
        (Some(pd), _) if pd != snap.predisplay => buf.set_predisplay(pd),
        (_, Some(dot)) if dot != snap.predisplay => buf.set_predisplay(dot),
        (Some(pd), _) => buf.set_predisplay(pd),
        (None, Some(dot)) => buf.set_predisplay(dot),
        (None, None) => buf.set_predisplay(String::new()),
    }

    if let Some(active) = read_int(state, "REGION_ACTIVE") {
        buf.set_region_active_mode(u8::try_from(active.clamp(0, 2)).unwrap_or(0));
    }
    if let Some(mark) = read_int(state, "MARK") {
        buf.set_mark_char(usize::try_from(mark).unwrap_or(0));
    }
    buf.set_numeric(read_int(state, "NUMERIC"));

    let highlights = read_array(state, "region_highlight");
    buf.set_region_highlight(highlights);
}

/// Reads a scalar shell variable as `SmallBytes`, returning `None` if unset.
pub(crate) fn read_scalar_bytes(state: &ShellState, name: &str) -> Option<SmallBytes> {
    let sym = state.interner.lookup(name.as_bytes())?;
    let slot = state.scopes.get(sym, state.policy.scope_mode)?;
    let val = slot.value.as_ref()?;
    Some(val.to_scalar_bytes(b' '))
}

/// Reads `$WORDCHARS` if set, falling back to [`crate::buffer::DEFAULT_WORDCHARS`].
pub(crate) fn read_wordchars(state: &ShellState) -> String {
    read_scalar_bytes(state, "WORDCHARS")
        .and_then(|sb| sb.as_str().ok().map(str::to_owned))
        .unwrap_or_else(|| crate::buffer::DEFAULT_WORDCHARS.to_owned())
}

fn set_scalar(state: &mut ShellState, name: &str, bytes: &[u8]) {
    let sym = state.intern_str(name);
    let _ = state.scopes.declare_local(
        sym,
        Some(Value::Scalar(SmallBytes::from_slice(bytes))),
        VarFlags::empty(),
    );
}

fn set_int(state: &mut ShellState, name: &str, value: i64) {
    let sym = state.intern_str(name);
    let _ = state
        .scopes
        .declare_local(sym, Some(Value::Integer(value)), VarFlags::empty());
}

fn set_array(state: &mut ShellState, name: &str, elems: Vec<SmallBytes>) {
    let sym = state.intern_str(name);
    let _ = state
        .scopes
        .declare_local(sym, Some(Value::DenseArray(elems)), VarFlags::empty());
}

fn unset_var(state: &mut ShellState, name: &str) {
    let Some(sym) = state.interner.lookup(name.as_bytes()) else {
        return;
    };
    let _ = state.scopes.unset_var(sym, state.policy.scope_mode);
}

fn read_string(state: &ShellState, name: &str) -> Option<String> {
    let bytes = read_scalar_bytes(state, name)?;
    Some(String::from_utf8_lossy(bytes.as_bytes()).into_owned())
}

fn read_int(state: &ShellState, name: &str) -> Option<i64> {
    let sym = state.interner.lookup(name.as_bytes())?;
    let slot = state.scopes.get(sym, state.policy.scope_mode)?;
    let val = slot.value.as_ref()?;
    Some(val.to_int())
}

fn read_array(state: &ShellState, name: &str) -> Vec<SmallBytes> {
    let Some(sym) = state.interner.lookup(name.as_bytes()) else {
        return Vec::new();
    };
    let Some(slot) = state.scopes.get(sym, state.policy.scope_mode) else {
        return Vec::new();
    };
    let Some(val) = slot.value.as_ref() else {
        return Vec::new();
    };
    match val {
        Value::DenseArray(elems) => elems.clone(),
        Value::Scalar(s) if s.is_empty() => Vec::new(),
        other => other.as_slice_elements(),
    }
}

pub(crate) fn sync_term_dimensions<W: OsWorld>(state: &mut ShellState, world: &W, out_fd: Fd) {
    let Some((cols, rows)) = world
        .term_size(out_fd)
        .or_else(|| world.term_size(Fd::STDIN))
    else {
        return;
    };
    let col_sym = state.intern_str("COLUMNS");
    let _ = state.scopes.declare_local(
        col_sym,
        Some(Value::Integer(i64::from(cols))),
        VarFlags::empty(),
    );
    let row_sym = state.intern_str("LINES");
    let _ = state.scopes.declare_local(
        row_sym,
        Some(Value::Integer(i64::from(rows))),
        VarFlags::empty(),
    );
}

pub(crate) fn select_output_fd<W: OsWorld>(world: &W) -> Fd {
    if world.isatty(Fd::STDERR) {
        Fd::STDERR
    } else if world.isatty(Fd::STDOUT) {
        Fd::STDOUT
    } else {
        Fd::STDERR
    }
}

pub(crate) fn record_history<W: OsWorld>(state: &mut ShellState, world: &W, line: &SmallBytes) {
    let bytes = line.as_bytes();
    if bytes.is_empty() {
        return;
    }
    if state.get_zsh_option("hist_ignore_space").unwrap_or(false) && bytes.starts_with(b" ") {
        return;
    }
    if state.get_zsh_option("hist_ignore_dups").unwrap_or(false)
        && state
            .history
            .entries()
            .last()
            .is_some_and(|last| last.command == *line)
    {
        return;
    }
    let timestamp = world.realtime_now().0;
    state.history.push(timestamp, line.clone());
}
