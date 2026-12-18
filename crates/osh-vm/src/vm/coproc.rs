//! Unix Zsh `coproc` bidirectional pipe launcher (`>&p` / `<&p`).
//!
//! Both pipes are lifted above stdio before `fork_subshell()` so child `dup2` onto FD 0/1
//! never collides when stdio starts closed, and parent endpoints are registered in
//! `state.private_fds` (`PrivateFdKind::CoprocPipe`) only after the fork succeeds.

use osh_core::{ExitStatus, Fd};
use osh_hir::{HirUnit, StmtId};
use osh_state::PrivateFdKind;
use osh_sys::{ForkOutcome, OsWorld};

use crate::error::{ControlFlow, VmError};
use crate::redir::is_enosys;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::exec::pipe_above_stdio;
use crate::vm::fd_ops::{ForkChildPolicy, close_private_handle, promote_private_fd};
use crate::vm::pipeline::exec_async;

/// Launches `body` as a Zsh coprocess wired to two CLOEXEC private pipes stored in
/// `ctx.state.coproc_fds`.
///
/// Replaces any previously active coprocess only after the new pipes and child succeed.
pub(crate) fn exec_coproc<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    body: StmtId,
) -> Result<ExitStatus, VmError> {
    let (to_child_r, to_child_w) = pipe_above_stdio(ctx.world)?;
    let (from_child_r, from_child_w) = match pipe_above_stdio(ctx.world) {
        Ok(pair) => pair,
        Err(err) => {
            let _ = ctx.world.close_fd(to_child_r);
            let _ = ctx.world.close_fd(to_child_w);
            return Err(err);
        }
    };

    match ctx.world.fork_subshell() {
        Ok(ForkOutcome::Child) => {
            ctx.state.subshell_depth = ctx.state.subshell_depth.saturating_add(1);
            ctx.state.reset_subshell_exit_traps();
            ctx.vm
                .prepare_forked_child(ctx.state, ctx.world, ForkChildPolicy::HELPER);
            (ctx.vm.tail_exit_eligible, ctx.vm.in_tail_exec) = (false, false);
            ctx.vm.pipe_multio_in = false;
            ctx.vm.pipe_multio_out = false;
            let _ = ctx.world.close_fd(to_child_w);
            let _ = ctx.world.close_fd(from_child_r);
            let d1 = ctx.world.dup2(to_child_r, Fd::STDIN);
            let d2 = ctx.world.dup2(from_child_w, Fd::STDOUT);
            let _ = ctx.world.close_fd(to_child_r);
            let _ = ctx.world.close_fd(from_child_w);
            if d1.is_err() || d2.is_err() {
                ctx.world.exit_subshell(ExitStatus::FAILURE);
            }
            let code = match ctx.exec_substatement_in_current_shell(unit, body) {
                Ok(st) => st,
                Err(
                    VmError::Exit(st)
                    | VmError::Aborted(st)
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
            let _ = ctx.world.close_fd(to_child_r);
            let _ = ctx.world.close_fd(from_child_w);
            let read_h = match promote_private_fd(
                ctx.state,
                ctx.world,
                from_child_r,
                PrivateFdKind::CoprocPipe,
            ) {
                Ok(h) => h,
                Err(err) => {
                    let _ = ctx.world.close_fd(to_child_w);
                    return Err(err);
                }
            };
            let write_h = match promote_private_fd(
                ctx.state,
                ctx.world,
                to_child_w,
                PrivateFdKind::CoprocPipe,
            ) {
                Ok(h) => h,
                Err(err) => {
                    close_private_handle(ctx.state, ctx.world, &read_h);
                    return Err(err);
                }
            };
            if let Some((old_in, old_out)) = ctx.state.coproc_fds.take() {
                if let Some(h) = old_in {
                    close_private_handle(ctx.state, ctx.world, &h);
                }
                if let Some(h) = old_out {
                    close_private_handle(ctx.state, ctx.world, &h);
                }
            }
            ctx.state.coproc_fds = Some((Some(read_h), Some(write_h)));
            ctx.state.last_bg_pid = Some(child);
            ctx.state.last_status = ExitStatus::SUCCESS;
            Ok(ExitStatus::SUCCESS)
        }
        Err(err) if is_enosys(err) => {
            let _ = ctx.world.close_fd(to_child_r);
            let _ = ctx.world.close_fd(to_child_w);
            let _ = ctx.world.close_fd(from_child_r);
            let _ = ctx.world.close_fd(from_child_w);
            exec_async(ctx, unit, body, false)
        }
        Err(err) => {
            let _ = ctx.world.close_fd(to_child_r);
            let _ = ctx.world.close_fd(to_child_w);
            let _ = ctx.world.close_fd(from_child_r);
            let _ = ctx.world.close_fd(from_child_w);
            Err(VmError::Sys(err))
        }
    }
}
