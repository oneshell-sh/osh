//! Background job status formatting, reaping, notifications, and exit checks over [`crate::JobTable`].

use osh_core::{ExitStatus, Fd, JobId, Pid, Signal, SmallBytes};
use osh_sys::{KillTarget, OsWorld, WaitOpts, WaitStatus, write_all_fd};

use crate::shell_state::ShellState;
use crate::tables::{JobEntry, JobState};

/// The argument with which Zsh calls the function that traps `signal`.
#[must_use]
pub fn signal_arg(signal: Signal) -> SmallBytes {
    SmallBytes::from(signal.0.to_string())
}

/// Reaps any finished `Running` background jobs with `WNOHANG`, returning how many jobs completed.
pub fn reap_completed_bg_jobs<W: OsWorld>(state: &mut ShellState, world: &mut W) -> usize {
    if state.session.jobs.is_inherited_snapshot() {
        return 0;
    }
    let running: Vec<(JobId, Vec<Pid>)> = state
        .session
        .jobs
        .iter()
        .filter(|(_, entry)| matches!(entry.state, JobState::Running))
        .map(|(&id, entry)| (id, entry.pids.clone()))
        .collect();
    let opts = WaitOpts {
        nohang: true,
        untraced: false,
    };
    let mut completed = 0usize;
    for (id, pids) in running {
        let mut all_done = true;
        let mut last_st = ExitStatus::SUCCESS;
        let mut last_sig: Option<Signal> = None;
        for pid in pids {
            match world.wait_pid(pid, opts) {
                Ok(WaitStatus::Exited(st)) => {
                    last_st = st;
                    last_sig = None;
                }
                Ok(WaitStatus::Signaled(sig)) => {
                    last_st = ExitStatus::from_signal(sig);
                    last_sig = Some(sig);
                }
                Ok(WaitStatus::Running | WaitStatus::Stopped(_)) => {
                    all_done = false;
                }
                Err(_) => {}
            }
        }
        if all_done {
            state.session.jobs.update_done(id, last_st, last_sig);
            completed += 1;
        }
    }
    completed
}

/// Formats a job's status string matching Zsh (`running`, `suspended`, `done`, `exit N`, or signal).
#[must_use]
pub fn format_job_state_label(entry: &JobEntry) -> String {
    match entry.state {
        JobState::Running => "running".to_owned(),
        JobState::Stopped(_) => "suspended".to_owned(),
        JobState::Done(st) => {
            if let Some(sig) = entry.term_signal {
                return signal_status_label(sig).to_owned();
            }
            if st.code() == 0 {
                "done".to_owned()
            } else {
                format!("exit {}", st.code())
            }
        }
    }
}

fn signal_status_label(sig: Signal) -> &'static str {
    match sig.0 {
        1 => "hangup",
        2 => "interrupt",
        3 => "quit",
        6 => "abort",
        9 => "killed",
        11 => "segmentation fault",
        13 => "broken pipe",
        14 => "alarm",
        15 => "terminated",
        _ => "terminated",
    }
}

/// Prints Zsh interactive completion notifications for finished jobs and removes them from `jobs`.
pub fn notify_done_jobs<W: OsWorld>(state: &mut ShellState, world: &mut W) {
    if !state.core.interactive
        || state.core.subshell_depth > 0
        || state.session.jobs.is_inherited_snapshot()
    {
        return;
    }
    let long_fmt = state.get_zsh_option("longlistjobs") == Some(true);
    let done_ids: Vec<JobId> = state
        .session
        .jobs
        .iter()
        .filter(|(_, e)| matches!(e.state, JobState::Done(_)) && !e.notified)
        .map(|(&id, _)| id)
        .collect();
    if done_ids.is_empty() {
        return;
    }
    let mut out = Vec::new();
    for &id in &done_ids {
        let Some(entry) = state.session.jobs.get(id) else {
            continue;
        };
        let marker = if state.session.jobs.current() == Some(id) {
            '+'
        } else if state.session.jobs.previous() == Some(id) {
            '-'
        } else {
            ' '
        };
        let label = format_job_state_label(entry);
        let cmd = String::from_utf8_lossy(entry.command.as_bytes());
        let line = if long_fmt {
            format!("[{}]  {marker} {} {label}  {cmd}\n", id.0, entry.pgid.0)
        } else {
            format!("[{}]  {marker} {label}  {cmd}\n", id.0)
        };
        out.extend_from_slice(line.as_bytes());
    }
    for id in done_ids {
        let _ = state.session.jobs.remove(id);
    }
    if !out.is_empty() {
        let _ = write_all_fd(world, Fd::STDERR, &out);
    }
}

/// Reaps any newly completed background jobs and prints interactive completion notices.
pub fn reap_and_notify_bg_jobs<W: OsWorld>(state: &mut ShellState, world: &mut W) {
    let _ = reap_completed_bg_jobs(state, world);
    notify_done_jobs(state, world);
}

/// Enforces Zsh `CHECK_JOBS` / `CHECK_RUNNING_JOBS` / `HUP` when an interactive shell exits.
///
/// Returns `false` when `allow_warn` is true and the first `exit` warns without exiting;
/// returns `true` when the shell should proceed with exit (after SIGHUPing live jobs if `HUP`).
pub fn check_interactive_exit_jobs<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    allow_warn: bool,
) -> bool {
    if !state.core.interactive
        || state.core.subshell_depth > 0
        || state.session.jobs.is_inherited_snapshot()
    {
        return true;
    }
    reap_and_notify_bg_jobs(state, world);

    let stopped: Vec<JobEntry> = state
        .session
        .jobs
        .iter()
        .filter(|(_, e)| matches!(e.state, JobState::Stopped(_)))
        .map(|(_, e)| e.clone())
        .collect();
    let running: Vec<JobEntry> = state
        .session
        .jobs
        .iter()
        .filter(|(_, e)| matches!(e.state, JobState::Running))
        .map(|(_, e)| e.clone())
        .collect();

    let prog = shell_prog_name(state);
    let is_bash = state.core.options.dialect == osh_core::DialectId::Bash;
    if is_bash {
        if allow_warn && !state.session.jobs.warned_on_exit() {
            if !stopped.is_empty() {
                let _ = write_all_fd(world, Fd::STDERR, b"There are stopped jobs.\n");
                state.session.jobs.set_exit_warning();
                return false;
            }
            if !running.is_empty() && state.get_bash_shopt("checkjobs") == Some(true) {
                let _ = write_all_fd(world, Fd::STDERR, b"There are running jobs.\n");
                state.session.jobs.set_exit_warning();
                return false;
            }
        }
        let send_hup = state.get_bash_shopt("huponexit") == Some(true)
            && state.core.options.get(osh_core::OptId::Login);
        if send_hup && !running.is_empty() {
            for job in &running {
                if world
                    .send_signal(KillTarget::Pgid(job.pgid), Signal(1))
                    .is_err()
                {
                    for &pid in &job.pids {
                        let _ = world.send_signal(KillTarget::Pid(pid), Signal(1));
                    }
                }
            }
        }
        return true;
    }

    let check_jobs = state.get_zsh_option("checkjobs") != Some(false);
    let check_running = state.get_zsh_option("checkrunningjobs") != Some(false);
    if allow_warn && check_jobs && !state.session.jobs.warned_on_exit() {
        if !stopped.is_empty() {
            let msg = format!("{prog}: you have suspended jobs.\n");
            let _ = write_all_fd(world, Fd::STDERR, msg.as_bytes());
            state.session.jobs.set_exit_warning();
            return false;
        }
        if !running.is_empty() && check_running {
            let msg = format!("{prog}: you have running jobs.\n");
            let _ = write_all_fd(world, Fd::STDERR, msg.as_bytes());
            state.session.jobs.set_exit_warning();
            return false;
        }
    }

    let send_hup = state.get_zsh_option("hup") != Some(false);
    if send_hup && !running.is_empty() {
        for job in &running {
            if world
                .send_signal(KillTarget::Pgid(job.pgid), Signal(1))
                .is_err()
            {
                for &pid in &job.pids {
                    let _ = world.send_signal(KillTarget::Pid(pid), Signal(1));
                }
            }
        }
        let msg = format!("{prog}: warning: {} jobs SIGHUPed\n", running.len());
        let _ = write_all_fd(world, Fd::STDERR, msg.as_bytes());
    }
    true
}

fn shell_prog_name(state: &ShellState) -> String {
    let raw = state.core.arg0.as_bytes();
    if raw.is_empty() {
        return "osh".to_owned();
    }
    let base = raw.rsplit(|&b| b == b'/').next().unwrap_or(raw);
    let clean = base.strip_prefix(b"-").unwrap_or(base);
    if clean.is_empty() {
        "osh".to_owned()
    } else {
        String::from_utf8_lossy(clean).into_owned()
    }
}
