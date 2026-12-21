//! Zsh `zsh/clone` module builtin (`clone`).

use osh_core::{ExitStatus, NulFreeBytes, SmallBytes};
use osh_state::ShellState;
use osh_sys::{ForkOutcome, OsWorld};
use osh_vm::{EvalHost, VmError};

use crate::util::write_builtin_stderr;

/// `clone tty` — forks the shell onto `tty` as a new session leader.
pub(crate) fn builtin_clone<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if args.is_empty() {
        write_builtin_stderr(state, world, "clone", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    }
    if args.len() > 1 {
        write_builtin_stderr(state, world, "clone", "too many arguments");
        return Ok(ExitStatus::FAILURE);
    }
    let raw = args[0].as_bytes();
    let Ok(tty_path) = NulFreeBytes::new(raw.to_vec()) else {
        write_builtin_stderr(state, world, "clone", "invalid tty path");
        return Ok(ExitStatus::FAILURE);
    };
    match world.clone_to_tty(&tty_path) {
        Ok(ForkOutcome::Parent { child }) => {
            state.core.last_bg_pid = Some(child);
            Ok(ExitStatus::SUCCESS)
        }
        Ok(ForkOutcome::Child) => {
            state.core.last_bg_pid = None;
            state.session.jobs = Default::default();
            state.core.last_status = ExitStatus::SUCCESS;
            Ok(ExitStatus::SUCCESS)
        }
        Err(err) => {
            write_builtin_stderr(
                state,
                world,
                "clone",
                &format!("{}: {}", String::from_utf8_lossy(raw), err.to_io_error()),
            );
            Ok(ExitStatus::FAILURE)
        }
    }
}
