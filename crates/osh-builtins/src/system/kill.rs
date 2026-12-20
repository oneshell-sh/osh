//! `kill`.

use osh_core::{DialectId, ExitStatus, Fd, Pgid, Pid, Signal, SmallBytes};
use osh_state::{JobState, ShellState};
use osh_sys::{KillTarget, OsWorld};
use osh_vm::{EvalHost, VmError};

use super::jobs::{dispatch_signal_trap, resolve_jobs_spec};
use crate::signals::{
    bash_signal_table, named_signals, parse_signal, signal_name, zsh_signal_table,
};
use crate::usage::report_usage;
use crate::util::{parse_int_arg, write_all_fd, write_builtin_stderr};

/// Why the options of `kill` make no sense. The text is the operand or the option.
enum BadOption {
    /// A lone `-`.
    MissingName,
    MissingArgument(&'static str),
    UnknownSignal(String),
    BadNumber(String),
}

/// `kill [-s name | -n number | -signal] pid | job ...`, `kill -l [signal ...]`
pub(crate) fn builtin_kill<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let is_zsh = state.core.options.dialect == DialectId::Zsh;
    match args.first().map(SmallBytes::as_bytes) {
        Some(b"-l") => return list_signals(&args[1..], state, world),
        Some(b"-L") if is_zsh => {
            write_all_fd(world, Fd::STDOUT, zsh_signal_table().as_bytes())?;
            return Ok(ExitStatus::SUCCESS);
        }
        Some(b"-L") => return list_signals(&args[1..], state, world),
        _ => {}
    }
    let (signal, targets) = match parse_options(args, is_zsh) {
        Ok(parsed) => parsed,
        Err(problem) => {
            report_bad_option(&problem, state, world);
            return Ok(ExitStatus::FAILURE);
        }
    };
    if targets.is_empty() {
        if is_zsh {
            write_builtin_stderr(state, world, "kill", "not enough arguments");
            return Ok(ExitStatus::FAILURE);
        }
        return Ok(report_usage("kill", state, world));
    }

    let mut failures = 0usize;
    for operand in targets {
        if !send_to(operand, signal, state, world) {
            failures += 1;
        }
        for pending in world.take_pending_signals() {
            dispatch_signal_trap(pending, state, world, host)?;
        }
    }
    Ok(if is_zsh {
        ExitStatus(i32::try_from(failures.min(255)).unwrap_or(255))
    } else if failures == targets.len() {
        ExitStatus::FAILURE
    } else {
        ExitStatus::SUCCESS
    })
}

/// The signal to send, and the operands after the options.
fn parse_options(args: &[SmallBytes], is_zsh: bool) -> Result<(Signal, &[SmallBytes]), BadOption> {
    let Some(option) = args
        .first()
        .and_then(|arg| arg.as_bytes().strip_prefix(b"-"))
    else {
        return Ok((Signal::TERM, args));
    };
    let option = String::from_utf8_lossy(option);
    let argument = args
        .get(1)
        .map(|arg| String::from_utf8_lossy(arg.as_bytes()));
    let parse = |spec: &str| {
        if !is_zsh && spec.eq_ignore_ascii_case("EXIT") {
            return Ok(Signal(0));
        }
        let is_number = spec.parse::<i32>().is_ok();
        let signal = parse_signal(spec).filter(|_| !(is_zsh && is_number && spec != "0"));
        signal.ok_or_else(|| BadOption::UnknownSignal(spec.to_owned()))
    };
    let (signal, used) = match option.as_ref() {
        "" if is_zsh => return Err(BadOption::MissingName),
        "-" => return Ok((Signal::TERM, &args[1..])),
        "s" => {
            let spec = argument.ok_or(BadOption::MissingArgument("-s"))?;
            (parse(&spec)?, 2)
        }
        "n" => {
            let spec = argument.ok_or(BadOption::MissingArgument("-n"))?;
            let number = spec.parse::<i32>().ok().map(Signal);
            let number = number.filter(|signal| is_zsh || parse_signal(&spec) == Some(*signal));
            (
                number.ok_or_else(|| BadOption::BadNumber(spec.into_owned()))?,
                2,
            )
        }
        spec if spec.starts_with(|first: char| first.is_ascii_digit()) => {
            let number = spec.parse::<i32>().ok().map(Signal);
            let number = number.filter(|signal| is_zsh || parse_signal(spec) == Some(*signal));
            (
                number.ok_or_else(|| BadOption::UnknownSignal(spec.to_owned()))?,
                1,
            )
        }
        spec if !is_zsh && spec.starts_with(['s', 'n']) => {
            (parse(&spec[1..]).or_else(|_| parse(spec))?, 1)
        }
        spec => (parse(spec)?, 1),
    };
    let mut targets = &args[used..];
    if let Some(first) = targets.first()
        && first.as_bytes() == b"--"
    {
        targets = &targets[1..];
    }
    Ok((signal, targets))
}

fn report_bad_option<W: OsWorld>(problem: &BadOption, state: &ShellState, world: &mut W) {
    let is_zsh = state.core.options.dialect == DialectId::Zsh;
    let message = match problem {
        BadOption::MissingName => "-: signal name expected".to_owned(),
        BadOption::MissingArgument(option) if is_zsh => format!("{option}: argument expected"),
        BadOption::MissingArgument(option) => format!("{option}: option requires an argument"),
        BadOption::BadNumber(text) if is_zsh => format!("invalid signal number: {text}"),
        BadOption::UnknownSignal(name) if is_zsh => {
            let message = format!("unknown signal: SIG{}", name.to_ascii_uppercase());
            write_builtin_stderr(state, world, "kill", &message);
            "type kill -L for a list of signals".to_owned()
        }
        BadOption::BadNumber(spec) | BadOption::UnknownSignal(spec) => {
            format!("{spec}: invalid signal specification")
        }
    };
    write_builtin_stderr(state, world, "kill", &message);
}

/// Signals the job or process that `operand` names. Returns `false` after reporting a failure.
fn send_to<W: OsWorld>(
    operand: &SmallBytes,
    signal: Signal,
    state: &mut ShellState,
    world: &mut W,
) -> bool {
    let is_zsh = state.core.options.dialect == DialectId::Zsh;
    let text = String::from_utf8_lossy(operand.as_bytes());
    let target = if let Some(name) = text.strip_prefix('%') {
        let job_id = resolve_jobs_spec(state, operand.as_bytes());
        if let Some(id) = job_id
            && let Some(job) = state.session.jobs.get(id).cloned()
        {
            // Without job control, the processes of a job stay in the group of the shell.
            let mut sent = world
                .send_signal(KillTarget::Pgid(job.pgid), signal)
                .is_ok();
            if !sent {
                for &pid in &job.pids {
                    sent |= world.send_signal(KillTarget::Pid(pid), signal).is_ok();
                }
            }
            if sent {
                if signal == Signal::CONT {
                    state.session.jobs.update_state(id, JobState::Running);
                }
                return true;
            }
        }
        Err(match name {
            "" | "%" | "+" if is_zsh => "no current job".to_owned(),
            _ if is_zsh && !name.starts_with(|first: char| first.is_ascii_digit()) => {
                format!("job not found: {name}")
            }
            _ => format!("{text}: no such job"),
        })
    } else {
        let number = parse_int_arg(operand.as_bytes()).and_then(|pid| i32::try_from(pid).ok());
        match number {
            Some(0) => Ok(KillTarget::OwnGroup),
            Some(pid) if pid > 0 => Ok(KillTarget::Pid(Pid(pid))),
            Some(pid) if pid > i32::MIN => Ok(KillTarget::Pgid(Pgid(-pid))),
            _ if is_zsh => Err(format!("illegal pid: {text}")),
            _ => Err(format!("`{text}': not a pid or valid job spec")),
        }
    };
    let target_pid = match &target {
        Ok(KillTarget::Pid(pid)) => Some(*pid),
        _ => None,
    };
    let sent = target.and_then(|target| {
        world.send_signal(target, signal).map_err(|error| {
            let reason = error.reason();
            if is_zsh {
                format!("kill {text} failed: {}", reason.to_ascii_lowercase())
            } else {
                format!("({text}) - {reason}")
            }
        })
    });
    if let Err(message) = &sent {
        write_builtin_stderr(state, world, "kill", message);
    } else if signal == Signal::CONT
        && let Some(pid) = target_pid
        && let Some(id) = state.session.jobs.find_by_pid(pid).map(|e| e.id)
    {
        state.session.jobs.update_state(id, JobState::Running);
    }
    sent.is_ok()
}

/// `kill -l [signal ...]`: turns numbers and exit statuses into names, and names into numbers.
fn list_signals<W: OsWorld>(
    specs: &[SmallBytes],
    state: &ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let dialect = state.core.options.dialect;
    let is_zsh = dialect == DialectId::Zsh;
    if specs.is_empty() {
        let list = if is_zsh {
            let names: Vec<String> = named_signals(dialect).map(|(_, name)| name).collect();
            names.join(" ") + "\n"
        } else {
            bash_signal_table()
        };
        write_all_fd(world, Fd::STDOUT, list.as_bytes())?;
        return Ok(ExitStatus::SUCCESS);
    }
    let mut failures = 0;
    for spec in specs {
        let spec = String::from_utf8_lossy(spec.as_bytes());
        let answer = match spec.parse::<i32>() {
            Ok(0) if !is_zsh => Some("EXIT".to_owned()),
            Ok(number) => {
                let signal = if number > 128 { number - 128 } else { number };
                let name = signal_name(Signal(signal), dialect);
                if is_zsh {
                    name.or(Some(number.to_string()))
                } else {
                    name
                }
            }
            Err(_) if !is_zsh && spec.eq_ignore_ascii_case("EXIT") => Some("0".to_owned()),
            Err(_) => parse_signal(&spec).map(|signal| signal.0.to_string()),
        };
        match answer {
            Some(answer) => write_all_fd(world, Fd::STDOUT, format!("{answer}\n").as_bytes())?,
            None => {
                let message = if is_zsh {
                    format!("unknown signal: SIG{}", spec.to_ascii_uppercase())
                } else {
                    format!("{spec}: invalid signal specification")
                };
                write_builtin_stderr(state, world, "kill", &message);
                failures += 1;
            }
        }
    }
    Ok(match failures {
        0 => ExitStatus::SUCCESS,
        _ if is_zsh => ExitStatus(failures),
        _ => ExitStatus::FAILURE,
    })
}
