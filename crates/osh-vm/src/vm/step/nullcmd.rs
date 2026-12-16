//! Zsh `NULLCMD` / `READNULLCMD` / `CSH_NULL_CMD` redirection-only simple-command execution.

use osh_core::{ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_hir::{HirUnit, OpenMode, RedirKind};
use osh_sys::{OsWorld, SignalSet, SpawnSpec};

use crate::error::VmError;
use crate::redir::{apply_redirs, write_all_fd};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::exec::resolve_command_path;
use crate::vm::pipeline::wait_for_exit_status;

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
        let spec = SpawnSpec {
            program: prog,
            argv: vec![argv0],
            envp: ctx.state.scopes.export_env_pairs(&ctx.state.interner),
            cwd: None,
            fd_actions: Vec::new(),
            pgid: None,
            reset_signals: SignalSet::EMPTY,
        };
        match ctx.world.spawn_external(&spec) {
            Ok(pid) => wait_for_exit_status(ctx.world, pid),
            Err(_) => ExitStatus::NOT_FOUND,
        }
    } else {
        ExitStatus::NOT_FOUND
    };
    saved.restore(ctx.world)?;
    ctx.state.last_status = status;
    Ok(Some(status))
}
