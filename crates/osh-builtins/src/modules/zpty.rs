//! `zsh/zpty` module builtin (`zpty`).

use std::time::Duration;

use osh_core::{ExitStatus, Fd, Pgid, Pid, Signal, SmallBytes};
use osh_hir::AssignScope;
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::{ShellState, Value, ZptyEntry};
use osh_sys::{ForkOutcome, KillTarget, OsWorld, SigDisp, SysError, WaitOpts, WaitStatus};
use osh_vm::{EvalHost, VmError};

use crate::flags::FlagParser;
use crate::util::{is_valid_ident, single_quote_bytes, write_all_fd, write_builtin_stderr};

const ERRNO_EIO: i32 = 5;
const ZPTY_SYNC_OK: u8 = 0;
const ZPTY_SYNC_ERR: u8 = 1;
const ZPTY_CHILD_SETUP_EXIT: ExitStatus = ExitStatus(127);
const SIG_HUP: Signal = Signal(1);
const SIG_INT: Signal = Signal(2);
const SIG_QUIT: Signal = Signal(3);
const SIG_KILL: Signal = Signal(9);
const SIG_TERM: Signal = Signal(15);
const WAITPID_EINTR_MAX_RETRIES: usize = 16;
/// 1 + 2 + 5 + 20 * 10 ms = 208 ms grace window after `SIGHUP` before `SIGKILL`.
const SIGHUP_POLL_STEPS: usize = 23;
/// Bounded post-`SIGKILL` reap window (~478 ms max) so `zpty -d` never hangs indefinitely.
const SIGKILL_POLL_STEPS: usize = 50;

#[derive(Default)]
struct ZptyFlags {
    echo: bool,
    nonblocking: bool,
    delete: bool,
    write: bool,
    read: bool,
    no_newline: bool,
    test_alive: bool,
    list_cmds: bool,
    mute_pattern: bool,
}

#[derive(Default)]
struct PendingPty {
    master_fd: Option<Fd>,
    slave_fd: Option<Fd>,
    sync_r: Option<Fd>,
    sync_w: Option<Fd>,
    child: Option<Pid>,
}

impl PendingPty {
    fn cleanup<W: OsWorld>(&mut self, world: &mut W) {
        for slot in [
            &mut self.sync_r,
            &mut self.sync_w,
            &mut self.slave_fd,
            &mut self.master_fd,
        ] {
            if let Some(fd) = slot.take() {
                let _ = world.close_fd(fd);
            }
        }
        if let Some(pid) = self.child.take() {
            let mut tmp = ZptyEntry {
                master_fd: Fd::STDIN,
                pid,
                pgid: Pgid(0),
                reaped: false,
                exit_status: None,
                nonblocking: false,
                echo: false,
                cmdline: SmallBytes::empty(),
            };
            terminate_and_reap_entry(world, &mut tmp);
        }
    }
}

/// `zpty [-eb] name cmd [arg...]` | `zpty -d [name...]` | `zpty -w [-n] name [str...]`
/// | `zpty -r [-mt] name [param [pattern]]` | `zpty -t name` | `zpty [-L]`
pub(crate) fn builtin_zpty<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut flags = ZptyFlags::default();
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'e' => flags.echo = true,
            b'b' => flags.nonblocking = true,
            b'd' => flags.delete = true,
            b'w' => flags.write = true,
            b'r' => flags.read = true,
            b'n' => flags.no_newline = true,
            b't' => flags.test_alive = true,
            b'L' => flags.list_cmds = true,
            b'm' => flags.mute_pattern = true,
            _ => return Ok(fp.bad_option(state, world, "zpty", c)),
        }
    }
    let rest = fp.rest();

    if flags.delete {
        return zpty_delete(rest, state, world);
    }
    if flags.write {
        return zpty_write(rest, flags.no_newline, state, world);
    }
    if flags.read {
        return zpty_read(rest, flags.test_alive, state, world);
    }
    if flags.test_alive {
        return zpty_test(rest, state, world);
    }
    if rest.is_empty() {
        return zpty_list(flags.list_cmds, state, world);
    }
    if rest.len() < 2 {
        write_builtin_stderr(state, world, "zpty", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    }

    zpty_spawn(
        &rest[0],
        &rest[1..],
        flags.echo,
        flags.nonblocking,
        state,
        world,
        host,
    )
}

fn zpty_spawn<W: OsWorld>(
    name: &SmallBytes,
    cmd_args: &[SmallBytes],
    echo: bool,
    nonblocking: bool,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if state.zpty_table.contains_key(name) {
        write_builtin_stderr(
            state,
            world,
            "zpty",
            &format!(
                "pty command name already used: {}",
                String::from_utf8_lossy(name.as_bytes())
            ),
        );
        return Ok(ExitStatus::FAILURE);
    }

    let mut pending = PendingPty::default();
    let (raw_master, slave_fd) = match world.open_pty(echo, nonblocking) {
        Ok(pair) => pair,
        Err(err) => {
            write_builtin_stderr(
                state,
                world,
                "zpty",
                &format!("can't open pseudo terminal: {err}"),
            );
            return Ok(ExitStatus::FAILURE);
        }
    };
    pending.master_fd = Some(raw_master);
    pending.slave_fd = Some(slave_fd);

    let min_fd = Fd::new(10).unwrap_or(Fd::STDERR);
    let master_fd = match world.dup_high_cloexec(raw_master, min_fd) {
        Ok(high) => {
            let _ = world.close_fd(raw_master);
            pending.master_fd = Some(high);
            high
        }
        Err(_) => raw_master,
    };

    let (sync_r, raw_sync_w) = match world.pipe_cloexec() {
        Ok(pair) => pair,
        Err(err) => {
            pending.cleanup(world);
            write_builtin_stderr(
                state,
                world,
                "zpty",
                &format!("can't create sync pipe: {err}"),
            );
            return Ok(ExitStatus::FAILURE);
        }
    };
    pending.sync_r = Some(sync_r);
    pending.sync_w = Some(raw_sync_w);

    // Keep sync_w above stdio (0..=2) so child `dup2(slave_fd, 0..=2)` never clobbers it.
    let sync_w = if raw_sync_w.as_raw() <= 2 {
        match world.dup_high_cloexec(raw_sync_w, min_fd) {
            Ok(high) => {
                let _ = world.close_fd(raw_sync_w);
                pending.sync_w = Some(high);
                high
            }
            Err(err) => {
                pending.cleanup(world);
                write_builtin_stderr(
                    state,
                    world,
                    "zpty",
                    &format!("can't create sync pipe: {err}"),
                );
                return Ok(ExitStatus::FAILURE);
            }
        }
    } else {
        raw_sync_w
    };

    let cmdline = format_quoted_command(cmd_args);
    match world.fork_subshell() {
        Ok(ForkOutcome::Child) => {
            osh_vm::discard_live_temp_dirfds(state, world);
            let _ = world.close_fd(sync_r);
            let _ = world.close_fd(master_fd);
            for (_, existing) in std::mem::take(&mut state.zpty_table) {
                let _ = world.close_fd(existing.master_fd);
            }
            if let Err(err) = world.setup_pty_child(slave_fd) {
                write_sync_err(world, sync_w, err);
                let _ = world.close_fd(sync_w);
                let _ = world.close_fd(slave_fd);
                world.exit_subshell(ZPTY_CHILD_SETUP_EXIT);
            }
            for sig in [SIG_HUP, SIG_INT, SIG_QUIT, SIG_TERM] {
                let _ = world.set_signal_disposition(sig, SigDisp::Default);
            }
            if write_all_fd(world, sync_w, &[ZPTY_SYNC_OK]).is_err() {
                let _ = world.close_fd(sync_w);
                world.exit_subshell(ZPTY_CHILD_SETUP_EXIT);
            }
            let _ = world.close_fd(sync_w);
            state.interactive = false;
            state.subshell_depth = state.subshell_depth.saturating_add(1);
            let status = host
                .eval_bytes(state, world, state.policy.dialect, cmdline.as_bytes())
                .unwrap_or(ExitStatus::FAILURE);
            world.exit_subshell(status);
        }
        Ok(ForkOutcome::Parent { child }) => {
            pending.child = Some(child);
            if let Some(fd) = pending.slave_fd.take() {
                let _ = world.close_fd(fd);
            }
            if let Some(fd) = pending.sync_w.take() {
                let _ = world.close_fd(fd);
            }
            let handshake = match pending.sync_r.take() {
                Some(rfd) => {
                    let res = read_sync_handshake(world, rfd);
                    let _ = world.close_fd(rfd);
                    res
                }
                None => Err(SysError::new(ERRNO_EIO, "setup_pty_child")),
            };
            if let Err(err) = handshake {
                pending.cleanup(world);
                write_builtin_stderr(
                    state,
                    world,
                    "zpty",
                    &format!("can't set up pseudo terminal: {err}"),
                );
                return Ok(ExitStatus::FAILURE);
            }
            let Some(master_fd) = pending.master_fd.take() else {
                pending.cleanup(world);
                write_builtin_stderr(state, world, "zpty", "can't open pseudo terminal");
                return Ok(ExitStatus::FAILURE);
            };
            let _ = pending.child.take();
            state.zpty_table.insert(
                name.clone(),
                ZptyEntry {
                    master_fd,
                    pid: child,
                    pgid: Pgid(child.0),
                    reaped: false,
                    exit_status: None,
                    nonblocking,
                    echo,
                    cmdline,
                },
            );
            Ok(ExitStatus::SUCCESS)
        }
        Err(err) => {
            pending.cleanup(world);
            write_builtin_stderr(state, world, "zpty", &format!("fork failed: {err}"));
            Ok(ExitStatus::FAILURE)
        }
    }
}

fn write_sync_err<W: OsWorld>(world: &mut W, sync_w: Fd, err: SysError) {
    let mut msg = [0u8; 5];
    msg[0] = ZPTY_SYNC_ERR;
    msg[1..5].copy_from_slice(&err.errno().to_le_bytes());
    let _ = write_all_fd(world, sync_w, &msg);
}

fn read_sync_handshake<W: OsWorld>(world: &mut W, sync_r: Fd) -> Result<(), SysError> {
    let mut buf = [0u8; 5];
    let mut len = 0usize;
    while len < buf.len() {
        match world.read_fd(sync_r, &mut buf[len..]) {
            Ok(0) => break,
            Ok(n) => {
                len += n;
                if buf[0] == ZPTY_SYNC_OK {
                    break;
                }
            }
            Err(err) if err.is_interrupted() => continue,
            Err(err) => return Err(err),
        }
    }
    if len >= 1 && buf[0] == ZPTY_SYNC_OK {
        return Ok(());
    }
    if len >= 5 && buf[0] == ZPTY_SYNC_ERR {
        let errno = i32::from_le_bytes([buf[1], buf[2], buf[3], buf[4]]);
        return Err(SysError::new(errno, "setup_pty_child"));
    }
    Err(SysError::new(ERRNO_EIO, "setup_pty_child"))
}

fn report_no_such_pty<W: OsWorld>(state: &ShellState, world: &mut W, name: &SmallBytes) {
    write_builtin_stderr(
        state,
        world,
        "zpty",
        &format!(
            "no such pty command: {}",
            String::from_utf8_lossy(name.as_bytes())
        ),
    );
}

fn zpty_write<W: OsWorld>(
    rest: &[SmallBytes],
    no_newline: bool,
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let Some(name) = rest.first() else {
        write_builtin_stderr(state, world, "zpty", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    };
    let Some(master_fd) = state.zpty_table.get(name).map(|e| e.master_fd) else {
        report_no_such_pty(state, world, name);
        return Ok(ExitStatus::FAILURE);
    };

    if rest.len() > 1 {
        let mut payload = Vec::new();
        for (idx, part) in rest[1..].iter().enumerate() {
            if idx > 0 {
                payload.push(b' ');
            }
            payload.extend_from_slice(part.as_bytes());
        }
        if !no_newline {
            payload.push(b'\n');
        }
        if write_all_fd(world, master_fd, &payload).is_err() {
            if let Some(entry) = state.zpty_table.get_mut(name) {
                let _ = poll_reap_entry(world, entry);
            }
            return Ok(ExitStatus::FAILURE);
        }
        return Ok(ExitStatus::SUCCESS);
    }

    let mut buf = [0u8; 4096];
    loop {
        match world.read_fd(Fd::STDIN, &mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if write_all_fd(world, master_fd, &buf[..n]).is_err() {
                    if let Some(entry) = state.zpty_table.get_mut(name) {
                        let _ = poll_reap_entry(world, entry);
                    }
                    return Ok(ExitStatus::FAILURE);
                }
            }
            Err(err) if err.is_interrupted() => continue,
            Err(_) => return Ok(ExitStatus::FAILURE),
        }
    }
    Ok(ExitStatus::SUCCESS)
}

fn zpty_read<W: OsWorld>(
    rest: &[SmallBytes],
    nonblocking_check: bool,
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let Some(name) = rest.first() else {
        write_builtin_stderr(state, world, "zpty", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    };
    let Some(master_fd) = state.zpty_table.get(name).map(|e| e.master_fd) else {
        report_no_such_pty(state, world, name);
        return Ok(ExitStatus::FAILURE);
    };

    let param_name = rest.get(1);
    if let Some(p) = param_name
        && !is_valid_ident(p.as_bytes())
    {
        write_builtin_stderr(state, world, "zpty", "invalid parameter name");
        return Ok(ExitStatus::FAILURE);
    }
    let pattern = rest.get(2);

    if nonblocking_check {
        let ready = world.poll_readable(&[master_fd], 0).unwrap_or_default();
        if !ready.iter().any(|r| r.readable) {
            if ready.iter().any(|r| r.hangup || r.error)
                && let Some(entry) = state.zpty_table.get_mut(name)
            {
                let _ = poll_reap_entry(world, entry);
            }
            return Ok(ExitStatus::FAILURE);
        }
    }

    let mut data = Vec::new();
    let mut chunk = [0u8; 4096];
    if let Some(pat_arg) = pattern {
        let pat = compile_pattern_bytes(
            pat_arg.as_bytes(),
            PatternOpts {
                extended_glob: state.syntax.extended_glob,
                ksh_glob: state.syntax.ksh_glob,
                nocase: state.policy.glob_nocase,
            },
        );
        loop {
            match read_pty_chunk(world, master_fd, &mut chunk) {
                PtyRead::Bytes(n) => {
                    data.extend_from_slice(&chunk[..n]);
                    if pat.is_match(&data) {
                        break;
                    }
                }
                PtyRead::Eof => {
                    if let Some(entry) = state.zpty_table.get_mut(name) {
                        let _ = poll_reap_entry(world, entry);
                    }
                    if pat.is_match(&data) {
                        break;
                    }
                    return Ok(ExitStatus::FAILURE);
                }
                PtyRead::WouldBlock => {
                    if pat.is_match(&data) {
                        break;
                    }
                    return Ok(ExitStatus::FAILURE);
                }
            }
        }
    } else {
        match read_pty_chunk(world, master_fd, &mut chunk) {
            PtyRead::Bytes(n) => data.extend_from_slice(&chunk[..n]),
            PtyRead::Eof => {
                if let Some(entry) = state.zpty_table.get_mut(name) {
                    let _ = poll_reap_entry(world, entry);
                }
                return Ok(ExitStatus::FAILURE);
            }
            PtyRead::WouldBlock => return Ok(ExitStatus::FAILURE),
        }
    }

    if let Some(var_name) = param_name {
        let sym = state.intern(var_name.as_bytes());
        let policy = state.policy.clone();
        state.scopes.set_var(
            sym,
            Value::Scalar(SmallBytes::from(data)),
            AssignScope::Default,
            &policy,
        )?;
    } else {
        write_all_fd(world, Fd::STDOUT, &data)?;
    }
    Ok(ExitStatus::SUCCESS)
}

enum PtyRead {
    Bytes(usize),
    Eof,
    WouldBlock,
}

fn read_pty_chunk<W: OsWorld>(world: &mut W, fd: Fd, buf: &mut [u8]) -> PtyRead {
    loop {
        match world.read_fd(fd, buf) {
            Ok(0) => return PtyRead::Eof,
            Ok(n) => return PtyRead::Bytes(n),
            Err(err) if err.is_interrupted() => continue,
            Err(err) if err.is_would_block() => return PtyRead::WouldBlock,
            Err(err) if err.errno() == ERRNO_EIO => return PtyRead::Eof,
            Err(_) => return PtyRead::Eof,
        }
    }
}

fn zpty_delete<W: OsWorld>(
    rest: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let targets: Vec<SmallBytes> = if rest.is_empty() {
        state.zpty_table.keys().cloned().collect()
    } else {
        rest.to_vec()
    };

    let mut status = ExitStatus::SUCCESS;
    for name in targets {
        let Some(mut entry) = state.zpty_table.remove(&name) else {
            report_no_such_pty(state, world, &name);
            status = ExitStatus::FAILURE;
            continue;
        };
        let _ = world.close_fd(entry.master_fd);
        terminate_and_reap_entry(world, &mut entry);
    }
    Ok(status)
}

fn zpty_test<W: OsWorld>(
    rest: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let Some(name) = rest.first() else {
        write_builtin_stderr(state, world, "zpty", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    };
    let Some(entry) = state.zpty_table.get_mut(name) else {
        return Ok(ExitStatus::FAILURE);
    };
    let alive = matches!(poll_reap_entry(world, entry), ReapPoll::Alive);
    Ok(if alive {
        ExitStatus::SUCCESS
    } else {
        ExitStatus::FAILURE
    })
}

fn zpty_list<W: OsWorld>(
    as_commands: bool,
    state: &ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut out = Vec::new();
    for (name, entry) in &state.zpty_table {
        if as_commands {
            out.extend_from_slice(b"zpty ");
            if entry.echo {
                out.extend_from_slice(b"-e ");
            }
            if entry.nonblocking {
                out.extend_from_slice(b"-b ");
            }
            out.extend_from_slice(name.as_bytes());
            out.push(b' ');
            out.extend_from_slice(entry.cmdline.as_bytes());
        } else {
            out.push(b'(');
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(b"): ");
            out.extend_from_slice(entry.cmdline.as_bytes());
        }
        out.push(b'\n');
    }
    if !out.is_empty() {
        write_all_fd(world, Fd::STDOUT, &out)?;
    }
    Ok(ExitStatus::SUCCESS)
}

enum ReapPoll {
    Alive,
    Reaped,
    Error,
}

fn wait_pid_eintr<W: OsWorld>(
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

fn poll_reap_entry<W: OsWorld>(world: &mut W, entry: &mut ZptyEntry) -> ReapPoll {
    if entry.reaped {
        return ReapPoll::Reaped;
    }
    match wait_pid_eintr(
        world,
        entry.pid,
        WaitOpts {
            nohang: true,
            untraced: false,
        },
    ) {
        Ok(WaitStatus::Running | WaitStatus::Stopped(_)) => ReapPoll::Alive,
        Ok(WaitStatus::Exited(code)) => {
            entry.mark_reaped(Some(code.code()));
            ReapPoll::Reaped
        }
        Ok(WaitStatus::Signaled(sig)) => {
            entry.mark_reaped(Some(128 + sig.0));
            ReapPoll::Reaped
        }
        Err(err) if err.is_no_child() => {
            entry.mark_reaped(None);
            ReapPoll::Reaped
        }
        Err(_) => ReapPoll::Error,
    }
}

fn terminate_and_reap_entry<W: OsWorld>(world: &mut W, entry: &mut ZptyEntry) {
    if entry.reaped {
        return;
    }
    if !matches!(poll_reap_entry(world, entry), ReapPoll::Alive) {
        return;
    }
    send_pty_signal(world, entry.pgid, entry.pid, SIG_HUP);
    if wait_reap_bounded(world, entry, SIGHUP_POLL_STEPS) {
        return;
    }
    send_pty_signal(world, entry.pgid, entry.pid, SIG_KILL);
    let _ = wait_reap_bounded(world, entry, SIGKILL_POLL_STEPS);
}

fn send_pty_signal<W: OsWorld>(world: &mut W, pgid: Pgid, pid: Pid, sig: Signal) {
    if pgid.0 > 0 {
        let _ = world.send_signal(KillTarget::Pgid(pgid), sig);
    }
    let _ = world.send_signal(KillTarget::Pid(pid), sig);
}

fn wait_reap_bounded<W: OsWorld>(world: &mut W, entry: &mut ZptyEntry, max_steps: usize) -> bool {
    if !matches!(poll_reap_entry(world, entry), ReapPoll::Alive) {
        return true;
    }
    for step in 0..max_steps {
        std::thread::sleep(Duration::from_millis(poll_delay_ms(step)));
        if !matches!(poll_reap_entry(world, entry), ReapPoll::Alive) {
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

fn format_quoted_command(args: &[SmallBytes]) -> SmallBytes {
    let mut out = Vec::new();
    for (idx, arg) in args.iter().enumerate() {
        if idx > 0 {
            out.push(b' ');
        }
        out.extend_from_slice(&single_quote_bytes(arg.as_bytes()));
    }
    SmallBytes::from(out)
}

#[cfg(test)]
#[path = "tests_zpty.rs"]
mod tests;
