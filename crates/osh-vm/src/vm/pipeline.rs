//! Pipeline, subshell, background job, command substitution, and process substitution engine.

use std::sync::Arc;

use osh_core::{ExitStatus, Fd, NulFreeBytes, Pgid, Pid, SmallBytes};
use osh_hir::{CmdSubstMode, HirUnit, ProcSubstDir, Stmt, StmtId};
use osh_sys::{ForkOutcome, OpenFlags, OsWorld, WaitOpts, WaitStatus};

use crate::error::{ControlFlow, VmError};
use crate::redir::{SavedFdFrame, is_enosys};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Executes a multi-stage or timed [`Stmt::Pipeline`] with `lastpipe`, `pipestatus`,
/// `pipefail`, and `!` negation.
pub(crate) fn exec_pipeline<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stmt_id: StmtId,
) -> Result<ExitStatus, VmError> {
    let (stages, pipe_stderr, negated, timed) = match unit.stmt(stmt_id).map(|(s, _)| s) {
        Some(Stmt::Pipeline {
            stages,
            pipe_stderr,
            negated,
            timed,
        }) => (stages.clone(), pipe_stderr.clone(), *negated, *timed),
        _ => return Err(VmError::Runtime(format!("expected pipeline at {stmt_id}"))),
    };
    let start_time = timed.then(std::time::Instant::now);

    if stages.is_empty() {
        ctx.state.pipestatus.clear();
        let st = if negated {
            ExitStatus::FAILURE
        } else {
            ExitStatus::SUCCESS
        };
        ctx.state.last_status = st;
        if let Some(t0) = start_time {
            emit_timefmt_report(ctx, unit, stmt_id, t0.elapsed());
        }
        return Ok(st);
    }

    if stages.len() == 1 {
        let st = ctx.exec_substatement_in_current_shell(unit, stages[0])?;
        ctx.state.pipestatus = vec![st];
        let final_st = if negated { negate_status(st) } else { st };
        ctx.state.last_status = final_st;
        if let Some(t0) = start_time {
            emit_timefmt_report(ctx, unit, stages[0], t0.elapsed());
        }
        return Ok(final_st);
    }

    // Create N - 1 CLOEXEC pipes.
    let n = stages.len();
    let mut pipes: Vec<(Fd, Fd)> = Vec::with_capacity(n - 1);
    for _ in 0..(n - 1) {
        match ctx.world.pipe_cloexec() {
            Ok(pair) => pipes.push(pair),
            Err(err) => {
                for (r, w) in pipes {
                    let _ = ctx.world.close_fd(r);
                    let _ = ctx.world.close_fd(w);
                }
                return Err(VmError::Sys(err));
            }
        }
    }

    // Fast path: spawn pure external pipelines directly via `posix_spawn` without `fork()`.
    let statuses = if let Some(sts) = crate::vm::pipeline_fast::try_exec_pipeline_posix_spawn(
        ctx,
        unit,
        &stages,
        &pipe_stderr,
        &pipes,
    )? {
        sts
    } else {
        // Attempt real Unix fork-based concurrent pipeline; fall back cleanly on ENOSYS (MockWorld).
        match exec_pipeline_forked(ctx, unit, &stages, &pipe_stderr, &pipes) {
            Ok(sts) => sts,
            Err(PipelineForkFallback::NoSys) => {
                exec_pipeline_in_process(ctx, unit, &stages, &pipe_stderr, &pipes)?
            }
            Err(PipelineForkFallback::Error(err)) => {
                close_all_pipes(ctx.world, &pipes);
                return Err(err);
            }
        }
    };

    ctx.state.pipestatus = statuses.clone();
    let mut final_st = if ctx.state.policy.pipefail {
        statuses
            .iter()
            .rev()
            .find(|st| !st.is_success())
            .copied()
            .unwrap_or(ExitStatus::SUCCESS)
    } else {
        statuses.last().copied().unwrap_or(ExitStatus::SUCCESS)
    };
    if negated {
        final_st = negate_status(final_st);
    }
    ctx.state.last_status = final_st;
    if let Some(t0) = start_time {
        emit_timefmt_report(ctx, unit, stmt_id, t0.elapsed());
    }
    Ok(final_st)
}

fn emit_timefmt_report<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stmt_id: StmtId,
    elapsed: std::time::Duration,
) {
    const DEFAULT_TIMEFMT: &[u8] = b"%J  %U user %S system %P cpu %*E total";
    let fmt_val = ctx
        .state
        .interner
        .lookup(b"TIMEFMT")
        .and_then(|sym| ctx.state.scopes.get(sym, ctx.state.policy.scope_mode))
        .and_then(|slot| slot.value.as_ref())
        .map(|val| val.to_scalar_bytes(b' '));
    let fmt = fmt_val
        .as_ref()
        .map_or(DEFAULT_TIMEFMT, SmallBytes::as_bytes);
    let secs = elapsed.as_secs_f64();
    let ms = elapsed.as_millis();
    let us = elapsed.as_micros();
    let mut out = Vec::with_capacity(fmt.len() + 32);
    let mut i = 0usize;
    while i < fmt.len() {
        if fmt[i] != b'%' || i + 1 >= fmt.len() {
            out.push(fmt[i]);
            i += 1;
            continue;
        }
        i += 1;
        let mod_ch = match fmt[i] {
            b'm' | b'u' | b'*' if i + 1 < fmt.len() => {
                let m = fmt[i];
                if matches!(fmt[i + 1], b'E' | b'U' | b'S') {
                    i += 1;
                    Some(m)
                } else {
                    None
                }
            }
            _ => None,
        };
        let spec = fmt[i];
        i += 1;
        match (mod_ch, spec) {
            (None, b'%') => out.push(b'%'),
            (None, b'E') => out.extend_from_slice(format!("{secs:.2}s").as_bytes()),
            (Some(b'm'), b'E') => out.extend_from_slice(format!("{ms}ms").as_bytes()),
            (Some(b'u'), b'E') => out.extend_from_slice(format!("{us}us").as_bytes()),
            (Some(b'*'), b'E') => out.extend_from_slice(format!("{secs:.3}").as_bytes()),
            (None, b'U' | b'S') => out.extend_from_slice(b"0.00s"),
            (Some(b'm'), b'U' | b'S') => out.extend_from_slice(b"0ms"),
            (Some(b'u'), b'U' | b'S') => out.extend_from_slice(b"0us"),
            (Some(b'*'), b'U' | b'S') => out.extend_from_slice(b"0.000"),
            (None, b'P') => out.extend_from_slice(b"0%"),
            (None, b'J') => {
                let text = osh_hir::format_zsh_stmt(unit, stmt_id, &ctx.state.interner);
                out.extend_from_slice(&text);
            }
            (None, other) => {
                out.push(b'%');
                out.push(other);
            }
            (Some(m), other) => {
                out.push(b'%');
                out.push(m);
                out.push(other);
            }
        }
    }
    out.push(b'\n');
    let _ = crate::redir::write_all_fd(ctx.world, Fd::STDERR, &out);
}

enum PipelineForkFallback {
    NoSys,
    Error(VmError),
}

fn exec_pipeline_forked<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stages: &[StmtId],
    pipe_stderr: &[bool],
    pipes: &[(Fd, Fd)],
) -> Result<Vec<ExitStatus>, PipelineForkFallback> {
    let n = stages.len();
    let run_last_in_parent = ctx.state.policy.lastpipe;
    let fork_count = if run_last_in_parent { n - 1 } else { n };
    let mut child_pids: Vec<Pid> = Vec::with_capacity(fork_count);

    for i in 0..fork_count {
        match ctx.world.fork_subshell() {
            Ok(ForkOutcome::Child) => {
                ctx.state.subshell_depth = ctx.state.subshell_depth.saturating_add(1);
                ctx.state.reset_subshell_exit_traps();
                if i > 0 {
                    let _ = ctx.world.dup2(pipes[i - 1].0, Fd::STDIN);
                }
                if i + 1 < n {
                    let _ = ctx.world.dup2(pipes[i].1, Fd::STDOUT);
                    if pipe_stderr.get(i).copied().unwrap_or(false) {
                        let _ = ctx.world.dup2(pipes[i].1, Fd::STDERR);
                    }
                }
                close_all_pipes(ctx.world, pipes);
                ctx.vm.pipe_multio_in = i > 0;
                ctx.vm.pipe_multio_out = i + 1 < n;
                let code = match ctx.exec_substatement_in_current_shell(unit, stages[i]) {
                    Ok(st) => st,
                    Err(
                        VmError::Exit(st)
                        | VmError::Control(ControlFlow::Exit(st) | ControlFlow::Return(st)),
                    ) => st,
                    Err(VmError::Control(_)) => ExitStatus::SUCCESS,
                    Err(_) => ExitStatus::FAILURE,
                };
                let code =
                    crate::vm::traps::run_subshell_exit_traps(ctx.state, ctx.world, ctx.host, code);
                ctx.world.exit_subshell(code);
            }
            Ok(ForkOutcome::Parent { child }) => {
                child_pids.push(child);
            }
            Err(err) if is_enosys(err) && i == 0 => {
                return Err(PipelineForkFallback::NoSys);
            }
            Err(err) => {
                for pid in child_pids {
                    let _ = wait_for_exit_status(ctx.world, pid);
                }
                return Err(PipelineForkFallback::Error(VmError::Sys(err)));
            }
        }
    }

    let mut statuses: Vec<ExitStatus> = Vec::with_capacity(n);

    if run_last_in_parent {
        // Close every pipe end in parent except the read end of the final pipe.
        let last_read = pipes[n - 2].0;
        for (idx, &(r, w)) in pipes.iter().enumerate() {
            if idx != n - 2 {
                let _ = ctx.world.close_fd(r);
            }
            let _ = ctx.world.close_fd(w);
        }
        let mut saved = SavedFdFrame::new();
        if let Err(err) = saved.save_fd(ctx.world, Fd::STDIN) {
            let _ = ctx.world.close_fd(last_read);
            for pid in child_pids {
                let _ = wait_for_exit_status(ctx.world, pid);
            }
            return Err(PipelineForkFallback::Error(err));
        }
        let dup_res = ctx.world.dup2(last_read, Fd::STDIN);
        let _ = ctx.world.close_fd(last_read);
        if let Err(err) = dup_res {
            let _ = saved.restore(ctx.world);
            for pid in child_pids {
                let _ = wait_for_exit_status(ctx.world, pid);
            }
            return Err(PipelineForkFallback::Error(VmError::Sys(err)));
        }

        let prev_in = ctx.vm.pipe_multio_in;
        let prev_out = ctx.vm.pipe_multio_out;
        ctx.vm.pipe_multio_in = true;
        ctx.vm.pipe_multio_out = false;
        let last_res = ctx.exec_substatement_in_current_shell(unit, stages[n - 1]);
        ctx.vm.pipe_multio_in = prev_in;
        ctx.vm.pipe_multio_out = prev_out;
        let _ = saved.restore(ctx.world);

        for pid in child_pids {
            statuses.push(wait_for_exit_status(ctx.world, pid));
        }
        let last_st = match last_res {
            Ok(st) => st,
            Err(VmError::Exit(st)) => return Err(PipelineForkFallback::Error(VmError::Exit(st))),
            Err(err) => return Err(PipelineForkFallback::Error(err)),
        };
        statuses.push(last_st);
    } else {
        close_all_pipes(ctx.world, pipes);
        for pid in child_pids {
            statuses.push(wait_for_exit_status(ctx.world, pid));
        }
    }

    Ok(statuses)
}

fn exec_pipeline_in_process<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stages: &[StmtId],
    pipe_stderr: &[bool],
    pipes: &[(Fd, Fd)],
) -> Result<Vec<ExitStatus>, VmError> {
    let n = stages.len();
    let mut statuses = Vec::with_capacity(n);

    for (i, &stage_id) in stages.iter().enumerate() {
        let mut saved = SavedFdFrame::new();
        if i > 0 {
            saved.save_fd(ctx.world, Fd::STDIN)?;
            ctx.world.dup2(pipes[i - 1].0, Fd::STDIN)?;
        }
        if i + 1 < n {
            saved.save_fd(ctx.world, Fd::STDOUT)?;
            ctx.world.dup2(pipes[i].1, Fd::STDOUT)?;
            if pipe_stderr.get(i).copied().unwrap_or(false) {
                saved.save_fd(ctx.world, Fd::STDERR)?;
                ctx.world.dup2(pipes[i].1, Fd::STDERR)?;
            }
        }

        let is_last_parent = i + 1 == n && ctx.state.policy.lastpipe;
        let stage_res = if is_last_parent {
            ctx.exec_substatement_in_current_shell(unit, stage_id)
        } else {
            ctx.exec_substatement_isolated(unit, stage_id)
        };

        let _ = saved.restore(ctx.world);
        if i > 0 {
            let _ = ctx.world.close_fd(pipes[i - 1].0);
        }
        if i + 1 < n {
            let _ = ctx.world.close_fd(pipes[i].1);
        }

        let st = match stage_res {
            Ok(st) => st,
            Err(
                VmError::Exit(st)
                | VmError::Control(ControlFlow::Exit(st) | ControlFlow::Return(st)),
            ) if !is_last_parent => st,
            Err(VmError::Control(_)) if !is_last_parent => ExitStatus::SUCCESS,
            Err(err) => {
                // Close any remaining pipe descriptors before propagating error.
                for &(r, w) in &pipes[i..] {
                    let _ = ctx.world.close_fd(r);
                    let _ = ctx.world.close_fd(w);
                }
                return Err(err);
            }
        };
        statuses.push(st);
    }

    Ok(statuses)
}

/// Executes a `Stmt::Subshell` body via `fork_subshell` + `exit_subshell`, or logical fork on `MockWorld`.
pub(crate) fn exec_subshell<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    body: StmtId,
) -> Result<ExitStatus, VmError> {
    match ctx.world.fork_subshell() {
        Ok(ForkOutcome::Child) => {
            ctx.state.subshell_depth = ctx.state.subshell_depth.saturating_add(1);
            ctx.state.reset_subshell_exit_traps();
            let st = match ctx.exec_substatement_in_current_shell(unit, body) {
                Ok(st) => st,
                Err(
                    VmError::Exit(st)
                    | VmError::Control(ControlFlow::Exit(st) | ControlFlow::Return(st)),
                ) => st,
                Err(VmError::Control(_)) => ExitStatus::SUCCESS,
                Err(err) => {
                    let msg = format!("osh: {err}\n");
                    let _ = crate::redir::write_all_fd(ctx.world, Fd::STDERR, msg.as_bytes());
                    ExitStatus::FAILURE
                }
            };
            let st = crate::vm::traps::run_subshell_exit_traps(ctx.state, ctx.world, ctx.host, st);
            ctx.world.exit_subshell(st);
        }
        Ok(ForkOutcome::Parent { child }) => {
            let st = wait_for_exit_status(ctx.world, child);
            ctx.state.last_status = st;
            Ok(st)
        }
        Err(err) if is_enosys(err) => {
            let st = match ctx.exec_substatement_isolated(unit, body) {
                Ok(st) => st,
                Err(
                    VmError::Exit(st)
                    | VmError::Control(ControlFlow::Exit(st) | ControlFlow::Return(st)),
                ) => st,
                Err(VmError::Control(_)) => ExitStatus::SUCCESS,
                Err(other) => return Err(other),
            };
            ctx.state.last_status = st;
            Ok(st)
        }
        Err(err) => Err(VmError::Sys(err)),
    }
}

/// Launches an asynchronous background job (`cmd &` / `cmd &!`).
pub(crate) fn exec_async<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stmt: StmtId,
    disown: bool,
) -> Result<ExitStatus, VmError> {
    match ctx.world.fork_subshell() {
        Ok(ForkOutcome::Child) => {
            ctx.state.subshell_depth = ctx.state.subshell_depth.saturating_add(1);
            let st = match ctx.exec_substatement_in_current_shell(unit, stmt) {
                Ok(st) => st,
                Err(
                    VmError::Exit(st)
                    | VmError::Control(ControlFlow::Exit(st) | ControlFlow::Return(st)),
                ) => st,
                Err(VmError::Control(_)) => ExitStatus::SUCCESS,
                Err(err) => {
                    let msg = format!("osh: {err}\n");
                    let _ = crate::redir::write_all_fd(ctx.world, Fd::STDERR, msg.as_bytes());
                    ExitStatus::FAILURE
                }
            };
            ctx.world.exit_subshell(st);
        }
        Ok(ForkOutcome::Parent { child }) => {
            ctx.state.last_bg_pid = Some(child);
            if !disown {
                ctx.state
                    .jobs
                    .insert(Pgid(child.0), vec![child], SmallBytes::from("&"), true);
            }
            ctx.state.last_status = ExitStatus::SUCCESS;
            Ok(ExitStatus::SUCCESS)
        }
        Err(err) if is_enosys(err) => {
            let _ = ctx.exec_substatement_isolated(unit, stmt);
            ctx.state.last_status = ExitStatus::SUCCESS;
            Ok(ExitStatus::SUCCESS)
        }
        Err(err) => Err(VmError::Sys(err)),
    }
}

/// Captures command substitution `$(...)` / `` `...` `` / `${| ... }` output, stripping trailing `\n`.
pub(crate) fn exec_cmd_subst<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    body: StmtId,
    mode: CmdSubstMode,
) -> Result<SmallBytes, VmError> {
    ctx.vm.cmd_subst_ran = true;
    if matches!(unit.stmt(body), Some((Stmt::Empty, _))) {
        ctx.state.last_status = ExitStatus::SUCCESS;
        return Ok(SmallBytes::empty());
    }
    ctx.state.eval_context.push(SmallBytes::from("cmdsubst"));
    let res = exec_cmd_subst_inner(ctx, unit, body, mode);
    ctx.state.eval_context.pop();
    res
}

fn exec_cmd_subst_inner<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    body: StmtId,
    mode: CmdSubstMode,
) -> Result<SmallBytes, VmError> {
    if mode == CmdSubstMode::NoFork {
        let (rfd, wfd) = ctx.world.pipe_cloexec()?;
        let mut saved = SavedFdFrame::new();
        saved.save_fd(ctx.world, Fd::STDOUT)?;
        ctx.world.dup2(wfd, Fd::STDOUT)?;
        let _ = ctx.world.close_fd(wfd);
        let run_res = ctx.exec_substatement_in_current_shell(unit, body);
        let _ = saved.restore(ctx.world);
        let raw = read_all_fd(ctx.world, rfd);
        let _ = ctx.world.close_fd(rfd);
        let status = run_res?;
        ctx.state.last_status = status;
        return Ok(strip_trailing_newlines(raw));
    }

    let reparse_src = if mode != CmdSubstMode::NoFork
        && crate::vm::cmd_subst_fast::cmd_subst_needs_alias_reparse(unit, body, ctx.state)
    {
        Some(osh_hir::zsh_text::format_zsh_stmt_structural(
            unit,
            body,
            &ctx.state.interner,
        ))
    } else {
        None
    };

    if reparse_src.is_none()
        && let Some(fast) = crate::vm::cmd_subst_fast::try_exec_cmd_subst_fast(ctx, unit, body)?
    {
        return Ok(fast);
    }

    let raw = exec_cmd_subst_raw(ctx, unit, body, reparse_src.as_deref())?;
    Ok(strip_trailing_newlines(raw))
}

/// Captures raw stdout bytes of a subshell command (preserving trailing `\n`, used by `=(...)`).
fn exec_cmd_subst_raw<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    body: StmtId,
    reparse_src: Option<&[u8]>,
) -> Result<Vec<u8>, VmError> {
    let (rfd, wfd) = ctx.world.pipe_cloexec()?;
    match ctx.world.fork_subshell() {
        Ok(ForkOutcome::Child) => {
            ctx.state.subshell_depth = ctx.state.subshell_depth.saturating_add(1);
            ctx.state.reset_subshell_exit_traps();
            ctx.vm.pipe_multio_in = false;
            ctx.vm.pipe_multio_out = false;
            let _ = ctx.world.close_fd(rfd);
            let _ = ctx.world.dup2(wfd, Fd::STDOUT);
            let _ = ctx.world.close_fd(wfd);
            let run_res = if let Some(src) = reparse_src {
                let dialect = ctx.state.policy.dialect;
                ctx.host.eval_bytes(ctx.state, ctx.world, dialect, src)
            } else {
                ctx.exec_substatement_in_current_shell(unit, body)
            };
            let st = match run_res {
                Ok(st) => st,
                Err(
                    VmError::Exit(st)
                    | VmError::Control(ControlFlow::Exit(st) | ControlFlow::Return(st)),
                ) => st,
                Err(VmError::Control(_)) => ExitStatus::SUCCESS,
                Err(err) => {
                    let msg = format!("osh: {err}\n");
                    let _ = crate::redir::write_all_fd(ctx.world, Fd::STDERR, msg.as_bytes());
                    ExitStatus::FAILURE
                }
            };
            let st = crate::vm::traps::run_subshell_exit_traps(ctx.state, ctx.world, ctx.host, st);
            ctx.world.exit_subshell(st);
        }
        Ok(ForkOutcome::Parent { child }) => {
            let _ = ctx.world.close_fd(wfd);
            let raw = read_all_fd(ctx.world, rfd);
            let _ = ctx.world.close_fd(rfd);
            let st = wait_for_exit_status(ctx.world, child);
            ctx.state.last_status = st;
            Ok(raw)
        }
        Err(err) if is_enosys(err) => {
            // In-process logical subshell capture on MockWorld.
            let mut saved = SavedFdFrame::new();
            saved.save_fd(ctx.world, Fd::STDOUT)?;
            ctx.world.dup2(wfd, Fd::STDOUT)?;
            let _ = ctx.world.close_fd(wfd);
            let run_res = if let Some(src) = reparse_src {
                let mut child = ctx.state.fork_logical();
                child.reset_subshell_exit_traps();
                let dialect = child.policy.dialect;
                ctx.host.eval_bytes(&mut child, ctx.world, dialect, src)
            } else {
                ctx.exec_substatement_isolated(unit, body)
            };
            let _ = saved.restore(ctx.world);
            let raw = read_all_fd(ctx.world, rfd);
            let _ = ctx.world.close_fd(rfd);
            let st = match run_res {
                Ok(st) => st,
                Err(
                    VmError::Exit(st)
                    | VmError::Control(ControlFlow::Exit(st) | ControlFlow::Return(st)),
                ) => st,
                Err(VmError::Control(_)) => ExitStatus::SUCCESS,
                Err(other) => return Err(other),
            };
            ctx.state.last_status = st;
            Ok(raw)
        }
        Err(err) => {
            let _ = ctx.world.close_fd(rfd);
            let _ = ctx.world.close_fd(wfd);
            Err(VmError::Sys(err))
        }
    }
}

/// Evaluates process substitution `<(...)`, `>(...)`, or Zsh `=(...)`.
pub(crate) fn exec_proc_subst<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    dir: ProcSubstDir,
    body: StmtId,
) -> Result<SmallBytes, VmError> {
    match dir {
        ProcSubstDir::TempFile => {
            let data = exec_cmd_subst_raw(ctx, unit, body, None)?;
            let path_str = format!(
                "/tmp/osh-psub-{}-{}",
                ctx.world.pid().0,
                ctx.vm.next_random()
            );
            let nfb = NulFreeBytes::new(path_str.as_bytes())
                .map_err(|_| VmError::Runtime("invalid temp path".to_owned()))?;
            let fd = ctx.world.open_fd(&nfb, OpenFlags::WRITE_TRUNC, 0o600)?;
            let write_res = crate::redir::write_all_fd(ctx.world, fd, &data);
            let _ = ctx.world.close_fd(fd);
            write_res?;
            Ok(SmallBytes::from(path_str))
        }
        ProcSubstDir::ReadFrom | ProcSubstDir::WriteTo => {
            let (rfd, wfd) = ctx.world.pipe_cloexec()?;
            match ctx.world.fork_subshell() {
                Ok(ForkOutcome::Child) => {
                    ctx.state.subshell_depth = ctx.state.subshell_depth.saturating_add(1);
                    ctx.vm.pipe_multio_in = false;
                    ctx.vm.pipe_multio_out = false;
                    for scope in &ctx.vm.proc_sub_scopes {
                        for &(fd, _) in scope {
                            let _ = ctx.world.close_fd(fd);
                        }
                    }
                    ctx.vm.proc_sub_scopes.clear();
                    if dir == ProcSubstDir::ReadFrom {
                        let _ = ctx.world.close_fd(rfd);
                        let _ = ctx.world.dup2(wfd, Fd::STDOUT);
                        let _ = ctx.world.close_fd(wfd);
                    } else {
                        let _ = ctx.world.close_fd(wfd);
                        let _ = ctx.world.dup2(rfd, Fd::STDIN);
                        let _ = ctx.world.close_fd(rfd);
                    }
                    let st = match ctx.exec_substatement_in_current_shell(unit, body) {
                        Ok(st) => st,
                        Err(
                            VmError::Exit(st)
                            | VmError::Control(ControlFlow::Exit(st) | ControlFlow::Return(st)),
                        ) => st,
                        Err(VmError::Control(_)) => ExitStatus::SUCCESS,
                        Err(_) => ExitStatus::FAILURE,
                    };
                    ctx.world.exit_subshell(st);
                }
                Ok(ForkOutcome::Parent { child }) => {
                    let exposed = if dir == ProcSubstDir::ReadFrom {
                        let _ = ctx.world.close_fd(wfd);
                        rfd
                    } else {
                        let _ = ctx.world.close_fd(rfd);
                        wfd
                    };
                    let _ = ctx.world.set_cloexec(exposed, false);
                    ctx.vm.record_proc_sub(exposed, child);
                    Ok(SmallBytes::from(format!("/dev/fd/{}", exposed.as_raw())))
                }
                Err(err) if is_enosys(err) => {
                    let _ = ctx.world.close_fd(rfd);
                    let _ = ctx.world.close_fd(wfd);
                    Ok(SmallBytes::from("/dev/null"))
                }
                Err(err) => {
                    let _ = ctx.world.close_fd(rfd);
                    let _ = ctx.world.close_fd(wfd);
                    Err(VmError::Sys(err))
                }
            }
        }
    }
}

pub(crate) fn sub_unit_for_stmt(unit: &HirUnit, stmt: StmtId) -> Arc<HirUnit> {
    let mut sub = unit.clone();
    sub.set_root(stmt);
    Arc::new(sub)
}

pub(crate) fn wait_for_exit_status<W: OsWorld>(world: &mut W, pid: Pid) -> ExitStatus {
    loop {
        match world.wait_pid(pid, WaitOpts::default()) {
            Ok(WaitStatus::Exited(st)) => return st,
            Ok(WaitStatus::Signaled(sig)) => return ExitStatus::from_signal(sig),
            Ok(WaitStatus::Stopped(sig)) => return ExitStatus::from_signal(sig),
            Ok(WaitStatus::Running) => return ExitStatus::SUCCESS,
            Err(err) if err.is_interrupted() => continue,
            Err(_) => return ExitStatus::FAILURE,
        }
    }
}

fn close_all_pipes<W: OsWorld>(world: &mut W, pipes: &[(Fd, Fd)]) {
    for &(r, w) in pipes {
        let _ = world.close_fd(r);
        let _ = world.close_fd(w);
    }
}

pub(super) fn read_all_fd<W: OsWorld>(world: &mut W, fd: Fd) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 16384];
    loop {
        match world.read_fd(fd, &mut buf) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(err) if err.is_interrupted() => continue,
            Err(_) => break,
        }
    }
    out
}

pub(super) fn strip_trailing_newlines(mut bytes: Vec<u8>) -> SmallBytes {
    while bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    SmallBytes::from(bytes)
}

#[inline]
pub(crate) const fn negate_status(status: ExitStatus) -> ExitStatus {
    if status.is_success() {
        ExitStatus::FAILURE
    } else {
        ExitStatus::SUCCESS
    }
}
