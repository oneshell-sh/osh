//! Command lookup and dispatch builtins:
//! `command`, `builtin`, `exec`, `whence`, `type`, `which`.

use std::path::{Component, Path, PathBuf};

use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::ShellState;
use osh_sys::{OsWorld, SignalSet, SpawnSpec, WaitOpts, WaitStatus};
use osh_vm::{EvalHost, VmError};

use crate::registry::{dispatch_builtin, is_known_builtin};
use crate::util::{
    quote_zsh_minimal, resolve_all_path_execs, resolve_path_exec, write_all_fd, write_stderr,
};

/// Sorted table of Zsh 5.9.2 reserved words for `whence` / `type`.
const RESERVED_WORDS: &[&[u8]] = &[
    b"!",
    b"[[",
    b"case",
    b"coproc",
    b"do",
    b"done",
    b"elif",
    b"else",
    b"end",
    b"esac",
    b"fi",
    b"for",
    b"foreach",
    b"function",
    b"if",
    b"in",
    b"nocorrect",
    b"repeat",
    b"select",
    b"then",
    b"time",
    b"until",
    b"while",
    b"{",
    b"}",
];

/// `command [-pVv] cmd [args...]`
pub(crate) fn builtin_command<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let mut use_default_path = false;
    let mut describe_short = false;
    let mut describe_long = false;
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
                b'p' => use_default_path = true,
                b'v' => describe_short = true,
                b'V' => describe_long = true,
                _ => {
                    write_stderr(
                        world,
                        "command",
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
        return Ok(ExitStatus::SUCCESS);
    }

    let path_override = use_default_path.then_some(b"/bin:/usr/bin".as_slice());

    if describe_short || describe_long {
        let mut status = ExitStatus::SUCCESS;
        for name in rest {
            if !describe_command_v(name.as_bytes(), describe_long, path_override, state, world)? {
                status = ExitStatus::FAILURE;
            }
        }
        return Ok(status);
    }

    let cmd = rest[0].as_bytes();
    if (state.policy.dialect != DialectId::Zsh
        || state.hot_opt(osh_state::HotOptions::POSIX_BUILTINS))
        && is_known_builtin(cmd)
    {
        return dispatch_builtin(cmd, &rest[1..], state, world, host);
    }
    spawn_external_direct(rest, path_override, state, world)
}

fn describe_command_v<W: OsWorld>(
    name: &[u8],
    verbose: bool,
    path_override: Option<&[u8]>,
    state: &ShellState,
    world: &mut W,
) -> Result<bool, VmError> {
    if let Some(sym) = state.interner.lookup(name)
        && let Some(val) = state.aliases.get_normal(sym)
    {
        let line = if verbose {
            format!(
                "{} is an alias for {}\n",
                String::from_utf8_lossy(name),
                String::from_utf8_lossy(val.as_bytes())
            )
        } else {
            format!(
                "alias {}='{}'\n",
                String::from_utf8_lossy(name),
                String::from_utf8_lossy(val.as_bytes())
            )
        };
        write_all_fd(world, Fd::STDOUT, line.as_bytes())?;
        return Ok(true);
    }
    if RESERVED_WORDS.binary_search(&name).is_ok() {
        let line = if verbose {
            format!("{} is a reserved word\n", String::from_utf8_lossy(name))
        } else {
            format!("{}\n", String::from_utf8_lossy(name))
        };
        write_all_fd(world, Fd::STDOUT, line.as_bytes())?;
        return Ok(true);
    }
    if let Some(sym) = state.interner.lookup(name)
        && state.functions.contains(sym)
    {
        let line = if verbose {
            format!("{} is a shell function\n", String::from_utf8_lossy(name))
        } else {
            format!("{}\n", String::from_utf8_lossy(name))
        };
        write_all_fd(world, Fd::STDOUT, line.as_bytes())?;
        return Ok(true);
    }
    if is_known_builtin(name)
        && state.modules.is_builtin_enabled(name)
        && !state.disabled_builtins.contains(name)
    {
        let line = if verbose {
            format!("{} is a shell builtin\n", String::from_utf8_lossy(name))
        } else {
            format!("{}\n", String::from_utf8_lossy(name))
        };
        write_all_fd(world, Fd::STDOUT, line.as_bytes())?;
        return Ok(true);
    }
    if let Some(path) = resolve_path_exec(state, world, name, path_override) {
        let line = if verbose {
            format!(
                "{} is {}\n",
                String::from_utf8_lossy(name),
                String::from_utf8_lossy(path.as_bytes())
            )
        } else {
            format!("{}\n", String::from_utf8_lossy(path.as_bytes()))
        };
        write_all_fd(world, Fd::STDOUT, line.as_bytes())?;
        return Ok(true);
    }
    if verbose {
        write_stderr(
            world,
            "command",
            &format!("{} not found", String::from_utf8_lossy(name)),
        );
    }
    Ok(false)
}

/// `builtin name [args...]`
pub(crate) fn builtin_builtin<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let Some(name) = args.first() else {
        return Ok(ExitStatus::SUCCESS);
    };
    if !is_known_builtin(name.as_bytes())
        || !state.modules.is_builtin_enabled(name.as_bytes())
        || state.disabled_builtins.contains(name.as_bytes())
    {
        write_stderr(
            world,
            "builtin",
            &format!(
                "no such builtin: {}",
                String::from_utf8_lossy(name.as_bytes())
            ),
        );
        return Ok(ExitStatus::FAILURE);
    }
    dispatch_builtin(name.as_bytes(), &args[1..], state, world, host)
}

/// `exec [cmd [args...]]`
pub(crate) fn builtin_exec<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let idx = usize::from(args.first().is_some_and(|a| a.as_bytes() == b"--"));
    let rest = &args[idx..];
    if rest.is_empty() {
        return Ok(ExitStatus::SUCCESS);
    }
    if state.hot_opt(osh_state::HotOptions::RESTRICTED) {
        write_stderr(
            world,
            "exec",
            &format!(
                "{}: restricted",
                String::from_utf8_lossy(rest[0].as_bytes())
            ),
        );
        return Ok(ExitStatus::FAILURE);
    }
    let cmd = rest[0].as_bytes();
    if state.policy.dialect == DialectId::Zsh
        && !state.hot_opt(osh_state::HotOptions::POSIX_BUILTINS)
        && state
            .interner
            .lookup(cmd)
            .is_some_and(|sym| state.functions.contains(sym))
    {
        let mut script = Vec::new();
        for (pos, arg) in rest.iter().enumerate() {
            if pos > 0 {
                script.push(b' ');
            }
            script.extend_from_slice(&quote_zsh_minimal(arg.as_bytes()));
        }
        let dialect = state.policy.dialect;
        let status = host.eval_bytes(state, world, dialect, &script)?;
        state.last_status = status;
        return Err(VmError::Exit(status));
    }
    let status = spawn_external_direct(rest, None, state, world)?;
    state.last_status = status;
    Err(VmError::Exit(status))
}

fn spawn_external_direct<W: OsWorld>(
    argv: &[SmallBytes],
    path_override: Option<&[u8]>,
    state: &ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let cmd = argv[0].as_bytes();
    let Some(program) = resolve_path_exec(state, world, cmd, path_override) else {
        write_stderr(
            world,
            "command",
            &format!("command not found: {}", String::from_utf8_lossy(cmd)),
        );
        return Ok(ExitStatus::NOT_FOUND);
    };
    let mut c_argv = Vec::with_capacity(argv.len());
    for a in argv {
        let bytes = a.as_bytes();
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        let nfb = NulFreeBytes::new(&bytes[..end])
            .map_err(|_| VmError::Runtime("argument contains NUL".to_owned()))?;
        c_argv.push(nfb);
    }
    let envp = state.scopes.export_env_pairs(&state.interner);
    let spec = SpawnSpec {
        program,
        argv: c_argv,
        envp,
        cwd: None,
        fd_actions: Vec::new(),
        pgid: None,
        reset_signals: SignalSet::EMPTY,
    };
    let pid = world.spawn_external(&spec)?;
    loop {
        match world.wait_pid(pid, WaitOpts::default()) {
            Ok(WaitStatus::Exited(st)) => return Ok(st),
            Ok(WaitStatus::Signaled(sig)) => return Ok(ExitStatus::from_signal(sig)),
            Ok(WaitStatus::Stopped(sig)) => return Ok(ExitStatus::from_signal(sig)),
            Ok(WaitStatus::Running) => continue,
            Err(err) if err.is_interrupted() => continue,
            Err(err) => return Err(VmError::Sys(err)),
        }
    }
}

/// `whence [-vwpafmc] name...`
pub(crate) fn builtin_whence<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_whence(args, false, false, state, world)
}

/// `type [-wpafm] name...` (equivalent to `whence -v`)
pub(crate) fn builtin_type<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_whence(args, true, false, state, world)
}

/// `which [-wpafm] name...` (equivalent to `whence -c`)
pub(crate) fn builtin_which<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_whence(args, false, true, state, world)
}

fn run_whence<W: OsWorld>(
    args: &[SmallBytes],
    default_verbose: bool,
    default_csh: bool,
    state: &ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut verbose = default_verbose;
    let mut csh = default_csh;
    let mut kind_only = false;
    let mut path_only = false;
    let mut all = false;
    let mut show_func = false;
    let mut pattern_mode = false;
    let mut resolve_symlink_final = false;
    let mut resolve_symlink_chain = false;
    let mut idx = 0usize;

    let mut tab_spaces: Option<usize> = None;

    while idx < args.len() {
        let b = args[idx].as_bytes();
        if b == b"--" {
            idx += 1;
            break;
        }
        if b.len() < 2 || b[0] != b'-' {
            break;
        }
        let mut ci = 1usize;
        let mut consumed_next = false;
        while ci < b.len() {
            match b[ci] {
                b'v' => verbose = true,
                b'w' => kind_only = true,
                b'p' => path_only = true,
                b'a' => all = true,
                b'f' => show_func = true,
                b'm' => pattern_mode = true,
                b'c' => csh = true,
                b's' => resolve_symlink_final = true,
                b'S' => resolve_symlink_chain = true,
                b'x' => {
                    let num_bytes = if ci + 1 < b.len() {
                        &b[ci + 1..]
                    } else if idx + 1 < args.len() {
                        consumed_next = true;
                        args[idx + 1].as_bytes()
                    } else {
                        b""
                    };
                    tab_spaces = std::str::from_utf8(num_bytes)
                        .ok()
                        .and_then(|s| s.parse::<usize>().ok());
                    break;
                }
                _ => {
                    write_stderr(
                        world,
                        "whence",
                        &format!("bad option: {}", String::from_utf8_lossy(b)),
                    );
                    return Ok(ExitStatus::FAILURE);
                }
            }
            ci += 1;
        }
        idx += if consumed_next { 2 } else { 1 };
    }

    let mut status = ExitStatus::SUCCESS;
    let mut out = Vec::new();

    for arg in &args[idx..] {
        let raw = arg.as_bytes();
        if pattern_mode {
            let pat = compile_pattern_bytes(
                raw,
                PatternOpts {
                    extended_glob: state.syntax.extended_glob,
                    ksh_glob: state.syntax.ksh_glob,
                    nocase: state.policy.glob_nocase,
                },
            );
            let mut matched = false;
            for (&sym, _) in state.functions.iter() {
                if let Some(n) = state.interner.try_resolve(sym)
                    && pat.is_match(n)
                {
                    matched = true;
                    out.extend_from_slice(n);
                    out.extend_from_slice(b": function\n");
                }
            }
            if !matched {
                status = ExitStatus::FAILURE;
            }
            continue;
        }

        let mut found = false;
        let name_s = String::from_utf8_lossy(raw);

        if !path_only {
            if let Some(sym) = state.interner.lookup(raw)
                && let Some(val) = state.aliases.get_normal(sym)
            {
                found = true;
                if kind_only {
                    out.extend_from_slice(format!("{name_s}: alias\n").as_bytes());
                } else if csh {
                    out.extend_from_slice(
                        format!(
                            "{name_s}: aliased to {}\n",
                            String::from_utf8_lossy(val.as_bytes())
                        )
                        .as_bytes(),
                    );
                } else if verbose {
                    out.extend_from_slice(
                        format!(
                            "{name_s} is an alias for {}\n",
                            String::from_utf8_lossy(val.as_bytes())
                        )
                        .as_bytes(),
                    );
                } else {
                    out.extend_from_slice(val.as_bytes());
                    out.push(b'\n');
                }
                if !all {
                    continue;
                }
            }

            if RESERVED_WORDS.binary_search(&raw).is_ok() {
                found = true;
                if kind_only {
                    out.extend_from_slice(format!("{name_s}: reserved\n").as_bytes());
                } else if csh {
                    out.extend_from_slice(format!("{name_s}: shell reserved word\n").as_bytes());
                } else if verbose {
                    out.extend_from_slice(format!("{name_s} is a reserved word\n").as_bytes());
                } else {
                    out.extend_from_slice(raw);
                    out.push(b'\n');
                }
                if !all {
                    continue;
                }
            }

            if let Some(sym) = state.interner.lookup(raw)
                && let Some(entry) = state.functions.get(sym)
            {
                found = true;
                if kind_only {
                    out.extend_from_slice(format!("{name_s}: function\n").as_bytes());
                } else if csh || show_func {
                    crate::vars::format::format_function_entry(
                        raw, entry, tab_spaces, state, &mut out,
                    );
                } else if verbose {
                    if let Some(ref sf) = entry.source_file {
                        out.extend_from_slice(
                            format!(
                                "{name_s} is a shell function from {}\n",
                                String::from_utf8_lossy(sf.as_bytes())
                            )
                            .as_bytes(),
                        );
                    } else {
                        out.extend_from_slice(format!("{name_s} is a shell function\n").as_bytes());
                    }
                } else {
                    out.extend_from_slice(raw);
                    out.push(b'\n');
                }
                if !all {
                    continue;
                }
            } else if let Some(sym) = state.interner.lookup(raw)
                && let Some(aspec) = state.autoloads.get(sym)
            {
                found = true;
                if kind_only {
                    out.extend_from_slice(format!("{name_s}: function\n").as_bytes());
                } else if csh || show_func {
                    crate::vars::format::format_autoload_entry(
                        raw, aspec, tab_spaces, state, &mut out,
                    );
                } else if verbose {
                    if let Some(ref ep) = aspec.explicit_path {
                        out.extend_from_slice(
                            format!(
                                "{name_s} is an autoload shell function from {}\n",
                                String::from_utf8_lossy(ep.as_bytes())
                            )
                            .as_bytes(),
                        );
                    } else {
                        out.extend_from_slice(
                            format!("{name_s} is an autoload shell function\n").as_bytes(),
                        );
                    }
                } else {
                    out.extend_from_slice(raw);
                    out.push(b'\n');
                }
                if !all {
                    continue;
                }
            }

            if is_known_builtin(raw)
                && state.modules.is_builtin_enabled(raw)
                && !state.disabled_builtins.contains(raw)
            {
                found = true;
                if kind_only {
                    out.extend_from_slice(format!("{name_s}: builtin\n").as_bytes());
                } else if csh {
                    out.extend_from_slice(format!("{name_s}: shell built-in command\n").as_bytes());
                } else if verbose {
                    out.extend_from_slice(format!("{name_s} is a shell builtin\n").as_bytes());
                } else {
                    out.extend_from_slice(raw);
                    out.push(b'\n');
                }
                if !all {
                    continue;
                }
            }
        }

        let paths = if all {
            resolve_all_path_execs(state, world, raw)
        } else {
            resolve_path_exec(state, world, raw, None)
                .into_iter()
                .collect()
        };
        for p in paths {
            let symlink_suffix = if resolve_symlink_chain || resolve_symlink_final {
                match format_symlink_chain(p.as_bytes(), resolve_symlink_chain) {
                    Some(suffix) => suffix,
                    None => {
                        status = ExitStatus::FAILURE;
                        continue;
                    }
                }
            } else {
                Vec::new()
            };
            found = true;
            if kind_only {
                out.extend_from_slice(format!("{name_s}: command\n").as_bytes());
            } else if verbose {
                out.extend_from_slice(
                    format!("{name_s} is {}", String::from_utf8_lossy(p.as_bytes())).as_bytes(),
                );
                out.extend_from_slice(&symlink_suffix);
                out.push(b'\n');
            } else {
                out.extend_from_slice(p.as_bytes());
                out.extend_from_slice(&symlink_suffix);
                out.push(b'\n');
            }
        }

        if !found
            && !path_only
            && let Some(dot) = raw.iter().rposition(|&b| b == b'.')
            && dot + 1 < raw.len()
        {
            let suffix = &raw[dot + 1..];
            if let Some(sym) = state.interner.lookup(suffix)
                && let Some(val) = state.aliases.get_suffix(sym)
            {
                found = true;
                let suf_s = String::from_utf8_lossy(suffix);
                let val_s = String::from_utf8_lossy(val.as_bytes());
                if kind_only {
                    out.extend_from_slice(format!("{suf_s}: suffix alias\n").as_bytes());
                } else if csh {
                    out.extend_from_slice(
                        format!("{suf_s}: suffix aliased to {val_s}\n").as_bytes(),
                    );
                } else if verbose {
                    out.extend_from_slice(
                        format!("{suf_s} is a suffix alias for {val_s}\n").as_bytes(),
                    );
                } else {
                    out.extend_from_slice(val.as_bytes());
                    out.push(b'\n');
                }
            }
        }

        if !found {
            status = ExitStatus::FAILURE;
            if kind_only {
                out.extend_from_slice(format!("{name_s}: none\n").as_bytes());
            } else if verbose || csh {
                out.extend_from_slice(format!("{name_s} not found\n").as_bytes());
            }
        }
    }

    write_all_fd(world, Fd::STDOUT, &out)?;
    Ok(status)
}

fn format_symlink_chain(start: &[u8], full_chain: bool) -> Option<Vec<u8>> {
    let start_str = std::str::from_utf8(start).ok()?;
    let mut cur = PathBuf::from(start_str);
    let mut hops: Vec<PathBuf> = Vec::new();
    let mut seen: Vec<PathBuf> = vec![cur.clone()];
    for _ in 0..40 {
        match std::fs::read_link(&cur) {
            Ok(target) => {
                let next = if target.is_absolute() {
                    normalize_fs_path(&target)
                } else {
                    let parent = cur.parent().unwrap_or_else(|| Path::new("/"));
                    normalize_fs_path(&parent.join(target))
                };
                if seen.contains(&next) {
                    return None;
                }
                seen.push(next.clone());
                hops.push(next.clone());
                cur = next;
            }
            Err(_) => break,
        }
    }
    if hops.is_empty() {
        return Some(Vec::new());
    }
    let mut out = Vec::new();
    if full_chain {
        for hop in hops {
            out.extend_from_slice(b" -> ");
            out.extend_from_slice(hop.to_string_lossy().as_bytes());
        }
    } else if let Some(last) = hops.last() {
        out.extend_from_slice(b" -> ");
        out.extend_from_slice(last.to_string_lossy().as_bytes());
    }
    Some(out)
}

fn normalize_fs_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}
