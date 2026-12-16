//! Job control, signal, `autoload`, and `zmodload` builtins.

use osh_core::{ExitStatus, Fd, JobId, NulFreeBytes, Pgid, Pid, Signal, SmallBytes};
use osh_state::{AutoloadSpec, JobState, ModuleState, ShellState};
use osh_sys::{KillTarget, OpenFlags, OsWorld, WaitOpts, WaitStatus};
use osh_vm::{EvalHost, VmError};

use crate::util::{
    SIGNALS, get_var_scalar, parse_int_arg, parse_signal, signal_name, write_all_fd, write_stderr,
};

/// Sorted table of all standard Zsh 5.9.2 modules recognized by `zmodload`.
pub(crate) const KNOWN_ZSH_MODULES: &[&[u8]] = &[
    b"zsh/attr",
    b"zsh/cap",
    b"zsh/clone",
    b"zsh/compctl",
    b"zsh/complete",
    b"zsh/complist",
    b"zsh/computil",
    b"zsh/curses",
    b"zsh/datetime",
    b"zsh/db/gdbm",
    b"zsh/deltochar",
    b"zsh/example",
    b"zsh/files",
    b"zsh/langinfo",
    b"zsh/main",
    b"zsh/mapfile",
    b"zsh/mathfunc",
    b"zsh/nearcolor",
    b"zsh/net/socket",
    b"zsh/net/tcp",
    b"zsh/newuser",
    b"zsh/param/private",
    b"zsh/parameter",
    b"zsh/pcre",
    b"zsh/regex",
    b"zsh/rlimits",
    b"zsh/sched",
    b"zsh/stat",
    b"zsh/system",
    b"zsh/termcap",
    b"zsh/terminfo",
    b"zsh/watch",
    b"zsh/zftp",
    b"zsh/zle",
    b"zsh/zleparameter",
    b"zsh/zprof",
    b"zsh/zpty",
    b"zsh/zselect",
    b"zsh/zutil",
];

/// `jobs [-lprs] [job ...]`
pub(crate) fn builtin_jobs<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut pids_only = false;
    let mut long_fmt = false;
    let mut running_only = false;
    let mut stopped_only = false;
    let mut idx = 0usize;

    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            idx += 1;
            break;
        }
        if b.len() < 2 || b[0] != b'-' {
            break;
        }
        for &c in &b[1..] {
            match c {
                b'p' => pids_only = true,
                b'l' => long_fmt = true,
                b'r' => running_only = true,
                b's' => stopped_only = true,
                b'd' | b'Z' => {}
                _ => {
                    write_stderr(world, "jobs", &format!("bad option: -{}", char::from(c)));
                    return Ok(ExitStatus::FAILURE);
                }
            }
        }
        idx += 1;
    }

    poll_job_states(state, world);

    let filter_ids: Option<Vec<JobId>> = if idx < args.len() {
        let mut ids = Vec::with_capacity(args.len() - idx);
        for spec in &args[idx..] {
            let Some(id) = resolve_jobs_spec(state, spec.as_bytes()) else {
                write_stderr(
                    world,
                    "jobs",
                    &format!("no such job: {}", String::from_utf8_lossy(spec.as_bytes())),
                );
                return Ok(ExitStatus::FAILURE);
            };
            ids.push(id);
        }
        Some(ids)
    } else {
        None
    };

    let mut out = Vec::new();
    let mut shown_done = Vec::new();
    for (&id, entry) in state.jobs.iter() {
        if let Some(ref wanted) = filter_ids
            && !wanted.contains(&id)
        {
            continue;
        }
        if running_only && !stopped_only && !matches!(entry.state, JobState::Running) {
            continue;
        }
        if stopped_only && !running_only && !matches!(entry.state, JobState::Stopped(_)) {
            continue;
        }
        if matches!(entry.state, JobState::Done(_)) {
            shown_done.push(id);
        }
        if pids_only {
            out.extend_from_slice(format!("{}\n", entry.pgid.0).as_bytes());
            continue;
        }
        let marker = if state.jobs.current() == Some(id) {
            '+'
        } else if state.jobs.previous() == Some(id) {
            '-'
        } else {
            ' '
        };
        let state_str = match entry.state {
            JobState::Running => "running",
            JobState::Stopped(_) => "suspended",
            JobState::Done(_) => "done",
        };
        let line = if long_fmt {
            format!(
                "[{}]  {marker} {} {state_str}  {}\n",
                id.0,
                entry.pgid.0,
                String::from_utf8_lossy(entry.command.as_bytes())
            )
        } else {
            format!(
                "[{}]  {marker} {state_str}  {}\n",
                id.0,
                String::from_utf8_lossy(entry.command.as_bytes())
            )
        };
        out.extend_from_slice(line.as_bytes());
    }
    for id in shown_done {
        let _ = state.jobs.remove(id);
    }
    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(ExitStatus::SUCCESS)
}

fn poll_job_states<W: OsWorld>(state: &mut ShellState, world: &mut W) {
    let active: Vec<(JobId, Vec<Pid>)> = state
        .jobs
        .iter()
        .filter(|(_, e)| !matches!(e.state, JobState::Done(_)))
        .map(|(&id, e)| (id, e.pids.clone()))
        .collect();
    let opts = WaitOpts {
        nohang: true,
        untraced: true,
    };
    for (id, pids) in active {
        if pids.is_empty() {
            continue;
        }
        let (mut stopped_sig, mut done_status, mut all_finished) = (None, None, true);
        for pid in pids {
            match world.wait_pid(pid, opts) {
                Ok(WaitStatus::Running) | Err(_) => all_finished = false,
                Ok(WaitStatus::Stopped(sig)) => {
                    stopped_sig = Some(sig);
                    all_finished = false;
                }
                Ok(WaitStatus::Exited(st)) => done_status = Some(st),
                Ok(WaitStatus::Signaled(sig)) => done_status = Some(ExitStatus::from_signal(sig)),
            }
        }
        if let Some(sig) = stopped_sig {
            state.jobs.update_state(id, JobState::Stopped(sig));
        } else if all_finished && let Some(st) = done_status {
            state.jobs.update_state(id, JobState::Done(st));
        }
    }
}

fn resolve_jobs_spec(state: &ShellState, raw: &[u8]) -> Option<JobId> {
    let s = String::from_utf8_lossy(raw);
    if let Some(rest) = s.strip_prefix('%') {
        return match rest {
            "" | "+" | "%" => state.jobs.current(),
            "-" => state.jobs.previous(),
            _ => rest
                .parse::<u32>()
                .ok()
                .map(JobId)
                .filter(|&id| state.jobs.get(id).is_some()),
        };
    }
    parse_int_arg(raw)
        .and_then(|v| i32::try_from(v).ok())
        .and_then(|n| state.jobs.find_by_pid(Pid(n)).map(|e| e.id))
}

/// `wait [pid | %job ...]`
pub(crate) fn builtin_wait<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if args.is_empty() {
        let pids: Vec<(JobId, Vec<Pid>)> = state
            .jobs
            .iter()
            .filter(|(_, e)| matches!(e.state, JobState::Running))
            .map(|(&id, e)| (id, e.pids.clone()))
            .collect();
        for (id, jpids) in pids {
            let last = jpids
                .into_iter()
                .fold(ExitStatus::SUCCESS, |_, pid| wait_one(world, pid));
            state.jobs.update_state(id, JobState::Done(last));
        }
        let _ = state.jobs.reap_done();
        return Ok(ExitStatus::SUCCESS);
    }

    let mut last_status = ExitStatus::SUCCESS;
    for arg in args {
        if arg.as_bytes().starts_with(b"%") {
            let Some(id) = resolve_jobs_spec(state, arg.as_bytes()) else {
                return Ok(ExitStatus::NOT_FOUND);
            };
            let Some(entry) = state.jobs.get(id).cloned() else {
                return Ok(ExitStatus::NOT_FOUND);
            };
            last_status = match entry.state {
                JobState::Done(st) => st,
                _ => entry
                    .pids
                    .into_iter()
                    .fold(last_status, |_, pid| wait_one(world, pid)),
            };
            state.jobs.update_state(id, JobState::Done(last_status));
            state.jobs.remove(id);
        } else if let Some(pid_num) =
            parse_int_arg(arg.as_bytes()).and_then(|n| i32::try_from(n).ok())
        {
            let pid = Pid(pid_num);
            last_status = wait_one(world, pid);
            if let Some(id) = state.jobs.find_by_pid(pid).map(|e| e.id) {
                state.jobs.update_state(id, JobState::Done(last_status));
                state.jobs.remove(id);
            }
        } else {
            write_stderr(
                world,
                "wait",
                &format!("invalid pid: {}", String::from_utf8_lossy(arg.as_bytes())),
            );
            return Ok(ExitStatus::FAILURE);
        }
    }
    Ok(last_status)
}

fn wait_one<W: OsWorld>(world: &mut W, pid: Pid) -> ExitStatus {
    loop {
        match world.wait_pid(pid, WaitOpts::default()) {
            Ok(WaitStatus::Exited(st)) => return st,
            Ok(WaitStatus::Signaled(sig)) => return ExitStatus::from_signal(sig),
            Ok(WaitStatus::Stopped(sig)) => return ExitStatus::from_signal(sig),
            Ok(WaitStatus::Running) => continue,
            Err(err) if err.is_interrupted() => continue,
            Err(_) => return ExitStatus::NOT_FOUND,
        }
    }
}

/// `kill [-s sig | -SIG | -l [sig]] pid ...`
pub(crate) fn builtin_kill<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if args.is_empty() {
        write_stderr(world, "kill", "not enough arguments");
        return Ok(ExitStatus::FAILURE);
    }

    if args[0].as_bytes() == b"-l" {
        if let Some(spec) = args.get(1) {
            let s = String::from_utf8_lossy(spec.as_bytes());
            if let Ok(num) = s.parse::<i32>() {
                let sig_num = if num > 128 { num - 128 } else { num };
                if let Some(name) = signal_name(Signal(sig_num)) {
                    write_all_fd(world, Fd::STDOUT, format!("{name}\n").as_bytes())?;
                    return Ok(ExitStatus::SUCCESS);
                }
                return Ok(ExitStatus::FAILURE);
            }
            if let Some(sig) = parse_signal(&s) {
                write_all_fd(world, Fd::STDOUT, format!("{}\n", sig.0).as_bytes())?;
                return Ok(ExitStatus::SUCCESS);
            }
            return Ok(ExitStatus::FAILURE);
        }
        let line: Vec<&str> = SIGNALS.iter().map(|&(_, n)| n).collect();
        let mut out = line.join(" ");
        out.push('\n');
        write_all_fd(world, Fd::STDOUT, out.as_bytes())?;
        return Ok(ExitStatus::SUCCESS);
    }

    let mut sig = Signal(15); // SIGTERM
    let mut idx = 0usize;
    if let Some(first) = args.first() {
        let b = first.as_bytes();
        if b == b"-s" {
            idx += 1;
            let Some(spec) = args.get(idx) else {
                write_stderr(world, "kill", "option requires an argument: -s");
                return Ok(ExitStatus::FAILURE);
            };
            let Some(parsed) = parse_signal(&String::from_utf8_lossy(spec.as_bytes())) else {
                write_stderr(world, "kill", "unknown signal");
                return Ok(ExitStatus::FAILURE);
            };
            sig = parsed;
            idx += 1;
        } else if b == b"--" {
            idx += 1;
        } else if b.len() >= 2
            && b[0] == b'-'
            && let Some(parsed) = parse_signal(&String::from_utf8_lossy(&b[1..]))
        {
            sig = parsed;
            idx += 1;
        }
    }

    let mut status = ExitStatus::SUCCESS;
    for arg in &args[idx..] {
        let s = String::from_utf8_lossy(arg.as_bytes());
        let target = if let Some(job_spec) = s.strip_prefix('%') {
            let jid = if job_spec.is_empty() || job_spec == "+" {
                state.jobs.current()
            } else {
                job_spec.parse::<u32>().ok().map(JobId)
            };
            match jid.and_then(|id| state.jobs.get(id)) {
                Some(entry) => KillTarget::Pgid(entry.pgid),
                None => {
                    write_stderr(world, "kill", &format!("no such job: {s}"));
                    status = ExitStatus::FAILURE;
                    continue;
                }
            }
        } else if let Some(n) = parse_int_arg(arg.as_bytes()).and_then(|v| i32::try_from(v).ok()) {
            if n < 0 {
                KillTarget::Pgid(Pgid(-n))
            } else {
                KillTarget::Pid(Pid(n))
            }
        } else {
            write_stderr(world, "kill", &format!("illegal pid: {s}"));
            status = ExitStatus::FAILURE;
            continue;
        };
        if let Err(err) = world.send_signal(target, sig) {
            write_stderr(world, "kill", &err.to_string());
            status = ExitStatus::FAILURE;
        }
    }
    Ok(status)
}

/// `autoload [-UzkXqw] [+X] [func ...]`
pub(crate) fn builtin_autoload<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut spec = AutoloadSpec::default();
    let mut load_eager = false;
    let mut load_and_exec = false;
    let mut wordcode_mode = false;
    let mut idx = 0usize;

    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            idx += 1;
            break;
        }
        if b.len() < 2 || (b[0] != b'-' && b[0] != b'+') {
            break;
        }
        let is_plus = b[0] == b'+';
        for &c in &b[1..] {
            match c {
                b'U' => spec.unaliased = !is_plus,
                b'z' => {
                    spec.zsh_style = !is_plus;
                    if spec.zsh_style {
                        spec.ksh_style = false;
                    }
                }
                b'k' => {
                    spec.ksh_style = !is_plus;
                    if spec.ksh_style {
                        spec.zsh_style = false;
                    }
                }
                b'q' => spec.silent = !is_plus,
                b'X' => {
                    if is_plus {
                        load_eager = true;
                    } else {
                        load_and_exec = true;
                    }
                }
                b'w' => wordcode_mode = true,
                b't' | b'T' | b'R' | b'd' | b'M' | b'c' | b'm' | b'p' | b'r' | b'C' | b'D'
                | b'W' | b'u' => {}
                _ => {
                    write_stderr(
                        world,
                        "autoload",
                        &format!("bad option: {}", String::from_utf8_lossy(b)),
                    );
                    return Ok(ExitStatus::FAILURE);
                }
            }
        }
        idx += 1;
    }

    if wordcode_mode {
        return Ok(ExitStatus::SUCCESS);
    }

    let names = &args[idx..];
    if names.is_empty() {
        let mut entries: Vec<(&[u8], AutoloadSpec)> = state
            .autoloads
            .iter()
            .filter_map(|(&sym, &sp)| state.interner.try_resolve(sym).map(|n| (n, sp)))
            .collect();
        entries.sort_unstable_by_key(|(n, _)| *n);
        let mut out = Vec::new();
        for (name, sp) in entries {
            out.extend_from_slice(name);
            out.extend_from_slice(b" () {\n\t# undefined\n\tbuiltin autoload -X");
            if sp.unaliased {
                out.push(b'U');
            }
            if sp.zsh_style {
                out.push(b'z');
            }
            if sp.ksh_style {
                out.push(b'k');
            }
            out.extend_from_slice(b"\n}\n");
        }
        write_all_fd(world, Fd::STDOUT, &out)?;
        return Ok(ExitStatus::SUCCESS);
    }

    let search_dirs = if load_eager || load_and_exec {
        collect_fpath(state)
    } else {
        Vec::new()
    };

    let mut status = ExitStatus::SUCCESS;
    for name in names {
        let sym = state.intern(name.as_bytes());
        if load_eager || load_and_exec {
            if let Some(body) = find_fpath_file(world, &search_dirs, name.as_bytes()) {
                let mut def = Vec::with_capacity(name.len() + body.len() + 16);
                def.extend_from_slice(name.as_bytes());
                def.extend_from_slice(b" () {\n");
                def.extend_from_slice(&body);
                def.extend_from_slice(b"\n}\n");
                let dialect = state.policy.dialect;
                let saved_comments = state.syntax.interactive_comments;
                state.syntax.interactive_comments = true;
                let eval_res = host.eval_bytes(state, world, dialect, &def);
                state.syntax.interactive_comments = saved_comments;
                let _ = eval_res?;
                state.autoloads.remove(sym);
                if load_and_exec {
                    let _ = host.eval_bytes(state, world, dialect, name.as_bytes())?;
                }
            } else {
                if !spec.silent {
                    write_stderr(
                        world,
                        "autoload",
                        &format!(
                            "function definition file not found: {}",
                            String::from_utf8_lossy(name.as_bytes())
                        ),
                    );
                }
                status = ExitStatus::FAILURE;
            }
        } else {
            state.autoloads.register(sym, spec);
        }
    }
    Ok(status)
}

fn collect_fpath(state: &ShellState) -> Vec<SmallBytes> {
    if !state.fpath.is_empty() {
        return state.fpath.clone();
    }
    if let Some(sym) = state.interner.lookup(b"fpath")
        && let Some(slot) = state.scopes.get(sym, state.policy.scope_mode)
        && let Some(ref val) = slot.value
    {
        return val.as_slice_elements();
    }
    if let Some(fp) = get_var_scalar(state, b"FPATH") {
        return fp
            .as_bytes()
            .split(|&b| b == b':')
            .filter(|d| !d.is_empty())
            .map(SmallBytes::from_slice)
            .collect();
    }
    Vec::new()
}

fn find_fpath_file<W: OsWorld>(world: &mut W, dirs: &[SmallBytes], name: &[u8]) -> Option<Vec<u8>> {
    for dir in dirs {
        let mut path = dir.as_bytes().to_vec();
        if !path.ends_with(b"/") {
            path.push(b'/');
        }
        path.extend_from_slice(name);
        let Ok(nfb) = NulFreeBytes::new(path) else {
            continue;
        };
        let Ok(fd) = world.open_fd(&nfb, OpenFlags::READ_ONLY, 0) else {
            continue;
        };
        let mut content = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match world.read_fd(fd, &mut buf) {
                Ok(0) => break,
                Ok(n) => content.extend_from_slice(&buf[..n]),
                Err(e) if e.is_interrupted() => continue,
                Err(_) => break,
            }
        }
        let _ = world.close_fd(fd);
        return Some(content);
    }
    None
}

/// `zmodload [-eiuFaL] [module [feature ...]]`
pub(crate) fn builtin_zmodload<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut query_loaded = false;
    let mut ignore_loaded = false;
    let mut unload = false;
    let mut feature_mode = false;
    let mut autoload_mode = false;
    let mut list_commands = false;
    let mut idx = 0usize;

    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            idx += 1;
            break;
        }
        if b.len() < 2 || b[0] != b'-' {
            break;
        }
        for &c in &b[1..] {
            match c {
                b'e' => query_loaded = true,
                b'i' => ignore_loaded = true,
                b'u' => unload = true,
                b'F' => feature_mode = true,
                b'a' => autoload_mode = true,
                b'L' => list_commands = true,
                b'b' | b'c' | b'p' | b'f' | b'd' | b'l' | b'A' => {}
                _ => {
                    write_stderr(
                        world,
                        "zmodload",
                        &format!("bad option: {}", String::from_utf8_lossy(b)),
                    );
                    return Ok(ExitStatus::FAILURE);
                }
            }
        }
        idx += 1;
    }

    let rest = &args[idx..];
    if rest.is_empty() {
        let mut loaded: Vec<&[u8]> = state
            .modules
            .iter()
            .filter_map(|(name, &st)| (st == ModuleState::Loaded).then_some(name.as_bytes()))
            .collect();
        loaded.sort_unstable();
        let mut out = Vec::new();
        for m in loaded {
            if list_commands {
                out.extend_from_slice(b"zmodload ");
            }
            out.extend_from_slice(m);
            out.push(b'\n');
        }
        write_all_fd(world, Fd::STDOUT, &out)?;
        return Ok(ExitStatus::SUCCESS);
    }

    if query_loaded {
        for m in rest {
            let canon = canonicalize_module_name(m.as_bytes());
            if !state.modules.is_loaded(canon.as_bytes()) {
                return Ok(ExitStatus::FAILURE);
            }
        }
        return Ok(ExitStatus::SUCCESS);
    }

    if unload {
        let mut status = ExitStatus::SUCCESS;
        for m in rest {
            let canon = canonicalize_module_name(m.as_bytes());
            if state.modules.unload(canon.as_bytes()).is_none() && !ignore_loaded {
                status = ExitStatus::FAILURE;
            }
        }
        return Ok(status);
    }

    if feature_mode {
        let mod_name = canonicalize_module_name(rest[0].as_bytes());
        if !is_known_zsh_module(mod_name.as_bytes()) {
            write_stderr(
                world,
                "zmodload",
                &format!(
                    "no such module: {}",
                    String::from_utf8_lossy(rest[0].as_bytes())
                ),
            );
            return Ok(ExitStatus::FAILURE);
        }
        state.modules.load(mod_name);
        return Ok(ExitStatus::SUCCESS);
    }

    let mut status = ExitStatus::SUCCESS;
    for m in rest {
        let canon = canonicalize_module_name(m.as_bytes());
        if !is_known_zsh_module(canon.as_bytes()) {
            write_stderr(
                world,
                "zmodload",
                &format!("no such module: {}", String::from_utf8_lossy(m.as_bytes())),
            );
            status = ExitStatus::FAILURE;
            continue;
        }
        if autoload_mode {
            state.modules.autoload(canon);
        } else {
            let _ = ignore_loaded;
            state.modules.load(canon);
        }
    }
    Ok(status)
}

fn canonicalize_module_name(raw: &[u8]) -> SmallBytes {
    if raw.contains(&b'/') {
        SmallBytes::from_slice(raw)
    } else {
        let mut full = Vec::with_capacity(4 + raw.len());
        full.extend_from_slice(b"zsh/");
        full.extend_from_slice(raw);
        SmallBytes::from(full)
    }
}

/// Returns `true` when `name` is a recognized Zsh 5.9.2 module.
#[must_use]
pub(crate) fn is_known_zsh_module(name: &[u8]) -> bool {
    KNOWN_ZSH_MODULES.binary_search(&name).is_ok()
}
