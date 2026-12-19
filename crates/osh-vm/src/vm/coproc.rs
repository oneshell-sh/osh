//! Unix Zsh `coproc` bidirectional pipe launcher (`>&p` / `<&p`).
//!
//! Both pipes are lifted above stdio and both parent endpoints are placed in unreserved
//! protected high slots **before** `fork_subshell()` so post-fork parent registration in
//! `state.private_fds` (`PrivateFdKind::CoprocPipe`) is purely in-memory and infallible.

use std::collections::BTreeMap;

use osh_core::{DialectId, ExitStatus, Fd, SmallBytes};
use osh_hir::{AssignScope, HirUnit, Stmt, StmtId};
use osh_state::{Message, PrivateFdKind, Value};
use osh_sys::{ForkOutcome, OsWorld};

use crate::arith::parse::is_valid_ident;
use crate::error::{ControlFlow, VmError};
use crate::redir::is_enosys;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::diag::write_diag_stderr;
use crate::vm::exec::pipe_above_stdio;
use crate::vm::fd_ops::{ForkChildPolicy, close_private_handle, lift_to_protected_slot};
use crate::vm::pipeline::exec_async;

/// Launches the body of `Stmt::Coproc` as a coprocess wired to two CLOEXEC private pipes stored in
/// `ctx.state.coproc_fds`.
///
/// Places both parent endpoints into unreserved high slots before `fork_subshell()` so any
/// `EMFILE` / reservation failure aborts cleanly without spawning an unmanaged child, and
/// replaces any previously active coprocess only after the fork succeeds.
pub(crate) fn exec_coproc<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stmt: StmtId,
) -> Result<ExitStatus, VmError> {
    let Some(&(Stmt::Coproc { name, body }, _)) = unit.stmt(stmt) else {
        return Ok(ctx.state.last_status);
    };
    let is_bash = ctx.state.policy.dialect == DialectId::Bash;
    let text = name
        .and_then(|name| ctx.state.interner.try_resolve(name))
        .map(String::from_utf8_lossy);
    if let Some(text) = text.filter(|text| !is_valid_ident(text.as_bytes())) {
        let msg = ctx.state.message(Message::NotIdentifier { text: &text });
        write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
        ctx.state.last_status = ExitStatus::FAILURE;
        return Ok(ExitStatus::FAILURE);
    }
    let (to_child_r, raw_to_child_w) = pipe_above_stdio(ctx.world)?;
    let (raw_from_child_r, from_child_w) = match pipe_above_stdio(ctx.world) {
        Ok(pair) => pair,
        Err(err) => {
            let _ = ctx.world.close_fd(to_child_r);
            let _ = ctx.world.close_fd(raw_to_child_w);
            return Err(err);
        }
    };
    let (to_child_w, from_child_r) = if is_bash {
        (raw_to_child_w, raw_from_child_r)
    } else {
        let w = match lift_to_protected_slot(ctx.state, ctx.world, raw_to_child_w) {
            Ok(fd) => fd,
            Err(err) => {
                let _ = ctx.world.close_fd(to_child_r);
                let _ = ctx.world.close_fd(raw_from_child_r);
                let _ = ctx.world.close_fd(from_child_w);
                return Err(err);
            }
        };
        let r = match lift_to_protected_slot(ctx.state, ctx.world, raw_from_child_r) {
            Ok(fd) => fd,
            Err(err) => {
                let _ = ctx.world.close_fd(to_child_r);
                let _ = ctx.world.close_fd(w);
                let _ = ctx.world.close_fd(from_child_w);
                return Err(err);
            }
        };
        (w, r)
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
            if is_bash {
                let arr_sym = name.unwrap_or_else(|| ctx.state.intern(b"COPROC"));
                let mut map = BTreeMap::new();
                map.insert(0, SmallBytes::from(from_child_r.as_raw().to_string()));
                map.insert(1, SmallBytes::from(to_child_w.as_raw().to_string()));
                let policy = ctx.state.policy.clone();
                let _ = ctx.state.scopes.set_var(
                    arr_sym,
                    Value::SparseArray(Box::new(map)),
                    AssignScope::Global,
                    &policy,
                );
                let mut pid_name = ctx
                    .state
                    .interner
                    .try_resolve(arr_sym)
                    .unwrap_or(b"COPROC")
                    .to_vec();
                pid_name.extend_from_slice(b"_PID");
                let pid_sym = ctx.state.intern(&pid_name);
                let _ = ctx.state.scopes.set_var(
                    pid_sym,
                    Value::Scalar(SmallBytes::from(child.0.to_string())),
                    AssignScope::Global,
                    &policy,
                );
            } else {
                // Both endpoints were placed in unreserved protected slots before `fork_subshell()`,
                // so post-fork registration is purely in-memory and infallible.
                let read_h = ctx
                    .state
                    .private_fds
                    .register(PrivateFdKind::CoprocPipe, from_child_r);
                let write_h = ctx
                    .state
                    .private_fds
                    .register(PrivateFdKind::CoprocPipe, to_child_w);
                if let Some((old_in, old_out)) = ctx.state.coproc_fds.take() {
                    if let Some(h) = old_in {
                        close_private_handle(ctx.state, ctx.world, &h);
                    }
                    if let Some(h) = old_out {
                        close_private_handle(ctx.state, ctx.world, &h);
                    }
                }
                ctx.state.coproc_fds = Some((Some(read_h), Some(write_h)));
            }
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
