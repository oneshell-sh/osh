//! Child reap, signal escalation, and command quoting helpers for `zsh/zpty`.

use std::time::Duration;

use osh_core::{Pgid, Pid, Signal, SmallBytes};
use osh_state::ZptyEntry;
use osh_sys::{KillTarget, OsWorld, SysError, WaitOpts, WaitStatus};

use crate::util::single_quote_bytes;

const SIG_HUP: Signal = Signal(1);
const SIG_KILL: Signal = Signal(9);
const WAITPID_EINTR_MAX_RETRIES: usize = 16;
/// 1 + 2 + 5 + 20 * 10 ms = 208 ms grace window after `SIGHUP` before `SIGKILL`.
const SIGHUP_POLL_STEPS: usize = 23;
/// Bounded post-`SIGKILL` reap window (~478 ms max) so `zpty -d` never hangs indefinitely.
const SIGKILL_POLL_STEPS: usize = 50;

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(super) enum ReapPoll {
    Alive,
    Reaped,
    Error,
}

pub(super) fn wait_pid_eintr<W: OsWorld>(
    world: &mut W,
    pid: Pid,
    opts: WaitOpts,
) -> Result<WaitStatus, SysError> {
    let mut retries = 0usize;
    loop {
        match world.wait_pid(pid, opts) {
            Err(err) if err.is_interrupted() && retries < WAITPID_EINTR_MAX_RETRIES => {
                retries += 1;
            }
            other => return other,
        }
    }
}

pub(super) fn terminate_and_reap_pid<W: OsWorld>(
    world: &mut W,
    pid: Pid,
    pgid: Pgid,
    reaped: &mut bool,
    exit_status: &mut Option<i32>,
) {
    if *reaped
        || !matches!(
            poll_reap_pid(world, pid, reaped, exit_status),
            ReapPoll::Alive
        )
    {
        return;
    }
    send_pty_signal(world, pgid, pid, SIG_HUP);
    if wait_reap_bounded(world, pid, reaped, exit_status, SIGHUP_POLL_STEPS) {
        return;
    }
    send_pty_signal(world, pgid, pid, SIG_KILL);
    let _ = wait_reap_bounded(world, pid, reaped, exit_status, SIGKILL_POLL_STEPS);
}

pub(super) fn poll_reap_pid<W: OsWorld>(
    world: &mut W,
    pid: Pid,
    reaped: &mut bool,
    exit_status: &mut Option<i32>,
) -> ReapPoll {
    if *reaped {
        return ReapPoll::Reaped;
    }
    match wait_pid_eintr(
        world,
        pid,
        WaitOpts {
            nohang: true,
            untraced: false,
        },
    ) {
        Ok(WaitStatus::Running | WaitStatus::Stopped(_)) => ReapPoll::Alive,
        Ok(WaitStatus::Exited(code)) => {
            *reaped = true;
            *exit_status = Some(code.code());
            ReapPoll::Reaped
        }
        Ok(WaitStatus::Signaled(sig)) => {
            *reaped = true;
            *exit_status = Some(128 + sig.0);
            ReapPoll::Reaped
        }
        Err(err) if err.is_no_child() => {
            *reaped = true;
            ReapPoll::Reaped
        }
        Err(_) => ReapPoll::Error,
    }
}

pub(super) fn poll_reap_entry<W: OsWorld>(world: &mut W, entry: &mut ZptyEntry) -> ReapPoll {
    poll_reap_pid(world, entry.pid, &mut entry.reaped, &mut entry.exit_status)
}

pub(super) fn terminate_and_reap_entry<W: OsWorld>(world: &mut W, entry: &mut ZptyEntry) {
    terminate_and_reap_pid(
        world,
        entry.pid,
        entry.pgid,
        &mut entry.reaped,
        &mut entry.exit_status,
    );
}

fn send_pty_signal<W: OsWorld>(world: &mut W, pgid: Pgid, pid: Pid, sig: Signal) {
    if pgid.0 > 0 {
        let _ = world.send_signal(KillTarget::Pgid(pgid), sig);
    }
    let _ = world.send_signal(KillTarget::Pid(pid), sig);
}

fn wait_reap_bounded<W: OsWorld>(
    world: &mut W,
    pid: Pid,
    reaped: &mut bool,
    exit_status: &mut Option<i32>,
    max_steps: usize,
) -> bool {
    if !matches!(
        poll_reap_pid(world, pid, reaped, exit_status),
        ReapPoll::Alive
    ) {
        return true;
    }
    for step in 0..max_steps {
        std::thread::sleep(Duration::from_millis(poll_delay_ms(step)));
        if !matches!(
            poll_reap_pid(world, pid, reaped, exit_status),
            ReapPoll::Alive
        ) {
            return true;
        }
    }
    false
}

const fn poll_delay_ms(step: usize) -> u64 {
    match step {
        0 => 1,
        1 => 2,
        2 => 5,
        _ => 10,
    }
}

pub(super) fn format_quoted_command(args: &[SmallBytes]) -> SmallBytes {
    let mut out = Vec::new();
    for (idx, arg) in args.iter().enumerate() {
        if idx > 0 {
            out.push(b' ');
        }
        out.extend_from_slice(&single_quote_bytes(arg.as_bytes()));
    }
    SmallBytes::from(out)
}
