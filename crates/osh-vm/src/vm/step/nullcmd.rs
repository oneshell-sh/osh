//! Zsh `NULLCMD` / `READNULLCMD` / `CSH_NULL_CMD` redirection-only simple-command execution.

use osh_core::{ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_hir::{HirUnit, OpenMode, RedirKind, Stmt};
use osh_sys::{OsWorld, write_all_fd};

use crate::arith::pure_builtin_head;
use crate::error::VmError;
use crate::expand::expand_command_argv_into;
use crate::redir::apply_redirs_unrestored;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::exec::{build_external_spawn_spec, resolve_command_path};
use crate::vm::pipeline::{FgJobControl, wait_for_exit_status};
use crate::vm::step::special;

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
    if state.core.options.dialect == osh_core::DialectId::Bash && is_cfor_loop(chunk, break_pc) {
        state.core.last_status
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
            state.core.last_status = lp.last_body_status;
        }
        lp.ran_body = true;
    }
}

/// Ends the innermost loop, whose status is that of the last body it ran.
pub(super) fn leave_loop(frame: &mut crate::vm::CallFrame, state: &mut osh_state::ShellState) {
    if let Some(lp) = frame.loop_stack.pop() {
        frame.iter_stack.truncate(lp.iter_depth);
        state.core.last_status = if lp.ran_body {
            lp.last_body_status
        } else {
            ExitStatus::SUCCESS
        };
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
            .core
            .eval_context
            .last()
            .is_some_and(|e| e.as_bytes() == b"cmdsubst")
    {
        ctx.vm
            .push_proc_sub_scope_for_redirs(ctx.state, unit, redirs);
        let redir_res = apply_redirs_unrestored(ctx, unit, redirs);
        let (psubs, temps) = ctx.vm.pop_proc_sub_scope(ctx.state);
        let mut saved = match redir_res {
            Ok(s) => s,
            Err(boxed) => {
                let (err, partial) = *boxed;
                crate::vm::diag::write_diag_stderr(
                    ctx.state,
                    ctx.world,
                    None,
                    err.to_string().as_bytes(),
                );
                let _ = partial.restore(ctx.state, ctx.world);
                ctx.vm
                    .cleanup_proc_subs(ctx.state, ctx.world, (psubs, temps));
                ctx.state.core.last_status = ExitStatus::FAILURE;
                return Ok(Some(ExitStatus::FAILURE));
            }
        };
        saved.extend_proc_subs(psubs);
        let status = copy_fd_to_fd(ctx.world, Fd::STDIN, Fd::STDOUT);
        let restore_res = saved.restore(ctx.state, ctx.world);
        ctx.vm.cleanup_temp_files(ctx.state, ctx.world, temps);
        restore_res?;
        ctx.state.core.last_status = status;
        return Ok(Some(status));
    }
    if ctx.state.core.options.get(osh_core::OptId::CshNullCmd) {
        crate::vm::diag::write_diag_stderr(
            ctx.state,
            ctx.world,
            None,
            b"redirection with no command",
        );
        ctx.state.core.last_status = ExitStatus::FAILURE;
        return Ok(Some(ExitStatus::FAILURE));
    }
    let lookup_scalar = |ctx: &ExecCtx<'_, W, B>, name: &[u8]| -> (bool, Option<SmallBytes>) {
        let Some(sym) = ctx.state.core.interner.lookup(name) else {
            return (false, None);
        };
        let val = ctx
            .state
            .core
            .scopes
            .get(sym)
            .and_then(|slot| slot.value.as_ref())
            .map(|v| v.to_scalar_bytes(b' '));
        (val.is_none(), val)
    };
    let (nullcmd_unset, nullcmd_val) = lookup_scalar(ctx, b"NULLCMD");
    if nullcmd_unset || nullcmd_val.as_ref().is_some_and(SmallBytes::is_empty) {
        crate::vm::diag::write_diag_stderr(
            ctx.state,
            ctx.world,
            None,
            b"redirection with no command",
        );
        ctx.state.core.last_status = ExitStatus::FAILURE;
        return Ok(Some(ExitStatus::FAILURE));
    }
    let null_cmd = if has_out {
        nullcmd_val.unwrap_or_else(|| SmallBytes::from_slice(b"cat"))
    } else {
        let (_, read_val) = lookup_scalar(ctx, b"READNULLCMD");
        read_val
            .filter(|v| !v.is_empty())
            .or(nullcmd_val)
            .unwrap_or_else(|| SmallBytes::from_slice(b"more"))
    };
    if null_cmd.as_bytes() == b":" {
        return Ok(None);
    }
    ctx.vm
        .push_proc_sub_scope_for_redirs(ctx.state, unit, redirs);
    let redir_res = apply_redirs_unrestored(ctx, unit, redirs);
    let (psubs, temps) = ctx.vm.pop_proc_sub_scope(ctx.state);
    let mut saved = match redir_res {
        Ok(s) => s,
        Err(boxed) => {
            let (err, partial) = *boxed;
            crate::vm::diag::write_diag_stderr(
                ctx.state,
                ctx.world,
                None,
                err.to_string().as_bytes(),
            );
            let _ = partial.restore(ctx.state, ctx.world);
            ctx.vm
                .cleanup_proc_subs(ctx.state, ctx.world, (psubs, temps));
            ctx.state.core.last_status = ExitStatus::FAILURE;
            return Ok(Some(ExitStatus::FAILURE));
        }
    };
    saved.extend_proc_subs(psubs);
    let is_fn_or_builtin = ctx
        .state
        .core
        .interner
        .lookup(null_cmd.as_bytes())
        .is_some_and(|s| ctx.state.core.functions.contains(s))
        || ctx
            .builtins
            .is_builtin(null_cmd.as_bytes(), ctx.state.core.options.dialect);
    let run_res: Result<ExitStatus, VmError> = if is_fn_or_builtin {
        let dialect = ctx.state.core.options.dialect;
        ctx.host
            .eval_bytes(ctx.state, ctx.world, dialect, null_cmd.as_bytes())
    } else if let Some(prog) = resolve_command_path(ctx, null_cmd.as_bytes()) {
        match NulFreeBytes::new(null_cmd.as_bytes()) {
            Ok(argv0) => {
                let mut fg = ctx.vm.enter_fg_job(ctx.state, ctx.world);
                let spec = build_external_spawn_spec(
                    ctx.state,
                    prog,
                    vec![argv0],
                    ctx.state
                        .core
                        .scopes
                        .export_env_pairs(&ctx.state.core.interner),
                    Vec::new(),
                    fg.as_ref().map(FgJobControl::next_spawn_pgid),
                );
                Ok(match ctx.world.spawn_external(&spec) {
                    Ok(pid) => match fg.as_mut() {
                        Some(job) => {
                            job.attach_child(ctx.world, pid, true);
                            job.wait_single(ctx.state, ctx.world, pid, |_| null_cmd.clone())
                        }
                        None => wait_for_exit_status(ctx.world, pid),
                    },
                    Err(_) => ExitStatus::NOT_FOUND,
                })
            }
            Err(_) => Err(VmError::Runtime("nullcmd contains NUL".to_owned())),
        }
    } else {
        Ok(ExitStatus::NOT_FOUND)
    };
    let restore_res = saved.restore(ctx.state, ctx.world);
    ctx.vm.cleanup_temp_files(ctx.state, ctx.world, temps);
    let status = run_res?;
    restore_res?;
    ctx.state.core.last_status = status;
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

fn printf_args_are_readonly(args: &[SmallBytes], is_bash: bool) -> bool {
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        let b = arg.as_bytes();
        if is_bash {
            if b == b"--" {
                i += 1;
                break;
            }
            if b == b"-" || b.len() < 2 || b[0] != b'-' {
                break;
            }
            if b[1..].contains(&b'v') {
                return false;
            }
            i += 1;
        } else if b == b"--" {
            i += 1;
            break;
        } else if b.starts_with(b"-v") {
            return false;
        } else {
            break;
        }
    }
    let Some((fmt, val_args)) = args[i..].split_first() else {
        return true;
    };
    if val_args.is_empty() {
        return true;
    }
    let bytes = fmt.as_bytes();
    let mut j = 0;
    while j < bytes.len() {
        if bytes[j] != b'%' {
            j += 1;
            continue;
        }
        j += 1;
        if bytes.get(j) == Some(&b'%') {
            j += 1;
            continue;
        }
        while j < bytes.len()
            && matches!(
                bytes[j],
                b'0'..=b'9'
                    | b'$'
                    | b'-'
                    | b'+'
                    | b' '
                    | b'#'
                    | b'\''
                    | b'*'
                    | b'.'
                    | b'l'
                    | b'h'
                    | b'z'
                    | b'j'
                    | b't'
            )
        {
            j += 1;
        }
        let Some(&conv) = bytes.get(j) else {
            return false;
        };
        if conv == b'(' {
            let Some(end_off) = bytes[j + 1..].iter().position(|&b| b == b')') else {
                return false;
            };
            j += end_off + 2;
            if bytes.get(j) != Some(&b'T') {
                return false;
            }
            j += 1;
            continue;
        }
        if conv == b'n' {
            return false;
        }
        j += 1;
    }
    true
}

pub(super) fn try_exec_readonly_subshell<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &osh_hir::HirUnit,
    mut stmt_id: osh_hir::StmtId,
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
    let pure_w = |w| super::word_is_pure_in_subshell(unit, w, ctx.state);
    let redir_ok = sc.redirs.is_empty()
        || (sc.redirs.len() == 1
            && unit.redir(sc.redirs[0]).is_some_and(|(r, _)| {
                !matches!(r.fd, osh_hir::RedirFd::VarAlloc(_))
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
    let Some(head) = pure_builtin_head(unit, &sc.args, ctx.state) else {
        return Ok(None);
    };
    let cmd = head.name.as_bytes();
    let forced = head.forced_builtin;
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
        || !ctx.builtins.is_builtin(cmd, ctx.state.core.options.dialect)
        || !ctx.state.session.modules.is_builtin_enabled(cmd)
        || (!forced && ctx.state.core.disabled_builtins.contains(cmd))
    {
        return Ok(None);
    }
    let closes_stdout = sc.redirs.first().is_some_and(|&rid| {
        unit.redir(rid).is_some_and(|(r, _)| {
            matches!(
                r.fd,
                osh_hir::RedirFd::Default | osh_hir::RedirFd::Explicit(Fd::STDOUT)
            ) && matches!(r.kind, RedirKind::Close)
        })
    });
    let out = special::with_subshell_vm_guard(ctx, true, |c| -> Option<ExitStatus> {
        let prev_unset_nr = std::mem::take(&mut c.state.core.scopes.bash_unset_no_reexpand);
        let prev_arr_refs = std::mem::take(&mut c.state.core.scopes.bash_unquoted_array_refs);
        let mut args = Vec::with_capacity(head.args.len());
        let expand_res = expand_command_argv_into(c, unit, head.args, &mut args);
        c.state.core.scopes.bash_unset_no_reexpand = prev_unset_nr;
        c.state.core.scopes.bash_unquoted_array_refs = prev_arr_refs;
        if let Err(err) = expand_res {
            return Some(finish_inproc_status(c.state, c.world, Err(err)));
        }
        if cmd == b"print" && !crate::vm::exec::is_safe_print_inproc(&args) {
            return None;
        }
        let is_bash = c.state.core.options.dialect == osh_core::DialectId::Bash;
        if cmd == b"printf" && !printf_args_are_readonly(&args, is_bash) {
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

pub(super) fn finish_inproc_status<W: OsWorld>(
    state: &osh_state::ShellState,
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

/// Executes `Stmt::Flow` (`return`, `exit`, `break`, `continue`), validating active loop context
/// and positive loop counts for `break` / `continue`.
pub(super) fn exec_flow_stmt<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    frames: &[crate::vm::CallFrame],
    unit: &HirUnit,
    stmt_id: osh_hir::StmtId,
) -> Result<crate::error::ControlFlow, VmError> {
    let Some((Stmt::Flow(fc), _)) = unit.stmt(stmt_id) else {
        return Ok(crate::error::ControlFlow::Normal);
    };
    let eval_opt_num =
        |ctx: &mut ExecCtx<'_, W, B>, w: Option<osh_hir::WordId>| -> Result<Option<i64>, VmError> {
            match w {
                Some(wid) => {
                    let raw = crate::expand::expand_word_scalar(ctx, unit, wid)?;
                    Ok(Some(
                        crate::arith::coerce_scalar_to_arith(ctx, raw.as_bytes(), 0)?.to_int(),
                    ))
                }
                None => Ok(None),
            }
        };
    match fc {
        osh_hir::FlowControl::Return(w) => {
            let in_func_or_source = ctx.state.in_function()
                || ctx
                    .state
                    .core
                    .eval_context
                    .iter()
                    .any(|c| c.as_bytes() == b"file");
            if ctx.state.core.options.dialect == osh_core::DialectId::Bash && !in_func_or_source {
                crate::vm::diag::write_diag_stderr(
                    ctx.state,
                    ctx.world,
                    Some("return"),
                    b"can only `return' from a function or sourced script",
                );
                ctx.state.core.last_status = ExitStatus(2);
                return Ok(crate::error::ControlFlow::Normal);
            }
            let code =
                eval_opt_num(ctx, *w)?.map_or(ctx.state.core.last_status, |n| ExitStatus(n as i32));
            ctx.state.core.zerr_already_fired = false;
            ctx.state.core.last_status = code;
            Ok(crate::error::ControlFlow::Return(code))
        }
        osh_hir::FlowControl::Exit(w) => {
            let code = eval_opt_num(ctx, *w)?.map_or(ctx.state.core.last_status, |n| {
                ExitStatus((n & 0xff) as i32)
            });
            ctx.state.core.last_status = code;
            Ok(crate::error::ControlFlow::Exit(code))
        }
        osh_hir::FlowControl::Break(w) | osh_hir::FlowControl::Continue(w) => {
            let is_break = matches!(fc, osh_hir::FlowControl::Break(_));
            let kw = if is_break { "break" } else { "continue" };
            let raw_levels = eval_opt_num(ctx, *w)?;
            if let Some(n) = raw_levels
                && n <= 0
            {
                if ctx.state.core.options.dialect == osh_core::DialectId::Bash {
                    let msg = format!("{n}: loop count out of range");
                    crate::vm::diag::write_diag_stderr(
                        ctx.state,
                        ctx.world,
                        Some(kw),
                        msg.as_bytes(),
                    );
                    ctx.state.core.last_status = ExitStatus::FAILURE;
                    return Ok(crate::error::ControlFlow::Break(u32::MAX));
                }
                let msg = format!("argument is not positive: {n}");
                crate::vm::diag::write_diag_stderr(ctx.state, ctx.world, Some(kw), msg.as_bytes());
                ctx.state.core.last_status = ExitStatus::FAILURE;
                return Err(VmError::Exit(ExitStatus::FAILURE));
            }
            let at_top_level = frames.first().is_some_and(|f| f.pushed_eval_context)
                || (ctx.state.core.eval_context.len() == 1
                    && ctx.state.core.eval_context[0].as_bytes() == b"file");
            if !frames.iter().any(|f| !f.loop_stack.is_empty()) && at_top_level {
                if ctx.state.core.options.dialect == osh_core::DialectId::Zsh {
                    crate::vm::diag::write_diag_stderr(
                        ctx.state,
                        ctx.world,
                        Some(kw),
                        b"not in while, until, select, or repeat loop",
                    );
                    ctx.state.core.last_status = ExitStatus::FAILURE;
                    return Err(VmError::Exit(ExitStatus::FAILURE));
                }
                if ctx.state.core.options.dialect == osh_core::DialectId::Bash
                    && !ctx.state.core.options.get(osh_core::OptId::BashPosix)
                {
                    crate::vm::diag::write_diag_stderr(
                        ctx.state,
                        ctx.world,
                        Some(kw),
                        b"only meaningful in a `for', `while', or `until' loop",
                    );
                }
                ctx.state.core.last_status = ExitStatus::SUCCESS;
                return Ok(crate::error::ControlFlow::Normal);
            }
            let levels = raw_levels.unwrap_or(1).max(1) as u32;
            Ok(if is_break {
                crate::error::ControlFlow::Break(levels)
            } else {
                crate::error::ControlFlow::Continue(levels)
            })
        }
    }
}

/// If a Bash `break`/`continue` has no enclosing loop at top level, emits Bash's diagnostic
/// and returns `Ok(ControlFlow::Normal)`.
pub(super) fn maybe_handle_orphan_loop_flow<W: OsWorld>(
    frames: &[crate::vm::CallFrame],
    state: &mut osh_state::ShellState,
    world: &mut W,
    flow: crate::error::ControlFlow,
) -> Option<crate::error::ControlFlow> {
    if state.core.options.dialect != osh_core::DialectId::Bash
        || !matches!(
            flow,
            crate::error::ControlFlow::Break(_) | crate::error::ControlFlow::Continue(_)
        )
        || frames.iter().any(|f| !f.loop_stack.is_empty())
    {
        return None;
    }
    let at_top_level = frames.first().is_some_and(|f| f.pushed_eval_context)
        || (state.core.eval_context.len() == 1 && state.core.eval_context[0].as_bytes() == b"file");
    if !at_top_level {
        return None;
    }
    let kw = if matches!(flow, crate::error::ControlFlow::Break(_)) {
        "break"
    } else {
        "continue"
    };
    if !state.core.options.get(osh_core::OptId::BashPosix) {
        crate::vm::diag::write_diag_stderr(
            state,
            world,
            Some(kw),
            b"only meaningful in a `for', `while', or `until' loop",
        );
    }
    state.core.last_status = ExitStatus::SUCCESS;
    Some(crate::error::ControlFlow::Normal)
}
