//! External commands: the search in `$PATH` and the start of the program.

use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_state::{LaunchError, ScopeKind};
use osh_sys::{OsWorld, SysError};

use crate::error::VmError;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::exec::build_external_spawn_spec;
use crate::vm::pipeline::FgJobControl;
use crate::vm::traps::{deadline_spawn_pgid, poll_signal_traps_after_fg_child, wait_pid_deadline};

pub(crate) fn is_exec_file<W: OsWorld>(world: &W, path: &NulFreeBytes) -> bool {
    if world.spawn_validates_program() {
        return osh_sys::eaccess_exec(path);
    }
    world
        .stat(path)
        .is_ok_and(|m| m.is_file && (m.mode & 0o111) != 0)
}

/// Resolves an external executable on `$PATH` (using `state.path_cache`) or direct slash path.
pub(crate) fn resolve_command_path<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    cmd: &[u8],
) -> Option<NulFreeBytes> {
    if cmd.is_empty() || cmd.contains(&0) {
        return None;
    }
    let has_slash = cmd.contains(&b'/');
    if has_slash {
        let nfb = NulFreeBytes::new(cmd).ok()?;
        if is_exec_file(ctx.world, &nfb) {
            return Some(nfb);
        }
        if cmd.starts_with(b"/")
            || cmd.starts_with(b"./")
            || cmd.starts_with(b"../")
            || !ctx.state.core.options.get(osh_core::OptId::PathDirs)
        {
            return None;
        }
    }

    let path_in_temp_env = ctx.state.core.interner.lookup(b"PATH").is_some_and(|ps| {
        ctx.state
            .core
            .scopes
            .frames
            .last()
            .is_some_and(|f| matches!(f.kind, ScopeKind::TempEnv) && f.find_slot(ps).is_some())
    });
    let sym = (!has_slash && !path_in_temp_env).then(|| ctx.state.intern(cmd));
    let execignore = compile_execignore(ctx);
    let checkhash = ctx.state.core.options.dialect == DialectId::Bash
        && ctx.state.get_bash_shopt("checkhash") == Some(true);
    if let Some(s) = sym
        && let Some(entry) = ctx.state.core.path_table.get_mut(&s)
    {
        if !checkhash || is_exec_file(ctx.world, &entry.path) {
            if !is_execignored(&execignore, entry.path.as_bytes()) {
                entry.hits = entry.hits.saturating_add(1);
                return Some(entry.path.clone());
            }
        } else {
            ctx.state.core.path_table.remove(&s);
        }
    }

    let path_val = ctx
        .state
        .core
        .interner
        .lookup(b"PATH")
        .and_then(|s| ctx.state.core.scopes.get(s))
        .and_then(|slot| slot.value.as_ref())
        .map(|v| v.to_scalar_bytes(b':'))
        .unwrap_or_else(|| SmallBytes::from("/usr/local/bin:/usr/bin:/bin"));

    for dir in path_val.as_bytes().split(|&b| b == b':') {
        let mut candidate = Vec::with_capacity(dir.len() + 1 + cmd.len());
        if dir.is_empty() {
            candidate.push(b'.');
        } else {
            candidate.extend_from_slice(dir);
        }
        if !candidate.ends_with(b"/") {
            candidate.push(b'/');
        }
        candidate.extend_from_slice(cmd);
        if let Ok(nfb) = NulFreeBytes::new(candidate)
            && !is_execignored(&execignore, nfb.as_bytes())
            && is_exec_file(ctx.world, &nfb)
        {
            if execignore.is_empty()
                && let Some(s) = sym
            {
                ctx.state.core.path_table.insert(
                    s,
                    osh_state::PathEntry {
                        path: nfb.clone(),
                        hits: 1,
                    },
                );
            }
            return Some(nfb);
        }
    }
    None
}

fn compile_execignore<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
) -> Vec<osh_pattern::Pattern> {
    if ctx.state.core.options.dialect != DialectId::Bash {
        return Vec::new();
    }
    let Some(val) = ctx
        .state
        .core
        .interner
        .lookup(b"EXECIGNORE")
        .and_then(|s| ctx.state.core.scopes.get(s))
        .and_then(|slot| slot.value.as_ref())
        .map(|v| v.to_scalar_bytes(b':'))
    else {
        return Vec::new();
    };
    if val.is_empty() {
        return Vec::new();
    }
    // GNU Bash matches EXECIGNORE with FNM_CASEFOLD regardless of nocaseglob.
    let opts = osh_pattern::PatternOpts::of(&ctx.state.syntax_view(), true);
    val.as_bytes()
        .split(|&b| b == b':')
        .filter(|p| !p.is_empty())
        .map(|p| osh_pattern::compile_pattern_bytes(p, opts))
        .collect()
}

fn is_execignored(patterns: &[osh_pattern::Pattern], path: &[u8]) -> bool {
    patterns.iter().any(|p| p.is_match(path))
}

pub(super) fn spawn_external_command<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    argv: &[SmallBytes],
    login_dash: bool,
) -> Result<ExitStatus, VmError> {
    let cmd = argv[0].as_bytes();
    let has_slash = cmd.contains(&b'/');
    if has_slash && ctx.state.core.options.get(osh_core::OptId::Restricted) {
        return Ok(LaunchError::Restricted.report(ctx.state, ctx.world, cmd, None));
    }
    let program = if has_slash {
        let Ok(nfb) = NulFreeBytes::new(cmd) else {
            return Ok(ExitStatus::NOT_FOUND);
        };
        let try_pathdirs = !cmd.starts_with(b"/")
            && !cmd.starts_with(b"./")
            && !cmd.starts_with(b"../")
            && ctx.state.core.options.get(osh_core::OptId::PathDirs);
        if try_pathdirs {
            if let Some(found) = resolve_command_path(ctx, cmd) {
                found
            } else {
                let error = LaunchError::System(SysError::NOT_FOUND);
                return Ok(error.report(ctx.state, ctx.world, cmd, None));
            }
        } else if ctx.world.spawn_validates_program() {
            nfb
        } else {
            let error = match ctx.world.stat(&nfb) {
                Ok(m) if m.is_dir || (m.mode & 0o111) == 0 => Some(SysError::PERMISSION_DENIED),
                Ok(_) => None,
                Err(_) => Some(SysError::NOT_FOUND),
            };
            if let Some(error) = error {
                return Ok(report_launch_failure(ctx, cmd, &nfb, error));
            }
            nfb
        }
    } else if let Some(found) = resolve_command_path(ctx, cmd) {
        found
    } else {
        let cnf_name: &[u8] = if ctx.state.core.options.dialect == DialectId::Bash {
            b"command_not_found_handle"
        } else {
            b"command_not_found_handler"
        };
        if cmd != cnf_name
            && let Some(sym) = ctx.state.core.interner.lookup(cnf_name)
            && ctx.state.core.functions.contains(sym)
        {
            return ctx.host.call_function(ctx.state, ctx.world, cnf_name, argv);
        }
        let error = LaunchError::unresolved(ctx.state.core.options.dialect, cmd);
        return Ok(error.report(ctx.state, ctx.world, cmd, None));
    };

    if let Some(pol) = ctx.state.core.exec_policy.clone()
        && let Err(reason) = pol.check_external_resolved(program.as_bytes(), cmd)
    {
        return Ok(deny_external_policy(ctx.state, ctx.world, reason));
    }

    let mut fg = ctx.vm.enter_fg_job(ctx.state, ctx.world);
    let base_envp = ctx
        .state
        .core
        .scopes
        .export_env_pairs_cached(&ctx.state.core.interner);
    let (argv0_env, mut custom_envp) =
        crate::vm::unwind::prepare_child_env_and_argv0(ctx.state, &base_envp, ctx.vm.in_tail_exec);
    if ctx.state.core.options.dialect == DialectId::Bash
        && let Ok(under) =
            NulFreeBytes::new([b"_=".as_slice(), program.as_bytes()].concat().as_slice())
    {
        let owned = custom_envp.get_or_insert_with(|| base_envp.to_vec());
        if let Some(slot) = owned.iter_mut().find(|e| e.as_bytes().starts_with(b"_=")) {
            *slot = under;
        } else {
            owned.push(under);
        }
    }
    let envp: &[NulFreeBytes] = custom_envp.as_deref().unwrap_or(&base_envp);
    let first_arg =
        argv0_env.or_else(|| login_dash.then(|| SmallBytes::from([b"-", cmd].concat())));
    let c_argv = std::iter::once(first_arg.as_ref().unwrap_or(&argv[0]))
        .chain(argv[1..].iter())
        .map(|arg| {
            let b = arg.as_bytes();
            let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
            NulFreeBytes::new(&b[..end])
                .map_err(|_| VmError::Runtime("argument contains NUL".to_owned()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let spawn_pgid = deadline_spawn_pgid(ctx.state, fg.as_ref().map(FgJobControl::next_spawn_pgid));
    let own_pgrp = fg.is_none() && spawn_pgid == Some(osh_core::Pgid(0));
    let spec = build_external_spawn_spec(
        ctx.state,
        program,
        c_argv,
        Vec::new(),
        Vec::new(),
        spawn_pgid,
    );
    let direct_exec = std::mem::take(&mut ctx.vm.direct_exec_in_child);
    if direct_exec
        && ctx.state.core.subshell_depth > 0
        && ctx
            .state
            .core
            .traps
            .get(osh_state::TrapTrigger::Exit)
            .is_none()
        && ctx
            .state
            .core
            .traps
            .get(osh_state::TrapTrigger::Err)
            .is_none()
        && spec.fd_actions.is_empty()
        && spec.pgid.is_none()
    {
        match ctx.world.exec_replace_with_envp(&spec, envp) {
            Ok(()) => unreachable!("execve only returns on error"),
            Err(err) if crate::redir::is_enosys(err) => {}
            Err(err) => {
                if err.is_not_found()
                    && ctx.state.core.options.dialect == DialectId::Zsh
                    && is_exec_file(ctx.world, &spec.program)
                    && let Some(new_spec) = crate::vm::autoload::build_slashless_shebang_spec(
                        ctx,
                        &spec,
                        fg.as_ref().map(FgJobControl::next_spawn_pgid),
                    )
                {
                    let _ = ctx.world.exec_replace_with_envp(&new_spec, envp);
                }
                return Ok(report_launch_failure(ctx, cmd, &spec.program, err));
            }
        }
    }

    ctx.state
        .core
        .record_spawned(&String::from_utf8_lossy(spec.program.as_bytes()));
    match ctx.world.spawn_external_with_envp(&spec, envp) {
        Ok(pid) => finish_spawned_child(ctx, &mut fg, pid, argv, own_pgrp),
        Err(err) => {
            if err.is_not_found()
                && ctx.state.core.options.dialect == DialectId::Zsh
                && is_exec_file(ctx.world, &spec.program)
                && let Some(new_spec) =
                    crate::vm::autoload::build_slashless_shebang_spec(ctx, &spec, spawn_pgid)
                && let Ok(pid) = ctx.world.spawn_external_with_envp(&new_spec, envp)
            {
                return finish_spawned_child(ctx, &mut fg, pid, argv, own_pgrp);
            }
            let err_cmd = if !has_slash && err.is_not_found() {
                spec.program.as_bytes()
            } else {
                cmd
            };
            Ok(report_launch_failure(ctx, err_cmd, &spec.program, err))
        }
    }
}

fn report_launch_failure<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    cmd: &[u8],
    program: &NulFreeBytes,
    error: SysError,
) -> ExitStatus {
    LaunchError::new(ctx.state.core.options.dialect, ctx.world, program, error)
        .report(ctx.state, ctx.world, cmd, None)
}

fn finish_spawned_child<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    fg: &mut Option<FgJobControl>,
    pid: osh_core::Pid,
    argv: &[SmallBytes],
    own_pgrp: bool,
) -> Result<ExitStatus, VmError> {
    let st = match fg.as_mut() {
        Some(job) => {
            job.attach_child(ctx.world, pid, true);
            job.wait_single(ctx.state, ctx.world, pid, |_| format_argv_cmd(argv))
        }
        None => wait_pid_deadline(ctx.world, ctx.state, pid, own_pgrp),
    };
    ctx.state.core.last_status = st;
    poll_signal_traps_after_fg_child(ctx)?;
    Ok(ctx.state.core.last_status)
}

pub(crate) fn format_argv_cmd(argv: &[SmallBytes]) -> SmallBytes {
    SmallBytes::from(
        argv.iter()
            .map(SmallBytes::as_bytes)
            .collect::<Vec<_>>()
            .join(&b' '),
    )
}

/// Spawns an external program directly (used by `command` and `exec` builtins)
/// with interactive foreground process-group handoff, signal resets, and TTY reclaim.
pub(crate) fn deny_external_policy<W: OsWorld>(
    state: &mut osh_state::ShellState,
    world: &mut W,
    reason: String,
) -> ExitStatus {
    let msg = format!("osh: policy denied: {reason}\n");
    state.core.last_policy_denied = Some(reason);
    let _ = osh_sys::write_all_fd(world, Fd::STDERR, msg.as_bytes());
    let status = ExitStatus(126);
    state.core.last_status = status;
    status
}

pub(crate) fn spawn_direct_fg<W: OsWorld>(
    state: &mut osh_state::ShellState,
    world: &mut W,
    program: NulFreeBytes,
    argv: Vec<NulFreeBytes>,
    envp: Vec<NulFreeBytes>,
    display_argv: &[SmallBytes],
    builtin_name: Option<&str>,
) -> Result<ExitStatus, VmError> {
    let cmd = display_argv.first().map_or(&[][..], SmallBytes::as_bytes);
    if let Some(pol) = state.core.exec_policy.clone()
        && let Err(reason) = pol.check_external_resolved(program.as_bytes(), cmd)
    {
        return Ok(deny_external_policy(state, world, reason));
    }
    let mut fg = FgJobControl::enter_observed(state, world, None);
    let spawn_pgid = deadline_spawn_pgid(state, fg.as_ref().map(FgJobControl::next_spawn_pgid));
    let own_pgrp = fg.is_none() && spawn_pgid == Some(osh_core::Pgid(0));
    let spec = build_external_spawn_spec(state, program, argv, envp, Vec::new(), spawn_pgid);
    state
        .core
        .record_spawned(&String::from_utf8_lossy(spec.program.as_bytes()));
    match world.spawn_external(&spec) {
        Ok(pid) => {
            let status = match fg.as_mut() {
                Some(job) => {
                    job.attach_child(world, pid, true);
                    job.wait_single(state, world, pid, |_| format_argv_cmd(display_argv))
                }
                None => wait_pid_deadline(world, state, pid, own_pgrp),
            };
            Ok(status)
        }
        Err(error) => {
            let cmd = display_argv.first().map_or(&[][..], SmallBytes::as_bytes);
            Ok(
                LaunchError::new(state.core.options.dialect, world, &spec.program, error).report(
                    state,
                    world,
                    cmd,
                    builtin_name,
                ),
            )
        }
    }
}

fn is_ascii_ident(bytes: &[u8]) -> bool {
    let Some((&first, rest)) = bytes.split_first() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && rest.iter().all(|&b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_zsh_autocd_extra_target<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    cmd: &[u8],
) -> bool {
    let lookup_scalar = |name: &[u8]| -> Option<SmallBytes> {
        let sym = ctx.state.core.interner.lookup(name)?;
        ctx.state
            .core
            .scopes
            .get(sym)?
            .value
            .as_ref()
            .map(|v| v.to_scalar_bytes(b' '))
    };
    if let Some(cdpath) = lookup_scalar(b"CDPATH")
        && !cdpath.is_empty()
    {
        for dir in cdpath.as_bytes().split(|&b| b == b':') {
            if dir.is_empty() {
                continue;
            }
            let mut cand = Vec::with_capacity(dir.len() + 1 + cmd.len());
            cand.extend_from_slice(dir);
            if !cand.ends_with(b"/") {
                cand.push(b'/');
            }
            cand.extend_from_slice(cmd);
            if NulFreeBytes::new(cand.as_slice())
                .is_ok_and(|p| ctx.world.stat(&p).is_ok_and(|m| m.is_dir))
            {
                return true;
            }
        }
    }
    ctx.state.core.options.get(osh_core::OptId::CdableVars)
        && is_ascii_ident(cmd)
        && lookup_scalar(cmd).is_some_and(|val| {
            val.as_bytes().starts_with(b"/")
                && NulFreeBytes::new(val.as_bytes())
                    .is_ok_and(|p| ctx.world.stat(&p).is_ok_and(|m| m.is_dir))
        })
}

pub(super) fn try_autocd<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    argv: &[SmallBytes],
) -> Result<Option<ExitStatus>, VmError> {
    let dialect = ctx.state.core.options.dialect;
    if !ctx.state.core.interactive || argv.len() != 1 {
        return Ok(None);
    }
    let enabled = (dialect == DialectId::Bash && ctx.state.get_bash_shopt("autocd") == Some(true))
        || (dialect == DialectId::Zsh && ctx.state.core.options.get(osh_core::OptId::AutoCd));
    let cmd = argv[0].as_bytes();
    if !enabled || cmd.is_empty() || NulFreeBytes::new(cmd).is_err() {
        return Ok(None);
    }
    let has_slash = cmd.contains(&b'/');
    if !has_slash && resolve_command_path(ctx, cmd).is_some() {
        return Ok(None);
    }
    let is_direct_dir =
        NulFreeBytes::new(cmd).is_ok_and(|nfb| ctx.world.stat(&nfb).is_ok_and(|m| m.is_dir));
    let is_target = is_direct_dir
        || (dialect == DialectId::Zsh && !has_slash && is_zsh_autocd_extra_target(ctx, cmd));
    if !is_target {
        return Ok(None);
    }
    if dialect == DialectId::Bash {
        let line = [b"cd -- ".as_slice(), cmd, b"\n".as_slice()].concat();
        let _ = osh_sys::write_all_fd(ctx.world, Fd::STDERR, &line);
    }
    let cd_args = [SmallBytes::from("--"), argv[0].clone()];
    Ok(Some(ctx.builtins.run_builtin(
        b"cd", &cd_args, ctx.state, ctx.world, ctx.host,
    )?))
}
