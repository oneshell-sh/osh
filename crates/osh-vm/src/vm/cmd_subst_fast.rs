//! Zero-fork fast paths for command substitution:
//! - `$(< file)` direct in-process file read without fork or pipe.
//! - Pure read-only builtins (`:`, `true`, `false`, `echo`, `print`, `printf`, `pwd`,
//!   `whence`/`type`/`which`, `command -v`/`-V`, `zstat`/`stat`) captured in-process via a pipe.
//! - Direct `posix_spawn` for simple external commands with optional scalar env overrides,
//!   `< file`, `2> file`, and `2>&1` redirections without an intermediate `fork_subshell()`.

use osh_core::{ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_hir::{
    AssignRhs, AssignTarget, HirUnit, OpenMode, Redir, RedirFd, RedirKind, SimpleCmd, Stmt, StmtId,
    WordId,
};
use osh_sys::{FdAction, OpenFlags, OsWorld};

use crate::error::VmError;
use crate::expand::{expand_word_fields, expand_word_scalar};
use crate::redir::SavedFdFrame;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::exec::build_external_spawn_spec;
use crate::vm::inproc::{
    BuiltinEffect, MAX_INPROC_BUILTIN_ARG_BYTES, classify_builtin, resolve_builtin,
    with_subshell_guard,
};
use crate::vm::pipeline::{read_all_fd, strip_trailing_newlines, unwrap_isolated_status};
use crate::vm::pipeline_fast::{resolve_external_stage, try_exec_pipeline_capture_posix_spawn};
use crate::vm::traps::{deadline_spawn_pgid, read_all_fd_deadline, wait_pid_deadline};

pub(super) use crate::vm::purity::{cmd_subst_needs_alias_reparse, word_is_pure_in_subshell};

/// Attempts to execute a `$(...)` body without calling `fork_subshell()`.
///
/// Returns `Ok(Some(output))` when handled directly, or `Ok(None)` to fall back to the
/// general forked subshell path.
pub(super) fn try_exec_cmd_subst_fast<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    body: StmtId,
) -> Result<Option<SmallBytes>, VmError> {
    with_subshell_guard(ctx, true, |c| try_exec_cmd_subst_fast_inner(c, unit, body))
}

fn try_exec_cmd_subst_fast_inner<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    body: StmtId,
) -> Result<Option<SmallBytes>, VmError> {
    let traced = crate::vm::xtrace::is_xtrace_active(ctx.state);
    if let Some((
        Stmt::Pipeline {
            stages,
            pipe_stderr,
            negated: false,
            timed: None,
        },
        _,
    )) = unit.stmt(body)
        && stages.len() >= 2
        && !traced
    {
        return try_exec_pipeline_capture_posix_spawn(ctx, unit, stages, pipe_stderr);
    }
    let Some(simple) = unwrap_simple_cmd(unit, body) else {
        return Ok(None);
    };

    // Fast Path A: Zsh `$(< file)` direct file read without fork or pipe.
    if simple.assigns.is_empty() && simple.args.is_empty() && simple.redirs.len() == 1 {
        let Some((redir, _)) = unit.redir(simple.redirs[0]) else {
            return Ok(None);
        };
        return try_read_file_subst(ctx, unit, redir);
    }

    if traced
        || simple.args.is_empty()
        || !simple
            .args
            .iter()
            .all(|&w| word_is_pure_in_subshell(unit, w, ctx.state))
        || !simple.assigns.iter().all(|a| {
            !a.append
                && matches!(a.target, AssignTarget::Var(_))
                && matches!(a.rhs, AssignRhs::Scalar(w) if word_is_pure_in_subshell(unit, w, ctx.state))
        })
    {
        return Ok(None);
    }

    let Some(parsed_redirs) = parse_fast_redirs(ctx, unit, &simple.redirs)? else {
        return Ok(None);
    };
    let mut argv: Vec<SmallBytes> = Vec::with_capacity(simple.args.len());
    for &w in &simple.args {
        let Ok(fields) = expand_word_fields(ctx, unit, w) else {
            return Ok(None);
        };
        argv.extend(fields);
    }
    if argv.is_empty() {
        return Ok(None);
    }

    // Fast Path C: pure read-only builtins captured in-process without fork().
    if simple.assigns.is_empty() && parsed_redirs.stdin_open.is_none() {
        if let Some(pol) = ctx.state.core.exec_policy.as_deref()
            && !redirs_allowed_by_policy(pol, &parsed_redirs)
        {
            return Ok(None);
        }
        if let Some(out) = try_exec_pure_builtin_subst(ctx, &argv, &parsed_redirs)? {
            return Ok(Some(out));
        }
    }

    // Fast Path B: direct `posix_spawn` for pure external commands.
    let Some((program, c_argv)) = resolve_external_stage(ctx, &argv) else {
        return Ok(None);
    };
    if let Some(pol) = ctx.state.core.exec_policy.as_deref()
        && (pol
            .check_external_resolved(program.as_bytes(), argv[0].as_bytes())
            .is_err()
            || !redirs_allowed_by_policy(pol, &parsed_redirs))
    {
        return Ok(None);
    }
    // Expand inline env assignments BEFORE opening any pipe so errors (e.g. `nounset`) never leak FDs.
    let base_envp = ctx
        .state
        .core
        .scopes
        .export_env_pairs_cached(&ctx.state.core.interner);
    let custom_envp = if simple.assigns.is_empty() {
        None
    } else {
        match build_custom_envp(ctx, unit, &simple.assigns, &base_envp)? {
            Some(merged) => Some(merged),
            None => return Ok(None),
        }
    };
    let envp_slice: &[NulFreeBytes] = custom_envp.as_deref().unwrap_or(&base_envp);
    if crate::vm::unwind::needs_zsh_argv0_strip(ctx.state, envp_slice) {
        return Ok(None);
    }

    let (rfd, wfd) = ctx.vm.pipe_above_stdio(ctx.world)?;
    let mut fd_actions = Vec::with_capacity(parsed_redirs.stderr_actions.len() + 4);
    if let Some((path, flags)) = parsed_redirs.stdin_open {
        fd_actions.push(FdAction::Open {
            fd: Fd::STDIN,
            path,
            flags,
            mode: 0,
        });
    }
    // Redirect stdout to the capture pipe BEFORE applying `2>&1` so `2>&1` targets the pipe.
    fd_actions.push(FdAction::Dup2 {
        from: wfd,
        to: Fd::STDOUT,
    });
    fd_actions.extend(parsed_redirs.stderr_actions);
    fd_actions.push(FdAction::Close(rfd));
    fd_actions.push(FdAction::Close(wfd));

    let spawn_pgid = deadline_spawn_pgid(ctx.state, None);
    let own_pgrp = spawn_pgid == Some(osh_core::Pgid(0));
    let spec = build_external_spawn_spec(
        ctx.state,
        program,
        c_argv,
        Vec::new(),
        fd_actions,
        spawn_pgid,
    );
    ctx.state
        .core
        .record_spawned(&String::from_utf8_lossy(spec.program.as_bytes()));
    match ctx.world.spawn_external_with_envp(&spec, envp_slice) {
        Ok(pid) => {
            let _ = ctx.world.close_fd(wfd);
            let raw = if own_pgrp {
                read_all_fd_deadline(ctx.world, ctx.state, rfd, Some((pid, true)))
            } else {
                read_all_fd(ctx.world, rfd)
            };
            let _ = ctx.world.close_fd(rfd);
            ctx.state.core.last_status = wait_pid_deadline(ctx.world, ctx.state, pid, own_pgrp);
            Ok(Some(strip_trailing_newlines(raw)))
        }
        Err(_) => {
            let _ = ctx.world.close_fd(rfd);
            let _ = ctx.world.close_fd(wfd);
            Ok(None)
        }
    }
}

fn build_custom_envp<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    assigns: &[osh_hir::Assignment],
    base_envp: &[NulFreeBytes],
) -> Result<Option<Vec<NulFreeBytes>>, VmError> {
    let mut merged = base_envp.to_vec();
    for assign in assigns {
        let (AssignTarget::Var(sym), AssignRhs::Scalar(wid)) = (&assign.target, &assign.rhs) else {
            continue;
        };
        let val = expand_word_scalar(ctx, unit, *wid)?;
        let name = ctx.state.core.interner.resolve_small(*sym);
        let mut entry = Vec::with_capacity(name.as_bytes().len() + 1 + val.as_bytes().len());
        entry.extend_from_slice(name.as_bytes());
        entry.push(b'=');
        entry.extend_from_slice(val.as_bytes());
        let Ok(nfb) = NulFreeBytes::new(entry) else {
            return Ok(None);
        };
        let prefix = &nfb.as_bytes()[..name.as_bytes().len() + 1];
        if let Some(slot) = merged.iter_mut().find(|e| e.as_bytes().starts_with(prefix)) {
            *slot = nfb;
        } else {
            merged.push(nfb);
        }
    }
    Ok(Some(merged))
}

struct FastRedirs {
    stdin_open: Option<(NulFreeBytes, OpenFlags)>,
    stderr_actions: Vec<FdAction>,
}

fn redirs_allowed_by_policy(pol: &osh_state::ExecPolicy, redirs: &FastRedirs) -> bool {
    if pol.no_network
        && let Some((ref path, _)) = redirs.stdin_open
        && osh_state::ExecPolicy::is_network_path(path.as_bytes())
    {
        return false;
    }
    let check_write = pol.no_write_redir || !pol.allow_write_dirs.is_empty();
    if check_write || pol.no_network {
        for action in &redirs.stderr_actions {
            if let FdAction::Open { path, .. } = action {
                let raw = path.as_bytes();
                if pol.no_network && osh_state::ExecPolicy::is_network_path(raw) {
                    return false;
                }
                if check_write && raw != b"/dev/null" {
                    return false;
                }
            }
        }
    }
    true
}

fn expand_pure_path<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    target: WordId,
) -> Result<Option<NulFreeBytes>, VmError> {
    if !word_is_pure_in_subshell(unit, target, ctx.state) {
        return Ok(None);
    }
    let path_sb = expand_word_scalar(ctx, unit, target)?;
    Ok(NulFreeBytes::new(path_sb.as_bytes()).ok())
}

fn parse_fast_redirs<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    redirs: &[osh_hir::RedirId],
) -> Result<Option<FastRedirs>, VmError> {
    let mut stdin_open = None;
    let mut stderr_actions = Vec::new();
    for &rid in redirs {
        let Some((redir, _)) = unit.redir(rid) else {
            return Ok(None);
        };
        match (redir.fd, &redir.kind) {
            (
                RedirFd::Default | RedirFd::Explicit(Fd::STDIN),
                RedirKind::File {
                    mode: OpenMode::Read,
                    target,
                },
            ) => {
                if stdin_open.is_some() && ctx.state.core.options.multios() {
                    return Ok(None);
                }
                let Some(nfb) = expand_pure_path(ctx, unit, *target)? else {
                    return Ok(None);
                };
                let mut flags = OpenFlags::READ_ONLY;
                flags.cloexec = false;
                stdin_open = Some((nfb, flags));
            }
            (RedirFd::Explicit(Fd::STDERR), RedirKind::File { mode, target }) => {
                if ctx.state.core.options.get(osh_core::OptId::Restricted)
                    || (!stderr_actions.is_empty() && ctx.state.core.options.multios())
                {
                    return Ok(None);
                }
                let mut flags = match mode {
                    OpenMode::Write if ctx.state.core.options.get(osh_core::OptId::Clobber) => {
                        OpenFlags::WRITE_TRUNC
                    }
                    OpenMode::WriteClobber => OpenFlags::WRITE_TRUNC,
                    OpenMode::Append | OpenMode::AppendClobber => OpenFlags::WRITE_APPEND,
                    _ => return Ok(None),
                };
                flags.cloexec = false;
                let Some(nfb) = expand_pure_path(ctx, unit, *target)? else {
                    return Ok(None);
                };
                stderr_actions.push(FdAction::Open {
                    fd: Fd::STDERR,
                    path: nfb,
                    flags,
                    mode: 0o666,
                });
            }
            (
                RedirFd::Explicit(Fd::STDERR),
                RedirKind::Dup {
                    target,
                    move_fd: false,
                },
            ) => {
                if !word_is_pure_in_subshell(unit, *target, ctx.state)
                    || expand_word_scalar(ctx, unit, *target)?.as_bytes() != b"1"
                {
                    return Ok(None);
                }
                stderr_actions.push(FdAction::Dup2 {
                    from: Fd::STDOUT,
                    to: Fd::STDERR,
                });
            }
            _ => return Ok(None),
        }
    }
    Ok(Some(FastRedirs {
        stdin_open,
        stderr_actions,
    }))
}

fn try_exec_pure_builtin_subst<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    argv: &[SmallBytes],
    redirs: &FastRedirs,
) -> Result<Option<SmallBytes>, VmError> {
    let Some(resolved) = resolve_builtin(ctx.state, ctx.builtins, argv) else {
        return Ok(None);
    };
    let (cmd, args) = (resolved.name.as_bytes(), resolved.args);

    // Zero-syscall fast path for `:` / `true` / `false`.
    if redirs.stderr_actions.is_empty() && matches!(cmd, b":" | b"true" | b"false") {
        ctx.state.core.last_status = if cmd == b"false" {
            ExitStatus::FAILURE
        } else {
            ExitStatus::SUCCESS
        };
        return Ok(Some(SmallBytes::empty()));
    }

    let merge_stderr = !redirs.stderr_actions.is_empty();
    if merge_stderr && !matches!(cmd, b"echo" | b"print") {
        return Ok(None);
    }
    match classify_builtin(ctx.state, ctx.world, cmd, args) {
        BuiltinEffect::ReadOnly {
            max_output_bytes: Some(n),
        } if n <= MAX_INPROC_BUILTIN_ARG_BYTES => {}
        _ => return Ok(None),
    }

    // Fast zero-syscall path: capture stdout directly in memory when stderr is untouched.
    if redirs.stderr_actions.is_empty() && ctx.world.begin_inproc_stdout_capture() {
        let res = ctx
            .builtins
            .run_builtin(cmd, args, ctx.state, ctx.world, ctx.host);
        let raw = ctx.world.finish_inproc_stdout_capture();
        ctx.state.core.last_status = unwrap_isolated_status(res)?;
        return Ok(Some(strip_trailing_newlines(raw)));
    }

    let (rfd, wfd) = ctx.vm.pipe_above_stdio(ctx.world)?;
    let mut saved = SavedFdFrame::new();
    let setup = saved
        .save_fd(ctx.state, ctx.world, Fd::STDOUT)
        .and_then(|()| ctx.world.dup2(wfd, Fd::STDOUT).map_err(VmError::Sys))
        .and_then(|()| {
            if redirs.stderr_actions.is_empty() {
                Ok(true)
            } else {
                saved.save_fd(ctx.state, ctx.world, Fd::STDERR)?;
                Ok(apply_inproc_stderr_actions(
                    ctx.world,
                    &redirs.stderr_actions,
                ))
            }
        });
    let _ = ctx.world.close_fd(wfd);
    if !matches!(setup, Ok(true)) {
        let _ = saved.restore(ctx.state, ctx.world);
        let _ = ctx.world.close_fd(rfd);
        return setup.map(|_| None);
    }

    let res = ctx
        .builtins
        .run_builtin(cmd, args, ctx.state, ctx.world, ctx.host);
    let _ = saved.restore(ctx.state, ctx.world);
    let raw = read_all_fd(ctx.world, rfd);
    let _ = ctx.world.close_fd(rfd);

    ctx.state.core.last_status = unwrap_isolated_status(res)?;
    Ok(Some(strip_trailing_newlines(raw)))
}

fn apply_inproc_stderr_actions<W: OsWorld>(world: &mut W, actions: &[FdAction]) -> bool {
    for action in actions {
        match action {
            FdAction::Open {
                fd,
                path,
                flags,
                mode,
            } => {
                let open_flags = OpenFlags {
                    cloexec: true,
                    ..*flags
                };
                let Ok(opened) = world.open_fd(path, open_flags, *mode) else {
                    return false;
                };
                let ok = if opened == *fd {
                    world.set_cloexec(opened, false).is_ok()
                } else {
                    let r = world.dup2(opened, *fd).is_ok();
                    let _ = world.close_fd(opened);
                    r
                };
                if !ok {
                    return false;
                }
            }
            FdAction::Dup2 { from, to } if world.dup2(*from, *to).is_ok() => {}
            _ => return false,
        }
    }
    true
}

fn try_read_file_subst<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    redir: &Redir,
) -> Result<Option<SmallBytes>, VmError> {
    let (
        RedirFd::Default | RedirFd::Explicit(Fd::STDIN),
        RedirKind::File {
            mode: OpenMode::Read,
            target,
        },
    ) = (redir.fd, &redir.kind)
    else {
        return Ok(None);
    };
    let Some(nfb) = expand_pure_path(ctx, unit, *target)? else {
        return Ok(None);
    };
    if let Some(pol) = ctx.state.core.exec_policy.as_deref()
        && pol.no_network
        && osh_state::ExecPolicy::is_network_path(nfb.as_bytes())
    {
        return Ok(None);
    }
    let Ok(fd) = ctx.world.open_fd(&nfb, OpenFlags::READ_ONLY, 0) else {
        return Ok(None);
    };
    let raw = read_all_fd(ctx.world, fd);
    let _ = ctx.world.close_fd(fd);
    ctx.state.core.last_status = ExitStatus::SUCCESS;
    Ok(Some(strip_trailing_newlines(raw)))
}

fn unwrap_simple_cmd(unit: &HirUnit, mut id: StmtId) -> Option<&SimpleCmd> {
    for _ in 0..8 {
        match &unit.stmt(id)?.0 {
            Stmt::Simple(simple) => return Some(simple),
            Stmt::Pipeline {
                stages,
                negated: false,
                timed: None,
                ..
            } if stages.len() == 1 => id = stages[0],
            _ => return None,
        }
    }
    None
}
