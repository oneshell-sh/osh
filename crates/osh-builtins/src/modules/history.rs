//! `fc` and `history` builtins backed by [`osh_state::HistoryStore`].

use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::{HistoryEntry, ShellState};
use osh_sys::{OpenFlags, OsWorld};
use osh_vm::{EvalHost, VmError};

use crate::exec_policy_fs::check_write_path;
use crate::flags::FlagParser;
use crate::modules::datetime::format_epoch_utc;
use crate::util::{get_var_scalar, parse_int_arg, write_all_fd, write_builtin_stderr};

/// `history [-nrdfEi] [first [last]]` (Zsh alias for `fc -l`)
pub(crate) fn builtin_history<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if state.core.options.dialect == osh_core::DialectId::Bash {
        return super::bash_history::builtin_history_bash(args, state, world);
    }
    run_fc(args, true, state, world, host)
}

/// `fc [-lnrRWApP] [-m pat] [first [last]]`
pub(crate) fn builtin_fc<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if state.core.options.dialect == osh_core::DialectId::Bash {
        return super::bash_fc::builtin_fc_bash(args, state, world, host);
    }
    run_fc(args, false, state, world, host)
}

fn run_fc<W: OsWorld>(
    args: &[SmallBytes],
    default_list: bool,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    state.session.histfile.ensure_started_if_interactive(
        &state.core,
        &mut state.session.history,
        world,
    );
    let mut list_mode = default_list;
    let mut no_numbers = false;
    let mut reverse = false;
    let mut show_time: Option<&'static [u8]> = None;
    let mut read_file = false;
    let mut write_file = false;
    let mut append_file = false;
    let mut push_local = false;
    let mut pop_local = false;
    let mut match_pat: Option<SmallBytes> = None;
    let mut fp = FlagParser::new(args).skip_dash_digit();
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'l' => list_mode = true,
            b'n' => no_numbers = true,
            b'r' => reverse = true,
            b'd' => show_time = Some(b"%H:%M"),
            b'f' => show_time = Some(b"%m/%d/%Y %H:%M"),
            b'E' => show_time = Some(b"%d.%m.%Y %H:%M"),
            b'i' => show_time = Some(b"%Y-%m-%d %H:%M"),
            b'R' => read_file = true,
            b'W' => write_file = true,
            b'A' => append_file = true,
            b'p' => push_local = true,
            b'P' => pop_local = true,
            b'D' | b'I' | b'L' | b'a' | b's' => {}
            b'm' => match_pat = fp.take_arg().map(SmallBytes::from_slice),
            b'e' | b't' => {
                let _ = fp.take_arg();
            }
            _ => return Ok(fp.bad_option(state, world, "fc", c)),
        }
    }

    let rest = fp.rest();
    if pop_local {
        return Ok(ExitStatus::SUCCESS);
    }
    if push_local {
        let histsize = if let Some(raw) = rest.get(1) {
            let Some(n) = parse_int_arg(raw.as_bytes()) else {
                write_builtin_stderr(state, world, "fc", "HISTSIZE must be an integer");
                return Ok(ExitStatus::FAILURE);
            };
            Some(n)
        } else {
            None
        };
        if let Some(raw) = rest.get(2)
            && parse_int_arg(raw.as_bytes()).is_none()
        {
            write_builtin_stderr(state, world, "fc", "SAVEHIST must be an integer");
            return Ok(ExitStatus::FAILURE);
        }
        state.session.history.reset_local();
        if let Some(n) = histsize
            && n > 0
        {
            state.session.history.set_max_entries(n as usize);
        }
        if let Some(file) = rest.first()
            && histsize.is_none_or(|n| n > 0)
        {
            let _ = load_history_file(file.as_bytes(), state, world, host);
        }
        return Ok(ExitStatus::SUCCESS);
    }
    if read_file {
        let path = resolve_histfile(rest.first(), state);
        return load_history_file(path.as_bytes(), state, world, host);
    }
    if write_file || append_file {
        let path = resolve_histfile(rest.first(), state);
        return save_history_file(path.as_bytes(), append_file, state, world, host);
    }

    if !list_mode && rest.is_empty() {
        return Ok(ExitStatus::SUCCESS);
    }

    let entries = state.session.history.entries();
    if entries.is_empty() {
        if let Some(first) = rest.first() {
            let msg = if parse_int_arg(first.as_bytes()).is_some() {
                format!(
                    "no such event: {}",
                    String::from_utf8_lossy(first.as_bytes())
                )
            } else {
                format!(
                    "event not found: {}",
                    String::from_utf8_lossy(first.as_bytes())
                )
            };
            write_builtin_stderr(state, world, "fc", &msg);
            return Ok(ExitStatus::FAILURE);
        }
        return Ok(ExitStatus::SUCCESS);
    }

    let (start_idx, end_idx) = match resolve_history_range(entries, rest.first(), rest.get(1)) {
        Ok(range) => range,
        Err(msg) => {
            write_builtin_stderr(state, world, "fc", &msg);
            return Ok(ExitStatus::FAILURE);
        }
    };
    let compiled_pat = match_pat
        .as_ref()
        .map(|p| compile_pattern_bytes(p.as_bytes(), PatternOpts::of(&state.syntax_view(), false)));

    let mut slice: Vec<&HistoryEntry> = entries[start_idx..=end_idx].iter().collect();
    if reverse {
        slice.reverse();
    }

    let mut out = Vec::new();
    for entry in slice {
        if let Some(ref pat) = compiled_pat
            && !pat.is_match(entry.command.as_bytes())
        {
            continue;
        }
        if !no_numbers {
            out.extend_from_slice(format!("{:>5}  ", entry.id).as_bytes());
        }
        if let Some(fmt) = show_time {
            let ts = format_epoch_utc(fmt, entry.timestamp);
            out.extend_from_slice(ts.as_bytes());
            out.extend_from_slice(b"  ");
        }
        for &b in entry.command.as_bytes() {
            if b == b'\n' {
                out.extend_from_slice(b"\\n");
            } else {
                out.push(b);
            }
        }
        out.push(b'\n');
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(ExitStatus::SUCCESS)
}

fn resolve_histfile(arg: Option<&SmallBytes>, state: &ShellState) -> SmallBytes {
    arg.cloned()
        .or_else(|| get_var_scalar(state, b"HISTFILE"))
        .unwrap_or_else(|| SmallBytes::from(".zsh_history"))
}

fn load_history_file<W: OsWorld>(
    path: &[u8],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let Ok(nfb) = NulFreeBytes::new(path) else {
        write_builtin_stderr(state, world, "fc", "invalid history file path");
        return Ok(ExitStatus::FAILURE);
    };
    let fd = match world.open_fd(&nfb, OpenFlags::READ_ONLY, 0) {
        Ok(fd) => fd,
        Err(err) => {
            write_builtin_stderr(state, world, "fc", &err.to_string());
            return Ok(ExitStatus::FAILURE);
        }
    };
    let file_id = world.fstat_fd(fd).ok().map(|m| (m.dev, m.ino));
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    let mut read_ok = true;
    loop {
        match world.read_fd(fd, &mut buf) {
            Ok(0) => break,
            Ok(n) => data.extend_from_slice(&buf[..n]),
            Err(err) if err.is_interrupted() => continue,
            Err(_) => {
                read_ok = false;
                break;
            }
        }
    }
    let _ = world.close_fd(fd);
    let _ = state.session.history.load_from_bytes(&data);
    if read_ok {
        state.session.histfile.clear_unreadable(file_id, path);
    }
    Ok(ExitStatus::SUCCESS)
}

fn save_history_file<W: OsWorld>(
    path: &[u8],
    append: bool,
    state: &mut ShellState,
    world: &mut W,
    _host: &dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if let Err(st) = check_write_path(state, world, "fc", path) {
        return Ok(st);
    }
    let Ok(nfb) = NulFreeBytes::new(path) else {
        write_builtin_stderr(state, world, "fc", "invalid history file path");
        return Ok(ExitStatus::FAILURE);
    };
    let flags = if append {
        OpenFlags::WRITE_APPEND
    } else {
        OpenFlags::WRITE_CREATE
    };
    let fd = match world.open_fd(&nfb, flags, 0o600) {
        Ok(fd) => fd,
        Err(err) => {
            write_builtin_stderr(state, world, "fc", &err.to_string());
            return Ok(ExitStatus::FAILURE);
        }
    };
    if !append {
        let file_id = match world.fstat_fd(fd) {
            Ok(m) => Some((m.dev, m.ino)),
            Err(err) => {
                let _ = world.close_fd(fd);
                write_builtin_stderr(state, world, "fc", &err.to_string());
                return Ok(ExitStatus::FAILURE);
            }
        };
        if state.session.histfile.is_write_protected(file_id, path) {
            let _ = world.close_fd(fd);
            write_builtin_stderr(
                state,
                world,
                "fc",
                "refusing to overwrite unreadable history file",
            );
            return Ok(ExitStatus::FAILURE);
        }
        if let Err(err) = world.ftruncate_fd(fd, 0) {
            let _ = world.close_fd(fd);
            write_builtin_stderr(state, world, "fc", &err.to_string());
            return Ok(ExitStatus::FAILURE);
        }
    }
    let extended = state.get_zsh_option("extendedhistory") == Some(true);
    let entries = state.session.history.entries();
    let slice = match get_var_scalar(state, b"SAVEHIST").and_then(|v| parse_int_arg(v.as_bytes())) {
        Some(n) if n > 0 => {
            let cap = n as usize;
            &entries[entries.len().saturating_sub(cap)..]
        }
        _ => entries,
    };
    let mut data = Vec::new();
    for entry in slice {
        osh_state::HistoryStore::format_entry_for_file(entry, extended, &mut data);
    }
    let res = write_all_fd(world, fd, &data);
    let _ = world.close_fd(fd);
    if let Err(err) = res {
        write_builtin_stderr(state, world, "fc", &err.to_string());
        return Ok(ExitStatus::FAILURE);
    }
    Ok(ExitStatus::SUCCESS)
}

fn resolve_history_range(
    entries: &[HistoryEntry],
    first: Option<&SmallBytes>,
    last: Option<&SmallBytes>,
) -> Result<(usize, usize), String> {
    let len = entries.len();
    let resolve_one = |arg: &SmallBytes| -> Result<usize, String> {
        if let Some(n) = parse_int_arg(arg.as_bytes()) {
            if n < 0 {
                let back = n.unsigned_abs() as usize;
                return Ok(len.saturating_sub(back));
            }
            if n == 0 {
                return Ok(0);
            }
            let target_id = n as u64;
            Ok(match entries.binary_search_by_key(&target_id, |e| e.id) {
                Ok(i) | Err(i) => i.min(len - 1),
            })
        } else {
            entries
                .iter()
                .rposition(|e| e.command.as_bytes().starts_with(arg.as_bytes()))
                .ok_or_else(|| {
                    format!(
                        "event not found: {}",
                        String::from_utf8_lossy(arg.as_bytes())
                    )
                })
        }
    };

    let start = match first {
        Some(f) => resolve_one(f)?,
        None => len.saturating_sub(16),
    };
    let end = match last {
        Some(l) => resolve_one(l)?,
        None => len - 1,
    };
    Ok(if start <= end {
        (start, end)
    } else {
        (end, start)
    })
}

/// Zsh `r [old=new ...] [event]` — re-executes a history event with optional substitution.
pub(crate) fn builtin_r<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    state.session.histfile.ensure_started_if_interactive(
        &state.core,
        &mut state.session.history,
        world,
    );
    let mut repls: Vec<(&[u8], &[u8])> = Vec::new();
    let mut event_arg: Option<&SmallBytes> = None;
    for arg in args {
        let bytes = arg.as_bytes();
        if event_arg.is_none()
            && let Some(eq) = bytes.iter().position(|&b| b == b'=')
            && eq > 0
        {
            repls.push((&bytes[..eq], &bytes[eq + 1..]));
        } else if event_arg.is_none() {
            event_arg = Some(arg);
        } else {
            break;
        }
    }

    let entries = state.session.history.entries();
    let idx = if let Some(ev) = event_arg {
        if entries.is_empty() {
            let msg = if parse_int_arg(ev.as_bytes()).is_some() {
                format!("no such event: {}", String::from_utf8_lossy(ev.as_bytes()))
            } else {
                format!(
                    "event not found: {}",
                    String::from_utf8_lossy(ev.as_bytes())
                )
            };
            write_builtin_stderr(state, world, "fc", &msg);
            return Ok(ExitStatus::FAILURE);
        }
        match resolve_history_range(entries, Some(ev), Some(ev)) {
            Ok((start, _)) => start,
            Err(msg) => {
                write_builtin_stderr(state, world, "fc", &msg);
                return Ok(ExitStatus::FAILURE);
            }
        }
    } else if let Some(last) = entries.len().checked_sub(1) {
        last
    } else {
        write_builtin_stderr(state, world, "fc", "no such event: 0");
        return Ok(ExitStatus::FAILURE);
    };

    let mut cmd = entries[idx].command.as_bytes().to_vec();
    for (old, new) in repls {
        if let Some(pos) = cmd.windows(old.len()).position(|w| w == old) {
            let mut next = Vec::with_capacity(cmd.len() - old.len() + new.len());
            next.extend_from_slice(&cmd[..pos]);
            next.extend_from_slice(new);
            next.extend_from_slice(&cmd[pos + old.len()..]);
            cmd = next;
        }
    }

    let mut echoed = cmd.clone();
    echoed.push(b'\n');
    write_all_fd(world, Fd::STDERR, &echoed)?;
    host.eval_bytes(state, world, DialectId::Zsh, &cmd)
}
