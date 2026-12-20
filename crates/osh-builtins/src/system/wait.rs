//! Bash `wait -n` / `wait -p` helpers with exact per-PID attribution.

use std::time::Duration;

use osh_core::{DialectId, ExitStatus, JobId, Pid, Signal, SmallBytes};
use osh_state::{JobEntry, JobState, ShellState};
use osh_sys::{OsWorld, WaitOpts, WaitStatus};
use osh_vm::{EvalHost, VmError};

use super::jobs::{finish_wait_chld, poll_job_states, poll_wait_interrupt, resolve_jobs_spec};
use crate::util::{parse_int_arg, write_builtin_stderr, write_shell_stderr};

pub(super) fn assign_wait_pid_var<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
    name: &[u8],
    pid: Pid,
) -> Result<(), VmError> {
    let _ = crate::var_target::assign_target(
        name,
        SmallBytes::from(pid.0.to_string()),
        state,
        world,
        host,
    )?;
    Ok(())
}

/// Waits for any candidate job to complete (or stop when `!force_term`).
/// Polls exact candidate PIDs with `WNOHANG` so `-p var` always attributes the exact job.
pub(super) fn wait_any_job<W: OsWorld>(
    args: &[SmallBytes],
    force_term: bool,
    pid_var: Option<&SmallBytes>,
    chld_fired: &mut usize,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut candidates: Vec<JobId> = Vec::new();
    let is_bash = state.core.options.dialect == DialectId::Bash;
    if args.is_empty() {
        candidates.extend(state.session.jobs.iter().map(|(&id, _)| id));
    } else {
        for arg in args {
            let raw = arg.as_bytes();
            let id = if raw.starts_with(b"%") {
                let found = resolve_jobs_spec(state, raw);
                if found.is_none() && is_bash {
                    write_builtin_stderr(
                        state,
                        world,
                        "wait",
                        &format!("{}: no such job", String::from_utf8_lossy(raw)),
                    );
                }
                found
            } else if let Some(n) = parse_int_arg(raw)
                .and_then(|n| i32::try_from(n).ok())
                .filter(|&n| !is_bash || n >= 0)
            {
                state.session.jobs.find_by_pid(Pid(n)).map(|e| e.id)
            } else {
                if is_bash {
                    write_builtin_stderr(
                        state,
                        world,
                        "wait",
                        &format!(
                            "`{}': not a pid or valid job spec",
                            String::from_utf8_lossy(raw)
                        ),
                    );
                    return Ok(ExitStatus::FAILURE);
                }
                None
            };
            if let Some(id) = id
                && !candidates.contains(&id)
            {
                candidates.push(id);
            }
        }
    }
    if candidates.is_empty() {
        return Ok(ExitStatus::NOT_FOUND);
    }

    let opts = WaitOpts {
        nohang: true,
        untraced: !force_term,
    };
    loop {
        if let Some(st) = poll_wait_interrupt(state, world, host, chld_fired)? {
            return Ok(st);
        }
        poll_job_states(state, world);
        let mut any_live = false;
        for &id in &candidates {
            let Some(entry) = state.session.jobs.get(id).cloned() else {
                continue;
            };
            match entry.state {
                JobState::Done(st) => {
                    for &pid in &entry.pids {
                        cleanup_bash_coproc_for_pid(state, world, pid);
                    }
                    if let (Some(var), Some(&pid)) = (pid_var, entry.pids.last()) {
                        assign_wait_pid_var(state, world, host, var.as_bytes(), pid)?;
                    }
                    state.session.jobs.remove(id);
                    finish_wait_chld(1, *chld_fired, state, world, host)?;
                    return Ok(st);
                }
                JobState::Stopped(sig) if !force_term => {
                    if let (Some(var), Some(&pid)) = (pid_var, entry.pids.last()) {
                        assign_wait_pid_var(state, world, host, var.as_bytes(), pid)?;
                    }
                    return Ok(ExitStatus::from_signal(sig));
                }
                _ => {}
            }
            let (mut job_live, mut job_done, mut job_stopped, mut last_st) =
                (false, false, None, ExitStatus::SUCCESS);
            for pid in &entry.pids {
                match world.wait_pid(*pid, opts) {
                    Ok(WaitStatus::Running) => job_live = true,
                    Ok(WaitStatus::Stopped(_)) if force_term => job_live = true,
                    Ok(WaitStatus::Stopped(sig)) => {
                        job_stopped = Some(sig);
                        job_live = true;
                    }
                    Ok(WaitStatus::Exited(st)) => {
                        last_st = st;
                        job_done = true;
                    }
                    Ok(WaitStatus::Signaled(sig)) => {
                        last_st = ExitStatus::from_signal(sig);
                        job_done = true;
                    }
                    Err(_) => {}
                }
            }
            if let Some(sig) = job_stopped {
                state.session.jobs.update_state(id, JobState::Stopped(sig));
                if let (Some(var), Some(&pid)) = (pid_var, entry.pids.last()) {
                    assign_wait_pid_var(state, world, host, var.as_bytes(), pid)?;
                }
                return Ok(ExitStatus::from_signal(sig));
            }
            if !job_live && job_done {
                for &pid in &entry.pids {
                    cleanup_bash_coproc_for_pid(state, world, pid);
                }
                state.session.jobs.update_state(id, JobState::Done(last_st));
                if let (Some(var), Some(&pid)) = (pid_var, entry.pids.last()) {
                    assign_wait_pid_var(state, world, host, var.as_bytes(), pid)?;
                }
                state.session.jobs.remove(id);
                finish_wait_chld(1, *chld_fired, state, world, host)?;
                return Ok(last_st);
            }
            if job_live {
                any_live = true;
            }
        }
        if !any_live {
            return Ok(ExitStatus::NOT_FOUND);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Formats a job's status string matching GNU Bash (`Running`, `Stopped`, `Done`, `Exit N`).
pub(super) fn format_bash_job_state(entry: &JobEntry) -> String {
    match entry.state {
        JobState::Running => "Running".to_owned(),
        JobState::Stopped(sig) => {
            if sig == Signal::STOP || sig.0 == 20 || sig.0 == 18 {
                "Stopped".to_owned()
            } else {
                format!("Stopped({})", sig.0)
            }
        }
        JobState::Done(st) => {
            if let Some(sig) = entry.term_signal {
                return match sig.0 {
                    1 => "Hangup".to_owned(),
                    2 => "Interrupt".to_owned(),
                    3 => "Quit".to_owned(),
                    6 => "Aborted".to_owned(),
                    9 => "Killed".to_owned(),
                    11 => "Segmentation fault".to_owned(),
                    13 => "Broken pipe".to_owned(),
                    14 => "Alarm clock".to_owned(),
                    15 => "Terminated".to_owned(),
                    _ => format!("Terminated({})", sig.0),
                };
            }
            if st.code() == 0 {
                "Done".to_owned()
            } else {
                format!("Exit {}", st.code())
            }
        }
    }
}

/// Closes remaining coproc FDs and unsets `COPROC` / `COPROC_PID` when `wait` reaps a Bash coproc.
pub(super) fn cleanup_bash_coproc_for_pid<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    pid: Pid,
) {
    if state.core.options.dialect != DialectId::Bash {
        return;
    }
    let Some((name_sym, pid_sym, rfd, wfd)) = state.session.jobs.take_bash_coproc_by_pid(pid)
    else {
        return;
    };
    if let Some(fd) = rfd {
        let _ = world.close_fd(fd);
    }
    if let Some(fd) = wfd {
        let _ = world.close_fd(fd);
    }
    if let Err(err) = state.core.scopes.unset_var_bash(name_sym, true) {
        if matches!(err, osh_state::StateError::ReadonlyVariable { .. }) {
            let text = String::from_utf8_lossy(state.core.interner.resolve(name_sym)).into_owned();
            write_shell_stderr(
                state,
                world,
                &format!("{text}: cannot unset: readonly variable"),
            );
        } else {
            let msg = state.describe_error(&err);
            write_shell_stderr(state, world, &msg);
        }
    }
    state.unset_bash_coproc_pid_var(pid_sym);
}
