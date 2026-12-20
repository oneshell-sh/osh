//! Bash `wait -n` / `wait -p` helpers with exact per-PID attribution.

use std::time::Duration;

use osh_core::{ExitStatus, JobId, Pid, SmallBytes};
use osh_hir::AssignScope;
use osh_state::{JobState, ShellState, Value};
use osh_sys::{OsWorld, WaitOpts, WaitStatus};
use osh_vm::{EvalHost, VmError};

use super::jobs::{finish_wait_chld, poll_job_states, poll_wait_interrupt, resolve_jobs_spec};
use crate::util::parse_int_arg;

pub(super) fn assign_wait_pid_var(
    state: &mut ShellState,
    name: &[u8],
    pid: Pid,
) -> Result<(), VmError> {
    let sym = state.intern(name);
    let policy = state.policy.clone();
    state.scopes.set_var(
        sym,
        Value::Scalar(SmallBytes::from(pid.0.to_string())),
        AssignScope::Default,
        &policy,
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
    if args.is_empty() {
        candidates.extend(state.jobs.iter().map(|(&id, _)| id));
    } else {
        for arg in args {
            let raw = arg.as_bytes();
            let id = if raw.starts_with(b"%") {
                resolve_jobs_spec(state, raw)
            } else {
                parse_int_arg(raw)
                    .and_then(|n| i32::try_from(n).ok())
                    .and_then(|n| state.jobs.find_by_pid(Pid(n)).map(|e| e.id))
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
            let Some(entry) = state.jobs.get(id).cloned() else {
                continue;
            };
            match entry.state {
                JobState::Done(st) => {
                    if let (Some(var), Some(&pid)) = (pid_var, entry.pids.last()) {
                        assign_wait_pid_var(state, var.as_bytes(), pid)?;
                    }
                    state.jobs.remove(id);
                    finish_wait_chld(1, *chld_fired, state, world, host)?;
                    return Ok(st);
                }
                JobState::Stopped(sig) if !force_term => {
                    if let (Some(var), Some(&pid)) = (pid_var, entry.pids.last()) {
                        assign_wait_pid_var(state, var.as_bytes(), pid)?;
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
                state.jobs.update_state(id, JobState::Stopped(sig));
                if let (Some(var), Some(&pid)) = (pid_var, entry.pids.last()) {
                    assign_wait_pid_var(state, var.as_bytes(), pid)?;
                }
                return Ok(ExitStatus::from_signal(sig));
            }
            if !job_live && job_done {
                state.jobs.update_state(id, JobState::Done(last_st));
                if let (Some(var), Some(&pid)) = (pid_var, entry.pids.last()) {
                    assign_wait_pid_var(state, var.as_bytes(), pid)?;
                }
                state.jobs.remove(id);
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
