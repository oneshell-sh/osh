//! Zsh `NULLCMD` / `READNULLCMD` / `CSH_NULL_CMD` redirection-only simple-command execution.

use osh_core::{ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_hir::{HirUnit, OpenMode, RedirKind};
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::redir::{apply_redirs, write_all_fd};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::exec::{build_external_spawn_spec, resolve_command_path};
use crate::vm::pipeline::{FgJobControl, wait_for_exit_status};

fn is_cfor_loop(chunk: &crate::bytecode::BytecodeChunk, break_pc: u32) -> bool {
    chunk.loop_meta.iter().any(|m| {
        m.exit_pc == break_pc
            && matches!(
                chunk.unit.stmt(m.stmt_id),
                Some((osh_hir::Stmt::Loop(osh_hir::LoopStmt::CFor { .. }), _))
            )
    })
}

/// Computes the initial `last_body_status` seed for `Op::LoopEnter`: Bash `for ((;;))` preserves
/// the incoming `$?` on the first iteration (with or without `init`/`cond`), whereas Zsh starts
/// at `0`. Zero-iteration loops still exit `0` via `Op::LoopExit` checking `ran_body`.
pub(super) fn initial_loop_body_status(
    chunk: &crate::bytecode::BytecodeChunk,
    break_pc: u32,
    state: &osh_state::ShellState,
) -> ExitStatus {
    if state.policy.dialect == osh_core::DialectId::Bash && is_cfor_loop(chunk, break_pc) {
        state.last_status
    } else {
        ExitStatus::SUCCESS
    }
}

/// Marks the active loop as having entered its body, restoring `last_body_status` for C-style
/// `for ((;;))` loops whose condition evaluation must not overwrite `$?` between iterations.
pub(super) fn mark_loop_body(
    chunk: &crate::bytecode::BytecodeChunk,
    frame: &mut crate::vm::CallFrame,
    state: &mut osh_state::ShellState,
) {
    if let Some(lp) = frame.loop_stack.last_mut() {
        if is_cfor_loop(chunk, lp.break_pc) {
            state.last_status = lp.last_body_status;
        }
        lp.ran_body = true;
    }
}

pub(super) fn try_exec_nullcmd<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    redirs: &[osh_hir::RedirId],
) -> Result<Option<ExitStatus>, VmError> {
    let mut has_out = false;
    let mut has_in = false;
    for &rid in redirs {
        if let Some((r, _)) = unit.redir(rid) {
            match &r.kind {
                RedirKind::File {
                    mode:
                        OpenMode::Write
                        | OpenMode::WriteClobber
                        | OpenMode::Append
                        | OpenMode::AppendClobber,
                    ..
                }
                | RedirKind::BothOut { .. } => has_out = true,
                RedirKind::File {
                    mode: OpenMode::Read | OpenMode::ReadWrite,
                    ..
                }
                | RedirKind::HereDoc { .. }
                | RedirKind::HereString(_) => has_in = true,
                _ => {}
            }
        }
    }
    if !has_out && !has_in {
        return Ok(None);
    }
    // Inside `$(...)`, bare `< file` copies stdin to stdout directly without invoking
    // `READNULLCMD` (e.g. `more`) or failing under `CSH_NULL_CMD`, matching Zsh `exec.c`.
    if has_in
        && !has_out
        && ctx
            .state
            .eval_context
            .last()
            .is_some_and(|e| e.as_bytes() == b"cmdsubst")
    {
        let saved = match apply_redirs(ctx, unit, redirs) {
            Ok(s) => s,
            Err(err) => {
                let msg = format!("osh: {err}\n");
                let _ = write_all_fd(ctx.world, Fd::STDERR, msg.as_bytes());
                ctx.state.last_status = ExitStatus::FAILURE;
                return Ok(Some(ExitStatus::FAILURE));
            }
        };
        let status = copy_fd_to_fd(ctx.world, Fd::STDIN, Fd::STDOUT);
        saved.restore(ctx.world)?;
        ctx.state.last_status = status;
        return Ok(Some(status));
    }
    if ctx.state.hot_opt(osh_state::HotOptions::CSH_NULL_CMD) {
        let _ = write_all_fd(ctx.world, Fd::STDERR, b"osh: redirection with no command\n");
        ctx.state.last_status = ExitStatus::FAILURE;
        return Ok(Some(ExitStatus::FAILURE));
    }
    let var_name = if has_out {
        b"NULLCMD".as_slice()
    } else {
        b"READNULLCMD".as_slice()
    };
    let looked_up = ctx
        .state
        .interner
        .lookup(var_name)
        .and_then(|s| ctx.state.scopes.get(s, ctx.state.policy.scope_mode))
        .and_then(|slot| slot.value.as_ref())
        .map(|v| v.to_scalar_bytes(b' '));
    let explicitly_unset = ctx.state.interner.lookup(var_name).is_some() && looked_up.is_none();
    let null_cmd =
        looked_up.unwrap_or_else(|| SmallBytes::from_slice(if has_out { b"cat" } else { b"more" }));
    if explicitly_unset || null_cmd.is_empty() {
        let _ = write_all_fd(ctx.world, Fd::STDERR, b"osh: redirection with no command\n");
        ctx.state.last_status = ExitStatus::FAILURE;
        return Ok(Some(ExitStatus::FAILURE));
    }
    if null_cmd.as_bytes() == b":" {
        return Ok(None);
    }
    let saved = match apply_redirs(ctx, unit, redirs) {
        Ok(s) => s,
        Err(err) => {
            let msg = format!("osh: {err}\n");
            let _ = write_all_fd(ctx.world, Fd::STDERR, msg.as_bytes());
            ctx.state.last_status = ExitStatus::FAILURE;
            return Ok(Some(ExitStatus::FAILURE));
        }
    };
    let is_fn_or_builtin = ctx
        .state
        .interner
        .lookup(null_cmd.as_bytes())
        .is_some_and(|s| ctx.state.functions.contains(s))
        || ctx
            .builtins
            .is_builtin(null_cmd.as_bytes(), ctx.state.policy.dialect);
    let status = if is_fn_or_builtin {
        let dialect = ctx.state.policy.dialect;
        ctx.host
            .eval_bytes(ctx.state, ctx.world, dialect, null_cmd.as_bytes())?
    } else if let Some(prog) = resolve_command_path(ctx, null_cmd.as_bytes()) {
        let argv0 = NulFreeBytes::new(null_cmd.as_bytes())
            .map_err(|_| VmError::Runtime("nullcmd contains NUL".to_owned()))?;
        let mut fg = FgJobControl::enter(ctx.state, ctx.world);
        let spec = build_external_spawn_spec(
            ctx.state,
            prog,
            vec![argv0],
            ctx.state.scopes.export_env_pairs(&ctx.state.interner),
            Vec::new(),
            fg.as_ref().map(FgJobControl::next_spawn_pgid),
        );
        match ctx.world.spawn_external(&spec) {
            Ok(pid) => match fg.as_mut() {
                Some(job) => {
                    job.attach_child(ctx.world, pid, true);
                    job.wait_single(ctx.state, ctx.world, pid, |_| null_cmd.clone())
                }
                None => wait_for_exit_status(ctx.world, pid),
            },
            Err(_) => ExitStatus::NOT_FOUND,
        }
    } else {
        ExitStatus::NOT_FOUND
    };
    saved.restore(ctx.world)?;
    ctx.state.last_status = status;
    Ok(Some(status))
}

fn copy_fd_to_fd<W: OsWorld>(world: &mut W, src: Fd, dst: Fd) -> ExitStatus {
    let mut buf = [0u8; 16384];
    loop {
        match world.read_fd(src, &mut buf) {
            Ok(0) => return ExitStatus::SUCCESS,
            Ok(n) => {
                if write_all_fd(world, dst, &buf[..n]).is_err() {
                    return ExitStatus::FAILURE;
                }
            }
            Err(err) if err.is_interrupted() => continue,
            Err(_) => return ExitStatus::FAILURE,
        }
    }
}
