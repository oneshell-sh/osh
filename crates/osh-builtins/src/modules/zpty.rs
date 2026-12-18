//! `zsh/zpty` module builtin (`zpty`).

use osh_core::{ExitStatus, Fd, Pgid, Pid, Signal, SmallBytes};
use osh_hir::AssignScope;
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::{ScopeCell, ShellState, Value, VarFlags};
use osh_sys::{ForkOutcome, KillTarget, OsWorld, SigDisp, WaitOpts, WaitStatus};
use osh_vm::{EvalHost, VmError};
use rustc_hash::FxHashMap;

use crate::flags::FlagParser;
use crate::util::{is_valid_ident, single_quote_bytes, write_all_fd, write_stderr};

const ZPTY_TABLE_VAR: &str = "__osh_zpty_table";
const ERRNO_EIO: i32 = 5;
const SIG_HUP: Signal = Signal(1);
const SIG_INT: Signal = Signal(2);
const SIG_QUIT: Signal = Signal(3);
const SIG_TERM: Signal = Signal(15);

#[derive(Clone, Debug)]
struct PtyEntry {
    master_fd: Fd,
    child_pid: Pid,
    nonblocking: bool,
    echo: bool,
    cmdline: SmallBytes,
}

impl PtyEntry {
    fn encode(&self) -> SmallBytes {
        let nb = u8::from(self.nonblocking);
        let ec = u8::from(self.echo);
        let prefix = format!(
            "{} {} {nb} {ec} ",
            self.master_fd.as_raw(),
            self.child_pid.0
        );
        let mut buf = Vec::with_capacity(prefix.len() + self.cmdline.len());
        buf.extend_from_slice(prefix.as_bytes());
        buf.extend_from_slice(self.cmdline.as_bytes());
        SmallBytes::from(buf)
    }

    fn decode(raw: &[u8]) -> Option<Self> {
        let mut parts = raw.splitn(5, |&b| b == b' ');
        let fd_i32 = std::str::from_utf8(parts.next()?)
            .ok()?
            .parse::<i32>()
            .ok()?;
        let pid_i32 = std::str::from_utf8(parts.next()?)
            .ok()?
            .parse::<i32>()
            .ok()?;
        let nb = parts.next()? == b"1";
        let ec = parts.next()? == b"1";
        let cmd = parts.next()?;
        let master_fd = Fd::new(fd_i32).ok()?;
        Some(Self {
            master_fd,
            child_pid: Pid(pid_i32),
            nonblocking: nb,
            echo: ec,
            cmdline: SmallBytes::from_slice(cmd),
        })
    }
}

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
            _ => return Ok(fp.bad_option(world, "zpty", c)),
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
        write_stderr(world, "zpty", "not enough arguments");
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
    let mut table = load_zpty_table(state);
    if table.contains_key(name) {
        write_stderr(
            world,
            "zpty",
            &format!(
                "pty command name already used: {}",
                String::from_utf8_lossy(name.as_bytes())
            ),
        );
        return Ok(ExitStatus::FAILURE);
    }

    let (raw_master, slave_fd) = match world.open_pty(echo, nonblocking) {
        Ok(pair) => pair,
        Err(err) => {
            write_stderr(world, "zpty", &format!("can't open pseudo terminal: {err}"));
            return Ok(ExitStatus::FAILURE);
        }
    };

    let min_fd = Fd::new(10).unwrap_or(Fd::STDERR);
    let master_fd = match world.dup_high_cloexec(raw_master, min_fd) {
        Ok(high) => {
            let _ = world.close_fd(raw_master);
            high
        }
        Err(_) => raw_master,
    };

    let cmdline = format_quoted_command(cmd_args);
    match world.fork_subshell() {
        Ok(ForkOutcome::Child) => {
            let _ = world.close_fd(master_fd);
            if world.setup_pty_child(slave_fd).is_err() {
                world.exit_subshell(ExitStatus::FAILURE);
            }
            for sig in [SIG_HUP, SIG_INT, SIG_QUIT, SIG_TERM] {
                let _ = world.set_signal_disposition(sig, SigDisp::Default);
            }
            state.interactive = false;
            state.subshell_depth = state.subshell_depth.saturating_add(1);
            let status = host
                .eval_bytes(state, world, state.policy.dialect, cmdline.as_bytes())
                .unwrap_or(ExitStatus::FAILURE);
            world.exit_subshell(status);
        }
        Ok(ForkOutcome::Parent { child }) => {
            let _ = world.close_fd(slave_fd);
            let entry = PtyEntry {
                master_fd,
                child_pid: child,
                nonblocking,
                echo,
                cmdline,
            };
            table.insert(name.clone(), entry.encode());
            store_zpty_table(state, table)?;
            Ok(ExitStatus::SUCCESS)
        }
        Err(err) => {
            let _ = world.close_fd(master_fd);
            let _ = world.close_fd(slave_fd);
            write_stderr(world, "zpty", &format!("fork failed: {err}"));
            Ok(ExitStatus::FAILURE)
        }
    }
}

fn zpty_write<W: OsWorld>(
    rest: &[SmallBytes],
    no_newline: bool,
    state: &ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let Some(name) = rest.first() else {
        write_stderr(world, "zpty", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    };
    let Some(entry) = lookup_pty(state, name) else {
        write_stderr(
            world,
            "zpty",
            &format!(
                "no such pty command: {}",
                String::from_utf8_lossy(name.as_bytes())
            ),
        );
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
        if write_all_fd(world, entry.master_fd, &payload).is_err() {
            return Ok(ExitStatus::FAILURE);
        }
        return Ok(ExitStatus::SUCCESS);
    }

    let mut buf = [0u8; 4096];
    loop {
        match world.read_fd(Fd::STDIN, &mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if write_all_fd(world, entry.master_fd, &buf[..n]).is_err() {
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
        write_stderr(world, "zpty", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    };
    let Some(entry) = lookup_pty(state, name) else {
        write_stderr(
            world,
            "zpty",
            &format!(
                "no such pty command: {}",
                String::from_utf8_lossy(name.as_bytes())
            ),
        );
        return Ok(ExitStatus::FAILURE);
    };

    let param_name = rest.get(1);
    if let Some(p) = param_name
        && !is_valid_ident(p.as_bytes())
    {
        write_stderr(world, "zpty", "invalid parameter name");
        return Ok(ExitStatus::FAILURE);
    }
    let pattern = rest.get(2);

    if nonblocking_check {
        let ready = world
            .poll_readable(&[entry.master_fd], 0)
            .unwrap_or_default();
        if !ready.iter().any(|r| r.readable) {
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
            match read_pty_chunk(world, entry.master_fd, &mut chunk) {
                PtyRead::Bytes(n) => {
                    data.extend_from_slice(&chunk[..n]);
                    if pat.is_match(&data) {
                        break;
                    }
                }
                PtyRead::Eof | PtyRead::WouldBlock => {
                    if pat.is_match(&data) {
                        break;
                    }
                    return Ok(ExitStatus::FAILURE);
                }
            }
        }
    } else {
        match read_pty_chunk(world, entry.master_fd, &mut chunk) {
            PtyRead::Bytes(n) => data.extend_from_slice(&chunk[..n]),
            PtyRead::Eof | PtyRead::WouldBlock => return Ok(ExitStatus::FAILURE),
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
    let mut table = load_zpty_table(state);
    let targets: Vec<SmallBytes> = if rest.is_empty() {
        table.keys().cloned().collect()
    } else {
        rest.to_vec()
    };

    let mut status = ExitStatus::SUCCESS;
    for name in targets {
        let Some(encoded) = table.remove(&name) else {
            write_stderr(
                world,
                "zpty",
                &format!(
                    "no such pty command: {}",
                    String::from_utf8_lossy(name.as_bytes())
                ),
            );
            status = ExitStatus::FAILURE;
            continue;
        };
        if let Some(entry) = PtyEntry::decode(encoded.as_bytes()) {
            let _ = world.close_fd(entry.master_fd);
            let _ = world.send_signal(KillTarget::Pgid(Pgid(entry.child_pid.0)), SIG_HUP);
            let _ = world.send_signal(KillTarget::Pid(entry.child_pid), SIG_HUP);
            let _ = world.wait_pid(entry.child_pid, WaitOpts::default());
        }
    }
    store_zpty_table(state, table)?;
    Ok(status)
}

fn zpty_test<W: OsWorld>(
    rest: &[SmallBytes],
    state: &ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let Some(name) = rest.first() else {
        write_stderr(world, "zpty", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    };
    let Some(entry) = lookup_pty(state, name) else {
        return Ok(ExitStatus::FAILURE);
    };
    let alive = matches!(
        world.wait_pid(
            entry.child_pid,
            WaitOpts {
                nohang: true,
                untraced: false,
            },
        ),
        Ok(WaitStatus::Running)
    );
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
    let table = load_zpty_table(state);
    let mut names: Vec<&SmallBytes> = table.keys().collect();
    names.sort();
    let mut out = Vec::new();
    for name in names {
        if let Some(encoded) = table.get(name)
            && let Some(entry) = PtyEntry::decode(encoded.as_bytes())
        {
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
    }
    if !out.is_empty() {
        write_all_fd(world, Fd::STDOUT, &out)?;
    }
    Ok(ExitStatus::SUCCESS)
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

fn lookup_pty(state: &ShellState, name: &SmallBytes) -> Option<PtyEntry> {
    let table = load_zpty_table(state);
    let encoded = table.get(name)?;
    PtyEntry::decode(encoded.as_bytes())
}

fn load_zpty_table(state: &ShellState) -> FxHashMap<SmallBytes, SmallBytes> {
    let Some(sym) = state.interner.lookup(ZPTY_TABLE_VAR.as_bytes()) else {
        return FxHashMap::default();
    };
    let Some(frame) = state.scopes.frames.first() else {
        return FxHashMap::default();
    };
    let Some(si) = frame.find_slot(sym) else {
        return FxHashMap::default();
    };
    let ScopeCell::Slot(slot) = &frame.slots[si] else {
        return FxHashMap::default();
    };
    match slot.value {
        Some(Value::AssocArray(ref map)) => (**map).clone(),
        _ => FxHashMap::default(),
    }
}

fn store_zpty_table(
    state: &mut ShellState,
    table: FxHashMap<SmallBytes, SmallBytes>,
) -> Result<(), VmError> {
    let sym = state.intern_str(ZPTY_TABLE_VAR);
    let policy = state.policy.clone();
    state.scopes.set_var(
        sym,
        Value::AssocArray(Box::new(table)),
        AssignScope::Global,
        &policy,
    )?;
    if let Some(fi) = state.scopes.frames.first_mut()
        && let Some(si) = fi.find_slot(sym)
        && let ScopeCell::Slot(ref mut slot) = fi.slots[si]
    {
        slot.flags |= VarFlags::HIDE;
    }
    Ok(())
}
