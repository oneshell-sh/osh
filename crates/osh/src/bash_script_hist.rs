//! Bash non-interactive `set -o history` / `set -H` script integration helpers.

use std::path::PathBuf;

use osh_core::{DialectId, SmallBytes};
use osh_state::ShellState;
use osh_sys::OsWorld;

use crate::bc_cache::write_stderr_all;

pub(crate) fn sync_bash_history_toggle<W: OsWorld>(
    prev_on: &mut bool,
    state: &mut ShellState,
    world: &mut W,
) {
    if state.core.options.dialect != DialectId::Bash {
        return;
    }
    let now_on = state.get_bash_option("history") == Some(true);
    if now_on
        && !*prev_on
        && state.session.history.is_empty()
        && let Some(sym) = state.core.interner.lookup(b"HISTFILE")
        && let Some(slot) = state.core.scopes.get(sym)
        && let Some(val) = slot.value.as_ref()
    {
        let path = val.to_scalar_bytes(b' ');
        if !path.is_empty()
            && let Ok(bytes) =
                osh_builtins::modules::load_bash_histfile_bytes(path.as_bytes(), world)
        {
            let mut count = 0usize;
            for line in bytes.split(|&b| b == b'\n') {
                let clean = line.strip_suffix(b"\r").unwrap_or(line);
                if !clean.is_empty() && !clean.starts_with(b"#") {
                    state.session.history.push(0, SmallBytes::from_slice(clean));
                    count += 1;
                }
            }
            state.set_bash_hist_cursor(count);
        }
    }
    *prev_on = now_on;
}

pub(crate) fn skip_bash_ws_and_comments<W: OsWorld>(
    remaining: &[u8],
    state: &mut ShellState,
    world: &W,
) -> usize {
    if state.core.options.dialect != DialectId::Bash || remaining.is_empty() {
        return 0;
    }
    let mut offset = 0usize;
    while offset < remaining.len() {
        let rest = &remaining[offset..];
        let line_end = rest
            .iter()
            .position(|&b| b == b'\n')
            .map_or(rest.len(), |p| p + 1);
        let line = &rest[..line_end];
        let trimmed = line.trim_ascii_start();
        if trimmed.is_empty() {
            offset += line_end;
            continue;
        }
        if trimmed.starts_with(b"#") {
            let cmd = trimmed.trim_ascii_end();
            if state.get_bash_option("history") == Some(true) && !cmd.is_empty() {
                let ts = world.realtime_now().0;
                osh_builtins::modules::record_bash_history_entry(cmd, ts, state);
            }
            offset += line_end;
            continue;
        }
        break;
    }
    offset
}

pub(crate) enum BashHistExpStep {
    None,
    PrintOnly(usize),
    Expanded(Vec<u8>, usize),
    Error(usize),
}

pub(crate) fn maybe_expand_bash_next_line<W: OsWorld>(
    remaining: &[u8],
    line_num: u32,
    state: &mut ShellState,
    world: &mut W,
) -> BashHistExpStep {
    if state.core.options.dialect != DialectId::Bash
        || state.get_bash_option("histexpand") != Some(true)
        || remaining.is_empty()
    {
        return BashHistExpStep::None;
    }
    let line_end = remaining
        .iter()
        .position(|&b| b == b'\n')
        .map_or(remaining.len(), |p| p + 1);
    let raw_line = &remaining[..line_end];
    if raw_line.iter().all(u8::is_ascii_whitespace) {
        return BashHistExpStep::None;
    }
    let cwd = world.getcwd().map_or_else(
        |_| PathBuf::from("/"),
        |c| PathBuf::from(String::from_utf8_lossy(c.as_bytes()).into_owned()),
    );
    let hc = osh_builtins::modules::bash_histchars(state);
    let posix = state.get_bash_option("posix") == Some(true);
    match osh_zle::history_expand::expand_bash_history_line_with_opts_mut(
        raw_line,
        &mut state.session.history,
        &cwd,
        hc,
        posix,
    ) {
        Ok(outcome) if outcome.expanded => {
            write_stderr_all(world, outcome.line.as_bytes());
            if !outcome.line.as_bytes().ends_with(b"\n") {
                write_stderr_all(world, b"\n");
            }
            if outcome.print_only {
                if state.get_bash_option("history") == Some(true) {
                    let trimmed = outcome.line.as_bytes().trim_ascii_end();
                    let ts = world.realtime_now().0;
                    osh_builtins::modules::record_bash_history_entry(trimmed, ts, state);
                }
                BashHistExpStep::PrintOnly(line_end)
            } else {
                BashHistExpStep::Expanded(outcome.line.as_bytes().to_vec(), line_end)
            }
        }
        Ok(_) => BashHistExpStep::None,
        Err(err) => {
            let label = String::from_utf8_lossy(state.sh_diag_label()).into_owned();
            let sep = if state.get_bash_shopt("gnu_errfmt") == Some(true) {
                ":"
            } else {
                ": line "
            };
            let msg = format!("{label}{sep}{line_num}: {}\n", err.message);
            write_stderr_all(world, msg.as_bytes());
            BashHistExpStep::Error(line_end)
        }
    }
}

pub(crate) fn expand_bash_multiline_unit<W: OsWorld>(
    raw_unit: &[u8],
    start_line_num: u32,
    state: &mut ShellState,
    world: &mut W,
) -> Result<Option<(Vec<u8>, bool)>, ()> {
    let hc = osh_builtins::modules::bash_histchars(state);
    if hc[0] == 0 || (!raw_unit.contains(&hc[0]) && !raw_unit.contains(&hc[1])) {
        return Ok(None);
    }
    let cwd = world.getcwd().map_or_else(
        |_| PathBuf::from("/"),
        |c| PathBuf::from(String::from_utf8_lossy(c.as_bytes()).into_owned()),
    );
    let mut out = Vec::with_capacity(raw_unit.len());
    let mut any_expanded = false;
    let mut any_print_only = false;
    let mut pending_heredocs: Vec<(Vec<u8>, bool)> = Vec::new();
    let posix = state.get_bash_option("posix") == Some(true);
    for (idx, line) in raw_unit.split_inclusive(|&b| b == b'\n').enumerate() {
        if let Some((delim, strip_tabs)) = pending_heredocs.first() {
            let no_nl = line.strip_suffix(b"\n").unwrap_or(line);
            let clean = no_nl.strip_suffix(b"\r").unwrap_or(no_nl);
            let check = if *strip_tabs {
                let mut s = clean;
                while let Some(rest) = s.strip_prefix(b"\t") {
                    s = rest;
                }
                s
            } else {
                clean
            };
            if check == delim.as_slice() {
                pending_heredocs.remove(0);
            }
            out.extend_from_slice(line);
            continue;
        }
        collect_line_heredocs(line, &mut pending_heredocs);
        match osh_zle::history_expand::expand_bash_history_line_with_opts_mut(
            line,
            &mut state.session.history,
            &cwd,
            hc,
            posix,
        ) {
            Ok(res) => {
                if res.expanded {
                    any_expanded = true;
                    any_print_only |= res.print_only;
                    write_stderr_all(world, res.line.as_bytes());
                    if !res.line.as_bytes().ends_with(b"\n") {
                        write_stderr_all(world, b"\n");
                    }
                }
                out.extend_from_slice(res.line.as_bytes());
            }
            Err(err) => {
                let label = String::from_utf8_lossy(state.sh_diag_label()).into_owned();
                let ln = start_line_num + idx as u32;
                let sep = if state.get_bash_shopt("gnu_errfmt") == Some(true) {
                    ":"
                } else {
                    ": line "
                };
                let msg = format!("{label}{sep}{ln}: {}\n", err.message);
                write_stderr_all(world, msg.as_bytes());
                return Err(());
            }
        }
    }
    if any_expanded {
        Ok(Some((out, any_print_only)))
    } else {
        Ok(None)
    }
}

pub(crate) fn record_bash_unit_source<W: OsWorld>(
    raw_unit: &[u8],
    state: &mut ShellState,
    world: &W,
) {
    if state.core.options.dialect != DialectId::Bash
        || state.get_bash_option("history") != Some(true)
    {
        return;
    }
    let trimmed = raw_unit.trim_ascii();
    if trimmed.is_empty() {
        return;
    }
    let cmdhist = state.get_bash_shopt("cmdhist").unwrap_or(true);
    let lithist = state.get_bash_shopt("lithist").unwrap_or(false);
    let has_heredoc = trimmed.windows(2).any(|w| w == b"<<");
    let mut normalized = if cmdhist && !lithist && !has_heredoc && trimmed.contains(&b'\n') {
        normalize_cmdhist(trimmed)
    } else {
        trimmed.to_vec()
    };
    if has_heredoc && !trimmed.contains(&b')') {
        normalized.push(b'\n');
    }
    let ts = world.realtime_now().0;
    osh_builtins::modules::record_bash_history_entry(&normalized, ts, state);
}

fn collect_line_heredocs(line: &[u8], pending: &mut Vec<(Vec<u8>, bool)>) {
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    while i < line.len() {
        let b = line[i];
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < line.len() {
            i += 2;
            continue;
        }
        if b == b'\'' && !in_double {
            in_single = true;
            i += 1;
            continue;
        }
        if b == b'"' {
            in_double = !in_double;
            i += 1;
            continue;
        }
        if !in_double
            && b == b'<'
            && line.get(i + 1) == Some(&b'<')
            && line.get(i + 2) != Some(&b'<')
        {
            i += 2;
            let strip_tabs = if line.get(i) == Some(&b'-') {
                i += 1;
                true
            } else {
                false
            };
            while i < line.len() && matches!(line[i], b' ' | b'\t') {
                i += 1;
            }
            let mut delim = Vec::new();
            while i < line.len()
                && !matches!(
                    line[i],
                    b' ' | b'\t' | b'\n' | b'\r' | b';' | b'|' | b'&' | b')'
                )
            {
                let c = line[i];
                if matches!(c, b'\'' | b'"') {
                    let q = c;
                    i += 1;
                    while i < line.len() && line[i] != q {
                        delim.push(line[i]);
                        i += 1;
                    }
                    if line.get(i) == Some(&q) {
                        i += 1;
                    }
                } else if c == b'\\' && i + 1 < line.len() {
                    delim.push(line[i + 1]);
                    i += 2;
                } else {
                    delim.push(c);
                    i += 1;
                }
            }
            if !delim.is_empty() {
                pending.push((delim, strip_tabs));
            }
            continue;
        }
        i += 1;
    }
}

fn normalize_cmdhist(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let lines: Vec<&[u8]> = raw.split(|&b| b == b'\n').collect();
    let mut in_single = false;
    let mut in_double = false;
    for (idx, line) in lines.iter().enumerate() {
        let l = line.strip_suffix(b"\r").unwrap_or(line);
        if idx > 0 {
            if in_single || in_double {
                out.push(b'\n');
            } else {
                let prev = out.last().copied();
                if !matches!(prev, Some(b';' | b'&' | b'|' | b'{' | b'('))
                    && !out.ends_with(b"do")
                    && !out.ends_with(b"then")
                    && !out.ends_with(b"else")
                {
                    out.push(b';');
                }
                out.push(b' ');
            }
        }
        out.extend_from_slice(l);
        let mut j = 0usize;
        while j < l.len() {
            let b = l[j];
            if in_single {
                if b == b'\'' {
                    in_single = false;
                }
                j += 1;
                continue;
            }
            if b == b'\\' && j + 1 < l.len() {
                j += 2;
                continue;
            }
            if b == b'\'' && !in_double {
                in_single = true;
            } else if b == b'"' {
                in_double = !in_double;
            }
            j += 1;
        }
    }
    out
}
