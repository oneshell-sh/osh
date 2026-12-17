//! Zero-fork `posix_spawn` fast path for multi-stage external command pipelines.

use osh_core::{ExitStatus, Fd, NulFreeBytes, Pid, SmallBytes};
use osh_hir::{AssignScope, HirUnit, OpenMode, RedirFd, RedirKind, Stmt, StmtId};
use osh_state::{HotOptions, TrapTrigger, Value};
use osh_sys::{FdAction, OpenFlags, OsWorld, SignalSet, SpawnSpec};

use crate::error::VmError;
use crate::expand::{expand_word_fields, expand_word_scalar};
use crate::redir::{is_enosys, write_all_fd};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::cmd_subst_fast::{is_shell_prefix_or_special, word_is_pure_no_side_effect};
use crate::vm::exec::resolve_command_path;
use crate::vm::pipeline::wait_for_exit_status;

struct PreparedStage {
    program: NulFreeBytes,
    argv: Vec<NulFreeBytes>,
    fd_actions: Vec<FdAction>,
    last_arg: SmallBytes,
}

/// Attempts to execute a multi-stage external pipeline via `posix_spawn` without `fork()`.
///
/// Returns `Ok(Some(statuses))` when every stage is a pure external command with simple
/// redirections; returns `Ok(None)` without side effects to fall back to `exec_pipeline_forked`.
pub(super) fn try_exec_pipeline_posix_spawn<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stages: &[StmtId],
    pipe_stderr: &[bool],
    pipes: &[(Fd, Fd)],
) -> Result<Option<Vec<ExitStatus>>, VmError> {
    let n = stages.len();
    if n < 2
        || ctx.vm.pipe_multio_in
        || ctx.vm.pipe_multio_out
        || ctx.state.hot_opt(HotOptions::XTRACE)
        || ctx.state.traps.get(TrapTrigger::Debug).is_some()
    {
        return Ok(None);
    }
    if !pipes.iter().all(|&(r, w)| r.as_raw() > 2 && w.as_raw() > 2) {
        return Ok(None);
    }

    let mut prepared = Vec::with_capacity(n);
    for (i, &stage_id) in stages.iter().enumerate() {
        let Some(stage) = prepare_stage(ctx, unit, stage_id, i, n, pipe_stderr, pipes)? else {
            return Ok(None);
        };
        prepared.push(stage);
    }

    let last_arg = prepared.last().map(|s| s.last_arg.clone());
    let envp = ctx
        .state
        .scopes
        .export_env_pairs_cached(&ctx.state.interner);

    let mut children: Vec<Result<Pid, ExitStatus>> = Vec::with_capacity(n);
    for (i, stage) in prepared.into_iter().enumerate() {
        let spec = SpawnSpec {
            program: stage.program,
            argv: stage.argv,
            envp: Vec::new(),
            cwd: None,
            fd_actions: stage.fd_actions,
            pgid: None,
            reset_signals: SignalSet::EMPTY,
        };
        match ctx.world.spawn_external_with_envp(&spec, &envp) {
            Ok(pid) => {
                if i > 0 {
                    let _ = ctx.world.close_fd(pipes[i - 1].0);
                }
                if i + 1 < n {
                    let _ = ctx.world.close_fd(pipes[i].1);
                }
                children.push(Ok(pid));
            }
            Err(err) if i == 0 && (is_enosys(err) || err.errno() != 0) => {
                return Ok(None);
            }
            Err(err) => {
                if i > 0 {
                    let _ = ctx.world.close_fd(pipes[i - 1].0);
                }
                if i + 1 < n {
                    let _ = ctx.world.close_fd(pipes[i].1);
                }
                let msg = format!("osh: {err}\n");
                let _ = write_all_fd(ctx.world, Fd::STDERR, msg.as_bytes());
                children.push(Err(ExitStatus::FAILURE));
            }
        }
    }

    if ctx.state.policy.lastpipe
        && let Some(arg) = last_arg
    {
        let sym_underscore = match ctx.vm.sym_underscore {
            Some(sym) => sym,
            None => {
                let sym = ctx.state.intern_str("_");
                ctx.vm.sym_underscore = Some(sym);
                sym
            }
        };
        let _ = ctx.state.scopes.set_var(
            sym_underscore,
            Value::Scalar(arg),
            AssignScope::Global,
            &ctx.state.policy,
        );
    }

    let mut statuses = Vec::with_capacity(n);
    for entry in children {
        match entry {
            Ok(pid) => statuses.push(wait_for_exit_status(ctx.world, pid)),
            Err(st) => statuses.push(st),
        }
    }
    Ok(Some(statuses))
}

fn prepare_stage<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stage_id: StmtId,
    stage_idx: usize,
    stage_count: usize,
    pipe_stderr: &[bool],
    pipes: &[(Fd, Fd)],
) -> Result<Option<PreparedStage>, VmError> {
    let Some((Stmt::Simple(simple), _)) = unit.stmt(stage_id) else {
        return Ok(None);
    };
    if !simple.assigns.is_empty() || simple.args.is_empty() {
        return Ok(None);
    }
    for &w in &simple.args {
        if !word_is_pure_no_side_effect(unit, w) {
            return Ok(None);
        }
    }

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
    let last_arg = argv.last().cloned().unwrap_or_default();

    let mut slice = argv.as_slice();
    let mut bypass_fn_builtin = false;
    if slice[0].as_bytes() == b"command" {
        let rest = &slice[1..];
        if rest.is_empty() {
            return Ok(None);
        }
        let rest = if rest[0].as_bytes() == b"--" {
            &rest[1..]
        } else if rest[0].as_bytes().starts_with(b"-") {
            return Ok(None);
        } else {
            rest
        };
        if rest.is_empty() {
            return Ok(None);
        }
        slice = rest;
        bypass_fn_builtin = true;
    }

    let cmd = slice[0].as_bytes();
    if cmd.is_empty() || is_shell_prefix_or_special(cmd) {
        return Ok(None);
    }
    if !bypass_fn_builtin {
        if let Some(sym) = ctx.state.interner.lookup(cmd)
            && (ctx.state.functions.contains(sym) || ctx.state.autoloads.contains(sym))
        {
            return Ok(None);
        }
        if !ctx.state.disabled_builtins.contains(cmd)
            && ctx.builtins.is_builtin(cmd, ctx.state.policy.dialect)
        {
            return Ok(None);
        }
    }

    let program = if cmd.contains(&b'/') {
        let Ok(nfb) = NulFreeBytes::new(cmd) else {
            return Ok(None);
        };
        match ctx.world.stat(&nfb) {
            Ok(meta) if !meta.is_dir && (meta.mode & 0o111) != 0 => nfb,
            _ => return Ok(None),
        }
    } else if let Some(found) = resolve_command_path(ctx, cmd) {
        found
    } else {
        return Ok(None);
    };

    let mut c_argv = Vec::with_capacity(slice.len());
    for arg in slice {
        let bytes = arg.as_bytes();
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        let Ok(nfb) = NulFreeBytes::new(&bytes[..end]) else {
            return Ok(None);
        };
        c_argv.push(nfb);
    }

    let Some(fd_actions) = build_stage_fd_actions(
        ctx,
        unit,
        &simple.redirs,
        stage_idx,
        stage_count,
        pipe_stderr,
        pipes,
    )?
    else {
        return Ok(None);
    };

    Ok(Some(PreparedStage {
        program,
        argv: c_argv,
        fd_actions,
        last_arg,
    }))
}

fn build_stage_fd_actions<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    redirs: &[osh_hir::RedirId],
    stage_idx: usize,
    stage_count: usize,
    pipe_stderr: &[bool],
    pipes: &[(Fd, Fd)],
) -> Result<Option<Vec<FdAction>>, VmError> {
    let mut actions = Vec::with_capacity(redirs.len() + 3);
    let mut seen_fds = 0u64;

    if stage_idx > 0 {
        actions.push(FdAction::Dup2 {
            from: pipes[stage_idx - 1].0,
            to: Fd::STDIN,
        });
        seen_fds |= 1u64 << Fd::STDIN.as_raw();
    }
    if stage_idx + 1 < stage_count {
        actions.push(FdAction::Dup2 {
            from: pipes[stage_idx].1,
            to: Fd::STDOUT,
        });
        seen_fds |= 1u64 << Fd::STDOUT.as_raw();
        if pipe_stderr.get(stage_idx).copied().unwrap_or(false) {
            actions.push(FdAction::Dup2 {
                from: pipes[stage_idx].1,
                to: Fd::STDERR,
            });
            seen_fds |= 1u64 << Fd::STDERR.as_raw();
        }
    }

    for &rid in redirs {
        let Some((redir, _)) = unit.redir(rid) else {
            return Ok(None);
        };
        match &redir.kind {
            RedirKind::File { mode, target } => {
                let dst = match redir.fd {
                    RedirFd::Default => {
                        if matches!(mode, OpenMode::Read | OpenMode::ReadWrite) {
                            Fd::STDIN
                        } else {
                            Fd::STDOUT
                        }
                    }
                    RedirFd::Explicit(fd) => fd,
                    RedirFd::VarAlloc(_) => return Ok(None),
                };
                let raw = dst.as_raw();
                if !(0..64).contains(&raw) || (seen_fds & (1u64 << raw)) != 0 {
                    return Ok(None);
                }
                seen_fds |= 1u64 << raw;

                let mut flags = match mode {
                    OpenMode::Read => OpenFlags::READ_ONLY,
                    OpenMode::Write => {
                        if ctx.state.policy.noclobber {
                            return Ok(None);
                        }
                        OpenFlags::WRITE_TRUNC
                    }
                    OpenMode::WriteClobber => OpenFlags::WRITE_TRUNC,
                    OpenMode::Append | OpenMode::AppendClobber => OpenFlags::WRITE_APPEND,
                    OpenMode::ReadWrite => OpenFlags {
                        read: true,
                        write: true,
                        create: true,
                        trunc: false,
                        append: false,
                        excl: false,
                        cloexec: false,
                    },
                };
                flags.cloexec = false;

                if !word_is_pure_no_side_effect(unit, *target) {
                    return Ok(None);
                }
                let Ok(path_sb) = expand_word_scalar(ctx, unit, *target) else {
                    return Ok(None);
                };
                let Ok(nfb) = NulFreeBytes::new(path_sb.as_bytes()) else {
                    return Ok(None);
                };
                if *mode == OpenMode::Read && ctx.world.stat(&nfb).is_err() {
                    return Ok(None);
                }
                actions.push(FdAction::Open {
                    fd: dst,
                    path: nfb,
                    flags,
                    mode: 0o666,
                });
            }
            RedirKind::BothOut {
                append,
                clobber,
                target,
            } => {
                let both_mask = (1u64 << Fd::STDOUT.as_raw()) | (1u64 << Fd::STDERR.as_raw());
                if (seen_fds & both_mask) != 0 {
                    return Ok(None);
                }
                seen_fds |= both_mask;
                if !*clobber && !*append && ctx.state.policy.noclobber {
                    return Ok(None);
                }
                if !word_is_pure_no_side_effect(unit, *target) {
                    return Ok(None);
                }
                let Ok(path_sb) = expand_word_scalar(ctx, unit, *target) else {
                    return Ok(None);
                };
                let Ok(nfb) = NulFreeBytes::new(path_sb.as_bytes()) else {
                    return Ok(None);
                };
                let mut flags = if *append {
                    OpenFlags::WRITE_APPEND
                } else {
                    OpenFlags::WRITE_TRUNC
                };
                flags.cloexec = false;
                actions.push(FdAction::Open {
                    fd: Fd::STDOUT,
                    path: nfb,
                    flags,
                    mode: 0o666,
                });
                actions.push(FdAction::Dup2 {
                    from: Fd::STDOUT,
                    to: Fd::STDERR,
                });
            }
            RedirKind::Dup { target, move_fd } => {
                let RedirFd::Explicit(dst) = redir.fd else {
                    return Ok(None);
                };
                let raw = dst.as_raw();
                if !(0..64).contains(&raw) || (seen_fds & (1u64 << raw)) != 0 {
                    return Ok(None);
                }
                seen_fds |= 1u64 << raw;
                if !word_is_pure_no_side_effect(unit, *target) {
                    return Ok(None);
                }
                let Ok(val) = expand_word_scalar(ctx, unit, *target) else {
                    return Ok(None);
                };
                if val.as_bytes() == b"-" {
                    actions.push(FdAction::Close(dst));
                } else if let Some(src_num) = std::str::from_utf8(val.as_bytes())
                    .ok()
                    .and_then(|s| s.parse::<i32>().ok())
                    && (0..=2).contains(&src_num)
                    && let Ok(src) = Fd::new(src_num)
                {
                    actions.push(FdAction::Dup2 { from: src, to: dst });
                    if *move_fd && src != dst {
                        actions.push(FdAction::Close(src));
                    }
                } else {
                    return Ok(None);
                }
            }
            RedirKind::Close => {
                let RedirFd::Explicit(dst) = redir.fd else {
                    return Ok(None);
                };
                let raw = dst.as_raw();
                if !(0..64).contains(&raw) || (seen_fds & (1u64 << raw)) != 0 {
                    return Ok(None);
                }
                seen_fds |= 1u64 << raw;
                actions.push(FdAction::Close(dst));
            }
            RedirKind::HereDoc { .. } | RedirKind::HereString(_) => return Ok(None),
        }
    }

    Ok(Some(actions))
}
