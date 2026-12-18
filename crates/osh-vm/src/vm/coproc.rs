//! Unix Zsh `coproc` bidirectional pipe launcher (`>&p` / `<&p`).

use osh_core::{ExitStatus, Fd};
use osh_hir::{HirUnit, StmtId};
use osh_sys::{ForkOutcome, OsWorld};

use crate::error::{ControlFlow, VmError};
use crate::redir::is_enosys;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::pipeline::exec_async;

/// Launches `body` as a Zsh coprocess wired to two CLOEXEC pipes stored in `ctx.state.coproc_fds`.
///
/// Closes any previously active coprocess descriptors before installing the new pair.
pub(crate) fn exec_coproc<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    body: StmtId,
) -> Result<ExitStatus, VmError> {
    if let Some((old_in, old_out)) = ctx.state.coproc_fds.take() {
        let _ = ctx.world.close_fd(old_in);
        let _ = ctx.world.close_fd(old_out);
    }

    let (to_child_r, to_child_w) = ctx.world.pipe_cloexec()?;
    let (from_child_r, from_child_w) = match ctx.world.pipe_cloexec() {
        Ok(pair) => pair,
        Err(err) => {
            let _ = ctx.world.close_fd(to_child_r);
            let _ = ctx.world.close_fd(to_child_w);
            return Err(VmError::Sys(err));
        }
    };

    match ctx.world.fork_subshell() {
        Ok(ForkOutcome::Child) => {
            ctx.state.subshell_depth = ctx.state.subshell_depth.saturating_add(1);
            ctx.state.reset_subshell_exit_traps();
            ctx.vm.discard_inherited_temp_files(ctx.state, ctx.world);
            (ctx.vm.tail_exit_eligible, ctx.vm.in_tail_exec) = (false, false);
            ctx.vm.pipe_multio_in = false;
            ctx.vm.pipe_multio_out = false;
            let _ = ctx.world.close_fd(to_child_w);
            let _ = ctx.world.close_fd(from_child_r);
            let _ = ctx.world.dup2(to_child_r, Fd::STDIN);
            let _ = ctx.world.dup2(from_child_w, Fd::STDOUT);
            let _ = ctx.world.close_fd(to_child_r);
            let _ = ctx.world.close_fd(from_child_w);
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
            ctx.state.coproc_fds = Some((from_child_r, to_child_w));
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
