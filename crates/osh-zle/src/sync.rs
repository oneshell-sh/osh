//! Bidirectional synchronization between [`EditBuffer`] and Zsh ZLE special
//! variables in [`osh_state::ShellState`].

use osh_core::{DialectId, Fd, SmallBytes};
use osh_state::{ShellState, Value, VarFlags, ZleLineVars};
use osh_sys::OsWorld;

use crate::buffer::EditBuffer;
use crate::vi::registers::ViRegisters;

/// Editor metadata exposed to ZLE widgets via special shell variables.
#[derive(Copy, Clone, Debug)]
pub(crate) struct WidgetContext<'a> {
    pub widget: &'a [u8],
    pub last_widget: &'a [u8],
    pub keys: &'a [u8],
    pub keymap: &'a [u8],
    pub pending: usize,
    pub keys_queued: usize,
    pub undo_change_no: i64,
    pub histno: i64,
}

/// Pre-invocation values needed to read the line back after a widget function.
#[derive(Debug)]
pub(crate) struct SyncSnapshot {
    /// Line published by an enclosing widget, restored once this one finishes.
    outer_line: Option<ZleLineVars>,
    predisplay: String,
    cutbuffer: String,
    killring: Vec<SmallBytes>,
    is_vi: bool,
}

/// Writes ZLE special variables from `buf`, `regs`, and `ctx` into `state` prior to invoking
/// a user-defined widget function.
pub(crate) fn push_to_state(
    buf: &EditBuffer,
    regs: &ViRegisters,
    ctx: &WidgetContext<'_>,
    state: &mut ShellState,
) -> SyncSnapshot {
    let is_vi = matches!(ctx.keymap, b"vicmd" | b"viins" | b"viopp" | b"visual");
    let use_regs = is_vi
        || buf.kill_ring.is_empty()
        || ((!regs.cutbuffer().is_empty() || !regs.killring().is_empty())
            && buf.kill_ring.last().map(String::as_str) == Some(regs.cutbuffer()));
    let (cutbuffer, killring) = if use_regs {
        (regs.cutbuffer().to_owned(), regs.killring())
    } else {
        (
            buf.kill_ring.last().cloned().unwrap_or_default(),
            buf.kill_ring
                .iter()
                .rev()
                .map(|s| SmallBytes::from_slice(s.as_bytes()))
                .collect(),
        )
    };
    let snap = SyncSnapshot {
        outer_line: state
            .ensure_zle_mut()
            .line
            .replace(ZleLineVars::new(buf.lbuffer(), buf.rbuffer())),
        predisplay: buf.predisplay().to_owned(),
        cutbuffer,
        killring,
        is_vi,
    };

    set_scalar(state, "BUFFER", buf.text().as_bytes());
    set_scalar(state, "LBUFFER", buf.lbuffer().as_bytes());
    set_scalar(state, "RBUFFER", buf.rbuffer().as_bytes());
    set_int(state, "CURSOR", buf.cursor_char() as i64);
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
    set_int(state, "UNDO_CHANGE_NO", ctx.undo_change_no);
    set_int(state, "HISTNO", ctx.histno);
    set_scalar(state, "CUTBUFFER", snap.cutbuffer.as_bytes());
    set_array(state, "killring", snap.killring.clone());
    set_array(state, "region_highlight", buf.region_highlight().to_vec());

    match buf.numeric() {
        Some(n) => set_int(state, "NUMERIC", n),
        None => unset_var(state, "NUMERIC"),
    }

    snap
}

/// Reads ZLE special variables back from `state` into `buf` and `regs` after a user-defined
/// widget finishes executing.
pub(crate) fn pull_from_state(
    buf: &mut EditBuffer,
    regs: &mut ViRegisters,
    snap: SyncSnapshot,
    state: &mut ShellState,
) {
    let (text, cursor) = state.resolve_zle_line();
    buf.set_text_and_cursor_char(text, cursor);
    state.ensure_zle_mut().line = snap.outer_line;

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

    let new_cutbuffer = read_string(state, "CUTBUFFER").unwrap_or_default();
    let new_killring = read_array(state, "killring");
    let cut_changed = new_cutbuffer != snap.cutbuffer;
    let ring_changed = new_killring != snap.killring;
    if cut_changed {
        regs.set_cutbuffer(new_cutbuffer.clone());
    }
    if ring_changed {
        regs.set_killring(new_killring.clone());
    }
    if !snap.is_vi && (cut_changed || ring_changed) {
        if ring_changed {
            buf.kill_ring = new_killring
                .iter()
                .rev()
                .take(64)
                .map(|sb| String::from_utf8_lossy(sb.as_bytes()).into_owned())
                .collect();
            if buf.kill_ring.last().map(String::as_str) != Some(new_cutbuffer.as_str()) {
                if buf.kill_ring.len() >= 64 {
                    buf.kill_ring.remove(0);
                }
                buf.kill_ring.push(new_cutbuffer.clone());
            }
            if !cut_changed {
                regs.set_cutbuffer(new_cutbuffer);
            }
        } else {
            regs.set_killring(new_killring);
            if new_cutbuffer.is_empty() {
                if buf.kill_ring.is_empty() {
                    buf.kill_ring.push(String::new());
                } else if let Some(last) = buf.kill_ring.last_mut() {
                    last.clear();
                }
            } else if let Some(last) = buf.kill_ring.last_mut() {
                *last = new_cutbuffer;
            } else {
                buf.kill_ring.push(new_cutbuffer);
            }
        }
    }
}

/// Reads a scalar shell variable as `SmallBytes`, returning `None` if unset.
pub(crate) fn read_scalar_bytes(state: &ShellState, name: &str) -> Option<SmallBytes> {
    let sym = state.core.interner.lookup(name.as_bytes())?;
    let slot = state.core.scopes.get(sym)?;
    let val = slot.value.as_ref()?;
    Some(val.to_scalar_bytes(b' '))
}

/// Reads `$WORDCHARS` if set, falling back to [`crate::buffer::DEFAULT_WORDCHARS`].
pub(crate) fn read_wordchars(state: &ShellState) -> String {
    read_scalar_bytes(state, "WORDCHARS")
        .and_then(|sb| sb.as_str().ok().map(str::to_owned))
        .unwrap_or_else(|| crate::buffer::DEFAULT_WORDCHARS.to_owned())
}

pub(crate) fn set_scalar(state: &mut ShellState, name: &str, bytes: &[u8]) {
    let sym = state.intern_str(name);
    let _ = state.core.scopes.declare_local(
        sym,
        Some(Value::Scalar(SmallBytes::from_slice(bytes))),
        VarFlags::empty(),
    );
}

fn set_int(state: &mut ShellState, name: &str, value: i64) {
    let sym = state.intern_str(name);
    let _ = state
        .core
        .scopes
        .declare_local(sym, Some(Value::Integer(value)), VarFlags::empty());
}

fn set_array(state: &mut ShellState, name: &str, elems: Vec<SmallBytes>) {
    let sym = state.intern_str(name);
    let _ = state
        .core
        .scopes
        .declare_local(sym, Some(Value::DenseArray(elems)), VarFlags::empty());
}

pub(crate) fn unset_var(state: &mut ShellState, name: &str) {
    let Some(sym) = state.core.interner.lookup(name.as_bytes()) else {
        return;
    };
    let _ = state.core.scopes.unset_var(sym);
}

fn read_string(state: &ShellState, name: &str) -> Option<String> {
    let bytes = read_scalar_bytes(state, name)?;
    Some(String::from_utf8_lossy(bytes.as_bytes()).into_owned())
}

fn read_int(state: &ShellState, name: &str) -> Option<i64> {
    let sym = state.core.interner.lookup(name.as_bytes())?;
    let slot = state.core.scopes.get(sym)?;
    let val = slot.value.as_ref()?;
    Some(val.to_int())
}

pub(crate) fn read_array(state: &ShellState, name: &str) -> Vec<SmallBytes> {
    let Some(sym) = state.core.interner.lookup(name.as_bytes()) else {
        return Vec::new();
    };
    let Some(slot) = state.core.scopes.get(sym) else {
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
    let _ = state.core.scopes.declare_local(
        col_sym,
        Some(Value::Integer(i64::from(cols))),
        VarFlags::empty(),
    );
    let row_sym = state.intern_str("LINES");
    let _ = state.core.scopes.declare_local(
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
    let is_zsh = state.core.options.dialect == DialectId::Zsh;
    if is_zsh {
        if state.get_zsh_option("hist_ignore_space").unwrap_or(false) && bytes.starts_with(b" ") {
            return;
        }
        if let Some(pat) = read_scalar_bytes(state, "HISTORY_IGNORE")
            && !pat.is_empty()
            && match_history_ignore(pat.as_bytes(), bytes)
        {
            return;
        }
    }
    let entry_line = if is_zsh && state.get_zsh_option("hist_reduce_blanks").unwrap_or(false) {
        reduce_history_blanks(bytes)
    } else {
        line.clone()
    };
    if entry_line.is_empty() {
        return;
    }
    if is_zsh
        && state
            .get_zsh_option("hist_ignore_all_dups")
            .unwrap_or(false)
    {
        if state
            .session
            .history
            .entries()
            .last()
            .is_some_and(|last| last.command == entry_line)
        {
            return;
        }
        if state
            .session
            .history
            .entries()
            .iter()
            .any(|e| e.command == entry_line)
        {
            let kept: Vec<(i64, SmallBytes)> = state
                .session
                .history
                .entries()
                .iter()
                .filter(|e| e.command != entry_line)
                .map(|e| (e.timestamp, e.command.clone()))
                .collect();
            let last_subst = state
                .session
                .history
                .last_subst()
                .map(|(l, r)| (SmallBytes::from_slice(l), SmallBytes::from_slice(r)));
            state.session.history.clear();
            if let Some((l, r)) = last_subst {
                state.session.history.set_last_subst(l, r);
            }
            for (ts, cmd) in kept {
                state.session.history.push(ts, cmd);
            }
        }
    } else if is_zsh
        && state.get_zsh_option("hist_ignore_dups").unwrap_or(false)
        && state
            .session
            .history
            .entries()
            .last()
            .is_some_and(|last| last.command == entry_line)
    {
        return;
    }
    let timestamp = world.realtime_now().0;
    state.session.history.push(timestamp, entry_line);
}

/// Normalizes unquoted horizontal whitespace runs to single spaces and trims outer blanks.
fn reduce_history_blanks(bytes: &[u8]) -> SmallBytes {
    let mut out = Vec::with_capacity(bytes.len());
    let mut in_sq = false;
    let mut in_dq = false;
    let mut pending_space = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_sq {
            out.push(b);
            if b == b'\'' {
                in_sq = false;
            }
            i += 1;
            continue;
        }
        if in_dq {
            if b == b'\\' && i + 1 < bytes.len() {
                out.push(b);
                out.push(bytes[i + 1]);
                i += 2;
                continue;
            }
            out.push(b);
            if b == b'"' {
                in_dq = false;
            }
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < bytes.len() {
            if pending_space && !out.is_empty() {
                out.push(b' ');
            }
            pending_space = false;
            out.push(b);
            out.push(bytes[i + 1]);
            i += 2;
            continue;
        }
        if b == b' ' || b == b'\t' {
            pending_space = true;
            i += 1;
            continue;
        }
        if pending_space && !out.is_empty() {
            out.push(b' ');
        }
        pending_space = false;
        if b == b'\'' {
            in_sq = true;
        } else if b == b'"' {
            in_dq = true;
        }
        out.push(b);
        i += 1;
    }
    SmallBytes::from(out)
}

/// Bounded Zsh glob matcher for `$HISTORY_IGNORE` (`*`, `?`, `[...]`, `\x`, `(a|b)`).
fn match_history_ignore(pat: &[u8], text: &[u8]) -> bool {
    let mut budget = 4096usize;
    match_pat_seq(pat, text, 0, &mut budget)
}

fn match_pat_seq(pat: &[u8], text: &[u8], depth: u8, budget: &mut usize) -> bool {
    if depth > 16 || *budget == 0 {
        return false;
    }
    *budget -= 1;
    if pat.is_empty() {
        return text.is_empty();
    }
    if pat[0] == b'('
        && let Some((alts, rest)) = split_group(pat)
    {
        for alt in alts {
            let mut combined = Vec::with_capacity(alt.len() + rest.len());
            combined.extend_from_slice(alt);
            combined.extend_from_slice(rest);
            if match_pat_seq(&combined, text, depth + 1, budget) {
                return true;
            }
        }
        return false;
    }
    match pat[0] {
        b'*' => {
            let mut rest = &pat[1..];
            while rest.starts_with(b"*") {
                rest = &rest[1..];
            }
            for i in 0..=text.len() {
                if match_pat_seq(rest, &text[i..], depth + 1, budget) {
                    return true;
                }
            }
            false
        }
        b'?' => !text.is_empty() && match_pat_seq(&pat[1..], &text[1..], depth, budget),
        b'\\' if pat.len() > 1 => {
            text.first() == Some(&pat[1]) && match_pat_seq(&pat[2..], &text[1..], depth, budget)
        }
        b'[' if let Some((matched, rest)) = match_char_class(pat, text.first().copied()) => {
            matched && match_pat_seq(rest, &text[1..], depth, budget)
        }
        lit => text.first() == Some(&lit) && match_pat_seq(&pat[1..], &text[1..], depth, budget),
    }
}

fn split_group(pat: &[u8]) -> Option<(Vec<&[u8]>, &[u8])> {
    let mut depth = 0usize;
    let mut start = 1usize;
    let mut alts = Vec::new();
    let mut i = 0usize;
    while i < pat.len() {
        match pat[i] {
            b'\\' => i += 2,
            b'(' => {
                depth += 1;
                i += 1;
            }
            b'|' if depth == 1 => {
                alts.push(&pat[start..i]);
                start = i + 1;
                i += 1;
            }
            b')' => {
                depth -= 1;
                if depth == 0 {
                    alts.push(&pat[start..i]);
                    return Some((alts, &pat[i + 1..]));
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

fn match_char_class(pat: &[u8], ch: Option<u8>) -> Option<(bool, &[u8])> {
    let c = ch?;
    let mut i = 1usize;
    let negate = matches!(pat.get(i), Some(b'!' | b'^'));
    if negate {
        i += 1;
    }
    let mut matched = false;
    let first_idx = i;
    while i < pat.len() {
        if pat[i] == b']' && i > first_idx {
            return Some((matched != negate, &pat[i + 1..]));
        }
        let lo = if pat[i] == b'\\' && i + 1 < pat.len() {
            i += 1;
            pat[i]
        } else {
            pat[i]
        };
        if i + 2 < pat.len() && pat[i + 1] == b'-' && pat[i + 2] != b']' {
            let hi = pat[i + 2];
            if c >= lo && c <= hi {
                matched = true;
            }
            i += 3;
        } else {
            if c == lo {
                matched = true;
            }
            i += 1;
        }
    }
    None
}
