//! Command lookup and dispatch builtins:
//! `command`, `builtin`, `exec`, `whence`, `type`, `which`.

use std::path::{Component, Path, PathBuf};

use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_pattern::{PatternOpts, compile_pattern_bytes};
use osh_state::{LaunchError, ShellState};
use osh_sys::{OsWorld, SignalSet, SpawnSpec, WaitOpts, WaitStatus};
use osh_vm::{EvalHost, VmError};

use crate::bash_lookup::{builtin_bash_type, describe_commands};
use crate::flags::FlagParser;
use crate::registry::{dispatch_builtin, is_builtin_for_world};
use crate::util::{
    quote_zsh_minimal, resolve_all_path_execs, resolve_path_exec, write_all_fd,
    write_builtin_stderr,
};
use crate::vars::format::{format_autoload_entry, format_function_entry};

/// Sorted table of Zsh 5.9.2 reserved words for `whence` / `type`.
#[rustfmt::skip]
const RESERVED_WORDS: &[&[u8]] = &[
    b"!", b"[[", b"case", b"coproc", b"do", b"done", b"elif", b"else", b"end", b"esac", b"fi",
    b"for", b"foreach", b"function", b"if", b"in", b"nocorrect", b"repeat", b"select", b"then",
    b"time", b"until", b"while", b"{", b"}",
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
    let mut fp = FlagParser::new(args);
    while let Some((_, c)) = fp.next_flag() {
        match c {
            b'p' => use_default_path = true,
            b'v' => describe_short = true,
            b'V' => describe_long = true,
            _ => return Ok(fp.bad_option(state, world, "command", c)),
        }
    }
    let rest = fp.rest();
    if rest.is_empty() {
        return Ok(ExitStatus::SUCCESS);
    }
    if use_default_path && state.core.options.get(osh_core::OptId::Restricted) {
        write_builtin_stderr(state, world, "command", "-p: restricted");
        return Ok(ExitStatus::FAILURE);
    }

    let path_override = use_default_path.then_some(b"/bin:/usr/bin".as_slice());

    if (describe_short || describe_long) && state.core.options.dialect != DialectId::Zsh {
        return describe_commands(rest, describe_long, path_override, state, world);
    }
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
    if (state.core.options.dialect != DialectId::Zsh
        || state.core.options.get(osh_core::OptId::PosixBuiltins))
        && is_builtin_for_world(cmd, state.core.options.dialect, world)
    {
        if cmd == b"." || cmd == b"source" {
            return crate::control::run_source_nonfatal(
                cmd == b"source",
                &rest[1..],
                state,
                world,
                host,
            );
        }
        return match dispatch_builtin(cmd, &rest[1..], state, world, host) {
            Err(VmError::Exit(st) | VmError::Aborted(st)) if cmd != b"exit" => {
                state.core.last_status = st;
                Ok(st)
            }
            other => other,
        };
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
    let ns = String::from_utf8_lossy(name);
    let line = if let Some(sym) = state.core.interner.lookup(name)
        && let Some(val) = state.core.aliases.get_normal(sym)
    {
        let vs = String::from_utf8_lossy(val.as_bytes());
        if verbose {
            format!("{ns} is an alias for {vs}\n")
        } else {
            format!("alias {ns}='{vs}'\n")
        }
    } else if let Some(sym) = state.core.interner.lookup(name)
        && let Some(val) = state.core.aliases.get_global(sym)
    {
        let vs = String::from_utf8_lossy(val.as_bytes());
        if verbose {
            format!("{ns} is a global alias for {vs}\n")
        } else {
            let quoted = quote_zsh_minimal(val.as_bytes());
            format!("alias -g {ns}={}\n", String::from_utf8_lossy(&quoted))
        }
    } else if RESERVED_WORDS.binary_search(&name).is_ok() {
        if verbose {
            format!("{ns} is a reserved word\n")
        } else {
            format!("{ns}\n")
        }
    } else if state
        .core
        .interner
        .lookup(name)
        .is_some_and(|s| state.core.functions.contains(s))
    {
        if verbose {
            format!("{ns} is a shell function\n")
        } else {
            format!("{ns}\n")
        }
    } else if is_builtin_for_world(name, state.core.options.dialect, world)
        && state.session.modules.is_builtin_enabled(name)
        && crate::zmodload_features::is_catalog_builtin_enabled(state, name)
        && !state.core.disabled_builtins.contains(name)
    {
        if verbose {
            format!("{ns} is a shell builtin\n")
        } else {
            format!("{ns}\n")
        }
    } else if let Some(path) = resolve_path_exec(state, world, name, path_override) {
        let ps = String::from_utf8_lossy(path.as_bytes());
        if verbose {
            format!("{ns} is {ps}\n")
        } else {
            format!("{ps}\n")
        }
    } else {
        if verbose {
            write_builtin_stderr(state, world, "command", &format!("{ns} not found"));
        }
        return Ok(false);
    };
    write_all_fd(world, Fd::STDOUT, line.as_bytes())?;
    Ok(true)
}

/// `builtin name [args...]`
pub(crate) fn builtin_builtin<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    let args = if state.core.options.dialect == DialectId::Bash {
        let mut fp = FlagParser::new(args);
        if let Some((_, c)) = fp.next_flag() {
            return Ok(fp.bad_option(state, world, "builtin", c));
        }
        fp.rest()
    } else {
        args
    };
    let Some(name) = args.first() else {
        return Ok(ExitStatus::SUCCESS);
    };
    if crate::zmodload_features::try_autoload_builtin(name.as_bytes(), state, world)?
        == crate::zmodload_features::BuiltinAutoloadOutcome::Failed
    {
        return Ok(ExitStatus::FAILURE);
    }
    if !is_builtin_for_world(name.as_bytes(), state.core.options.dialect, world)
        || !state.session.modules.is_builtin_enabled(name.as_bytes())
        || !crate::zmodload_features::is_catalog_builtin_enabled(state, name.as_bytes())
        || state.core.disabled_builtins.contains(name.as_bytes())
    {
        let s = String::from_utf8_lossy(name.as_bytes());
        let msg = if state.core.options.dialect == DialectId::Bash {
            format!("{s}: not a shell builtin")
        } else {
            format!("no such builtin: {s}")
        };
        write_builtin_stderr(state, world, "builtin", &msg);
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
    if state.core.options.get(osh_core::OptId::Restricted) {
        write_builtin_stderr(
            state,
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
    if state.core.options.dialect == DialectId::Zsh
        && !state.core.options.get(osh_core::OptId::PosixBuiltins)
        && state
            .core
            .interner
            .lookup(cmd)
            .is_some_and(|sym| state.core.functions.contains(sym))
    {
        let status = host.call_function(state, world, cmd, &rest[1..])?;
        state.core.last_status = status;
        return Err(VmError::Exit(status));
    }
    let status = spawn_external_direct(rest, None, state, world)?;
    state.core.last_status = status;
    Err(VmError::Exit(status))
}

fn spawn_external_direct<W: OsWorld>(
    argv: &[SmallBytes],
    path_override: Option<&[u8]>,
    state: &ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let cmd = argv[0].as_bytes();
    if cmd.contains(&b'/') && state.core.options.get(osh_core::OptId::Restricted) {
        let text = format!(
            "{}: restricted: cannot specify `/' in command names",
            String::from_utf8_lossy(cmd)
        );
        crate::util::write_shell_stderr(state, world, &text);
        return Ok(ExitStatus::FAILURE);
    }
    let program = if cmd.contains(&b'/') {
        NulFreeBytes::new(cmd).ok()
    } else {
        resolve_path_exec(state, world, cmd, path_override)
    };
    let Some(program) = program else {
        return Ok(LaunchError::unresolved(state.core.options.dialect, cmd)
            .report(state, world, cmd, None));
    };
    let mut c_argv = Vec::with_capacity(argv.len());
    for a in argv {
        let bytes = a.as_bytes();
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        let nfb = NulFreeBytes::new(&bytes[..end])
            .map_err(|_| VmError::Runtime("argument contains NUL".to_owned()))?;
        c_argv.push(nfb);
    }
    let envp = state.core.scopes.export_env_pairs(&state.core.interner);
    let spec = SpawnSpec {
        program,
        argv: c_argv,
        envp,
        cwd: None,
        fd_actions: Vec::new(),
        pgid: None,
        reset_signals: SignalSet::EMPTY,
        script_shell: None,
    };
    let pid = match world.spawn_external(&spec) {
        Ok(pid) => pid,
        Err(error) => {
            let error = LaunchError::new(state.core.options.dialect, world, &spec.program, error);
            return Ok(error.report(state, world, cmd, None));
        }
    };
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
    run_whence(args, false, false, false, state, world)
}

/// `type [-wpafm] name...` (equivalent to `whence -v`)
pub(crate) fn builtin_type<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if state.core.options.dialect != DialectId::Zsh {
        return builtin_bash_type(args, state, world);
    }
    run_whence(args, true, false, false, state, world)
}

/// `which [-wpafm] name...` (equivalent to `whence -c`)
pub(crate) fn builtin_which<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_whence(args, false, true, false, state, world)
}

/// `where [-wpafm] name...` (equivalent to `whence -ca`)
pub(crate) fn builtin_where<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    _host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    run_whence(args, false, true, true, state, world)
}

/// Zsh precommand modifiers (`noglob`, `-`) when invoked through `builtin` or lookup tables.
pub(crate) fn builtin_precommand_mod<W: OsWorld>(
    args: &[SmallBytes],
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
) -> Result<ExitStatus, VmError> {
    if args.is_empty() {
        return Ok(ExitStatus::SUCCESS);
    }
    let mut cmd = Vec::new();
    for (i, arg) in args.iter().enumerate() {
        if i > 0 {
            cmd.push(b' ');
        }
        cmd.push(b'\'');
        for &b in arg.as_bytes() {
            if b == b'\'' {
                cmd.extend_from_slice(b"'\\''");
            } else {
                cmd.push(b);
            }
        }
        cmd.push(b'\'');
    }
    host.eval_bytes(state, world, DialectId::Zsh, &cmd)
}

fn run_whence<W: OsWorld>(
    args: &[SmallBytes],
    default_verbose: bool,
    default_csh: bool,
    default_all: bool,
    state: &mut ShellState,
    world: &mut W,
) -> Result<ExitStatus, VmError> {
    let mut verbose = default_verbose;
    let mut csh = default_csh;
    let mut kind_only = false;
    let mut path_only = false;
    let mut all = default_all;
    let mut show_func = false;
    let mut pattern_mode = false;
    let mut resolve_symlink_final = false;
    let mut resolve_symlink_chain = false;
    let mut tab_spaces: Option<usize> = None;
    let mut fp = FlagParser::new(args).with_single_dash();
    while let Some((_, c)) = fp.next_flag() {
        match c {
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
                tab_spaces = fp
                    .take_arg()
                    .and_then(|n| std::str::from_utf8(n).ok())
                    .and_then(|s| s.parse::<usize>().ok());
            }
            _ => return Ok(fp.bad_option(state, world, "whence", c)),
        }
    }
    if fp.rest().is_empty() {
        return Ok(ExitStatus::FAILURE);
    }

    let mut status = ExitStatus::SUCCESS;
    let mut out = Vec::new();

    for arg in fp.rest() {
        let raw = arg.as_bytes();
        if pattern_mode {
            let pat = compile_pattern_bytes(
                raw,
                PatternOpts::of(&state.syntax_view(), state.core.options.glob_nocase()),
            );
            let mut matched = false;
            for (&sym, _) in state.core.functions.iter() {
                if let Some(n) = state.core.interner.try_resolve(sym)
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
            let emit =
                |out: &mut Vec<u8>, kind_s: &str, csh_s: &str, verb_s: &str, plain: &[u8]| {
                    if kind_only {
                        out.extend_from_slice(format!("{name_s}: {kind_s}\n").as_bytes());
                    } else if csh {
                        out.extend_from_slice(format!("{name_s}: {csh_s}\n").as_bytes());
                    } else if verbose {
                        out.extend_from_slice(format!("{name_s} {verb_s}\n").as_bytes());
                    } else {
                        out.extend_from_slice(plain);
                        out.push(b'\n');
                    }
                };

            if let Some(sym) = state.core.interner.lookup(raw) {
                if let Some(val) = state.core.aliases.get_normal(sym) {
                    found = true;
                    let vs = String::from_utf8_lossy(val.as_bytes());
                    emit(
                        &mut out,
                        "alias",
                        &format!("aliased to {vs}"),
                        &format!("is an alias for {vs}"),
                        val.as_bytes(),
                    );
                    if !all {
                        continue;
                    }
                } else if let Some(val) = state.core.aliases.get_global(sym) {
                    found = true;
                    let vs = String::from_utf8_lossy(val.as_bytes());
                    emit(
                        &mut out,
                        "global alias",
                        &format!("globally aliased to {vs}"),
                        &format!("is a global alias for {vs}"),
                        val.as_bytes(),
                    );
                    if !all {
                        continue;
                    }
                }
            }

            if RESERVED_WORDS.binary_search(&raw).is_ok()
                && !state.core.disabled_reswords.contains(raw)
            {
                found = true;
                emit(
                    &mut out,
                    "reserved",
                    "shell reserved word",
                    "is a reserved word",
                    raw,
                );
                if !all {
                    continue;
                }
            }

            if let Some(sym) = state.core.interner.lookup(raw) {
                let func_entry = state.core.functions.get(sym).cloned();
                let auto_entry = func_entry
                    .is_none()
                    .then(|| state.session.autoloads.get(sym).cloned())
                    .flatten();
                if func_entry.is_some() || auto_entry.is_some() {
                    found = true;
                    if (csh || show_func) && !kind_only {
                        if let Some(ref entry) = func_entry
                            && let Err(e) =
                                format_function_entry(raw, entry, tab_spaces, state, &mut out)
                        {
                            write_builtin_stderr(state, world, "whence", &format!("{name_s}: {e}"));
                            status = ExitStatus::FAILURE;
                        } else if func_entry.is_none()
                            && let Some(ref aspec) = auto_entry
                        {
                            format_autoload_entry(raw, aspec, tab_spaces, state, &mut out);
                        }
                    } else {
                        let (base_desc, src) = if let Some(ref entry) = func_entry {
                            ("is a shell function", entry.source_file.as_ref())
                        } else {
                            (
                                "is an autoload shell function",
                                auto_entry.as_ref().and_then(|a| a.explicit_path.as_ref()),
                            )
                        };
                        let verb = match src {
                            Some(sf) => format!(
                                "{base_desc} from {}",
                                String::from_utf8_lossy(sf.as_bytes())
                            ),
                            None => base_desc.to_owned(),
                        };
                        emit(&mut out, "function", "", &verb, raw);
                    }
                    if !all {
                        continue;
                    }
                }
            }

            if is_builtin_for_world(raw, state.core.options.dialect, world)
                && state.session.modules.is_builtin_enabled(raw)
                && crate::zmodload_features::is_catalog_builtin_enabled(state, raw)
                && !state.core.disabled_builtins.contains(raw)
            {
                found = true;
                emit(
                    &mut out,
                    "builtin",
                    "shell built-in command",
                    "is a shell builtin",
                    raw,
                );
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
            if let Some(sym) = state.core.interner.lookup(suffix)
                && let Some(val) = state.core.aliases.get_suffix(sym)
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
    let shown = if full_chain {
        hops.as_slice()
    } else {
        hops.last().map_or(&[][..], std::slice::from_ref)
    };
    for hop in shown {
        out.extend_from_slice(b" -> ");
        out.extend_from_slice(hop.to_string_lossy().as_bytes());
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

#[cfg(test)]
mod tests {
    use osh_core::{DialectId, ExitStatus, SmallBytes};
    use osh_state::ShellState;
    use osh_sys::MockWorld;
    use osh_vm::NoopEvalHost;

    use super::builtin_type;

    #[test]
    fn type_reports_global_alias_and_normal_precedence() {
        let mut state = ShellState::new(DialectId::Zsh, false);
        let bar = state.intern(b"bar");
        state
            .aliases_mut()
            .set_global(bar, SmallBytes::from("echo"));
        let mut world = MockWorld::new();
        let mut host = NoopEvalHost;

        let st = builtin_type(
            &[SmallBytes::from("bar")],
            &mut state,
            &mut world,
            &mut host,
        )
        .expect("type should succeed");
        assert_eq!(st, ExitStatus::SUCCESS);
        let st_w = builtin_type(
            &[SmallBytes::from("-w"), SmallBytes::from("bar")],
            &mut state,
            &mut world,
            &mut host,
        )
        .expect("type -w should succeed");
        assert_eq!(st_w, ExitStatus::SUCCESS);
        let out = String::from_utf8_lossy(world.stdout_bytes());
        assert_eq!(out, "bar is a global alias for echo\nbar: global alias\n");
    }
}
