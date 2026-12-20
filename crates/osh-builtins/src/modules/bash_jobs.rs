//! Bash-mode `fg`, `bg`, `disown`, and `suspend` builtins.

use osh_core::{ExitStatus, Fd, JobId, Pgid, Pid, Signal, SmallBytes};
use osh_state::{JobState, OptId, ShellState};
use osh_sys::{KillTarget, OsWorld, WaitOpts, WaitStatus};
use osh_vm::VmError;

use crate::usage::report_usage;
use crate::util::{write_all_fd, write_builtin_stderr};

/// RAII guard restoring the shell's foreground process group on every exit path of `fg`.
struct FgPgrpGuard<'w, W: OsWorld> {
    world: &'w mut W,
    shell_pgid: Option<Pgid>,
}

impl<W: OsWorld> Drop for FgPgrpGuard<'_, W> {
    fn drop(&mut self) {
        if let Some(pgid) = self.shell_pgid {
            let _ = self.world.tcsetpgrp(Fd::STDIN, pgid);
        }
    }
}

fn invalid_opt<W: OsWorld>(cmd: &str, ch: u8, state: &ShellState, world: &mut W) -> ExitStatus {
    let msg = format!("-{}: invalid option", char::from(ch));
    write_builtin_stderr(state, world, cmd, &msg);
    report_usage(cmd, state, world)
}

fn parse_no_flags<'a, W: OsWorld>(
    cmd: &str,
    args: &'a [SmallBytes],
    state: &ShellState,
    world: &mut W,
) -> Result<Vec<&'a [u8]>, ExitStatus> {
    let mut rest = Vec::new();
    let mut saw_dashdash = false;
    for arg in args {
        let b = arg.as_bytes();
        if !saw_dashdash && b == b"--" {
            saw_dashdash = true;
            continue;
        }
        if !saw_dashdash && b.starts_with(b"-") && b.len() > 1 {
            return Err(invalid_opt(cmd, b[1], state, world));
        }
        rest.push(b);
    }
    Ok(rest)
}

fn job_marker(state: &ShellState, id: JobId) -> char {
    if state.session.jobs.current() == Some(id) {
        '+'
    } else if state.session.jobs.previous() == Some(id) {
        '-'
    } else {
        ' '
    }
}

fn resolve_bash_job_spec(
    state: &ShellState,
    raw: &[u8],
    allow_pid: bool,
) -> Result<JobId, &'static str> {
    if let Some(rest) = raw.strip_prefix(b"%") {
        if rest.is_empty() || rest == b"+" || rest == b"%" {
            return state.session.jobs.current().ok_or("no such job");
        }
        if rest == b"-" {
            return state.session.jobs.previous().ok_or("no such job");
        }
        if let Ok(s) = std::str::from_utf8(rest)
            && let Ok(num) = s.parse::<u32>()
        {
            let id = JobId(num);
            return state.session.jobs.get(id).map(|_| id).ok_or("no such job");
        }
        if let Some(needle) = rest.strip_prefix(b"?") {
            let mut found = None;
            for (id, entry) in state.session.jobs.iter() {
                if !needle.is_empty()
                    && entry
                        .command
                        .as_bytes()
                        .windows(needle.len())
                        .any(|w| w == needle)
                {
                    if found.is_some() {
                        return Err("ambiguous job spec");
                    }
                    found = Some(*id);
                }
            }
            return found.ok_or("no such job");
        }
        let mut found = None;
        for (id, entry) in state.session.jobs.iter() {
            if entry.command.as_bytes().starts_with(rest) {
                if found.is_some() {
                    return Err("ambiguous job spec");
                }
                found = Some(*id);
            }
        }
        return found.ok_or("no such job");
    }
    if allow_pid
        && !raw.is_empty()
        && raw.iter().all(u8::is_ascii_digit)
        && let Ok(s) = std::str::from_utf8(raw)
        && let Ok(pid_n) = s.parse::<i32>()
        && let Some(entry) = state.session.jobs.find_by_pid(Pid(pid_n))
    {
        return Ok(entry.id);
    }
    Err("no such job")
}

fn resolve_bash_job_or_err<W: OsWorld>(
    cmd: &str,
    spec: Option<&[u8]>,
    allow_pid: bool,
    warn_leading_pct: bool,
    state: &ShellState,
    world: &mut W,
) -> Option<JobId> {
    match spec {
        Some(raw) => {
            if warn_leading_pct && !raw.starts_with(b"%") && !raw.iter().all(u8::is_ascii_digit) {
                let msg = format!(
                    "warning: {}: job specification requires leading `%'",
                    String::from_utf8_lossy(raw)
                );
                write_builtin_stderr(state, world, cmd, &msg);
            }
            match resolve_bash_job_spec(state, raw, allow_pid) {
                Ok(id) => Some(id),
                Err(reason) => {
                    let msg = format!("{}: {reason}", String::from_utf8_lossy(raw));
                    write_builtin_stderr(state, world, cmd, &msg);
                    None
                }
            }
        }
        None => state.session.jobs.current().or_else(|| {
            write_builtin_stderr(state, world, cmd, "current: no such job");
            None
        }),
    }
}

pub(crate) fn bash_disown<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut all = false;
    let mut running_only = false;
    let mut no_hup = false;
    let mut saw_dashdash = false;
    let mut rest: Vec<&[u8]> = Vec::new();

    for arg in args {
        let b = arg.as_bytes();
        if !saw_dashdash && b == b"--" {
            saw_dashdash = true;
            continue;
        }
        if !saw_dashdash && b.starts_with(b"-") && b.len() > 1 {
            for &ch in &b[1..] {
                match ch {
                    b'a' => all = true,
                    b'r' => running_only = true,
                    b'h' => no_hup = true,
                    _ => return Ok(invalid_opt("disown", ch, state, world)),
                }
            }
            continue;
        }
        rest.push(b);
    }

    if state.session.jobs.is_inherited_snapshot() {
        if rest.is_empty() {
            if all || running_only {
                return Ok(ExitStatus::SUCCESS);
            }
            write_builtin_stderr(state, world, "disown", "current: no such job");
            return Ok(ExitStatus::FAILURE);
        }
        for spec in rest {
            if !spec.starts_with(b"%") && !spec.iter().all(u8::is_ascii_digit) {
                let warn = format!(
                    "warning: {}: job specification requires leading `%'",
                    String::from_utf8_lossy(spec)
                );
                write_builtin_stderr(state, world, "disown", &warn);
            }
            let msg = format!("{}: no such job", String::from_utf8_lossy(spec));
            write_builtin_stderr(state, world, "disown", &msg);
        }
        return Ok(ExitStatus::FAILURE);
    }

    if rest.is_empty() {
        if all || running_only {
            let ids: Vec<JobId> = state
                .session
                .jobs
                .iter()
                .filter(|(_, e)| !running_only || matches!(e.state, JobState::Running))
                .map(|(&id, _)| id)
                .collect();
            if !no_hup {
                for id in ids {
                    let _ = state.session.jobs.remove(id);
                }
            }
            return Ok(ExitStatus::SUCCESS);
        }
        let Some(cur) = resolve_bash_job_or_err("disown", None, true, true, state, world) else {
            return Ok(ExitStatus::FAILURE);
        };
        if !no_hup {
            let _ = state.session.jobs.remove(cur);
        }
        return Ok(ExitStatus::SUCCESS);
    }

    let mut status = ExitStatus::SUCCESS;
    for spec in rest {
        if let Some(id) = resolve_bash_job_or_err("disown", Some(spec), true, true, state, world) {
            if !no_hup {
                let _ = state.session.jobs.remove(id);
            }
        } else {
            status = ExitStatus::FAILURE;
        }
    }
    Ok(status)
}

fn resume_bash_bg_job<W: OsWorld>(
    id: JobId,
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let Some(mut entry) = state.session.jobs.get(id).cloned() else {
        write_builtin_stderr(state, world, "bg", &format!("{}: no such job", id.0));
        return Ok(ExitStatus::FAILURE);
    };
    if matches!(entry.state, JobState::Running) {
        let poll_opts = WaitOpts {
            nohang: true,
            untraced: true,
        };
        for &pid in &entry.pids {
            if let Ok(WaitStatus::Stopped(sig)) = world.wait_pid(pid, poll_opts) {
                entry.state = JobState::Stopped(sig);
                state.session.jobs.update_state(id, JobState::Stopped(sig));
                break;
            }
        }
    }
    if !state.core.options.get(OptId::Monitor) {
        write_builtin_stderr(state, world, "bg", "no job control");
        return Ok(ExitStatus::FAILURE);
    }
    if !entry.job_control {
        write_builtin_stderr(
            state,
            world,
            "bg",
            &format!("job {} started without job control", id.0),
        );
        return Ok(ExitStatus::FAILURE);
    }
    if matches!(entry.state, JobState::Running) {
        write_builtin_stderr(
            state,
            world,
            "bg",
            &format!("job {} already in background", id.0),
        );
        return Ok(ExitStatus::SUCCESS);
    }
    let _ = world.send_signal(KillTarget::Pgid(entry.pgid), Signal::CONT);
    state.session.jobs.update_state(id, JobState::Running);
    state.session.jobs.promote_to_current(id);
    let marker = job_marker(state, id);
    let msg = format!(
        "[{}]{marker} {} &\n",
        id.0,
        String::from_utf8_lossy(entry.command.as_bytes())
    );
    write_all_fd(world, Fd::STDOUT, msg.as_bytes())?;
    Ok(ExitStatus::SUCCESS)
}

pub(crate) fn bash_bg<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let rest = match parse_no_flags("bg", args, state, world) {
        Ok(r) => r,
        Err(st) => return Ok(st),
    };
    if state.session.jobs.is_inherited_snapshot() {
        write_builtin_stderr(state, world, "bg", "no current jobs");
        return Ok(ExitStatus::FAILURE);
    }
    if !state.core.options.get(OptId::Monitor) {
        write_builtin_stderr(state, world, "bg", "no job control");
        return Ok(ExitStatus::FAILURE);
    }
    if rest.is_empty() {
        let Some(id) = resolve_bash_job_or_err("bg", None, false, false, state, world) else {
            return Ok(ExitStatus::FAILURE);
        };
        return resume_bash_bg_job(id, state, world);
    }
    let mut status = ExitStatus::SUCCESS;
    for spec in rest {
        let Some(id) = resolve_bash_job_or_err("bg", Some(spec), false, false, state, world) else {
            status = ExitStatus::FAILURE;
            continue;
        };
        if resume_bash_bg_job(id, state, world)? != ExitStatus::SUCCESS {
            status = ExitStatus::FAILURE;
        }
    }
    Ok(status)
}

pub(crate) fn bash_fg<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let rest = match parse_no_flags("fg", args, state, world) {
        Ok(r) => r,
        Err(st) => return Ok(st),
    };
    if state.session.jobs.is_inherited_snapshot() {
        write_builtin_stderr(state, world, "fg", "no current jobs");
        return Ok(ExitStatus::FAILURE);
    }
    if !state.core.options.get(OptId::Monitor) {
        write_builtin_stderr(state, world, "fg", "no job control");
        return Ok(ExitStatus::FAILURE);
    }
    let Some(id) = resolve_bash_job_or_err("fg", rest.first().copied(), false, false, state, world)
    else {
        return Ok(ExitStatus::FAILURE);
    };
    let Some(entry) = state.session.jobs.get(id).cloned() else {
        write_builtin_stderr(state, world, "fg", "current: no such job");
        return Ok(ExitStatus::FAILURE);
    };
    if !entry.job_control {
        write_builtin_stderr(
            state,
            world,
            "fg",
            &format!("job {} started without job control", id.0),
        );
        return Ok(ExitStatus::FAILURE);
    }

    let line = format!("{}\n", String::from_utf8_lossy(entry.command.as_bytes()));
    write_all_fd(world, Fd::STDOUT, line.as_bytes())?;

    let shell_pgid = if world.isatty(Fd::STDIN) {
        world
            .tcgetpgrp(Fd::STDIN)
            .ok()
            .or_else(|| Some(Pgid(world.pid().0)))
    } else {
        None
    };

    let mut last_status = ExitStatus::SUCCESS;
    let mut stopped_sig: Option<Signal> = None;
    {
        let guard = FgPgrpGuard { world, shell_pgid };
        if guard.shell_pgid.is_some() {
            let _ = guard.world.tcsetpgrp(Fd::STDIN, entry.pgid);
        }
        let _ = guard
            .world
            .send_signal(KillTarget::Pgid(entry.pgid), Signal::CONT);
        state.session.jobs.update_state(id, JobState::Running);

        let wait_opts = WaitOpts {
            nohang: false,
            untraced: true,
        };
        for pid in entry.pids {
            loop {
                match guard.world.wait_pid(pid, wait_opts) {
                    Ok(WaitStatus::Exited(st)) => {
                        last_status = st;
                        break;
                    }
                    Ok(WaitStatus::Signaled(sig)) => {
                        last_status = ExitStatus::from_signal(sig);
                        break;
                    }
                    Ok(WaitStatus::Stopped(sig)) => {
                        stopped_sig = Some(sig);
                        last_status = ExitStatus::from_signal(sig);
                        break;
                    }
                    Ok(WaitStatus::Running) => continue,
                    Err(err) if err.is_interrupted() => continue,
                    Err(_) => break,
                }
            }
            if stopped_sig.is_some() {
                break;
            }
        }
    }

    if let Some(sig) = stopped_sig {
        state.session.jobs.update_state(id, JobState::Stopped(sig));
        state.session.jobs.promote_to_current(id);
    } else {
        let _ = state.session.jobs.remove(id);
    }
    Ok(last_status)
}

/// Bash `suspend [-f]`
pub(crate) fn builtin_suspend<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn osh_vm::EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut force = false;
    let mut saw_dashdash = false;
    for arg in args {
        let b = arg.as_bytes();
        if !saw_dashdash && b == b"--" {
            saw_dashdash = true;
            continue;
        }
        if !saw_dashdash && b.starts_with(b"-") && b.len() > 1 {
            for &ch in &b[1..] {
                match ch {
                    b'f' => force = true,
                    _ => return Ok(invalid_opt("suspend", ch, state, world)),
                }
            }
        }
    }

    if !state.core.options.get(OptId::Monitor) {
        write_builtin_stderr(state, world, "suspend", "cannot suspend: no job control");
        return Ok(ExitStatus::FAILURE);
    }
    if !force && state.core.options.get(osh_core::OptId::Login) {
        write_builtin_stderr(state, world, "suspend", "cannot suspend a login shell");
        return Ok(ExitStatus::FAILURE);
    }
    let _ = world.send_signal(KillTarget::Pid(world.pid()), Signal::STOP);
    Ok(ExitStatus::SUCCESS)
}
