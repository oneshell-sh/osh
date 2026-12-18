//! Job control and signal builtins (`jobs`, `kill`, `wait`).

use osh_core::{DialectId, ExitStatus, Fd, JobId, Pgid, Pid, Signal, SmallBytes};
use osh_state::{JobState, ShellState, TrapAction, TrapTrigger};
use osh_sys::{KillTarget, OsWorld, WaitOpts, WaitStatus};
use osh_vm::{EvalHost, VmError};

use crate::flags::FlagParser;
use crate::util::{
    SIGNALS, parse_int_arg, parse_signal, signal_name, write_all_fd, write_builtin_stderr,
};

/// `jobs [-lprs] [job ...]`
pub(crate) fn builtin_jobs<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut pids_only = false;
    let mut long_fmt = state.get_zsh_option("longlistjobs") == Some(true);
    let mut show_dirs = false;
    let mut running_only = false;
    let mut stopped_only = false;
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'p' => pids_only = true,
            b'l' => long_fmt = true,
            b'r' => running_only = true,
            b's' => stopped_only = true,
            b'd' => show_dirs = true,
            b'Z' => {}
            _ => return Ok(fp.bad_option(state, world, "jobs", c)),
        }
    }

    poll_job_states(state, world);

    let rest = fp.rest();
    let filter_ids: Option<Vec<JobId>> = if !rest.is_empty() {
        let mut ids = Vec::with_capacity(rest.len());
        for spec in rest {
            let Some(id) = resolve_jobs_spec(state, spec.as_bytes()) else {
                write_builtin_stderr(
                    state,
                    world,
                    "jobs",
                    &format!("no such job: {}", String::from_utf8_lossy(spec.as_bytes())),
                );
                return Ok(ExitStatus::FAILURE);
            };
            ids.push(id);
        }
        Some(ids)
    } else {
        None
    };

    let mut out = Vec::new();
    let mut shown_done = Vec::new();
    let silent_done = !state.interactive && state.extra_option("notify", true);
    for (&id, entry) in state.jobs.iter() {
        if let Some(ref wanted) = filter_ids
            && !wanted.contains(&id)
        {
            continue;
        }
        if running_only && !stopped_only && !matches!(entry.state, JobState::Running) {
            continue;
        }
        if stopped_only && !running_only && !matches!(entry.state, JobState::Stopped(_)) {
            continue;
        }
        if matches!(entry.state, JobState::Done(_)) {
            shown_done.push(id);
            if silent_done {
                continue;
            }
        }
        if pids_only && state.policy.dialect != DialectId::Zsh {
            out.extend_from_slice(format!("{}\n", entry.pgid.0).as_bytes());
            continue;
        }
        let marker = if state.jobs.current() == Some(id) {
            '+'
        } else if state.jobs.previous() == Some(id) {
            '-'
        } else {
            ' '
        };
        let state_str = osh_vm::format_job_state_label(entry);
        let show_pid = long_fmt || pids_only;
        let line = if show_pid {
            format!(
                "[{}]  {marker} {} {state_str}  {}\n",
                id.0,
                entry.pgid.0,
                String::from_utf8_lossy(entry.command.as_bytes())
            )
        } else {
            format!(
                "[{}]  {marker} {state_str}  {}\n",
                id.0,
                String::from_utf8_lossy(entry.command.as_bytes())
            )
        };
        out.extend_from_slice(line.as_bytes());
        if show_dirs {
            let dir = if entry.cwd.is_empty() {
                world.getcwd().map_or_else(
                    |_| ".".to_owned(),
                    |c| String::from_utf8_lossy(c.as_bytes()).into_owned(),
                )
            } else {
                String::from_utf8_lossy(entry.cwd.as_bytes()).into_owned()
            };
            out.extend_from_slice(format!("(pwd : {dir})\n").as_bytes());
        }
    }
    for id in shown_done {
        let _ = state.jobs.remove(id);
    }
    if state.interactive && state.subshell_depth == 0 {
        state.jobs.set_exit_warning();
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(ExitStatus::SUCCESS)
}

fn poll_job_states<W: OsWorld>(state: &mut ShellState, world: &mut W) {
    if state.jobs.is_inherited_snapshot() {
        return;
    }
    let active: Vec<(JobId, Vec<Pid>)> = state
        .jobs
        .iter()
        .filter(|(_, e)| !matches!(e.state, JobState::Done(_)))
        .map(|(&id, e)| (id, e.pids.clone()))
        .collect();
    let opts = WaitOpts {
        nohang: true,
        untraced: true,
    };
    for (id, pids) in active {
        if pids.is_empty() {
            continue;
        }
        let (mut stopped_sig, mut done_status, mut any_live, mut saw_done) =
            (None, None, false, false);
        for pid in pids {
            match world.wait_pid(pid, opts) {
                Ok(WaitStatus::Running) => any_live = true,
                Ok(WaitStatus::Stopped(sig)) => {
                    stopped_sig = Some(sig);
                    any_live = true;
                }
                Ok(WaitStatus::Exited(st)) => {
                    done_status = Some(st);
                    saw_done = true;
                }
                Ok(WaitStatus::Signaled(sig)) => {
                    done_status = Some(ExitStatus::from_signal(sig));
                    saw_done = true;
                }
                Err(_) => {}
            }
        }
        if let Some(sig) = stopped_sig {
            state.jobs.update_state(id, JobState::Stopped(sig));
        } else if !any_live
            && saw_done
            && let Some(st) = done_status
        {
            state.jobs.update_state(id, JobState::Done(st));
        }
    }
}

fn resolve_jobs_spec(state: &ShellState, raw: &[u8]) -> Option<JobId> {
    let s = String::from_utf8_lossy(raw);
    if let Some(rest) = s.strip_prefix('%') {
        return match rest {
            "" | "+" | "%" => state.jobs.current(),
            "-" => state.jobs.previous(),
            _ if rest.bytes().all(|b| b.is_ascii_digit()) => rest
                .parse::<u32>()
                .ok()
                .map(JobId)
                .filter(|&id| state.jobs.get(id).is_some()),
            _ if let Some(needle) = rest.strip_prefix('?') => {
                if needle.is_empty() {
                    return None;
                }
                let nb = needle.as_bytes();
                state
                    .jobs
                    .iter()
                    .filter(|(_, entry)| {
                        entry.command.as_bytes().windows(nb.len()).any(|w| w == nb)
                    })
                    .map(|(&id, _)| id)
                    .last()
            }
            _ => {
                let pb = rest.as_bytes();
                state
                    .jobs
                    .iter()
                    .filter(|(_, entry)| entry.command.as_bytes().starts_with(pb))
                    .map(|(&id, _)| id)
                    .last()
            }
        };
    }
    parse_int_arg(raw)
        .and_then(|v| i32::try_from(v).ok())
        .and_then(|n| state.jobs.find_by_pid(Pid(n)).map(|e| e.id))
}

const SIG_CHLD: Signal = Signal(17);

fn is_active_job(state: &ShellState, id: JobId) -> bool {
    state
        .jobs
        .get(id)
        .is_some_and(|e| !matches!(e.state, JobState::Done(_)))
}

fn resolve_wait_job_spec(state: &ShellState, raw: &[u8]) -> Option<JobId> {
    if state.interactive {
        return resolve_jobs_spec(state, raw);
    }
    let s = String::from_utf8_lossy(raw);
    let rest = s.strip_prefix('%')?;
    let active: Vec<JobId> = state
        .jobs
        .iter()
        .filter(|(_, entry)| !matches!(entry.state, JobState::Done(_)))
        .map(|(&id, _)| id)
        .collect();
    match rest {
        "" | "+" | "%" => state
            .jobs
            .current()
            .filter(|&id| is_active_job(state, id))
            .or_else(|| active.last().copied()),
        "-" => state
            .jobs
            .previous()
            .filter(|&id| is_active_job(state, id))
            .or_else(|| active.len().checked_sub(2).map(|i| active[i])),
        _ if rest.bytes().all(|b| b.is_ascii_digit()) => rest
            .parse::<u32>()
            .ok()
            .map(JobId)
            .filter(|&id| is_active_job(state, id)),
        _ if let Some(needle) = rest.strip_prefix('?') => {
            if needle.is_empty() {
                return None;
            }
            let nb = needle.as_bytes();
            state
                .jobs
                .iter()
                .filter(|(_, entry)| {
                    !matches!(entry.state, JobState::Done(_))
                        && entry.command.as_bytes().windows(nb.len()).any(|w| w == nb)
                })
                .map(|(&id, _)| id)
                .last()
        }
        _ => {
            let pb = rest.as_bytes();
            state
                .jobs
                .iter()
                .filter(|(_, entry)| {
                    !matches!(entry.state, JobState::Done(_))
                        && entry.command.as_bytes().starts_with(pb)
                })
                .map(|(&id, _)| id)
                .last()
        }
    }
}

/// `wait [pid | %job ...]`
pub(crate) fn builtin_wait<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let args = if args.first().is_some_and(|a| a.as_bytes() == b"--") {
        &args[1..]
    } else {
        args
    };
    if args.is_empty() {
        let pids: Vec<(JobId, Vec<Pid>)> = state
            .jobs
            .iter()
            .filter(|(_, e)| matches!(e.state, JobState::Running))
            .map(|(&id, e)| (id, e.pids.clone()))
            .collect();
        for (id, jpids) in pids {
            let mut last = ExitStatus::SUCCESS;
            for pid in jpids {
                match wait_one(state, world, host, pid)? {
                    WaitOutcome::Exited(st) => last = st,
                    WaitOutcome::NotChild => last = ExitStatus::NOT_FOUND,
                    WaitOutcome::Interrupted(st) => return Ok(st),
                }
            }
            state.jobs.update_state(id, JobState::Done(last));
        }
        osh_vm::notify_done_jobs(state, world);
        let _ = state.jobs.reap_done();
        return Ok(ExitStatus::SUCCESS);
    }

    let posix_builtins = state.extra_option("posixbuiltins", false);
    let mut last_status = ExitStatus::SUCCESS;
    for arg in args {
        let raw = arg.as_bytes();
        if raw.starts_with(b"%") {
            poll_job_states(state, world);
            let Some(id) = resolve_wait_job_spec(state, raw) else {
                if !posix_builtins {
                    emit_missing_job_warning(state, world, raw);
                }
                last_status = ExitStatus::NOT_FOUND;
                continue;
            };
            let Some(entry) = state.jobs.get(id).cloned() else {
                if !posix_builtins {
                    emit_missing_job_warning(state, world, raw);
                }
                last_status = ExitStatus::NOT_FOUND;
                continue;
            };
            last_status = match entry.state {
                JobState::Done(st) => st,
                _ => {
                    let mut st_out = last_status;
                    for pid in entry.pids {
                        match wait_one(state, world, host, pid)? {
                            WaitOutcome::Exited(st) => st_out = st,
                            WaitOutcome::NotChild => st_out = ExitStatus::NOT_FOUND,
                            WaitOutcome::Interrupted(st) => return Ok(st),
                        }
                    }
                    st_out
                }
            };
            state.jobs.update_state(id, JobState::Done(last_status));
            state.jobs.remove(id);
        } else if let Some(pid_num) = parse_int_arg(raw).and_then(|n| i32::try_from(n).ok()) {
            let pid = Pid(pid_num);
            if let Some((id, JobState::Done(st))) = state
                .jobs
                .find_by_pid(pid)
                .map(|entry| (entry.id, entry.state))
            {
                last_status = st;
                state.jobs.remove(id);
                continue;
            }
            match wait_one(state, world, host, pid)? {
                WaitOutcome::Exited(st) => last_status = st,
                WaitOutcome::Interrupted(st) => return Ok(st),
                WaitOutcome::NotChild => {
                    if !posix_builtins {
                        write_builtin_stderr(
                            state,
                            world,
                            "wait",
                            &format!("pid {pid_num} is not a child of this shell"),
                        );
                    }
                    last_status = ExitStatus::NOT_FOUND;
                }
            }
            if let Some(id) = state.jobs.find_by_pid(pid).map(|e| e.id) {
                state.jobs.update_state(id, JobState::Done(last_status));
                state.jobs.remove(id);
            }
        } else {
            write_builtin_stderr(
                state,
                world,
                "wait",
                &format!("invalid pid: {}", String::from_utf8_lossy(raw)),
            );
            return Ok(ExitStatus::FAILURE);
        }
    }
    Ok(last_status)
}

fn emit_missing_job_warning<W: OsWorld>(state: &ShellState, world: &mut W, raw: &[u8]) {
    let s = String::from_utf8_lossy(raw);
    let rest = s.strip_prefix('%').unwrap_or(&s);
    if matches!(rest, "" | "%" | "+" | "-") || rest.chars().all(|c| c.is_ascii_digit()) {
        write_builtin_stderr(state, world, "wait", &format!("{s}: no such job"));
    } else {
        write_builtin_stderr(state, world, "wait", &format!("job not found: {rest}"));
    }
}

enum WaitOutcome {
    Exited(ExitStatus),
    NotChild,
    Interrupted(ExitStatus),
}

fn dispatch_signal_trap<W: OsWorld>(
    sig: Signal,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<bool, VmError> {
    if let Some(TrapAction::Run { source, dialect }) =
        state.traps.get(TrapTrigger::Signal(sig)).cloned()
    {
        let _ = host.eval_bytes(state, world, dialect, source.as_bytes())?;
        return Ok(true);
    }
    if let Some(name) = signal_name(sig) {
        let fn_name = format!("TRAP{name}");
        if state
            .interner
            .lookup(fn_name.as_bytes())
            .is_some_and(|sym| state.functions.contains(sym))
        {
            let dialect = state.policy.dialect;
            let _ = host.eval_bytes(state, world, dialect, fn_name.as_bytes())?;
            return Ok(true);
        }
    }
    Ok(false)
}

fn poll_wait_interrupt<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<Option<ExitStatus>, VmError> {
    let pending = world.take_pending_signals();
    if pending.is_empty() {
        return Ok(None);
    }
    let mut interrupted_by: Option<Signal> = None;
    for sig in pending {
        let ran = dispatch_signal_trap(sig, state, world, host)?;
        if ran && sig != SIG_CHLD && interrupted_by.is_none() {
            interrupted_by = Some(sig);
        }
    }
    Ok(interrupted_by.map(ExitStatus::from_signal))
}

fn wait_one<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
    pid: Pid,
) -> Result<WaitOutcome, VmError> {
    loop {
        if let Some(st) = poll_wait_interrupt(state, world, host)? {
            return Ok(WaitOutcome::Interrupted(st));
        }
        match world.wait_pid(pid, WaitOpts::default()) {
            Ok(WaitStatus::Exited(st)) => return Ok(WaitOutcome::Exited(st)),
            Ok(WaitStatus::Signaled(sig)) => {
                return Ok(WaitOutcome::Exited(ExitStatus::from_signal(sig)));
            }
            Ok(WaitStatus::Stopped(sig)) => {
                return Ok(WaitOutcome::Exited(ExitStatus::from_signal(sig)));
            }
            Ok(WaitStatus::Running) => continue,
            Err(err) if err.is_interrupted() => {
                if let Some(st) = poll_wait_interrupt(state, world, host)? {
                    return Ok(WaitOutcome::Interrupted(st));
                }
            }
            Err(_) => return Ok(WaitOutcome::NotChild),
        }
    }
}

/// `kill [-s sig | -SIG | -l [sig]] pid ...`
pub(crate) fn builtin_kill<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if args.is_empty() {
        write_builtin_stderr(state, world, "kill", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    }

    if args[0].as_bytes() == b"-l" {
        if let Some(spec) = args.get(1) {
            let s = String::from_utf8_lossy(spec.as_bytes());
            if let Ok(num) = s.parse::<i32>() {
                let sig_num = if num > 128 { num - 128 } else { num };
                if let Some(name) = signal_name(Signal(sig_num)) {
                    write_all_fd(world, Fd::STDOUT, format!("{name}\n").as_bytes())?;
                    return Ok(ExitStatus::SUCCESS);
                }
                return Ok(ExitStatus::FAILURE);
            }
            if let Some(sig) = parse_signal(&s) {
                write_all_fd(world, Fd::STDOUT, format!("{}\n", sig.0).as_bytes())?;
                return Ok(ExitStatus::SUCCESS);
            }
            return Ok(ExitStatus::FAILURE);
        }
        let line: Vec<&str> = SIGNALS.iter().map(|&(_, n)| n).collect();
        let mut out = line.join(" ");
        out.push('\n');
        write_all_fd(world, Fd::STDOUT, out.as_bytes())?;
        return Ok(ExitStatus::SUCCESS);
    }

    let mut sig = Signal(15); // SIGTERM
    let mut idx = 0usize;
    if let Some(first) = args.first() {
        let b = first.as_bytes();
        if b == b"-s" {
            idx += 1;
            let Some(spec) = args.get(idx) else {
                write_builtin_stderr(state, world, "kill", "option requires an argument: -s");
                return Ok(ExitStatus::FAILURE);
            };
            let Some(parsed) = parse_signal(&String::from_utf8_lossy(spec.as_bytes())) else {
                write_builtin_stderr(state, world, "kill", "unknown signal");
                return Ok(ExitStatus::FAILURE);
            };
            sig = parsed;
            idx += 1;
        } else if b == b"--" {
            idx += 1;
        } else if b.len() >= 2
            && b[0] == b'-'
            && let Some(parsed) = parse_signal(&String::from_utf8_lossy(&b[1..]))
        {
            sig = parsed;
            idx += 1;
        }
    }

    if idx >= args.len() {
        write_builtin_stderr(state, world, "kill", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    }

    let mut errors: u32 = 0;
    for arg in &args[idx..] {
        let s = String::from_utf8_lossy(arg.as_bytes());
        let target = if let Some(job_spec) = s.strip_prefix('%') {
            let jid = if job_spec.is_empty() || job_spec == "+" {
                state.jobs.current()
            } else {
                job_spec.parse::<u32>().ok().map(JobId)
            };
            match jid.and_then(|id| state.jobs.get(id)) {
                Some(entry) => KillTarget::Pgid(entry.pgid),
                None => {
                    write_builtin_stderr(state, world, "kill", &format!("no such job: {s}"));
                    errors = errors.saturating_add(1);
                    continue;
                }
            }
        } else if let Some(n) = parse_int_arg(arg.as_bytes()).and_then(|v| i32::try_from(v).ok()) {
            if n < 0 {
                KillTarget::Pgid(Pgid(-n))
            } else {
                KillTarget::Pid(Pid(n))
            }
        } else {
            write_builtin_stderr(state, world, "kill", &format!("illegal pid: {s}"));
            errors = errors.saturating_add(1);
            continue;
        };
        if let Err(err) = world.send_signal(target, sig) {
            write_builtin_stderr(state, world, "kill", &err.to_string());
            errors = errors.saturating_add(1);
            continue;
        }
        let pending = world.take_pending_signals();
        if !pending.is_empty() {
            for pending_sig in pending {
                if let Some(TrapAction::Run { source, dialect }) =
                    state.traps.get(TrapTrigger::Signal(pending_sig)).cloned()
                {
                    let _ = host.eval_bytes(state, world, dialect, source.as_bytes())?;
                }
            }
        }
    }
    Ok(if errors == 0 {
        ExitStatus::SUCCESS
    } else {
        ExitStatus(errors.min(255) as i32)
    })
}

#[cfg(test)]
mod tests {
    use osh_core::{DialectId, ExitStatus, Pgid, Pid, SmallBytes};
    use osh_state::{JobState, ShellState};

    use super::{resolve_jobs_spec, resolve_wait_job_spec};

    #[test]
    fn resolve_jobs_spec_handles_prefix_and_substring() {
        let mut state = ShellState::new(DialectId::Zsh, false);
        let id1 = state.jobs.insert(
            Pgid(100),
            vec![Pid(100)],
            SmallBytes::from("sleep 10"),
            true,
        );
        let id2 = state.jobs.insert(
            Pgid(200),
            vec![Pid(200)],
            SmallBytes::from("echo hello world"),
            true,
        );

        assert_eq!(resolve_jobs_spec(&state, b"%%"), Some(id2));
        assert_eq!(resolve_jobs_spec(&state, b"%+"), Some(id2));
        assert_eq!(resolve_jobs_spec(&state, b"%-"), Some(id1));
        assert_eq!(resolve_jobs_spec(&state, b"%1"), Some(id1));
        assert_eq!(resolve_jobs_spec(&state, b"%sl"), Some(id1));
        assert_eq!(resolve_jobs_spec(&state, b"%?hello"), Some(id2));
        assert_eq!(resolve_jobs_spec(&state, b"%?missing"), None);
        assert_eq!(resolve_jobs_spec(&state, b"%?"), None);
        assert_eq!(resolve_jobs_spec(&state, b"%foo"), None);
    }

    #[test]
    fn resolve_wait_job_spec_skips_done_jobs_in_noninteractive_shell() {
        let mut state = ShellState::new(DialectId::Zsh, false);
        let id1 = state
            .jobs
            .insert(Pgid(101), vec![Pid(101)], SmallBytes::from("sleep 1"), true);
        state
            .jobs
            .update_state(id1, JobState::Done(ExitStatus::SUCCESS));

        assert_eq!(resolve_wait_job_spec(&state, b"%%"), None);
        assert_eq!(resolve_wait_job_spec(&state, b"%+"), None);
        assert_eq!(resolve_wait_job_spec(&state, b"%1"), None);
        assert!(state.jobs.find_by_pid(Pid(101)).is_some());
    }
}
