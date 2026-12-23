//! Unified builtin resolution, subshell isolation guard, and zero-fork in-process execution
//! shared by subshells, command substitutions, and `lastpipe` pipeline producers.

mod classify;

use osh_core::{ExitStatus, Fd, SmallBytes};
use osh_hir::{
    ArrayInitItem, AssignRhs, AssignTarget, CommandHead, FlowControl, HirUnit, ListOp, RedirFd,
    RedirKind, Stmt, StmtId, WordId,
};
use osh_state::ShellState;
use osh_sys::OsWorld;

use crate::cond::cond_is_pure;
use crate::error::VmError;
use crate::expand::expand_command_argv_into;
use crate::redir::apply_redirs_unrestored;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::assign::special::is_unshadowed_builtin_cmd;

pub(crate) use classify::{BuiltinEffect, MAX_INPROC_BUILTIN_ARG_BYTES, classify_builtin};

/// A builtin invocation verified to be unshadowed (or forced via `builtin`), enabled in both
/// `disabled_builtins` and module tables, and registered in the active dialect.
#[derive(Copy, Clone, Debug)]
pub(crate) struct ResolvedBuiltin<'a> {
    pub(crate) name: &'a SmallBytes,
    pub(crate) args: &'a [SmallBytes],
}

/// Checks whether `cmd` resolves to a dispatchable builtin.
///
/// Function/autoload shadowing is bypassed when `forced` is `true` (`builtin cmd`). Disabled
/// builtins, missing dialect builtins, and disabled module builtins are always rejected even
/// when `forced` is `true` (matching Zsh and Bash `disable echo; builtin echo hi` -> rc=1).
fn is_dispatchable_builtin<W: OsWorld, B: BuiltinDispatcher<W>>(
    state: &ShellState,
    builtins: &B,
    cmd: &[u8],
    forced: bool,
) -> bool {
    let shadowed = !forced
        && state.core.interner.lookup(cmd).is_some_and(|sym| {
            state.core.functions.contains(sym) || state.session.autoloads.contains(sym)
        });
    !shadowed
        && !state.core.disabled_builtins.contains(cmd)
        && builtins.is_builtin(cmd, state.core.options.dialect)
        && state.session.modules.is_builtin_enabled(cmd)
}

/// Resolves an expanded `argv` slice to a dispatchable builtin, unwrapping an unshadowed
/// `builtin` prefix when present.
pub(crate) fn resolve_builtin<'a, W: OsWorld, B: BuiltinDispatcher<W>>(
    state: &ShellState,
    builtins: &B,
    argv: &'a [SmallBytes],
) -> Option<ResolvedBuiltin<'a>> {
    let (head, rest) = argv.split_first()?;
    let (name, args, forced_builtin) = if head.as_bytes() == b"builtin" {
        if !is_unshadowed_builtin_cmd(state) {
            return None;
        }
        let (inner, rest) = rest.split_first()?;
        (inner, rest, true)
    } else {
        (head, rest, false)
    };
    is_dispatchable_builtin(state, builtins, name.as_bytes(), forced_builtin)
        .then_some(ResolvedBuiltin { name, args })
}

/// Resolves a statically-known HIR command head to a dispatchable builtin, unwrapping an
/// unshadowed `builtin` prefix when present.
pub(crate) fn resolve_builtin_head<'a, W: OsWorld, B: BuiltinDispatcher<W>>(
    unit: &HirUnit,
    args: &'a [WordId],
    state: &ShellState,
    builtins: &B,
) -> Option<CommandHead<'a>> {
    let head = unit.command_head(args)?;
    if head.forced_builtin && !is_unshadowed_builtin_cmd(state) {
        return None;
    }
    is_dispatchable_builtin(state, builtins, head.name.as_bytes(), head.forced_builtin)
        .then_some(head)
}

/// Runs `f` with subshell VM invariants saved/restored and pipe-multio flags cleared.
pub(crate) fn with_subshell_guard<W: OsWorld, B: BuiltinDispatcher<W>, T>(
    ctx: &mut ExecCtx<'_, W, B>,
    bump_depth: bool,
    f: impl FnOnce(&mut ExecCtx<'_, W, B>) -> T,
) -> T {
    let (c, v) = (&mut ctx.state.core, &mut *ctx.vm);
    let saved = (
        c.subshell_depth,
        v.pipe_multio_in,
        v.pipe_multio_out,
        v.cmd_subst_ran,
        c.rng,
        v.allow_exec_replace,
    );
    if bump_depth {
        c.subshell_depth = saved.0.saturating_add(1);
    }
    (v.pipe_multio_in, v.pipe_multio_out) = (false, false);
    v.allow_exec_replace = false;
    let out = f(ctx);
    let (c, v) = (&mut ctx.state.core, &mut *ctx.vm);
    (
        c.subshell_depth,
        v.pipe_multio_in,
        v.pipe_multio_out,
        v.cmd_subst_ran,
        c.rng,
        v.allow_exec_replace,
    ) = saved;
    out
}

/// Conservative static purity predicate for zero-fork in-process subshell execution.
pub(crate) fn is_inproc_pure_subshell<W: OsWorld, B: BuiltinDispatcher<W>>(
    unit: &HirUnit,
    stmt_id: StmtId,
    state: &ShellState,
    builtins: &B,
    depth: u8,
) -> bool {
    if depth > 32 {
        return false;
    }
    let Some((stmt, _)) = unit.stmt(stmt_id) else {
        return false;
    };
    let pure_w = |w| crate::vm::word_is_pure_in_subshell(unit, w, state);
    match stmt {
        Stmt::Empty => true,
        Stmt::Simple(sc) => {
            let assigns_ok = sc.assigns.iter().all(|a| {
                matches!(a.target, AssignTarget::Var(_))
                    && match &a.rhs {
                        AssignRhs::Scalar(w) => pure_w(*w),
                        AssignRhs::Array(items) => items.iter().all(|it| match it {
                            ArrayInitItem::Value(w) => pure_w(*w),
                            ArrayInitItem::Keyed { key, value, .. } => {
                                pure_w(*key) && pure_w(*value)
                            }
                        }),
                    }
            });
            let redirs_ok = sc.redirs.is_empty()
                || ((sc.redirs.len() == 1 || !state.core.options.multios())
                    && sc.redirs.iter().all(|&rid| {
                        unit.redir(rid).is_some_and(|(r, _)| {
                            !matches!(r.fd, RedirFd::VarAlloc(_))
                                && match &r.kind {
                                    RedirKind::Close => true,
                                    RedirKind::File { target, .. }
                                    | RedirKind::Dup {
                                        target,
                                        move_fd: false,
                                    } => pure_w(*target),
                                    _ => false,
                                }
                        })
                    }));
            if !redirs_ok || !assigns_ok {
                return false;
            }
            if sc.args.is_empty() {
                return sc.redirs.is_empty()
                    || state.core.options.dialect != osh_core::DialectId::Zsh
                    || state.core.options.sh_nullcmd();
            }
            if !sc.args.iter().all(|&w| pure_w(w)) {
                return false;
            }
            let Some(head) = resolve_builtin_head(unit, &sc.args, state, builtins) else {
                return false;
            };
            let cmd = head.name.as_bytes();
            crate::vm::is_inproc_pure_builtin(cmd)
                || (cmd == b"let" && state.session.math_funcs.is_empty())
                || (cmd == b"command"
                    && head
                        .args
                        .first()
                        .is_some_and(|&w| unit.arg_is(w, b"-v") || unit.arg_is(w, b"-V")))
        }
        Stmt::ArithCmd { expr, redirs } => {
            redirs.is_empty()
                && state.session.math_funcs.is_empty()
                && crate::arith::arith_is_pure(unit, *expr)
        }
        Stmt::CondCmd { expr, redirs } => redirs.is_empty() && cond_is_pure(unit, *expr),
        Stmt::Flow(
            FlowControl::Exit(w)
            | FlowControl::Return(w)
            | FlowControl::Break(w)
            | FlowControl::Continue(w),
        ) => w.is_none_or(pure_w),
        Stmt::List { first, op, second } => {
            matches!(op, ListOp::Seq | ListOp::And | ListOp::Or)
                && is_inproc_pure_subshell(unit, *first, state, builtins, depth + 1)
                && is_inproc_pure_subshell(unit, *second, state, builtins, depth + 1)
        }
        Stmt::Pipeline {
            stages,
            timed: None,
            ..
        } => {
            stages.len() == 1
                && is_inproc_pure_subshell(unit, stages[0], state, builtins, depth + 1)
        }
        Stmt::Block { body, redirs, .. } | Stmt::Subshell { body, redirs, .. } => {
            redirs.is_empty() && is_inproc_pure_subshell(unit, *body, state, builtins, depth + 1)
        }
        Stmt::If {
            branches,
            else_body,
            redirs,
        } => {
            redirs.is_empty()
                && branches.iter().all(|&(cond, body)| {
                    is_inproc_pure_subshell(unit, cond, state, builtins, depth + 1)
                        && is_inproc_pure_subshell(unit, body, state, builtins, depth + 1)
                })
                && else_body
                    .is_none_or(|eb| is_inproc_pure_subshell(unit, eb, state, builtins, depth + 1))
        }
        _ => false,
    }
}

/// Executes pure read-only single-command subshells in-process without `fork()`.
pub(crate) fn try_exec_readonly_subshell<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    mut stmt_id: StmtId,
) -> Result<Option<ExitStatus>, VmError> {
    let sc = loop {
        match unit.stmt(stmt_id).map(|(s, _)| s) {
            Some(Stmt::Simple(sc)) => break sc,
            Some(Stmt::Pipeline {
                stages,
                negated: false,
                timed: None,
                ..
            }) if stages.len() == 1 => stmt_id = stages[0],
            _ => return Ok(None),
        }
    };
    let pure_w = |w| crate::vm::word_is_pure_in_subshell(unit, w, ctx.state);
    let redir_ok = sc.redirs.is_empty()
        || (sc.redirs.len() == 1
            && unit.redir(sc.redirs[0]).is_some_and(|(r, _)| {
                !matches!(r.fd, RedirFd::VarAlloc(_))
                    && match &r.kind {
                        RedirKind::Close => true,
                        RedirKind::Dup {
                            target,
                            move_fd: false,
                        }
                        | RedirKind::File { target, .. } => pure_w(*target),
                        _ => false,
                    }
            }));
    if !sc.assigns.is_empty() || !redir_ok || !sc.args.iter().all(|&w| pure_w(w)) {
        return Ok(None);
    }
    let Some(head) = resolve_builtin_head(unit, &sc.args, ctx.state, ctx.builtins) else {
        return Ok(None);
    };
    let cmd = head.name.as_bytes();
    let is_cmd_v = cmd == b"command"
        && head
            .args
            .first()
            .is_some_and(|&w| unit.arg_is(w, b"-v") || unit.arg_is(w, b"-V"));
    if !(is_cmd_v
        || matches!(
            cmd,
            b":" | b"true"
                | b"false"
                | b"type"
                | b"whence"
                | b"which"
                | b"echo"
                | b"printf"
                | b"print"
        ))
    {
        return Ok(None);
    }
    let closes_stdout = sc.redirs.first().is_some_and(|&rid| {
        unit.redir(rid).is_some_and(|(r, _)| {
            matches!(r.fd, RedirFd::Default | RedirFd::Explicit(Fd::STDOUT))
                && matches!(r.kind, RedirKind::Close)
        })
    });
    let out = with_subshell_guard(ctx, true, |c| -> Option<ExitStatus> {
        // Isolate Bash array-ref / unset-no-reexpand bookkeeping so `CSH_NULL_GLOB` (`E01options #16`)
        // and outer expansions remain undisturbed.
        let prev_unset_nr = std::mem::take(&mut c.state.core.scopes.bash_unset_no_reexpand);
        let prev_arr_refs = std::mem::take(&mut c.state.core.scopes.bash_unquoted_array_refs);
        let mut args = Vec::with_capacity(head.args.len());
        let expand_res = expand_command_argv_into(c, unit, head.args, &mut args);
        c.state.core.scopes.bash_unset_no_reexpand = prev_unset_nr;
        c.state.core.scopes.bash_unquoted_array_refs = prev_arr_refs;
        if let Err(err) = expand_res {
            return Some(finish_inproc_status(c.state, c.world, Err(err)));
        }
        if !matches!(
            classify_builtin(c.state, c.world, cmd, &args),
            BuiltinEffect::ReadOnly { .. }
        ) {
            return None;
        }
        let prev_closed_stdout = c.state.core.cmd_closed_stdout;
        let saved_frame = if sc.redirs.is_empty() {
            None
        } else {
            c.state.core.cmd_closed_stdout = closes_stdout;
            match apply_redirs_unrestored(c, unit, &sc.redirs) {
                Ok(frame) => Some(frame),
                Err(boxed) => {
                    let (err, frame) = *boxed;
                    let st = finish_inproc_status(c.state, c.world, Err(err));
                    let _ = frame.restore(c.state, c.world);
                    c.state.core.cmd_closed_stdout = prev_closed_stdout;
                    return Some(st);
                }
            }
        };
        let res = match cmd {
            b":" | b"true" => Ok(ExitStatus::SUCCESS),
            b"false" => Ok(ExitStatus::FAILURE),
            _ => c.builtins.run_builtin(cmd, &args, c.state, c.world, c.host),
        };
        let st = finish_inproc_status(c.state, c.world, res);
        if let Some(frame) = saved_frame {
            let _ = frame.restore(c.state, c.world);
            c.state.core.cmd_closed_stdout = prev_closed_stdout;
        }
        Some(st)
    });
    Ok(out)
}

/// Converts an isolated in-process subshell result into an [`ExitStatus`], writing errors to stderr.
pub(crate) fn finish_inproc_status<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    res: Result<ExitStatus, VmError>,
) -> ExitStatus {
    match crate::vm::pipeline::unwrap_isolated_status(res) {
        Ok(st) => st,
        Err(err) => {
            let text = match &err {
                VmError::State(se) => state.describe_error(se),
                other => other.to_string(),
            };
            crate::vm::diag::write_diag_stderr(state, world, None, text.as_bytes());
            ExitStatus::FAILURE
        }
    }
}
