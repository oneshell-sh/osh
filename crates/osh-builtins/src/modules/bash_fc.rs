//! Bash 5.x `fc` builtin (`fc [-e ename] [-lnr] [first] [last]` / `fc -s [pat=rep] [cmd]`).

use std::sync::atomic::{AtomicU64, Ordering};

use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, OptId, SmallBytes};
use osh_state::{HistoryEntry, ShellState};
use osh_sys::{OpenFlags, OsWorld};
use osh_vm::{EvalHost, VmError};

use crate::exec_policy_fs::check_write_path;
use crate::flags::FlagParser;
use crate::modules::bash_history::{rebuild_history_preserving_base, record_bash_history_entry};
use crate::util::{get_var_scalar, parse_int_arg, write_all_fd, write_builtin_stderr};

pub(crate) fn builtin_fc_bash<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut list_mode = false;
    let mut no_numbers = false;
    let mut reverse = false;
    let mut subst_mode = false;
    let mut editor: Option<SmallBytes> = None;
    let mut fp = FlagParser::new(args).skip_dash_digit();
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'l' => list_mode = true,
            b'n' => no_numbers = true,
            b'r' => reverse = true,
            b's' => subst_mode = true,
            b'e' => match fp.take_arg_or_err(state, world, "fc", b'e') {
                Ok(e) => editor = Some(SmallBytes::from_slice(e)),
                Err(st) => return Ok(st),
            },
            _ => return Ok(fp.bad_option(state, world, "fc", c)),
        }
    }
    if !list_mode
        && !subst_mode
        && editor.as_ref().is_some_and(|e| e.as_bytes() != b"-")
        && state.core.options.get(OptId::Restricted)
    {
        write_builtin_stderr(state, world, "fc", "restricted");
        return Ok(ExitStatus::FAILURE);
    }
    let rest = fp.rest();
    let has_trailing_entry =
        !state.session.history.is_empty() && state.get_bash_option("history") == Some(true);
    let last_is_fc = has_trailing_entry
        && state.session.history.entries().last().is_some_and(|e| {
            let cmd = e.command.as_bytes().trim_ascii_start();
            let first = cmd
                .split(|&b| b == b' ' || b == b'\t')
                .next()
                .unwrap_or(b"");
            first == b"fc"
                || state.core.interner.lookup(first).is_some_and(|sym| {
                    state
                        .core
                        .aliases
                        .get_normal(sym)
                        .is_some_and(|v| v.as_bytes().trim_ascii_start().starts_with(b"fc"))
                })
        });
    let last_is_fc_ctx = last_is_fc
        || (has_trailing_entry
            && state
                .session
                .history
                .entries()
                .last()
                .is_some_and(|e| e.command.as_bytes().windows(4).any(|w| w == b"$(fc")));

    if subst_mode {
        let avail_len = state
            .session
            .history
            .entries()
            .len()
            .saturating_sub(usize::from(last_is_fc));
        let entries = &state.session.history.entries()[..avail_len];
        let mut repls: Vec<(&[u8], &[u8])> = Vec::new();
        let mut pat_arg: Option<&[u8]> = None;
        for a in rest {
            let b = a.as_bytes();
            if pat_arg.is_none()
                && let Some(eq) = b.iter().position(|&c| c == b'=')
            {
                repls.push((&b[..eq], &b[eq + 1..]));
            } else if pat_arg.is_none() {
                pat_arg = Some(b);
            }
        }
        let target = match pat_arg {
            None => entries.last().map(|e| e.command.as_bytes().to_vec()),
            Some(p) => {
                if p == b"-0" {
                    None
                } else if let Some(n) = parse_int_arg(p) {
                    resolve_fc_idx(entries, n)
                        .and_then(|i| entries.get(i))
                        .map(|e| e.command.as_bytes().to_vec())
                } else {
                    entries
                        .iter()
                        .rev()
                        .find(|e| e.command.as_bytes().starts_with(p))
                        .map(|e| e.command.as_bytes().to_vec())
                }
            }
        };
        let Some(mut cmd) = target else {
            write_builtin_stderr(state, world, "fc", "no command found");
            return Ok(ExitStatus::FAILURE);
        };
        if last_is_fc {
            let base_id = state.session.history.entries()[0].id;
            let mut kept = state.session.history.entries().to_vec();
            kept.pop();
            rebuild_history_preserving_base(base_id, kept, state);
        }
        for (old, new) in repls {
            if !old.is_empty() {
                cmd = replace_all_bytes(&cmd, old, new);
            }
        }
        let mut echoed = cmd.clone();
        echoed.push(b'\n');
        write_all_fd(world, Fd::STDERR, &echoed)?;
        let ts = world.realtime_now().0;
        record_bash_history_entry(&cmd, ts, state);
        return host.eval_bytes(state, world, DialectId::Bash, &cmd);
    }

    if list_mode {
        let full_entries = state.session.history.entries();
        let avail_len = full_entries
            .len()
            .saturating_sub(usize::from(last_is_fc_ctx));
        let (start, end) =
            match resolve_fc_range(full_entries, avail_len, rest.first(), rest.get(1), true) {
                Ok(Some(r)) => r,
                Ok(None) => return Ok(ExitStatus::SUCCESS),
                Err(msg) => {
                    write_builtin_stderr(state, world, "fc", &msg);
                    return Ok(ExitStatus::FAILURE);
                }
            };
        let mut out = Vec::new();
        let iter: Box<dyn Iterator<Item = &HistoryEntry>> = if reverse {
            Box::new(full_entries[start..=end].iter().rev())
        } else {
            Box::new(full_entries[start..=end].iter())
        };
        for e in iter {
            if !no_numbers {
                out.extend_from_slice(format!("{}\t", e.id).as_bytes());
            } else {
                out.push(b'\t');
            }
            out.push(b' ');
            out.extend_from_slice(e.command.as_bytes());
            out.push(b'\n');
        }
        write_all_fd(world, Fd::STDOUT, &out)?;
        return Ok(ExitStatus::SUCCESS);
    }

    let avail_len = state
        .session
        .history
        .entries()
        .len()
        .saturating_sub(usize::from(last_is_fc));
    let (start, end) = {
        let entries = state.session.history.entries();
        match resolve_fc_range(entries, avail_len, rest.first(), rest.get(1), false) {
            Ok(Some(r)) => r,
            Ok(None) => return Ok(ExitStatus::SUCCESS),
            Err(msg) => {
                write_builtin_stderr(state, world, "fc", &msg);
                return Ok(ExitStatus::FAILURE);
            }
        }
    };
    let mut cmd_buf = Vec::new();
    {
        let entries = state.session.history.entries();
        let iter: Box<dyn Iterator<Item = &HistoryEntry>> = if reverse {
            Box::new(entries[start..=end].iter().rev())
        } else {
            Box::new(entries[start..=end].iter())
        };
        for e in iter {
            cmd_buf.extend_from_slice(e.command.as_bytes());
            cmd_buf.push(b'\n');
        }
    }
    if last_is_fc {
        let base_id = state.session.history.entries()[0].id;
        let mut kept = state.session.history.entries().to_vec();
        kept.pop();
        rebuild_history_preserving_base(base_id, kept, state);
    }
    if let Some(ref ed) = editor
        && ed.as_bytes() != b"-"
    {
        let (dirfd, leaf, tmp_path) = match create_fc_temp_file(state, world, &cmd_buf) {
            Ok(t) => t,
            Err(msg) => {
                write_builtin_stderr(state, world, "fc", &msg);
                return Ok(ExitStatus::FAILURE);
            }
        };
        let mut edit_cmd = ed.as_bytes().to_vec();
        edit_cmd.push(b' ');
        edit_cmd.extend_from_slice(&tmp_path);
        let eval_res = host.eval_bytes(state, world, DialectId::Bash, &edit_cmd);
        let updated = match &eval_res {
            Ok(st) if st.is_success() => read_fc_temp_file(world, dirfd, &leaf),
            _ => None,
        };
        let _ = world.unlink_at(dirfd, &leaf);
        let _ = world.close_fd(dirfd);
        let ed_st = eval_res?;
        if !ed_st.is_success() {
            return Ok(ed_st);
        }
        if let Some(bytes) = updated {
            cmd_buf = bytes;
        }
    }
    let trimmed = cmd_buf.trim_ascii_end();
    if !trimmed.is_empty() && state.get_bash_option("history") == Some(true) {
        let ts = world.realtime_now().0;
        record_bash_history_entry(trimmed, ts, state);
    }
    write_all_fd(world, Fd::STDERR, &cmd_buf)?;
    host.eval_bytes(state, world, DialectId::Bash, &cmd_buf)
}

fn create_fc_temp_file<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    data: &[u8],
) -> Result<(Fd, NulFreeBytes, Vec<u8>), String> {
    static FC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    const MAX_ATTEMPTS: usize = 64;
    const EXCL_FLAGS: OpenFlags = OpenFlags {
        excl: true,
        ..OpenFlags::WRITE_CREATE
    };
    let tmp_dir = get_var_scalar(state, b"TMPDIR").unwrap_or_else(|| SmallBytes::from("/tmp"));
    if check_write_path(state, world, "fc", tmp_dir.as_bytes()).is_err() {
        return Err("policy denied".to_owned());
    }
    let dir_nfb = NulFreeBytes::new(tmp_dir.as_bytes()).map_err(|_| "invalid TMPDIR".to_owned())?;
    let dirfd = world.open_dir_fd(&dir_nfb).map_err(|e| e.to_string())?;
    let pid = world.pid().0;
    for _ in 0..MAX_ATTEMPTS {
        let seq = FC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let rnd = state.core.rng.next_zsh_random();
        let leaf_str = format!("osh-fc-{pid}-{seq}-{rnd:04x}");
        let Ok(leaf) = NulFreeBytes::new(leaf_str.as_bytes()) else {
            let _ = world.close_fd(dirfd);
            return Err("invalid temp file name".to_owned());
        };
        match world.open_fd_at(dirfd, &leaf, EXCL_FLAGS, 0o600) {
            Ok(fd) => {
                let wr = write_all_fd(world, fd, data);
                let cl = world.close_fd(fd);
                if let Err(err) = wr.and(cl) {
                    let _ = world.unlink_at(dirfd, &leaf);
                    let _ = world.close_fd(dirfd);
                    return Err(err.to_string());
                }
                let mut tmp_path = tmp_dir.as_bytes().to_vec();
                if !tmp_path.ends_with(b"/") {
                    tmp_path.push(b'/');
                }
                tmp_path.extend_from_slice(leaf.as_bytes());
                return Ok((dirfd, leaf, tmp_path));
            }
            Err(e) if e.to_io_error().kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                let _ = world.close_fd(dirfd);
                return Err(e.to_string());
            }
        }
    }
    let _ = world.close_fd(dirfd);
    Err("cannot create temp file for document".to_owned())
}

fn read_fc_temp_file<W: OsWorld>(world: &mut W, dirfd: Fd, leaf: &NulFreeBytes) -> Option<Vec<u8>> {
    let fd = world
        .open_fd_at(dirfd, leaf, OpenFlags::READ_ONLY_NONBLOCK, 0)
        .ok()?;
    let meta = world.fstat_fd(fd).ok()?;
    if !meta.is_file {
        let _ = world.close_fd(fd);
        return None;
    }
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match world.read_fd(fd, &mut buf) {
            Ok(0) => break,
            Ok(n) => data.extend_from_slice(&buf[..n]),
            Err(e) if e.is_interrupted() => continue,
            Err(_) => {
                let _ = world.close_fd(fd);
                return None;
            }
        }
    }
    let _ = world.close_fd(fd);
    Some(data)
}

fn resolve_fc_idx(entries: &[HistoryEntry], n: i64) -> Option<usize> {
    if entries.is_empty() {
        return None;
    }
    if n < 0 {
        let back = n.unsigned_abs() as usize;
        if back == 0 {
            return None;
        }
        Some(entries.len().saturating_sub(back))
    } else if n == 0 {
        Some(entries.len() - 1)
    } else {
        let id = n as u64;
        entries
            .binary_search_by_key(&id, |e| e.id)
            .ok()
            .or_else(|| {
                if id < entries[0].id {
                    Some(0)
                } else {
                    Some(entries.len() - 1)
                }
            })
    }
}

fn resolve_fc_range(
    full_entries: &[HistoryEntry],
    avail_len: usize,
    first: Option<&SmallBytes>,
    last: Option<&SmallBytes>,
    list_mode: bool,
) -> Result<Option<(usize, usize)>, String> {
    let entries = &full_entries[..avail_len.min(full_entries.len())];
    if entries.is_empty() {
        return if first.is_some() {
            Err("history specification out of range".to_owned())
        } else {
            Ok(None)
        };
    }
    let resolve_one = |arg: &SmallBytes, is_first_of_pair: bool| -> Result<usize, String> {
        let b = arg.as_bytes();
        if b == b"-0" {
            return if list_mode {
                Ok(full_entries.len() - 1)
            } else {
                Err("history specification out of range".to_owned())
            };
        }
        if let Some(n) = parse_int_arg(b) {
            if n == 0 {
                return if list_mode {
                    Ok(entries.len() - 1)
                } else {
                    Err("history specification out of range".to_owned())
                };
            }
            if n < 0 {
                let back = n.unsigned_abs() as usize;
                return Ok(entries.len().saturating_sub(back));
            }
            let id = n as u64;
            return Ok(match entries.binary_search_by_key(&id, |e| e.id) {
                Ok(i) => i,
                Err(i) => {
                    if list_mode && is_first_of_pair && id > entries[entries.len() - 1].id {
                        0
                    } else {
                        i.min(entries.len() - 1)
                    }
                }
            });
        }
        entries
            .iter()
            .rposition(|e| e.command.as_bytes().starts_with(b))
            .ok_or_else(|| {
                if list_mode {
                    "no command found".to_owned()
                } else {
                    "history specification out of range".to_owned()
                }
            })
    };
    let start = match first {
        Some(f) => resolve_one(f, last.is_some())?,
        None if list_mode => entries.len().saturating_sub(16),
        None => entries.len() - 1,
    };
    let end = match last {
        Some(l) => resolve_one(l, false)?,
        None if first.is_some_and(|f| f.as_bytes() == b"-0") && list_mode => start,
        None if first.is_some() && !list_mode => start,
        None => entries.len() - 1,
    };
    Ok(Some(if start <= end {
        (start, end)
    } else {
        (end, start)
    }))
}

fn replace_all_bytes(haystack: &[u8], needle: &[u8], rep: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(haystack.len());
    let mut i = 0usize;
    while i + needle.len() <= haystack.len() {
        if &haystack[i..i + needle.len()] == needle {
            out.extend_from_slice(rep);
            i += needle.len();
        } else {
            out.push(haystack[i]);
            i += 1;
        }
    }
    out.extend_from_slice(&haystack[i..]);
    out
}
