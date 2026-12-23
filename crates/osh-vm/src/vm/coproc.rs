//! Unix Zsh `coproc` bidirectional pipe launcher (`>&p` / `<&p`).
//!
//! Both pipes are lifted above stdio and both parent endpoints are placed in unreserved
//! protected high slots **before** `fork_subshell()` so post-fork parent registration in
//! `state.private_fds` (`PrivateFdKind::CoprocPipe`) is purely in-memory and infallible.

use std::collections::BTreeMap;

use osh_core::{DialectId, ExitStatus, Fd, Pgid, SmallBytes, is_valid_ident};
use osh_hir::bash_text::{CommandPart, format_bash_command};
use osh_hir::{AssignScope, HirUnit, Stmt, StmtId};
use osh_state::{Message, PrivateFdKind, Value, VarFlags};
use osh_sys::{ForkOutcome, OsWorld};

use crate::error::{ControlFlow, VmError};
use crate::redir::is_enosys;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::diag::write_diag_stderr;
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
        return Ok(ctx.state.core.last_status);
    };
    let is_bash = ctx.state.core.options.dialect == DialectId::Bash;
    let text = name
        .and_then(|name| ctx.state.core.interner.try_resolve(name))
        .map(String::from_utf8_lossy);
    if let Some(text) = text.filter(|text| !is_valid_ident(text.as_bytes())) {
        let msg = ctx.state.message(Message::NotIdentifier { text: &text });
        write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
        ctx.state.core.last_status = ExitStatus::FAILURE;
        return Ok(ExitStatus::FAILURE);
    }
    let bash_syms = if is_bash {
        match resolve_bash_coproc_syms(ctx.state, name) {
            Ok(pair) => Some(pair),
            Err(msg) => {
                write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
                ctx.state.core.last_status = ExitStatus::FAILURE;
                return Ok(ExitStatus::FAILURE);
            }
        }
    } else {
        None
    };
    let (raw_from_child_r, raw_from_child_w) = ctx.vm.pipe_above_stdio(ctx.world)?;
    let (raw_to_child_r, raw_to_child_w) = match ctx.vm.pipe_above_stdio(ctx.world) {
        Ok(pair) => pair,
        Err(err) => {
            let _ = ctx.world.close_fd(raw_from_child_r);
            let _ = ctx.world.close_fd(raw_from_child_w);
            return Err(err);
        }
    };
    let (from_child_r, from_child_w, to_child_r, to_child_w) = if is_bash {
        let fr = move_fd_down_from_63(ctx.state, ctx.world, raw_from_child_r);
        let fw = move_fd_down_from_63(ctx.state, ctx.world, raw_from_child_w);
        let tr = move_fd_down_from_63(ctx.state, ctx.world, raw_to_child_r);
        let tw = move_fd_down_from_63(ctx.state, ctx.world, raw_to_child_w);
        (fr, fw, tr, tw)
    } else {
        let w = match lift_to_protected_slot(ctx.state, ctx.world, raw_to_child_w) {
            Ok(fd) => fd,
            Err(err) => {
                let _ = ctx.world.close_fd(raw_to_child_r);
                let _ = ctx.world.close_fd(raw_from_child_r);
                let _ = ctx.world.close_fd(raw_from_child_w);
                return Err(err);
            }
        };
        let r = match lift_to_protected_slot(ctx.state, ctx.world, raw_from_child_r) {
            Ok(fd) => fd,
            Err(err) => {
                let _ = ctx.world.close_fd(raw_to_child_r);
                let _ = ctx.world.close_fd(w);
                let _ = ctx.world.close_fd(raw_from_child_w);
                return Err(err);
            }
        };
        (r, raw_from_child_w, raw_to_child_r, w)
    };

    match ctx.world.fork_subshell() {
        Ok(ForkOutcome::Child) => {
            ctx.vm.allow_exec_replace = true;
            ctx.state.core.subshell_depth = ctx.state.core.subshell_depth.saturating_add(1);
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
                let (arr_sym, pid_base_sym) = bash_syms.unwrap_or_else(|| {
                    let s = ctx.state.intern(b"COPROC");
                    (s, s)
                });
                let mut pid_name = ctx
                    .state
                    .core
                    .interner
                    .try_resolve(pid_base_sym)
                    .unwrap_or(b"COPROC")
                    .to_vec();
                pid_name.extend_from_slice(b"_PID");
                let pid_sym = ctx.state.intern(&pid_name);
                let mut map = BTreeMap::new();
                map.insert(0, SmallBytes::from(from_child_r.as_raw().to_string()));
                map.insert(1, SmallBytes::from(to_child_w.as_raw().to_string()));
                let policy = ctx.state.core.options;
                if let Some((nr_fi, _, None, None, _)) =
                    ctx.state.core.scopes.lookup_nameref_cell(arr_sym)
                {
                    let vname =
                        String::from_utf8_lossy(ctx.state.core.interner.resolve(pid_base_sym))
                            .into_owned();
                    let warn = format!("warning: {vname}: removing nameref attribute");
                    write_diag_stderr(ctx.state, ctx.world, None, warn.as_bytes());
                    ctx.state.core.scopes.remove_nameref_attr(
                        nr_fi,
                        arr_sym,
                        None,
                        VarFlags::empty(),
                        VarFlags::empty(),
                    );
                }
                if let Err(err) = ctx.state.core.scopes.set_var(
                    arr_sym,
                    Value::SparseArray(Box::new(map)),
                    AssignScope::Default,
                    &policy,
                ) {
                    let msg = ctx.state.describe_error(&err);
                    write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
                } else if let Err(err) = ctx.state.core.scopes.set_var(
                    pid_sym,
                    Value::Scalar(SmallBytes::from(child.0.to_string())),
                    AssignScope::Global,
                    &policy,
                ) {
                    let msg = ctx.state.describe_error(&err);
                    write_diag_stderr(ctx.state, ctx.world, None, msg.as_bytes());
                }
                let cmd_text = SmallBytes::from(format_bash_command(
                    unit,
                    CommandPart::Whole(stmt),
                    &ctx.state.core.interner,
                ));
                let cwd = ctx.world.getcwd().map_or_else(
                    |_| SmallBytes::from("."),
                    |c| SmallBytes::from_slice(c.as_bytes()),
                );
                let id = ctx.state.session.jobs.insert_with_context(
                    Pgid(child.0),
                    vec![child],
                    cmd_text,
                    true,
                    cwd,
                    ctx.state.core.subshell_depth == 0,
                );
                ctx.state
                    .session
                    .jobs
                    .set_job_control(id, ctx.state.core.options.get(osh_core::OptId::Monitor));
                ctx.state.session.jobs.push_bash_coproc(
                    arr_sym,
                    pid_sym,
                    child,
                    from_child_r,
                    to_child_w,
                );
            } else {
                // Both endpoints were placed in unreserved protected slots before `fork_subshell()`,
                // so post-fork registration is purely in-memory and infallible.
                let read_h = ctx
                    .state
                    .core
                    .private_fds
                    .register(PrivateFdKind::CoprocPipe, from_child_r);
                let write_h = ctx
                    .state
                    .core
                    .private_fds
                    .register(PrivateFdKind::CoprocPipe, to_child_w);
                if let Some((old_in, old_out)) = ctx.state.session.coproc_fds.take() {
                    if let Some(h) = old_in {
                        close_private_handle(ctx.state, ctx.world, &h);
                    }
                    if let Some(h) = old_out {
                        close_private_handle(ctx.state, ctx.world, &h);
                    }
                }
                ctx.state.session.coproc_fds = Some((Some(read_h), Some(write_h)));
            }
            ctx.state.core.last_bg_pid = Some(child);
            ctx.state.core.last_status = ExitStatus::SUCCESS;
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

fn resolve_bash_coproc_syms(
    state: &mut osh_state::ShellState,
    name: Option<osh_core::Symbol>,
) -> Result<(osh_core::Symbol, osh_core::Symbol), String> {
    let Some(sym) = name else {
        let s = state.intern(b"COPROC");
        return Ok((s, s));
    };
    let (target_sym, sub_opt, is_empty, _) = state
        .core
        .scopes
        .resolve_nameref_for_declare(sym, false, false)
        .map_err(|e| state.describe_error(&e))?;
    if let Some(sub) = sub_opt {
        let base = state.core.interner.resolve(target_sym);
        let text = format!(
            "{}[{}]",
            String::from_utf8_lossy(base),
            String::from_utf8_lossy(sub.as_bytes())
        );
        return Err(state.message(Message::NotIdentifier { text: &text }));
    }
    if is_empty {
        return Ok((target_sym, sym));
    }
    let target_bytes = state.core.interner.resolve(target_sym);
    if !is_valid_ident(target_bytes) {
        let text = String::from_utf8_lossy(target_bytes).into_owned();
        return Err(state.message(Message::NotIdentifier { text: &text }));
    }
    Ok((target_sym, sym))
}

/// Allocates a Bash coprocess pipe descriptor downward from `63` (matching GNU Bash's
/// `BASH_FD` high-FD convention) with `FD_CLOEXEC` set, falling back to `raw` if all
/// slots `3..=63` are busy.
fn move_fd_down_from_63<W: OsWorld>(state: &osh_state::ShellState, world: &mut W, raw: Fd) -> Fd {
    for raw_num in (3..=63).rev() {
        let Ok(cand) = Fd::new(raw_num) else {
            continue;
        };
        if state.core.private_fds.contains_fd(cand)
            || state.core.private_fds.is_reserved(cand)
            || world.fstat_fd(cand).is_ok()
        {
            continue;
        }
        if world.dup2(raw, cand).is_ok() {
            let _ = world.set_cloexec(cand, true);
            let _ = world.close_fd(raw);
            return cand;
        }
    }
    raw
}
