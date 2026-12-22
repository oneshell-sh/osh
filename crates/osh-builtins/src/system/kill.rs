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
            let mut sent = if job.job_control {
                world
                    .send_signal(KillTarget::Pgid(job.pgid), signal)
                    .is_ok()
            } else {
                false
            };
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;

    use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, Pgid, Pid, Signal, SmallBytes};
    use osh_state::ShellState;
    use osh_sys::{
        DirEntry, FdIo, FileMeta, ForkOutcome, FsOps, HostInfo, KillTarget, MockWorld, NetOps,
        OpenFlags, ProcessOps, SigDisp, SignalOps, SignalSet, SpawnSpec, SysError, TtyOps,
        WaitOpts, WaitStatus,
    };
    use osh_vm::NoopEvalHost;

    use super::builtin_kill;

    struct RecordingSignalWorld {
        inner: MockWorld,
        sent: Vec<(KillTarget, Signal)>,
        fail_pgid: bool,
    }

    impl RecordingSignalWorld {
        fn new(fail_pgid: bool) -> Self {
            Self {
                inner: MockWorld::new(),
                sent: Vec::new(),
                fail_pgid,
            }
        }
    }

    impl FdIo for RecordingSignalWorld {
        fn pipe_cloexec(&mut self) -> Result<(Fd, Fd), SysError> {
            self.inner.pipe_cloexec()
        }
        fn dup_high_cloexec(&mut self, fd: Fd, min_fd: Fd) -> Result<Fd, SysError> {
            self.inner.dup_high_cloexec(fd, min_fd)
        }
        fn open_fd(&mut self, p: &NulFreeBytes, f: OpenFlags, m: u32) -> Result<Fd, SysError> {
            self.inner.open_fd(p, f, m)
        }
        fn dup2(&mut self, from: Fd, to: Fd) -> Result<(), SysError> {
            self.inner.dup2(from, to)
        }
        fn close_fd(&mut self, fd: Fd) -> Result<(), SysError> {
            self.inner.close_fd(fd)
        }
        fn read_fd(&mut self, fd: Fd, buf: &mut [u8]) -> Result<usize, SysError> {
            self.inner.read_fd(fd, buf)
        }
        fn write_fd(&mut self, fd: Fd, buf: &[u8]) -> Result<usize, SysError> {
            self.inner.write_fd(fd, buf)
        }
        fn fstat_fd(&self, fd: Fd) -> Result<FileMeta, SysError> {
            self.inner.fstat_fd(fd)
        }
        fn ftruncate_fd(&mut self, fd: Fd, len: u64) -> Result<(), SysError> {
            self.inner.ftruncate_fd(fd, len)
        }
    }

    impl FsOps for RecordingSignalWorld {
        fn getcwd(&self) -> Result<NulFreeBytes, SysError> {
            self.inner.getcwd()
        }
        fn chdir(&mut self, path: &NulFreeBytes) -> Result<(), SysError> {
            self.inner.chdir(path)
        }
        fn stat(&self, path: &NulFreeBytes) -> Result<FileMeta, SysError> {
            self.inner.stat(path)
        }
        fn lstat(&self, path: &NulFreeBytes) -> Result<FileMeta, SysError> {
            self.inner.lstat(path)
        }
        fn read_dir(&self, path: &NulFreeBytes) -> Result<Vec<DirEntry>, SysError> {
            self.inner.read_dir(path)
        }
        fn umask(&mut self, mask: Option<u32>) -> u32 {
            self.inner.umask(mask)
        }
    }

    impl ProcessOps for RecordingSignalWorld {
        fn spawn_external(&mut self, spec: &SpawnSpec) -> Result<Pid, SysError> {
            self.inner.spawn_external(spec)
        }
        fn fork_subshell(&mut self) -> Result<ForkOutcome, SysError> {
            self.inner.fork_subshell()
        }
        fn exit_subshell(&mut self, status: ExitStatus) -> ! {
            self.inner.exit_subshell(status)
        }
        fn wait_pid(&mut self, pid: Pid, opts: WaitOpts) -> Result<WaitStatus, SysError> {
            self.inner.wait_pid(pid, opts)
        }
        fn spawn_multio_tee(&mut self, i: Fd, o: &[Fd]) -> Result<Pid, SysError> {
            self.inner.spawn_multio_tee(i, o)
        }
        fn spawn_multio_cat(&mut self, i: &[Fd], o: Fd) -> Result<Pid, SysError> {
            self.inner.spawn_multio_cat(i, o)
        }
    }

    impl SignalOps for RecordingSignalWorld {
        fn send_signal(&mut self, target: KillTarget, sig: Signal) -> Result<(), SysError> {
            self.sent.push((target, sig));
            if self.fail_pgid && matches!(target, KillTarget::Pgid(_)) {
                return Err(SysError::new(3, "kill"));
            }
            self.inner.send_signal(target, sig)
        }
        fn set_signal_disposition(&mut self, sig: Signal, disp: SigDisp) -> Result<(), SysError> {
            self.inner.set_signal_disposition(sig, disp)
        }
        fn take_pending_signals(&mut self) -> SignalSet {
            self.inner.take_pending_signals()
        }
        fn take_pending_signals_masked(&mut self, mask: SignalSet) -> SignalSet {
            self.inner.take_pending_signals_masked(mask)
        }
        fn pending_signals_atomic(&self) -> &AtomicU64 {
            self.inner.pending_signals_atomic()
        }
    }

    impl TtyOps for RecordingSignalWorld {}

    impl HostInfo for RecordingSignalWorld {
        fn pid(&self) -> Pid {
            self.inner.pid()
        }
    }

    impl NetOps for RecordingSignalWorld {}

    #[test]
    fn kill_jobspec_signals_pids_directly_without_job_control() {
        let mut state = ShellState::new(DialectId::Zsh, false);
        let id = state.session.jobs.insert(
            Pgid(301),
            vec![Pid(301), Pid(302)],
            SmallBytes::from("sleep 10 | cat"),
            true,
        );
        state.session.jobs.set_job_control(id, false);
        let mut world = RecordingSignalWorld::new(false);
        let mut host = NoopEvalHost;

        let st = builtin_kill(&[SmallBytes::from("%1")], &mut state, &mut world, &mut host)
            .expect("kill %1");
        assert_eq!(st, ExitStatus::SUCCESS);
        assert_eq!(
            world.sent,
            vec![
                (KillTarget::Pid(Pid(301)), Signal::TERM),
                (KillTarget::Pid(Pid(302)), Signal::TERM),
            ]
        );
    }

    #[test]
    fn kill_jobspec_uses_pgid_with_pid_fallback_when_job_control_enabled() {
        let mut state = ShellState::new(DialectId::Zsh, false);
        let id = state.session.jobs.insert(
            Pgid(401),
            vec![Pid(401), Pid(402)],
            SmallBytes::from("sleep 10 | cat"),
            true,
        );
        state.session.jobs.set_job_control(id, true);
        let mut host = NoopEvalHost;

        let mut world = RecordingSignalWorld::new(false);
        let st = builtin_kill(&[SmallBytes::from("%1")], &mut state, &mut world, &mut host)
            .expect("kill %1");
        assert_eq!(st, ExitStatus::SUCCESS);
        assert_eq!(
            world.sent,
            vec![(KillTarget::Pgid(Pgid(401)), Signal::TERM)]
        );

        let mut fallback_world = RecordingSignalWorld::new(true);
        let st = builtin_kill(
            &[SmallBytes::from("%1")],
            &mut state,
            &mut fallback_world,
            &mut host,
        )
        .expect("kill %1 fallback");
        assert_eq!(st, ExitStatus::SUCCESS);
        assert_eq!(
            fallback_world.sent,
            vec![
                (KillTarget::Pgid(Pgid(401)), Signal::TERM),
                (KillTarget::Pid(Pid(401)), Signal::TERM),
                (KillTarget::Pid(Pid(402)), Signal::TERM),
            ]
        );
    }
}
