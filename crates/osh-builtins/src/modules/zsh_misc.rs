//! Remaining Zsh 5.9.2 builtins: `functions`, `disable`, `enable`, `ulimit`, `times`,
//! `disown`, `bg`, `fg`, and `vared`.

use osh_core::{DialectId, ExitStatus, Fd, JobId, Pgid, Pid, Signal, SmallBytes};
use osh_hir::AssignScope;
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::{AutoloadSpec, JobState, ShellState, Value};
use osh_sys::{KillTarget, OsWorld, WaitOpts, WaitStatus};
use osh_vm::{EvalHost, VmError};

use crate::flags::FlagParser;
use crate::util::{
    is_valid_ident, parse_int_arg, single_quote_bytes, write_all_fd, write_builtin_stderr,
};

/// `functions [-UzkutTm+] [name ...]`
pub(crate) fn builtin_functions<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut autoload_flag = false;
    let mut spec = AutoloadSpec::default();
    let mut names_only = false;
    let mut pattern_mode = false;
    let mut copy_mode = false;
    let mut math_mode = false;
    let mut math_remove = false;
    let mut math_string_arg = false;
    let mut set_trace_t: Option<bool> = None;
    let mut set_trace_cap_t: Option<bool> = None;
    let mut set_warn_nested: Option<bool> = None;
    let mut tab_spaces: Option<usize> = None;
    let mut fp = FlagParser::new(args).with_plus();
    loop {
        if fp.take_raw_if(|b| b == b"+").is_some() {
            names_only = true;
            continue;
        }
        let Some((is_plus, c)) = fp.next_flag() else {
            break;
        };
        if is_plus && !matches!(c, b't' | b'T' | b'W') {
            names_only = true;
        }
        match c {
            b'u' => autoload_flag = !is_plus,
            b'U' => {
                spec.unaliased = !is_plus;
                autoload_flag = true;
            }
            b'z' => spec.zsh_style = !is_plus,
            b'k' => spec.ksh_style = !is_plus,
            b'm' => pattern_mode = true,
            b'c' => copy_mode = !is_plus,
            b't' => set_trace_t = Some(!is_plus),
            b'T' => set_trace_cap_t = Some(!is_plus),
            b'M' => {
                math_mode = true;
                math_remove = is_plus;
            }
            b's' => math_string_arg = !is_plus,
            b'x' => {
                let Some(num_bytes) = fp.take_arg() else {
                    write_builtin_stderr(state, world, "functions", "number expected after -x");
                    return Ok(ExitStatus::FAILURE);
                };
                let Some(n) = std::str::from_utf8(num_bytes)
                    .ok()
                    .and_then(|s| s.parse::<usize>().ok())
                else {
                    write_builtin_stderr(
                        state,
                        world,
                        "functions",
                        &format!(
                            "number expected after -x: {}",
                            String::from_utf8_lossy(num_bytes)
                        ),
                    );
                    return Ok(ExitStatus::FAILURE);
                };
                tab_spaces = Some(n);
            }
            b'w' | b'X' => {}
            b'W' => set_warn_nested = Some(!is_plus),
            _ => return Ok(fp.bad_option(state, world, "functions", c)),
        }
    }

    let rest = fp.rest();
    if math_mode {
        return crate::system::autoload_cmd::handle_functions_math(
            rest,
            math_remove,
            math_string_arg,
            state,
            world,
        );
    }
    if copy_mode {
        return crate::vars::format::copy_function_entry(rest, state, world, host);
    }
    if (set_trace_t.is_some() || set_trace_cap_t.is_some() || set_warn_nested.is_some())
        && !rest.is_empty()
        && !pattern_mode
    {
        return crate::vars::format::apply_function_trace_flags(
            rest,
            set_trace_t,
            set_trace_cap_t,
            set_warn_nested,
            state,
        );
    }
    if autoload_flag && !rest.is_empty() && !names_only && !pattern_mode {
        for name in rest {
            let sym = state.intern(name.as_bytes());
            state.autoloads.register(sym, spec.clone());
        }
        return Ok(ExitStatus::SUCCESS);
    }

    let mut all_names: Vec<(&[u8], bool)> = Vec::new();
    for (&sym, _) in state.functions.iter() {
        if let Some(n) = state.interner.try_resolve(sym) {
            all_names.push((n, false));
        }
    }
    for (&sym, _) in state.autoloads.iter() {
        if let Some(n) = state.interner.try_resolve(sym)
            && !all_names.iter().any(|&(existing, _)| existing == n)
        {
            all_names.push((n, true));
        }
    }
    all_names.sort_unstable_by_key(|(n, _)| *n);

    let mut selected: Vec<(&[u8], bool)> = Vec::new();
    let mut status = ExitStatus::SUCCESS;
    if rest.is_empty() {
        selected = all_names;
    } else if pattern_mode {
        let popts = PatternOpts::of(&state.syntax, state.policy.glob_nocase);
        for pat_arg in rest {
            let pat = compile_pattern_bytes(pat_arg.as_bytes(), popts);
            for &(name, is_auto) in &all_names {
                if pat.is_match(name) && !selected.iter().any(|&(s, _)| s == name) {
                    selected.push((name, is_auto));
                }
            }
        }
    } else {
        for want in rest {
            if let Some(&pair) = all_names.iter().find(|&&(n, _)| n == want.as_bytes()) {
                selected.push(pair);
            } else {
                status = ExitStatus::FAILURE;
            }
        }
    }

    let mut out = Vec::new();
    for (name, is_auto) in selected {
        if names_only {
            out.extend_from_slice(name);
            out.push(b'\n');
            continue;
        }
        if is_auto {
            let aspec = state
                .interner
                .lookup(name)
                .and_then(|sym| state.autoloads.get(sym))
                .cloned()
                .unwrap_or_default();
            crate::vars::format::format_autoload_entry(name, &aspec, tab_spaces, state, &mut out);
        } else if let Some(sym) = state.interner.lookup(name)
            && let Some(entry) = state.functions.get(sym)
        {
            crate::vars::format::format_function_entry(name, entry, tab_spaces, state, &mut out);
        } else {
            out.extend_from_slice(name);
            out.extend_from_slice(b" () {\n\t# function\n}\n");
        }
    }
    if !out.is_empty() {
        write_all_fd(world, Fd::STDOUT, &out)?;
    }
    Ok(status)
}

/// `disable [-afmrp] [name ...]`
pub(crate) fn builtin_disable<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    toggle_disabled("disable", args, true, state, world)
}

/// `enable [-afmrp] [name ...]`
pub(crate) fn builtin_enable<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    toggle_disabled("enable", args, false, state, world)
}

fn toggle_disabled<W: OsWorld>(
    cmd_name: &str,
    args: &[SmallBytes],
    mut disable: bool,
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let is_bash_enable = cmd_name == "enable" && state.policy.dialect == osh_core::DialectId::Bash;
    let mut reswords = false;
    let mut patterns = false;
    let mut show_all = false;
    let mut special_only = false;
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'n' if is_bash_enable => disable = true,
            b'a' if is_bash_enable => show_all = true,
            b's' if is_bash_enable => special_only = true,
            b'r' if !is_bash_enable => reswords = true,
            b'p' if !is_bash_enable => patterns = true,
            b'p' if is_bash_enable => {}
            b'a' | b'f' | b'm' | b's' => {}
            _ => return Ok(fp.bad_option(state, world, cmd_name, c)),
        }
    }
    let rest = fp.rest();
    if is_bash_enable && rest.is_empty() {
        let mut out = Vec::new();
        for name in
            crate::registry::BuiltinRegistry::builtin_names_for_dialect(osh_core::DialectId::Bash)
        {
            if special_only && !crate::registry::BuiltinRegistry::is_special(name) {
                continue;
            }
            let is_dis = state.disabled_builtins.contains(name);
            if show_all || is_dis == disable {
                out.extend_from_slice(if is_dis { b"enable -n " } else { b"enable " });
                out.extend_from_slice(name);
                out.push(b'\n');
            }
        }
        write_all_fd(world, Fd::STDOUT, &out)?;
        return Ok(ExitStatus::SUCCESS);
    }
    if rest.is_empty() {
        if patterns {
            if !state.disabled_patterns.is_empty() {
                let mut pats: Vec<&[u8]> = state
                    .disabled_patterns
                    .iter()
                    .map(SmallBytes::as_bytes)
                    .collect();
                pats.sort_unstable_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
                let mut out = Vec::new();
                for (i, p) in pats.iter().enumerate() {
                    if i > 0 {
                        out.push(b' ');
                    }
                    out.extend_from_slice(&single_quote_bytes(p));
                }
                out.push(b'\n');
                write_all_fd(world, Fd::STDOUT, &out)?;
            }
            return Ok(ExitStatus::SUCCESS);
        }
        let mut names: Vec<&[u8]> = if reswords {
            state
                .disabled_reswords
                .iter()
                .map(SmallBytes::as_bytes)
                .collect()
        } else {
            state
                .disabled_builtins
                .iter()
                .map(SmallBytes::as_bytes)
                .collect()
        };
        names.sort_unstable();
        let mut out = Vec::new();
        for n in names {
            out.extend_from_slice(n);
            out.push(b'\n');
        }
        write_all_fd(world, Fd::STDOUT, &out)?;
        return Ok(ExitStatus::SUCCESS);
    }

    if patterns {
        for name in rest {
            if disable {
                state.disabled_patterns.insert(name.clone());
            } else {
                state.disabled_patterns.remove(name.as_bytes());
            }
        }
    } else if reswords {
        for name in rest {
            if disable {
                state.disabled_reswords.insert(name.clone());
            } else {
                state.disabled_reswords.remove(name.as_bytes());
            }
        }
    } else {
        for name in rest {
            if disable {
                state.disabled_builtins.insert(name.clone());
            } else {
                state.disabled_builtins.remove(name.as_bytes());
            }
        }
    }
    Ok(ExitStatus::SUCCESS)
}

/// `times`
pub(crate) fn builtin_times<W: OsWorld>(
    _args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let digits = match state.policy.dialect {
        DialectId::Zsh => 2,
        _ => 3,
    };
    let text = |time: std::time::Duration| {
        let seconds = time.as_secs_f64();
        let minutes = (seconds / 60.0).floor();
        format!("{minutes}m{:.digits$}s", seconds - minutes * 60.0)
    };
    let (own, children) = world.cpu_times_split();
    let out: String = [own, children]
        .map(|spent| format!("{} {}\n", text(spent.user), text(spent.system)))
        .concat();
    write_all_fd(world, Fd::STDOUT, out.as_bytes())?;
    Ok(ExitStatus::SUCCESS)
}

/// `disown [-ah] [job ...]`
pub(crate) fn builtin_disown<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut all = false;
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        if c == b'a' {
            all = true;
        }
    }
    if all {
        let ids: Vec<JobId> = state.jobs.iter().map(|(&id, _)| id).collect();
        for id in ids {
            let _ = state.jobs.remove(id);
        }
        return Ok(ExitStatus::SUCCESS);
    }
    let rest = fp.rest();
    if rest.is_empty() {
        let Some(cur) = resolve_job_or_err("disown", None, state, world) else {
            return Ok(ExitStatus::FAILURE);
        };
        let _ = state.jobs.remove(cur);
        return Ok(ExitStatus::SUCCESS);
    }
    let mut status = ExitStatus::SUCCESS;
    for spec in rest {
        if let Some(id) = resolve_job_or_err("disown", Some(spec.as_bytes()), state, world) {
            let _ = state.jobs.remove(id);
        } else {
            status = ExitStatus::FAILURE;
        }
    }
    Ok(status)
}

#[cfg(target_os = "linux")]
const SIG_CONT: Signal = Signal(18);
#[cfg(not(target_os = "linux"))]
const SIG_CONT: Signal = Signal(19);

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

/// `bg [job ...]`
pub(crate) fn builtin_bg<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if args.is_empty() {
        let Some(id) = resolve_job_or_err("bg", None, state, world) else {
            return Ok(ExitStatus::FAILURE);
        };
        return resume_bg_job(id, state, world);
    }

    let mut status = ExitStatus::SUCCESS;
    for spec in args {
        let Some(id) = resolve_job_or_err("bg", Some(spec.as_bytes()), state, world) else {
            status = ExitStatus::FAILURE;
            continue;
        };
        if resume_bg_job(id, state, world)? != ExitStatus::SUCCESS {
            status = ExitStatus::FAILURE;
        }
    }
    Ok(status)
}

fn emit_job_continued<W: OsWorld>(state: &ShellState, id: JobId, cmd: &[u8], world: &mut W) {
    let marker = job_marker(state, id);
    let msg = format!(
        "[{}]  {marker} continued  {}\n",
        id.0,
        String::from_utf8_lossy(cmd)
    );
    let _ = write_all_fd(world, Fd::STDERR, msg.as_bytes());
}

fn resume_bg_job<W: OsWorld>(
    id: JobId,
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let Some(entry) = state.jobs.get(id).cloned() else {
        write_builtin_stderr(state, world, "bg", "no such job");
        return Ok(ExitStatus::FAILURE);
    };
    if state.policy.dialect == osh_core::DialectId::Bash {
        if !state.hot_opt(osh_state::HotOptions::MONITOR) {
            write_builtin_stderr(state, world, "bg", "no job control");
            return Ok(ExitStatus::FAILURE);
        }
        if !entry.job_control {
            write_builtin_stderr(
                state,
                world,
                "bg",
                &format!("job {}: started without job control", id.0),
            );
            return Ok(ExitStatus::FAILURE);
        }
    }
    let _ = world.send_signal(KillTarget::Pgid(entry.pgid), SIG_CONT);
    state.jobs.update_state(id, JobState::Running);
    emit_job_continued(state, id, entry.command.as_bytes(), world);
    Ok(ExitStatus::SUCCESS)
}

/// `fg [job]`
pub(crate) fn builtin_fg<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let Some(id) = resolve_job_or_err("fg", args.first().map(SmallBytes::as_bytes), state, world)
    else {
        return Ok(ExitStatus::FAILURE);
    };
    let Some(entry) = state.jobs.get(id).cloned() else {
        write_builtin_stderr(state, world, "fg", "no such job");
        return Ok(ExitStatus::FAILURE);
    };
    if state.policy.dialect == osh_core::DialectId::Bash {
        if !state.hot_opt(osh_state::HotOptions::MONITOR) {
            write_builtin_stderr(state, world, "fg", "no job control");
            return Ok(ExitStatus::FAILURE);
        }
        if !entry.job_control {
            write_builtin_stderr(
                state,
                world,
                "fg",
                &format!("job {}: started without job control", id.0),
            );
            return Ok(ExitStatus::FAILURE);
        }
    }

    emit_job_continued(state, id, entry.command.as_bytes(), world);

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
            .send_signal(KillTarget::Pgid(entry.pgid), SIG_CONT);
        state.jobs.update_state(id, JobState::Running);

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
        state.jobs.update_state(id, JobState::Stopped(sig));
        let stop_msg = format!(
            "\n[{}]  + suspended  {}\n",
            id.0,
            String::from_utf8_lossy(entry.command.as_bytes())
        );
        let _ = write_all_fd(world, Fd::STDERR, stop_msg.as_bytes());
    } else {
        let _ = state.jobs.remove(id);
    }
    Ok(last_status)
}

fn job_marker(state: &ShellState, id: JobId) -> char {
    if state.jobs.current() == Some(id) {
        '+'
    } else if state.jobs.previous() == Some(id) {
        '-'
    } else {
        ' '
    }
}

fn resolve_job_or_err<W: OsWorld>(
    cmd: &str,
    spec: Option<&[u8]>,
    state: &ShellState,
    world: &mut W,
) -> Option<JobId> {
    match spec {
        Some(raw) => resolve_job_spec(state, raw).or_else(|| {
            write_builtin_stderr(
                state,
                world,
                cmd,
                &format!("no such job: {}", String::from_utf8_lossy(raw)),
            );
            None
        }),
        None => state.jobs.current().or_else(|| {
            write_builtin_stderr(state, world, cmd, "no current job");
            None
        }),
    }
}

fn resolve_job_spec(state: &ShellState, raw: &[u8]) -> Option<JobId> {
    let s = String::from_utf8_lossy(raw);
    if let Some(rest) = s.strip_prefix('%') {
        if rest.is_empty() || rest == "+" || rest == "%" {
            return state.jobs.current();
        }
        if rest == "-" {
            return state.jobs.previous();
        }
        if let Ok(num) = rest.parse::<u32>() {
            let id = JobId(num);
            return state.jobs.get(id).map(|_| id);
        }
        return None;
    }
    if let Some(pid_n) = parse_int_arg(raw).and_then(|v| i32::try_from(v).ok()) {
        return state.jobs.find_by_pid(Pid(pid_n)).map(|e| e.id);
    }
    None
}

/// `vared [-p prompt] [-r rprompt] [-ceh] var`
pub(crate) fn builtin_vared<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut prompt: Option<SmallBytes> = None;
    let mut create = false;
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'c' => create = true,
            b'p' => prompt = fp.take_arg().map(SmallBytes::from_slice),
            b'r' | b'M' | b'm' | b'i' | b'f' => {
                let _ = fp.take_arg();
            }
            _ => {}
        }
    }

    let Some(var) = fp.rest().first() else {
        write_builtin_stderr(state, world, "vared", "missing variable name");
        return Ok(ExitStatus::FAILURE);
    };
    if !is_valid_ident(var.as_bytes()) {
        write_builtin_stderr(state, world, "vared", "invalid variable name");
        return Ok(ExitStatus::FAILURE);
    }
    let exists = state
        .interner
        .lookup(var.as_bytes())
        .and_then(|s| state.scopes.get(s, state.policy.scope_mode))
        .is_some();
    if !exists && !create {
        write_builtin_stderr(
            state,
            world,
            "vared",
            &format!(
                "no such variable: {}",
                String::from_utf8_lossy(var.as_bytes())
            ),
        );
        return Ok(ExitStatus::FAILURE);
    }

    if let Some(ref p) = prompt {
        let _ = write_all_fd(world, Fd::STDERR, p.as_bytes());
    }

    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    let mut saw_any = false;
    loop {
        match world.read_fd(Fd::STDIN, &mut byte) {
            Ok(0) => break,
            Ok(_) => {
                saw_any = true;
                if byte[0] == b'\n' {
                    break;
                }
                line.push(byte[0]);
            }
            Err(err) if err.is_interrupted() => continue,
            Err(err) => return Err(VmError::Sys(err)),
        }
    }
    if line.ends_with(b"\r") {
        line.pop();
    }
    if !saw_any {
        return Ok(ExitStatus::FAILURE);
    }
    let sym = state.intern(var.as_bytes());
    let policy = state.policy.clone();
    state.scopes.set_var(
        sym,
        Value::Scalar(SmallBytes::from(line)),
        AssignScope::Default,
        &policy,
    )?;
    Ok(ExitStatus::SUCCESS)
}
