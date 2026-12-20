//! Special simple-command handling (`exec` permanent redirs/`-a`/`-c`/`-l`, Zsh `NULLCMD`/`READNULLCMD`, and `XTRACE`).

use osh_sys::{OsWorld, write_all_fd};
use std::sync::Arc;

use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_hir::{HirUnit, Stmt, StmtId};
use osh_state::{ScopeFrame, ScopeKind, ShellState};
use smallvec::SmallVec;

use crate::bytecode::{BytecodeChunk, compile_hir_subroot};
use crate::cond::is_inproc_pure_subshell;
use crate::error::VmError;
use crate::expand::{GlobMode, expand_word_fields, expand_word_fields_with_glob};
use crate::redir::{SavedFdFrame, apply_redirs};
use crate::store_attr::store_text;
use crate::traits::{BuiltinDispatcher, EvalHost};
use crate::vm::assign::apply_assignments;
use crate::vm::assign::special::{
    advance_exec_opt_scan, assign_for_var, is_unshadowed_builtin_cmd, word_has_attached_exec_a,
};
use crate::vm::diag::{report_arith_error, write_diag_stderr};
use crate::vm::exec::{build_external_spawn_spec, resolve_command_path};
use crate::vm::launch_error::LaunchError;
use crate::vm::pipeline::wait_for_exit_status;
use crate::vm::xtrace::{ArithPlace, eval_traced_arith, trace_loop_head, trace_loop_value};
use crate::vm::{CallFrame, ExecCtx, ShellVm};

/// Handles `exec` (permanent redirections + `-a`/`-c`/`-l`) and Zsh `NULLCMD`/`READNULLCMD`
/// redirection-only commands before falling back to normal simple-command dispatch.
pub(crate) fn try_exec_special_simple_cmd<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stmt_id: StmtId,
) -> Result<Option<ExitStatus>, VmError> {
    let Some(Stmt::Simple(cmd)) = unit.stmt(stmt_id).map(|(s, _)| s) else {
        return Ok(None);
    };

    // Zsh NULLCMD / READNULLCMD for redirection-only simple commands (`>file`, `<file`).
    if cmd.args.is_empty()
        && cmd.assigns.is_empty()
        && !cmd.redirs.is_empty()
        && ctx.state.policy.dialect == DialectId::Zsh
        && !ctx.state.policy.sh_nullcmd
    {
        return super::nullcmd::try_exec_nullcmd(ctx, unit, &cmd.redirs);
    }

    let is_exec = cmd.args.first().is_some_and(|&w| unit.arg_is(w, b"exec"));
    let is_builtin_exec = !is_exec
        && cmd
            .args
            .first()
            .is_some_and(|&w| unit.arg_is(w, b"builtin"))
        && cmd.args.get(1).is_some_and(|&w| unit.arg_is(w, b"exec"))
        && is_unshadowed_builtin_cmd(ctx.state);
    if !is_exec && !is_builtin_exec {
        return Ok(None);
    }

    let exec_hint = usize::from(is_builtin_exec);
    ctx.vm
        .push_proc_sub_scope_for_redirs(ctx.state, unit, &cmd.redirs);
    let mut argv: Vec<SmallBytes> = Vec::with_capacity(cmd.args.len());
    let (mut in_opts, mut next_no_glob) = (true, false);
    let expand_res: Result<(), VmError> = (|| {
        for (i, &wid) in cmd.args.iter().enumerate() {
            let is_opt_arg = next_no_glob;
            let attached_a =
                !is_opt_arg && in_opts && i > exec_hint && word_has_attached_exec_a(unit, wid);
            let no_glob = is_opt_arg || attached_a;
            next_no_glob = false;
            let fields = if no_glob {
                expand_word_fields_with_glob(ctx, unit, wid, GlobMode::Disabled)?
            } else {
                expand_word_fields(ctx, unit, wid)?
            };
            if !is_opt_arg && !attached_a && in_opts && i > exec_hint {
                advance_exec_opt_scan(&fields, &mut in_opts, &mut next_no_glob);
            }
            argv.extend(fields);
        }
        Ok(())
    })();
    if let Err(err) = expand_res {
        let ps = ctx.vm.pop_proc_sub_scope(ctx.state);
        ctx.vm.cleanup_proc_subs(ctx.state, ctx.world, ps);
        return Err(err);
    }
    let exec_pos = if is_builtin_exec
        && argv.first().map(SmallBytes::as_bytes) == Some(b"builtin")
        && argv.get(1).map(SmallBytes::as_bytes) == Some(b"exec")
    {
        1usize
    } else if argv.first().map(SmallBytes::as_bytes) == Some(b"exec") {
        0usize
    } else {
        let ps = ctx.vm.pop_proc_sub_scope(ctx.state);
        ctx.vm.cleanup_proc_subs(ctx.state, ctx.world, ps);
        return Ok(None);
    };

    if ctx.state.policy.dialect != DialectId::Zsh {
        crate::vm::xtrace::emit_argv(ctx.state, ctx.world, ctx.host, &argv);
    }

    let (mut clear_env, mut login_dash, mut argv0_override) = (false, false, None);
    let mut idx = exec_pos + 1;
    while let Some(arg) = argv.get(idx).map(SmallBytes::as_bytes) {
        if arg == b"--" || arg == b"-" {
            idx += 1;
            break;
        }
        if !arg.starts_with(b"-") || arg.len() == 1 {
            break;
        }
        let mut bad_opt = false;
        for (j, &c) in arg[1..].iter().enumerate() {
            match c {
                b'c' => clear_env = true,
                b'l' => login_dash = true,
                b'a' => {
                    argv0_override = if j + 2 < arg.len() {
                        Some(SmallBytes::from_slice(&arg[j + 2..]))
                    } else if idx + 1 < argv.len() {
                        idx += 1;
                        Some(argv[idx].clone())
                    } else {
                        None
                    };
                    break;
                }
                _ => {
                    bad_opt = true;
                    break;
                }
            }
        }
        if bad_opt {
            break;
        }
        idx += 1;
    }

    let redir_res = apply_redirs(ctx, unit, &cmd.redirs);
    let ps = ctx.vm.pop_proc_sub_scope(ctx.state);
    let mut saved = match redir_res {
        Ok(s) => s,
        Err(err) => {
            ctx.vm.cleanup_proc_subs(ctx.state, ctx.world, ps);
            if matches!(
                err,
                VmError::Exit(_) | VmError::Aborted(_) | VmError::Control(_)
            ) {
                return Err(err);
            }
            write_diag_stderr(ctx.state, ctx.world, None, err.to_string().as_bytes());
            ctx.state.last_status = ExitStatus::FAILURE;
            if (ctx.state.policy.dialect == DialectId::Posix
                || ctx.state.hot_opt(osh_state::HotOptions::POSIX_BUILTINS))
                && !ctx.state.interactive
                && !ctx.state.hot_opt(osh_state::HotOptions::CONTINUE_ON_ERROR)
            {
                return Err(VmError::Exit(ExitStatus::FAILURE));
            }
            return Ok(Some(ExitStatus::FAILURE));
        }
    };
    let (psubs, temps) = ps;
    let rest = &argv[idx..];
    if rest.is_empty() {
        if !cmd.assigns.is_empty() {
            let assign_res = if ctx.state.hot_opt(osh_state::HotOptions::POSIX_BUILTINS) {
                apply_assignments(ctx, unit, &cmd.assigns, false)
            } else {
                ctx.state
                    .scopes
                    .push_frame(ScopeFrame::new(ScopeKind::TempEnv));
                let r = apply_assignments(ctx, unit, &cmd.assigns, true);
                let _ = ctx.state.scopes.pop_frame();
                r
            };
            if let Err(err) = assign_res {
                let _ = saved.restore(ctx.state, ctx.world);
                ctx.vm
                    .cleanup_proc_subs(ctx.state, ctx.world, (psubs, temps));
                return Err(err);
            }
        }
        saved.commit_permanent(ctx.state, ctx.world);
        ctx.vm
            .detach_permanent_proc_subs(ctx.state, ctx.world, psubs);
        ctx.vm.cleanup_temp_files(ctx.state, ctx.world, temps);
        ctx.state.last_status = ExitStatus::SUCCESS;
        return Ok(Some(ExitStatus::SUCCESS));
    }
    // `exec` with a command keeps argument process-substitution descriptors open until the
    // spawned command or Zsh function finishes; attaching to `saved` cleans up on every exit path.
    saved.extend_proc_subs(psubs);

    if ctx.state.hot_opt(osh_state::HotOptions::RESTRICTED) {
        let _ = saved.restore(ctx.state, ctx.world);
        ctx.vm.cleanup_temp_files(ctx.state, ctx.world, temps);
        let msg = format!("{}: restricted", rest[0].as_str().unwrap_or(""));
        write_diag_stderr(ctx.state, ctx.world, Some("exec"), msg.as_bytes());
        ctx.state.last_status = ExitStatus::FAILURE;
        return Ok(Some(ExitStatus::FAILURE));
    }

    let is_zsh_fn = !clear_env
        && !login_dash
        && argv0_override.is_none()
        && ctx.state.policy.dialect == DialectId::Zsh
        && !ctx.state.hot_opt(osh_state::HotOptions::POSIX_BUILTINS)
        && ctx
            .state
            .interner
            .lookup(rest[0].as_bytes())
            .is_some_and(|s| ctx.state.functions.contains(s));
    if is_zsh_fn {
        crate::vm::xtrace::emit_argv(ctx.state, ctx.world, ctx.host, rest);
        let eval_res = ctx
            .host
            .call_function(ctx.state, ctx.world, rest[0].as_bytes(), &rest[1..]);
        let _ = saved.restore(ctx.state, ctx.world);
        ctx.vm.cleanup_temp_files(ctx.state, ctx.world, temps);
        let st = eval_res?;
        ctx.state.last_status = st;
        return Err(VmError::Exit(st));
    }

    let mut envp = if clear_env {
        Vec::new()
    } else if !cmd.assigns.is_empty() {
        ctx.state
            .scopes
            .push_frame(ScopeFrame::new(ScopeKind::TempEnv));
        let assign_res = apply_assignments(ctx, unit, &cmd.assigns, true);
        let pairs = ctx.state.scopes.export_env_pairs(&ctx.state.interner);
        let _ = ctx.state.scopes.pop_frame();
        if let Err(err) = assign_res {
            let _ = saved.restore(ctx.state, ctx.world);
            ctx.vm.cleanup_temp_files(ctx.state, ctx.world, temps);
            return Err(err);
        }
        pairs
    } else {
        ctx.state.scopes.export_env_pairs(&ctx.state.interner)
    };
    let dec_shlvl = !clear_env && (ctx.state.subshell_depth == 0 || ctx.vm.in_tail_exec);
    let argv0_env = crate::vm::unwind::adjust_owned_child_env(ctx.state, &mut envp, dec_shlvl);

    let command = rest[0].as_bytes();
    let program = if command.contains(&b'/') {
        NulFreeBytes::new(command).ok()
    } else {
        resolve_command_path(ctx, command)
    };
    let Some(program) = program else {
        let _ = saved.restore(ctx.state, ctx.world);
        ctx.vm.cleanup_temp_files(ctx.state, ctx.world, temps);
        let error = LaunchError::unresolved(ctx.state.policy.dialect, command);
        let status = error.report(ctx.state, ctx.world, command, Some("exec"));
        ctx.state.last_status = status;
        return Err(VmError::Exit(status));
    };

    let first_arg = argv0_override.or(argv0_env).unwrap_or_else(|| {
        if login_dash {
            SmallBytes::from([b"-", rest[0].as_bytes()].concat())
        } else {
            rest[0].clone()
        }
    });
    let mut c_argv = Vec::with_capacity(rest.len());
    for raw in
        std::iter::once(first_arg.as_bytes()).chain(rest[1..].iter().map(SmallBytes::as_bytes))
    {
        let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
        let Ok(nfb) = NulFreeBytes::new(&raw[..end]) else {
            let _ = saved.restore(ctx.state, ctx.world);
            ctx.vm.cleanup_temp_files(ctx.state, ctx.world, temps);
            return Err(VmError::Runtime("argument contains NUL".to_owned()));
        };
        c_argv.push(nfb);
    }

    let spec = build_external_spawn_spec(ctx.state, program, c_argv, envp, Vec::new(), None);
    let status = match ctx.world.spawn_external(&spec) {
        Ok(pid) => wait_for_exit_status(ctx.world, pid),
        Err(error) => {
            let error = LaunchError::new(ctx.state.policy.dialect, ctx.world, &spec.program, error);
            error.report(ctx.state, ctx.world, command, None)
        }
    };
    let _ = saved.restore(ctx.state, ctx.world);
    ctx.vm.cleanup_temp_files(ctx.state, ctx.world, temps);
    ctx.state.last_status = status;
    Err(VmError::Exit(status))
}

/// Runs `(( expr ))`. An error in it is reported and only makes the command fail.
pub(crate) fn run_arith_cmd<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    expr: osh_hir::ArithId,
) -> Result<(), VmError> {
    ctx.state.last_status = match eval_traced_arith(ctx, unit, expr, ArithPlace::Command) {
        Ok(val) => {
            ctx.state.last_arith_val = val.as_last_result();
            ExitStatus(i32::from(!val.is_truthy()))
        }
        Err(err) => {
            report_arith_error(ctx.state, ctx.world, "((", err)?;
            match ctx.state.policy.dialect {
                osh_core::DialectId::Zsh => ExitStatus(2),
                _ => ExitStatus::FAILURE,
            }
        }
    };
    Ok(())
}

/// Evaluates a clause of `for ((…))`, moving `frame` to `exit_pc` if the loop is over.
pub(crate) fn run_for_clause<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    expr: osh_hir::ArithId,
    is_cond: bool,
    exit_pc: u32,
    frame: &mut crate::vm::CallFrame,
) -> Result<(), VmError> {
    match eval_traced_arith(ctx, unit, expr, ArithPlace::ForClause) {
        Ok(val) => {
            ctx.state.last_arith_val = val.as_last_result();
            if !is_cond || val.is_truthy() {
                return Ok(());
            }
        }
        Err(err) if ctx.state.policy.dialect == osh_core::DialectId::Zsh => return Err(err),
        Err(err) => {
            report_arith_error(ctx.state, ctx.world, "((", err)?;
            if let Some(active) = frame.loop_stack.last_mut() {
                active.ran_body = true;
                active.last_body_status = ExitStatus::FAILURE;
            }
        }
    }
    frame.pc = exit_pc as usize;
    Ok(())
}

/// Prompts on stderr, reads `REPLY` from stdin, and assigns the selected menu item to `var`.
pub(crate) fn step_select_next<W: OsWorld>(
    frame: &mut crate::vm::CallFrame,
    chunk: &BytecodeChunk,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
    var: osh_core::Symbol,
    exit_pc: u32,
) -> Result<(), VmError> {
    let Some(items) = frame.iter_stack.last().and_then(|s| match s {
        crate::vm::IterState::Select { items, .. } if !items.is_empty() => Some(items.clone()),
        _ => None,
    }) else {
        frame.pc = exit_pc as usize;
        return Ok(());
    };
    let ps3 = state
        .interner
        .lookup(b"PS3")
        .and_then(|sym| state.scopes.get(sym, state.policy.scope_mode))
        .and_then(|slot| slot.value.as_ref())
        .map(|val| val.to_scalar_bytes(b' '))
        .unwrap_or_else(|| {
            SmallBytes::from_slice(match state.policy.dialect {
                DialectId::Zsh => b"?# ",
                _ => b"#? ",
            })
        });

    loop {
        if let Some(crate::vm::IterState::Select { printed_menu, .. }) = frame.iter_stack.last_mut()
            && !std::mem::replace(printed_menu, true)
        {
            if let Some(stmt) = loop_of_iterator(frame.pc, chunk) {
                trace_loop_head(state, world, host, &chunk.unit, stmt);
            }
            let menu = crate::vm::select_menu::format_select_menu(state, &items);
            let _ = write_all_fd(world, Fd::STDERR, &menu);
        }
        let _ = write_all_fd(world, Fd::STDERR, ps3.as_bytes());
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        let mut got_any = false;
        while let Ok(n) = world.read_fd(Fd::STDIN, &mut byte) {
            if n == 0 {
                break;
            }
            got_any = true;
            if byte[0] == b'\n' {
                break;
            }
            line.push(byte[0]);
        }
        if !got_any {
            if state.policy.dialect == DialectId::Zsh {
                let _ = write_all_fd(world, Fd::STDERR, b"\n");
            } else {
                let _ = write_all_fd(world, Fd::STDOUT, b"\n");
                if let Some(active) = frame.loop_stack.last_mut() {
                    active.ran_body = true;
                    active.last_body_status = ExitStatus::FAILURE;
                }
            }
            frame.pc = exit_pc as usize;
            return Ok(());
        }
        let reply_sym = state.intern_str("REPLY");
        let _ = store_text(reply_sym, line.clone().into(), state, world, host);
        let trimmed = std::str::from_utf8(&line).unwrap_or("").trim();
        if trimmed.is_empty() {
            if let Some(crate::vm::IterState::Select { printed_menu, .. }) =
                frame.iter_stack.last_mut()
            {
                *printed_menu = false;
            }
            continue;
        }
        let chosen = trimmed
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|idx| items.get(idx))
            .cloned()
            .unwrap_or_default();
        assign_for_var(state, world, host, var, chosen)?;
        return Ok(());
    }
}

/// Advances the top `ForIn` iterator into `var` (plus any extra Zsh multi-var loop variables).
#[expect(
    clippy::too_many_arguments,
    reason = "a loop step reads the frame and assigns through the evaluator"
)]
pub(crate) fn step_for_in_next<W: OsWorld>(
    frame: &mut crate::vm::CallFrame,
    chunk: &crate::bytecode::BytecodeChunk,
    unit: &HirUnit,
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
    var: osh_core::Symbol,
    exit_pc: u32,
) -> Result<(), VmError> {
    let stmt = loop_of_iterator(frame.pc, chunk);
    let extra_vars = match stmt {
        Some(stmt) if !unit.for_extra_vars.is_empty() => unit.for_extra_vars_for(stmt),
        _ => &[],
    };
    let next_vals = match frame.iter_stack.last_mut() {
        Some(crate::vm::IterState::ForIn { items, idx }) if *idx < items.len() => {
            let mut vals = Vec::with_capacity(1 + extra_vars.len());
            vals.push(items[*idx].clone());
            *idx += 1;
            for _ in extra_vars {
                let ev = if *idx < items.len() {
                    let v = items[*idx].clone();
                    *idx += 1;
                    v
                } else {
                    SmallBytes::empty()
                };
                vals.push(ev);
            }
            Some(vals)
        }
        _ => None,
    };
    match next_vals {
        Some(mut vals) => {
            if let Some(stmt) = stmt {
                trace_loop_head(state, world, host, unit, stmt);
            }
            let first_v = vals.remove(0);
            trace_loop_value(state, world, host, var, first_v.as_bytes());
            assign_for_var(state, world, host, var, first_v)?;
            for (&ev_sym, ev_val) in extra_vars.iter().zip(vals) {
                trace_loop_value(state, world, host, ev_sym, ev_val.as_bytes());
                assign_for_var(state, world, host, ev_sym, ev_val)?;
            }
        }
        None => frame.pc = exit_pc as usize,
    }
    Ok(())
}

/// The loop whose iterator the instruction before `pc` advances.
pub(crate) fn loop_of_iterator(pc: usize, chunk: &BytecodeChunk) -> Option<StmtId> {
    match chunk.ops.get(pc.wrapping_sub(2)) {
        Some(crate::bytecode::Op::ForInInit { stmt, .. }) => Some(*stmt),
        _ => None,
    }
}

/// Executes `Op::DefFunc`, preserving per-function tracing flags on self-redefinition.
pub(crate) fn exec_def_func<W: OsWorld, B: BuiltinDispatcher<W>>(
    vm: &mut ShellVm,
    unit: &Arc<HirUnit>,
    stmt_id: StmtId,
    state: &mut ShellState,
    world: &mut W,
    builtins: &mut B,
    host: &mut dyn EvalHost<W>,
) -> Result<(), VmError> {
    let Some((Stmt::FuncDef { names, body, attrs }, span)) = unit.stmt(stmt_id) else {
        return Ok(());
    };
    let dialect = attrs.sticky_emulation.unwrap_or(state.policy.dialect);
    let body_root = *body;
    // Only Zsh counts `LINENO` from the start of the function.
    let func_line_base = (state.policy.dialect == DialectId::Zsh)
        .then(|| vm.file_line_at_offset_cached(unit, span.start))
        .flatten();

    let single_lit = if names.len() == 1 {
        unit.word_literal(names[0])
    } else {
        None
    };
    let expanded_names: SmallVec<[SmallBytes; 2]> = if let Some(lit) = single_lit {
        smallvec::smallvec![lit]
    } else {
        let mut out = SmallVec::with_capacity(names.len());
        let mut ctx = ExecCtx::new(state, world, builtins, host, vm);
        for &w in names {
            out.extend(expand_word_fields_with_glob(
                &mut ctx,
                unit,
                w,
                GlobMode::Disabled,
            )?);
        }
        out
    };
    let source_text: Option<Arc<str>> = attrs
        .source_text
        .as_ref()
        .map(|b| Arc::from(String::from_utf8_lossy(b.as_bytes()).into_owned()));
    let posix_traps = state.hot_opt(osh_state::HotOptions::POSIX_TRAPS);
    let in_fn = state.in_function();
    let has_source = state.current_source_file.is_some() || state.current_lineno > 0;
    for name in expanded_names {
        let sym = state.intern(name.as_bytes());
        let is_local_trapexit = name.as_bytes() == b"TRAPEXIT" && in_fn && !posix_traps;
        if !is_local_trapexit
            && let Some(trigger) = crate::vm::traps::parse_trap_fn_trigger(name.as_bytes())
        {
            state.traps.remove(trigger);
            if let osh_state::TrapTrigger::Signal(sig) = trigger {
                if state.trap_fn(sig) != Some(sym) {
                    state.remove_trap_fn(sig);
                }
                if sig == osh_core::Signal::CHLD {
                    let _ = crate::vm::traps::reap_completed_bg_jobs(state, world);
                }
                let _ = world.set_signal_disposition(sig, osh_sys::SigDisp::Catch);
            }
            state.record_trap_fn(sym);
        }
        let prev_trace = state
            .functions
            .get(sym)
            .filter(|_| {
                state.scopes.frames.iter().any(
                    |f| matches!(f.kind, ScopeKind::Function { name: active, .. } if active == sym),
                )
            })
            .map(|e| (e.traced, e.trace_local));
        let (traced, trace_local) = if attrs.traced {
            (true, true)
        } else if let Some((t, tl)) = prev_trace
            && t
        {
            (t, tl)
        } else {
            (false, false)
        };
        let (src_file, src_line) = if has_source {
            (state.current_source_file.clone(), state.current_lineno)
        } else {
            (None, 0)
        };
        let sticky = state.active_sticky.clone();
        let _ = state.functions_mut().define_full(
            sym,
            dialect,
            Arc::clone(unit),
            body_root,
            func_line_base,
            *span,
            source_text.clone(),
            src_file,
            src_line,
            traced,
            trace_local,
            sticky,
        );
        if is_local_trapexit && let Some(entry) = state.functions.get(sym).cloned() {
            state.func_exit_trap = Some(osh_state::FuncExitTrap::Fn(entry));
        }
    }
    state.last_status = ExitStatus::SUCCESS;
    Ok(())
}

pub(super) fn with_subshell_vm_guard<W: OsWorld, B: BuiltinDispatcher<W>, T>(
    ctx: &mut ExecCtx<'_, W, B>,
    bump_depth: bool,
    f: impl FnOnce(&mut ExecCtx<'_, W, B>) -> T,
) -> T {
    let saved = (
        ctx.state.subshell_depth,
        ctx.vm.pipe_multio_in,
        ctx.vm.pipe_multio_out,
        ctx.vm.cmd_subst_ran,
        ctx.vm.rng_state,
    );
    if bump_depth {
        ctx.state.subshell_depth = saved.0.saturating_add(1);
    }
    (ctx.vm.pipe_multio_in, ctx.vm.pipe_multio_out) = (false, false);
    let out = f(ctx);
    (
        ctx.state.subshell_depth,
        ctx.vm.pipe_multio_in,
        ctx.vm.pipe_multio_out,
        ctx.vm.cmd_subst_ran,
        ctx.vm.rng_state,
    ) = saved;
    out
}

/// Runs pure side-effect-free subshells in-process (zero `fork`), preserving full Zsh semantics.
pub(crate) fn try_exec_subshell_inproc<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &Arc<HirUnit>,
    body: StmtId,
) -> Result<Option<ExitStatus>, VmError> {
    if !ctx.state.traps.is_empty()
        || !ctx.state.active_trap_fns.is_empty()
        || ctx.state.func_exit_trap.is_some()
    {
        return Ok(None);
    }
    if !ctx.state.hot_opt(osh_state::HotOptions::XTRACE)
        && let Some(st) = super::nullcmd::try_exec_readonly_subshell(ctx, unit, body)?
    {
        return Ok(Some(st));
    }
    if !is_inproc_pure_subshell(unit, body, ctx.state, 0) {
        return Ok(None);
    }
    let chunk = compile_hir_subroot(Arc::clone(unit), body, None, None)?;
    let mut child = ctx.state.fork_logical();
    child.reset_subshell_exit_traps();
    let res = with_subshell_vm_guard(ctx, false, |c| {
        c.vm.exec_chunk(&mut child, c.world, c.builtins, c.host, chunk)
    });
    Ok(Some(super::nullcmd::finish_inproc_status(
        &child, ctx.world, res,
    )))
}

/// Executes `Op::CallAnonFunc`, pushing a heap call frame with optional `function -T` tracing.
#[expect(
    clippy::too_many_arguments,
    reason = "anonymous function dispatch needs frame stack and execution context"
)]
pub(crate) fn exec_call_anon<W: OsWorld, B: BuiltinDispatcher<W>>(
    vm: &mut ShellVm,
    frames: &mut Vec<CallFrame>,
    unit: &Arc<HirUnit>,
    stmt_id: StmtId,
    state: &mut ShellState,
    world: &mut W,
    builtins: &mut B,
    host: &mut dyn EvalHost<W>,
) -> Result<(), VmError> {
    let Some((
        Stmt::AnonFunc {
            body, args, traced, ..
        },
        _,
    )) = unit.stmt(stmt_id)
    else {
        return Ok(());
    };
    let anon_traced = *traced;
    if super::current_function_depth(state) >= super::effective_funcnest(vm, state) {
        return Err(VmError::MaxCallDepth);
    }
    vm.push_proc_sub_scope();
    let mut expanded_args = Vec::with_capacity(args.len());
    let expand_res: Result<(), VmError> = (|| {
        let mut ctx = ExecCtx::new(state, world, builtins, host, vm);
        for &w in args {
            expanded_args.extend(expand_word_fields(&mut ctx, unit, w)?);
        }
        Ok(())
    })();
    let (psubs, temps) = vm.pop_proc_sub_scope(state);
    let anon_chunk =
        match expand_res.and_then(|()| compile_hir_subroot(Arc::clone(unit), *body, None, None)) {
            Ok(c) => c,
            Err(err) => {
                vm.cleanup_proc_subs(state, world, (psubs, temps));
                return Err(err);
            }
        };
    crate::vm::xtrace::emit_line(state, world, host, b"'(anon)'");
    let saved_xtrace = anon_traced.then(|| {
        let prev = (
            state.hot_opt(osh_state::HotOptions::XTRACE),
            state.xtrace_local,
        );
        let _ = state.set_zsh_option("xtrace", true);
        state.xtrace_local = true;
        prev
    });
    let anon_last_arg = expanded_args.last().cloned().unwrap_or_default();
    let anon_sym = state.intern_str("(anon)");
    crate::vm::sticky::push_call_site(state, Some(anon_sym));
    state.eval_context.push(SmallBytes::from("shfunc"));
    state.push_function_frame(anon_sym, unit.dialect, expanded_args);
    let mut saved_redirs = SavedFdFrame::new();
    saved_redirs.extend_proc_subs(psubs);
    let mut cf = CallFrame::new_function(anon_chunk, saved_redirs, false);
    cf.saved_optind = crate::vm::unwind::save_zsh_getopts_for_call(vm, state, unit.dialect);
    (cf.caller_temp_files, cf.saved_xtrace, cf.saved_underscore) =
        (temps, saved_xtrace, Some(anon_last_arg));
    (cf.pushed_eval_context, cf.pushed_call_trace) = (true, true);
    frames.push(cf);
    Ok(())
}
