//! Bash 5.x `history` and `fc` builtins plus `HISTCONTROL`/`HISTIGNORE`/`HISTSIZE` recording.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use osh_core::{ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::{HistoryEntry, HistoryStore, ShellState};
use osh_sys::{OpenFlags, OsWorld};
use osh_vm::VmError;

use crate::exec_policy_fs::check_write_path;
use crate::flags::FlagParser;
use crate::modules::datetime::format_epoch_utc;
use crate::usage::report_usage;
use crate::util::{get_var_scalar, parse_int_arg, write_all_fd, write_builtin_stderr};

type BashHistExpander =
    fn(&[u8], &mut HistoryStore, &Path, [u8; 3]) -> Result<(SmallBytes, bool, bool), String>;

static BASH_HIST_EXPANDER: OnceLock<BashHistExpander> = OnceLock::new();

/// Registers the `osh-zle` Bash history expansion hook for `history -p`.
pub fn register_bash_hist_expander(f: BashHistExpander) {
    let _ = BASH_HIST_EXPANDER.set(f);
}

pub fn bash_histchars(state: &ShellState) -> [u8; 3] {
    let raw = get_var_scalar(state, b"histchars");
    let b = raw.as_ref().map_or(b"".as_slice(), SmallBytes::as_bytes);
    let mut out = *b"!^#";
    if let Some(&c0) = b.first() {
        out[0] = c0;
        out[1] = b.get(1).copied().unwrap_or(0);
        out[2] = b.get(2).copied().unwrap_or(0);
    }
    out
}

pub(crate) fn apply_bash_histsize(state: &mut ShellState) {
    if let Some(raw) = get_var_scalar(state, b"HISTSIZE") {
        if let Some(n) = parse_int_arg(raw.as_bytes()) {
            if n <= 0 {
                state.session.history.clear();
                state.session.history.set_max_entries(1);
                state.session.history.clear();
            } else {
                state.session.history.set_max_entries(n as usize);
            }
        } else {
            state.session.history.set_max_entries(0);
        }
    } else {
        state.session.history.set_max_entries(0);
    }
}

pub(crate) fn should_record_bash_history(cmd: &[u8], state: &mut ShellState) -> bool {
    if cmd.is_empty() {
        return false;
    }
    if let Some(raw) = get_var_scalar(state, b"HISTSIZE")
        && parse_int_arg(raw.as_bytes()).is_some_and(|n| n <= 0)
    {
        return false;
    }
    let hc = get_var_scalar(state, b"HISTCONTROL").unwrap_or_default();
    let mut ignorespace = false;
    let mut ignoredups = false;
    let mut erasedups = false;
    for tok in hc.as_bytes().split(|&b| b == b':') {
        match tok {
            b"ignorespace" => ignorespace = true,
            b"ignoredups" => ignoredups = true,
            b"ignoreboth" => {
                ignorespace = true;
                ignoredups = true;
            }
            b"erasedups" => erasedups = true,
            _ => {}
        }
    }
    if ignorespace && cmd.starts_with(b" ") {
        return false;
    }
    if ignoredups
        && state
            .session
            .history
            .entries()
            .last()
            .is_some_and(|e| e.command.as_bytes() == cmd)
    {
        return false;
    }
    if let Some(hi) = get_var_scalar(state, b"HISTIGNORE") {
        let prev = state
            .session
            .history
            .entries()
            .last()
            .map(|e| e.command.as_bytes());
        let opts = PatternOpts::of(&state.syntax_view(), false);
        for pat in hi.as_bytes().split(|&b| b == b':') {
            if pat.is_empty() {
                continue;
            }
            if pat == b"&" {
                if prev.is_some_and(|p| p == cmd) {
                    return false;
                }
                continue;
            }
            if compile_pattern_bytes(pat, opts).is_match(cmd) {
                return false;
            }
        }
    }
    if erasedups
        && state
            .session
            .history
            .entries()
            .iter()
            .any(|e| e.command.as_bytes() == cmd)
    {
        let kept: Vec<HistoryEntry> = state
            .session
            .history
            .entries()
            .iter()
            .filter(|e| e.command.as_bytes() != cmd)
            .cloned()
            .collect();
        state.session.history.reset_local();
        for e in kept {
            state.session.history.push(e.timestamp, e.command);
        }
    }
    true
}

pub fn record_bash_history_entry(cmd: &[u8], ts: i64, state: &mut ShellState) {
    apply_bash_histsize(state);
    if should_record_bash_history(cmd, state) {
        state.session.history.push(ts, SmallBytes::from_slice(cmd));
    }
}

pub fn load_bash_histfile_bytes<W: OsWorld>(path: &[u8], world: &mut W) -> Result<Vec<u8>, String> {
    let nfb = NulFreeBytes::new(path).map_err(|_| "invalid history file path".to_owned())?;
    let fd = world
        .open_fd(&nfb, OpenFlags::READ_ONLY, 0)
        .map_err(|e| e.to_string())?;
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match world.read_fd(fd, &mut buf) {
            Ok(0) => break,
            Ok(n) => data.extend_from_slice(&buf[..n]),
            Err(e) if e.is_interrupted() => continue,
            Err(_) => break,
        }
    }
    let _ = world.close_fd(fd);
    Ok(data)
}

pub(crate) fn append_bash_histfile_entries<W: OsWorld>(
    path: &[u8],
    entries: &[HistoryEntry],
    append: bool,
    with_ts: bool,
    world: &mut W,
) -> Result<(), String> {
    let nfb = NulFreeBytes::new(path).map_err(|_| "invalid history file path".to_owned())?;
    let flags = if append {
        OpenFlags::WRITE_APPEND
    } else {
        OpenFlags::WRITE_CREATE
    };
    let fd = world
        .open_fd(&nfb, flags, 0o600)
        .map_err(|e| e.to_string())?;
    if !append && let Err(e) = world.ftruncate_fd(fd, 0) {
        let _ = world.close_fd(fd);
        return Err(e.to_string());
    }
    let mut data = Vec::new();
    for e in entries {
        if with_ts {
            data.extend_from_slice(format!("#{}\n", e.timestamp).as_bytes());
        }
        data.extend_from_slice(e.command.as_bytes());
        data.push(b'\n');
    }
    let res = write_all_fd(world, fd, &data);
    let _ = world.close_fd(fd);
    res.map_err(|e| e.to_string())
}

fn resolve_bash_histfile(arg: Option<&SmallBytes>, state: &ShellState) -> Option<SmallBytes> {
    arg.cloned()
        .or_else(|| get_var_scalar(state, b"HISTFILE").filter(|v| !v.is_empty()))
}

pub(crate) fn builtin_history_bash<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut clear = false;
    let mut delete_spec: Option<SmallBytes> = None;
    let mut mode: Option<u8> = None;
    let mut expand_print = false;
    let mut store_literal = false;

    let mut fp = FlagParser::new(args).skip_dash_digit();
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'c' => clear = true,
            b'd' => match fp.take_arg_or_err(state, world, "history", b'd') {
                Ok(d) => delete_spec = Some(SmallBytes::from_slice(d)),
                Err(st) => return Ok(st),
            },
            b'a' | b'n' | b'r' | b'w' => {
                if mode.is_some_and(|prev| prev != c) {
                    write_builtin_stderr(
                        state,
                        world,
                        "history",
                        "cannot use more than one of -anrw",
                    );
                    return Ok(ExitStatus::FAILURE);
                }
                mode = Some(c);
            }
            b'p' => expand_print = true,
            b's' => store_literal = true,
            _ => return Ok(fp.bad_option(state, world, "history", c)),
        }
    }

    if clear {
        state.session.history.reset_local();
        state.set_bash_hist_cursor(0);
        return Ok(ExitStatus::SUCCESS);
    }

    if let Some(ref spec) = delete_spec {
        return delete_history_entry(spec.as_bytes(), state, world);
    }

    let rest = fp.rest();
    if expand_print {
        let cwd = world.getcwd().map_or_else(
            |_| PathBuf::from("/"),
            |c| PathBuf::from(String::from_utf8_lossy(c.as_bytes()).into_owned()),
        );
        let hc = bash_histchars(state);
        for arg in rest {
            let res = if let Some(expander) = BASH_HIST_EXPANDER.get() {
                expander(arg.as_bytes(), &mut state.session.history, &cwd, hc)
            } else {
                Ok((arg.clone(), false, false))
            };
            match res {
                Ok((out, _, _)) => {
                    let mut line = out.as_bytes().to_vec();
                    line.push(b'\n');
                    write_all_fd(world, Fd::STDOUT, &line)?;
                }
                Err(msg) => {
                    write_builtin_stderr(state, world, "history", &msg);
                    return Ok(ExitStatus::FAILURE);
                }
            }
        }
        return Ok(ExitStatus::SUCCESS);
    }

    if store_literal {
        if !rest.is_empty() {
            let mut joined = Vec::new();
            for (i, a) in rest.iter().enumerate() {
                if i > 0 {
                    joined.push(b' ');
                }
                joined.extend_from_slice(a.as_bytes());
            }
            let ts = world.realtime_now().0;
            record_bash_history_entry(&joined, ts, state);
        }
        return Ok(ExitStatus::SUCCESS);
    }

    if let Some(m) = mode {
        let Some(path) = resolve_bash_histfile(rest.first(), state) else {
            return Ok(ExitStatus::SUCCESS);
        };
        let total = state.session.history.entries().len();
        match m {
            b'r' => {
                if let Ok(bytes) = load_bash_histfile_bytes(path.as_bytes(), world) {
                    let parsed = parse_bash_histfile_entries(&bytes);
                    for (ts, cmd) in parsed {
                        state.session.history.push(ts, SmallBytes::from(cmd));
                    }
                    state.set_bash_hist_cursor(state.session.history.entries().len());
                }
            }
            b'n' => {
                if let Ok(bytes) = load_bash_histfile_bytes(path.as_bytes(), world) {
                    let cur = state.bash_hist_cursor();
                    let parsed = parse_bash_histfile_entries(&bytes);
                    for (ts, cmd) in parsed.into_iter().skip(cur) {
                        state.session.history.push(ts, SmallBytes::from(cmd));
                    }
                    state.set_bash_hist_cursor(state.session.history.entries().len());
                }
            }
            b'a' | b'w' => {
                if state.core.options.get(osh_core::OptId::Restricted) {
                    write_builtin_stderr(
                        state,
                        world,
                        "history",
                        &format!("{}: restricted", String::from_utf8_lossy(path.as_bytes())),
                    );
                    return Ok(ExitStatus::FAILURE);
                }
                if let Err(st) = check_write_path(state, world, "history", path.as_bytes()) {
                    return Ok(st);
                }
                let (slice, append) = if m == b'a' {
                    let cur = state.bash_hist_cursor().min(total);
                    (&state.session.history.entries()[cur..], true)
                } else {
                    (state.session.history.entries(), false)
                };
                let with_ts = get_var_scalar(state, b"HISTTIMEFORMAT").is_some();
                if let Err(err) =
                    append_bash_histfile_entries(path.as_bytes(), slice, append, with_ts, world)
                {
                    write_builtin_stderr(state, world, "history", &err);
                    return Ok(ExitStatus::FAILURE);
                }
                state.set_bash_hist_cursor(total);
            }
            _ => {}
        }
        return Ok(ExitStatus::SUCCESS);
    }

    let entries = state.session.history.entries();
    let count = if rest.len() > 1 {
        write_builtin_stderr(state, world, "history", "too many arguments");
        return Ok(ExitStatus::MISUSE);
    } else if let Some(raw) = rest.first() {
        let Some(n) = parse_int_arg(raw.as_bytes()) else {
            let s = String::from_utf8_lossy(raw.as_bytes());
            write_builtin_stderr(
                state,
                world,
                "history",
                &format!("{s}: numeric argument required"),
            );
            return Ok(ExitStatus::MISUSE);
        };
        if n < 0 {
            let s = String::from_utf8_lossy(raw.as_bytes());
            write_builtin_stderr(state, world, "history", &format!("{s}: invalid option"));
            return Ok(report_usage("history", state, world));
        }
        (n as usize).min(entries.len())
    } else {
        entries.len()
    };

    let tfmt = get_var_scalar(state, b"HISTTIMEFORMAT");
    let tz = get_var_scalar(state, b"TZ");
    let lc_time = [b"LC_ALL".as_slice(), b"LC_TIME", b"LANG"]
        .into_iter()
        .find_map(|name| get_var_scalar(state, name).filter(|v| !v.is_empty()));
    let start = entries.len().saturating_sub(count);
    let mut out = Vec::new();
    for entry in &entries[start..] {
        out.extend_from_slice(format!("{:>5}  ", entry.id).as_bytes());
        if let Some(ref fmt) = tfmt
            && !fmt.is_empty()
        {
            let formatted = osh_sys::format_strftime_with_tz(
                fmt.as_bytes(),
                entry.timestamp,
                tz.as_ref().map(SmallBytes::as_bytes),
                lc_time.as_ref().map(SmallBytes::as_bytes),
            );
            if let Some(bytes) = formatted {
                out.extend_from_slice(&bytes);
            } else {
                out.extend_from_slice(format_epoch_utc(fmt.as_bytes(), entry.timestamp).as_bytes());
            }
        }
        out.extend_from_slice(entry.command.as_bytes());
        out.push(b'\n');
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(ExitStatus::SUCCESS)
}

pub fn load_bash_histfile_on_startup<W: OsWorld>(state: &mut ShellState, world: &mut W) {
    if !state.core.options.dialect.caps().bash_ext {
        return;
    }
    apply_bash_histsize(state);
    if state.get_bash_option("history") != Some(true) {
        return;
    }
    let Some(path) = resolve_bash_histfile(None, state) else {
        return;
    };
    if let Ok(bytes) = load_bash_histfile_bytes(path.as_bytes(), world) {
        let parsed = parse_bash_histfile_entries(&bytes);
        for (ts, cmd) in parsed {
            state.session.history.push(ts, SmallBytes::from(cmd));
        }
        state.set_bash_hist_cursor(state.session.history.entries().len());
    }
}

pub fn save_bash_histfile_on_exit<W: OsWorld>(state: &ShellState, world: &mut W) {
    if !state.core.options.dialect.caps().bash_ext {
        return;
    }
    let Some(path) = get_var_scalar(state, b"HISTFILE").filter(|v| !v.is_empty()) else {
        return;
    };
    let entries = state.session.history.entries();
    let histappend = state.get_bash_shopt("histappend") == Some(true);
    let base = if histappend {
        let cur = state.bash_hist_cursor().min(entries.len());
        &entries[cur..]
    } else {
        entries
    };
    let slice = match get_var_scalar(state, b"HISTFILESIZE") {
        Some(raw) => match parse_int_arg(raw.as_bytes()) {
            Some(n) if n <= 0 => &base[base.len()..],
            Some(n) => &base[base.len().saturating_sub(n as usize)..],
            None => base,
        },
        None => base,
    };
    if histappend && slice.is_empty() {
        return;
    }
    let with_ts = get_var_scalar(state, b"HISTTIMEFORMAT").is_some();
    let _ = append_bash_histfile_entries(path.as_bytes(), slice, histappend, with_ts, world);
}

fn parse_bash_histfile_entries(bytes: &[u8]) -> Vec<(i64, Vec<u8>)> {
    let mut out = Vec::new();
    let has_ts = bytes
        .split(|&b| b == b'\n')
        .any(|l| parse_bash_ts_line(l.strip_suffix(b"\r").unwrap_or(l)).is_some());
    if !has_ts {
        for raw in bytes.split(|&b| b == b'\n') {
            let clean = raw.strip_suffix(b"\r").unwrap_or(raw);
            if !clean.is_empty() {
                out.push((0, clean.to_vec()));
            }
        }
        return out;
    }
    let mut cur_ts: Option<i64> = None;
    let mut cur_buf: Vec<u8> = Vec::new();
    let flush = |ts: i64, buf: &mut Vec<u8>, out: &mut Vec<(i64, Vec<u8>)>| {
        if let Some(end) = buf.iter().rposition(|&b| b == b'\n') {
            let mut s = buf.as_slice();
            while let Some(nl) = s.iter().position(|&b| b == b'\n') {
                if s[..nl]
                    .iter()
                    .all(|&b| b == b' ' || b == b'\t' || b == b'\r')
                {
                    s = &s[nl + 1..];
                } else {
                    break;
                }
            }
            let _ = end;
            if let Some(trimmed) = s.strip_suffix(b"\n") {
                out.push((ts, trimmed.to_vec()));
            } else if !s.is_empty() {
                out.push((ts, s.to_vec()));
            }
        } else if !buf.is_empty() {
            out.push((ts, buf.clone()));
        }
        buf.clear();
    };
    for raw in bytes.split_inclusive(|&b| b == b'\n') {
        let no_nl = raw.strip_suffix(b"\n").unwrap_or(raw);
        let clean = no_nl.strip_suffix(b"\r").unwrap_or(no_nl);
        if let Some(ts) = parse_bash_ts_line(clean) {
            if let Some(prev_ts) = cur_ts {
                flush(prev_ts, &mut cur_buf, &mut out);
            }
            cur_ts = Some(ts);
            continue;
        }
        if cur_ts.is_some() {
            if cur_buf.is_empty() && clean.is_empty() {
                continue;
            }
            cur_buf.extend_from_slice(raw);
        } else if !clean.is_empty() {
            out.push((0, clean.to_vec()));
        }
    }
    if let Some(prev_ts) = cur_ts {
        flush(prev_ts, &mut cur_buf, &mut out);
    }
    out
}

fn parse_bash_ts_line(line: &[u8]) -> Option<i64> {
    let digits = line.strip_prefix(b"#")?;
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(digits).ok()?.parse::<i64>().ok()
}

pub(crate) fn rebuild_history_preserving_base(
    base_id: u64,
    kept: Vec<HistoryEntry>,
    state: &mut ShellState,
) {
    state.session.history.reset_local();
    if base_id > 1 && !kept.is_empty() {
        let dummy_count = (base_id - 1) as usize;
        let target_len = kept.len();
        state.session.history.set_max_entries(0);
        for _ in 0..dummy_count {
            state.session.history.push(0, SmallBytes::empty());
        }
        for e in kept {
            state.session.history.push(e.timestamp, e.command);
        }
        state.session.history.set_max_entries(target_len);
    } else {
        for e in kept {
            state.session.history.push(e.timestamp, e.command);
        }
    }
    apply_bash_histsize(state);
}

fn delete_history_entry<W: OsWorld>(
    spec: &[u8],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let entries = state.session.history.entries();
    if entries.is_empty() {
        let s = String::from_utf8_lossy(spec);
        write_builtin_stderr(
            state,
            world,
            "history",
            &format!("{s}: history position out of range"),
        );
        return Ok(ExitStatus::FAILURE);
    }
    let len = entries.len();
    let base_id = entries[0].id;
    let resolve_pos = |part: &[u8]| -> Option<usize> {
        let n = parse_int_arg(part)?;
        if n < 0 {
            let back = n.unsigned_abs() as usize;
            (back > 0 && back <= len).then(|| len - back)
        } else {
            let target = n as u64;
            entries.binary_search_by_key(&target, |e| e.id).ok()
        }
    };
    if let Some((start_s, end_s)) = split_hist_range(spec) {
        let Some(s_idx) = resolve_pos(start_s) else {
            let err_tok = if is_decimal_int(start_s) {
                start_s
            } else {
                spec
            };
            let s = String::from_utf8_lossy(err_tok);
            write_builtin_stderr(
                state,
                world,
                "history",
                &format!("{s}: history position out of range"),
            );
            return Ok(ExitStatus::FAILURE);
        };
        let Some(e_idx) = resolve_pos(end_s) else {
            let err_tok = if is_decimal_int(end_s) { end_s } else { spec };
            let s = String::from_utf8_lossy(err_tok);
            write_builtin_stderr(
                state,
                world,
                "history",
                &format!("{s}: history position out of range"),
            );
            return Ok(ExitStatus::FAILURE);
        };
        if s_idx > e_idx {
            let s = String::from_utf8_lossy(spec);
            write_builtin_stderr(
                state,
                world,
                "history",
                &format!("{s}: history position out of range"),
            );
            return Ok(ExitStatus::FAILURE);
        }
        let mut kept: Vec<HistoryEntry> = entries.to_vec();
        kept.drain(s_idx..=e_idx);
        rebuild_history_preserving_base(base_id, kept, state);
        return Ok(ExitStatus::SUCCESS);
    }
    let Some(_n) = parse_int_arg(spec) else {
        let s = String::from_utf8_lossy(spec);
        write_builtin_stderr(state, world, "history", &format!("{s}: invalid number"));
        return Ok(ExitStatus::FAILURE);
    };
    let Some(idx) = resolve_pos(spec) else {
        let s = String::from_utf8_lossy(spec);
        write_builtin_stderr(
            state,
            world,
            "history",
            &format!("{s}: history position out of range"),
        );
        return Ok(ExitStatus::FAILURE);
    };
    let mut kept: Vec<HistoryEntry> = entries.to_vec();
    kept.remove(idx);
    rebuild_history_preserving_base(base_id, kept, state);
    Ok(ExitStatus::SUCCESS)
}

fn is_decimal_int(b: &[u8]) -> bool {
    let digits = b.strip_prefix(b"-").unwrap_or(b);
    !digits.is_empty() && digits.iter().all(u8::is_ascii_digit)
}

fn split_hist_range(spec: &[u8]) -> Option<(&[u8], &[u8])> {
    let start = usize::from(spec.starts_with(b"-"));
    let dash = spec[start..].iter().position(|&b| b == b'-')? + start;
    if dash == 0 || dash + 1 >= spec.len() {
        return None;
    }
    Some((&spec[..dash], &spec[dash + 1..]))
}
