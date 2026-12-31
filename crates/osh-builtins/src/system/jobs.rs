//! Job control builtins (`jobs`, `wait`).

use osh_core::{DialectId, ExitStatus, Fd, JobId, Pid, Signal, SmallBytes, split_subscript};
use osh_state::{JobState, ShellState, TrapAction, TrapTrigger};
use osh_sys::{OsWorld, WaitOpts, WaitStatus};
use osh_vm::{BuiltinServices, EvalHost, VmError};

use crate::flags::FlagParser;
use crate::util::{parse_int_arg, write_all_fd, write_builtin_stderr};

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
    let mut changed_only = false;
    let is_bash = state.core.options.dialect == DialectId::Bash;
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'p' => pids_only = true,
            b'l' => long_fmt = true,
            b'n' if is_bash => changed_only = true,
            b'r' => running_only = true,
            b's' => stopped_only = true,
            b'd' if !is_bash => show_dirs = true,
            b'Z' if !is_bash => {}
            _ => return Ok(fp.bad_option(state, world, "jobs", c)),
        }
    }

    poll_job_states(state, world);

    let rest = fp.rest();
    let filter_ids: Option<Vec<JobId>> = if !rest.is_empty() {
        let mut ids = Vec::with_capacity(rest.len());
        for spec in rest {
            let Some(id) = resolve_jobs_spec(state, spec.as_bytes()) else {
                let raw = String::from_utf8_lossy(spec.as_bytes());
                let msg = if is_bash {
                    format!("{raw}: no such job")
                } else {
                    format!("no such job: {raw}")
                };
                write_builtin_stderr(state, world, "jobs", &msg);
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
    let silent_done =
        !is_bash && !state.core.interactive && state.core.options.get(osh_core::OptId::Notify);
    for (&id, entry) in state.session.jobs.iter() {
        if let Some(ref wanted) = filter_ids
            && !wanted.contains(&id)
        {
            continue;
        }
        if changed_only && entry.notified {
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
        if pids_only && !state.core.options.dialect.caps().zsh_ext {
            out.extend_from_slice(format!("{}\n", entry.pgid.0).as_bytes());
            continue;
        }
        let marker = if state.session.jobs.current() == Some(id) {
            '+'
        } else if state.session.jobs.previous() == Some(id) {
            '-'
        } else {
            ' '
        };
        let cmd = String::from_utf8_lossy(entry.command.as_bytes());
        let line = if is_bash {
            let state_str = super::wait::format_bash_job_state(entry);
            let suffix = if matches!(entry.state, JobState::Running) {
                " &"
            } else {
                ""
            };
            if long_fmt {
                format!(
                    "[{}]{marker} {:<5} {:<27}{cmd}{suffix}\n",
                    id.0, entry.pgid.0, state_str
                )
            } else {
                format!("[{}]{marker}  {:<27}{cmd}{suffix}\n", id.0, state_str)
            }
        } else {
            let state_str = osh_state::format_job_state_label(entry);
            let show_pid = long_fmt || pids_only;
            if show_pid {
                format!("[{}]  {marker} {} {state_str}  {cmd}\n", id.0, entry.pgid.0)
            } else {
                format!("[{}]  {marker} {state_str}  {cmd}\n", id.0)
            }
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
        let _ = state.session.jobs.remove(id);
    }
    if state.core.interactive && state.core.subshell_depth == 0 {
        state.session.jobs.set_exit_warning();
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(ExitStatus::SUCCESS)
}

pub(super) fn poll_job_states<W: OsWorld>(state: &mut ShellState, world: &mut W) {
    if state.session.jobs.is_inherited_snapshot() {
        return;
    }
    let active: Vec<(JobId, Vec<Pid>)> = state
        .session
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
            let was_stopped = state
                .session
                .jobs
                .get(id)
                .is_some_and(|e| matches!(e.state, JobState::Stopped(_)));
            state.session.jobs.update_state(id, JobState::Stopped(sig));
            if !was_stopped && state.core.options.dialect == DialectId::Bash {
                state.session.jobs.promote_to_current(id);
            }
        } else if !any_live
            && saw_done
            && let Some(st) = done_status
        {
            state.session.jobs.update_state(id, JobState::Done(st));
        }
    }
}

pub(super) fn resolve_jobs_spec(state: &ShellState, raw: &[u8]) -> Option<JobId> {
    let s = String::from_utf8_lossy(raw);
    if let Some(rest) = s.strip_prefix('%') {
        return match rest {
            "" | "+" | "%" => state.session.jobs.current(),
            "-" => state.session.jobs.previous(),
            _ if rest.bytes().all(|b| b.is_ascii_digit()) => rest
                .parse::<u32>()
                .ok()
                .map(JobId)
                .filter(|&id| state.session.jobs.get(id).is_some()),
            _ if let Some(needle) = rest.strip_prefix('?') => {
                if needle.is_empty() {
                    return None;
                }
                let nb = needle.as_bytes();
                state
                    .session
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
                    .session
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
        .and_then(|n| state.session.jobs.find_by_pid(Pid(n)).map(|e| e.id))
}

fn is_active_job(state: &ShellState, id: JobId) -> bool {
    state
        .session
        .jobs
        .get(id)
        .is_some_and(|e| !matches!(e.state, JobState::Done(_)))
}

fn resolve_wait_job_spec(state: &ShellState, raw: &[u8]) -> Option<JobId> {
    if state.core.interactive || state.core.options.dialect == DialectId::Bash {
        return resolve_jobs_spec(state, raw);
    }
    let s = String::from_utf8_lossy(raw);
    let rest = s.strip_prefix('%')?;
    let active: Vec<JobId> = state
        .session
        .jobs
        .iter()
        .filter(|(_, entry)| !matches!(entry.state, JobState::Done(_)))
        .map(|(&id, _)| id)
        .collect();
    match rest {
        "" | "+" | "%" => state
            .session
            .jobs
            .current()
            .filter(|&id| is_active_job(state, id))
            .or_else(|| active.last().copied()),
        "-" => state
            .session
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
                .session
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
                .session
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

/// `wait [-nf] [-p varname] [pid | %job ...]`
pub(crate) fn builtin_wait<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut wait_any = false;
    let mut force_term = false;
    let mut pid_var: Option<SmallBytes> = None;
    let is_bash = state.core.options.dialect == DialectId::Bash;
    let args: &[SmallBytes] = if is_bash {
        let mut fp = FlagParser::new(args);
        while let Some((_, c)) = fp.next_flag() {
            match c {
                b'n' => wait_any = true,
                b'f' => force_term = true,
                b'p' => match fp.take_arg_or_err(state, world, "wait", b'p') {
                    Ok(name) => pid_var = Some(SmallBytes::from_slice(name)),
                    Err(st) => return Ok(st),
                },
                _ => return Ok(fp.bad_option(state, world, "wait", c)),
            }
        }
        fp.rest()
    } else if args.first().is_some_and(|a| a.as_bytes() == b"--") {
        &args[1..]
    } else {
        args
    };

    if let Some(ref var) = pid_var {
        let raw = var.as_bytes();
        if !crate::var_target::check_target("wait", raw, state, world) {
            return Ok(ExitStatus::MISUSE);
        }
        let sub = split_subscript(raw);
        let base = sub.map_or(raw, |(name, _)| name);
        let sym = state.intern(base);
        if state
            .core
            .scopes
            .get(sym)
            .is_some_and(|s| s.flags.contains(osh_state::VarFlags::READONLY))
        {
            let msg = format!(
                "{}: cannot unset: readonly variable",
                String::from_utf8_lossy(base)
            );
            write_builtin_stderr(state, world, "wait", &msg);
            return Ok(ExitStatus::FAILURE);
        }
        if sub.is_none() {
            let _ = state.core.scopes.unset_var(sym);
        }
    }

    let mut chld_fired = 0usize;
    let mut completed = 0usize;
    if wait_any {
        return super::wait::wait_any_job(
            args,
            force_term,
            pid_var.as_ref(),
            &mut chld_fired,
            state,
            world,
            host,
        );
    }

    if args.is_empty() {
        let pids: Vec<(JobId, Vec<Pid>)> = state
            .session
            .jobs
            .iter()
            .filter(|(_, e)| matches!(e.state, JobState::Running))
            .map(|(&id, e)| (id, e.pids.clone()))
            .collect();
        for (id, jpids) in pids {
            let mut last = ExitStatus::SUCCESS;
            for pid in jpids {
                match wait_one(state, world, host, pid, force_term, &mut chld_fired)? {
                    WaitOutcome::Exited(st) => {
                        completed += 1;
                        last = st;
                        super::wait::cleanup_bash_coproc_for_pid(state, world, pid);
                    }
                    WaitOutcome::NotChild => last = ExitStatus::NOT_FOUND,
                    WaitOutcome::Interrupted(st) => return Ok(st),
                }
            }
            state.session.jobs.update_state(id, JobState::Done(last));
        }
        finish_wait_chld(completed, chld_fired, state, world, host)?;
        osh_state::notify_done_jobs(state, world);
        for entry in state.session.jobs.reap_done() {
            for pid in entry.pids {
                super::wait::cleanup_bash_coproc_for_pid(state, world, pid);
            }
        }
        return Ok(ExitStatus::SUCCESS);
    }

    let posix_builtins = state.core.options.get(osh_core::OptId::PosixBuiltins);
    let mut last_status = ExitStatus::SUCCESS;
    let mut last_waited_pid: Option<Pid> = None;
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
            let Some(entry) = state.session.jobs.get(id).cloned() else {
                if !posix_builtins {
                    emit_missing_job_warning(state, world, raw);
                }
                last_status = ExitStatus::NOT_FOUND;
                continue;
            };
            last_waited_pid = entry.pids.last().copied();
            last_status = match entry.state {
                JobState::Done(st) => st,
                _ => {
                    let mut st_out = last_status;
                    for &pid in &entry.pids {
                        match wait_one(state, world, host, pid, force_term, &mut chld_fired)? {
                            WaitOutcome::Exited(st) => {
                                completed += 1;
                                st_out = st;
                                super::wait::cleanup_bash_coproc_for_pid(state, world, pid);
                            }
                            WaitOutcome::NotChild => st_out = ExitStatus::NOT_FOUND,
                            WaitOutcome::Interrupted(st) => return Ok(st),
                        }
                    }
                    st_out
                }
            };
            for &pid in &entry.pids {
                super::wait::cleanup_bash_coproc_for_pid(state, world, pid);
            }
            state
                .session
                .jobs
                .update_state(id, JobState::Done(last_status));
            state.session.jobs.remove(id);
        } else if let Some(pid_num) = parse_int_arg(raw)
            .and_then(|n| i32::try_from(n).ok())
            .filter(|&n| !is_bash || n >= 0)
        {
            let pid = Pid(pid_num);
            if let Some((id, JobState::Done(st))) = state
                .session
                .jobs
                .find_by_pid(pid)
                .map(|entry| (entry.id, entry.state))
            {
                last_waited_pid = Some(pid);
                last_status = st;
                super::wait::cleanup_bash_coproc_for_pid(state, world, pid);
                state.session.jobs.remove(id);
                continue;
            }
            if let Some(st) = state.session.jobs.take_procsub_status(pid) {
                last_waited_pid = Some(pid);
                last_status = st;
                continue;
            }
            match wait_one(state, world, host, pid, force_term, &mut chld_fired)? {
                WaitOutcome::Exited(st) => {
                    last_waited_pid = Some(pid);
                    completed += 1;
                    last_status = st;
                    super::wait::cleanup_bash_coproc_for_pid(state, world, pid);
                }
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
            if let Some(id) = state.session.jobs.find_by_pid(pid).map(|e| e.id) {
                state
                    .session
                    .jobs
                    .update_state(id, JobState::Done(last_status));
                state.session.jobs.remove(id);
            }
        } else {
            let msg = if is_bash {
                format!(
                    "`{}': not a pid or valid job spec",
                    String::from_utf8_lossy(raw)
                )
            } else {
                format!("invalid pid: {}", String::from_utf8_lossy(raw))
            };
            write_builtin_stderr(state, world, "wait", &msg);
            return Ok(ExitStatus::FAILURE);
        }
    }
    if let (Some(var), Some(pid)) = (pid_var.as_ref(), last_waited_pid) {
        super::wait::assign_wait_pid_var(state, world, host, var.as_bytes(), pid)?;
    }
    finish_wait_chld(completed, chld_fired, state, world, host)?;
    Ok(last_status)
}

pub(super) fn finish_wait_chld<W: OsWorld>(
    completed: usize,
    mut chld_fired: usize,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<(), VmError> {
    if state.core.options.dialect == osh_core::DialectId::Zsh || completed == 0 {
        return Ok(());
    }
    let _ = poll_wait_interrupt(state, world, host, &mut chld_fired)?;
    if completed <= chld_fired {
        return Ok(());
    }
    let saved_status = state.core.last_status;
    for _ in 0..(completed - chld_fired) {
        let _ = dispatch_signal_trap(Signal::CHLD, state, world, host)?;
    }
    state.core.last_status = saved_status;
    Ok(())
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

pub(super) fn dispatch_signal_trap<W: OsWorld>(
    sig: Signal,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<bool, VmError> {
    if let Some(TrapAction::Run { source, dialect }) =
        state.core.traps.get(TrapTrigger::Signal(sig)).cloned()
    {
        let _ = BuiltinServices::run_trap_text(
            state,
            world,
            host,
            TrapTrigger::Signal(sig),
            dialect,
            &source,
        )?;
        return Ok(true);
    }
    if let Some(sym) = state.trap_fn(sig) {
        let fn_name = state.core.interner.resolve_small(sym).clone();
        let _ = host.call_function(
            state,
            world,
            fn_name.as_bytes(),
            &[osh_state::signal_arg(sig)],
        )?;
        return Ok(true);
    }
    Ok(false)
}

pub(super) fn poll_wait_interrupt<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
    chld_fired: &mut usize,
) -> Result<Option<ExitStatus>, VmError> {
    let pending = world.take_pending_signals();
    if pending.is_empty() {
        return Ok(None);
    }
    let mut interrupted_by: Option<Signal> = None;
    for sig in pending {
        let ran = dispatch_signal_trap(sig, state, world, host)?;
        if ran && sig == Signal::CHLD {
            *chld_fired += 1;
        } else if ran && sig != Signal::CHLD && interrupted_by.is_none() {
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
    force_term: bool,
    chld_fired: &mut usize,
) -> Result<WaitOutcome, VmError> {
    let opts = WaitOpts {
        nohang: false,
        untraced: !force_term,
    };
    loop {
        if let Some(st) = poll_wait_interrupt(state, world, host, chld_fired)? {
            return Ok(WaitOutcome::Interrupted(st));
        }
        match world.wait_pid(pid, opts) {
            Ok(WaitStatus::Exited(st)) => return Ok(WaitOutcome::Exited(st)),
            Ok(WaitStatus::Signaled(sig)) => {
                return Ok(WaitOutcome::Exited(ExitStatus::from_signal(sig)));
            }
            Ok(WaitStatus::Stopped(_)) if force_term => continue,
            Ok(WaitStatus::Stopped(sig)) => {
                return Ok(WaitOutcome::Exited(ExitStatus::from_signal(sig)));
            }
            Ok(WaitStatus::Running) => continue,
            Err(err) if err.is_interrupted() => {
                if let Some(st) = poll_wait_interrupt(state, world, host, chld_fired)? {
                    return Ok(WaitOutcome::Interrupted(st));
                }
            }
            Err(_) => return Ok(WaitOutcome::NotChild),
        }
    }
}

#[cfg(test)]
mod tests {
    use osh_core::{DialectId, ExitStatus, Pgid, Pid, SmallBytes};
    use osh_state::{JobState, ShellState};

    use super::{resolve_jobs_spec, resolve_wait_job_spec};

    #[test]
    fn resolve_jobs_spec_handles_prefix_and_substring() {
        let mut state = ShellState::new(DialectId::Zsh, false);
        let id1 = state.session.jobs.insert(
            Pgid(100),
            vec![Pid(100)],
            SmallBytes::from("sleep 10"),
            true,
        );
        let id2 = state.session.jobs.insert(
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
        let id1 =
            state
                .session
                .jobs
                .insert(Pgid(101), vec![Pid(101)], SmallBytes::from("sleep 1"), true);
        state
            .session
            .jobs
            .update_state(id1, JobState::Done(ExitStatus::SUCCESS));

        assert_eq!(resolve_wait_job_spec(&state, b"%%"), None);
        assert_eq!(resolve_wait_job_spec(&state, b"%+"), None);
        assert_eq!(resolve_wait_job_spec(&state, b"%1"), None);
        assert!(state.session.jobs.find_by_pid(Pid(101)).is_some());
    }
}
