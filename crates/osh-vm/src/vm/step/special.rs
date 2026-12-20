//! Arithmetic commands, `for`/`select` loop steps, function definitions, and in-process subshells.

use osh_sys::{OsWorld, write_all_fd};
use std::sync::Arc;

use osh_core::{DialectId, ExitStatus, Fd, SmallBytes};
use osh_hir::{HirUnit, Stmt, StmtId};
use osh_state::{ScopeKind, ShellState};
use smallvec::SmallVec;

use crate::bytecode::{BytecodeChunk, compile_hir_subroot};
use crate::cond::is_inproc_pure_subshell;
use crate::error::VmError;
use crate::expand::{GlobMode, expand_word_fields, expand_word_fields_with_glob};
use crate::redir::SavedFdFrame;
use crate::store_attr::store_text;
use crate::traits::{BuiltinDispatcher, EvalHost};
use crate::vm::assign::special::assign_for_var;
use crate::vm::diag::{is_subscript_arith_err, report_arith_error};
use crate::vm::xtrace::{ArithPlace, eval_traced_arith, trace_loop_head, trace_loop_value};
use crate::vm::{CallFrame, ExecCtx, ShellVm};

/// Fast path for a single unquoted ASCII literal temp-env assignment.
pub(crate) fn try_eval_simple_temp_env<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    assigns: &[osh_hir::Assignment],
) -> Option<()> {
    if assigns.len() != 1
        || ctx.state.hot_opt(osh_state::HotOptions::RESTRICTED)
        || crate::vm::xtrace::is_xtrace_active(ctx.state)
    {
        return None;
    }
    let assign = &assigns[0];
    if assign.append {
        return None;
    }
    let osh_hir::AssignTarget::Var(sym) = assign.target else {
        return None;
    };
    let osh_hir::AssignRhs::Scalar(word_id) = assign.rhs else {
        return None;
    };
    let name = ctx.state.interner.try_resolve(sym)?;
    if crate::vm::assign::is_special_assign_name(name) {
        return None;
    }
    let (word, _) = unit.word(word_id)?;
    if word.concat_override.is_some() {
        return None;
    }
    let val = match word.parts.as_slice() {
        [] => SmallBytes::empty(),
        [osh_hir::WordPart::Literal { bytes, quoted }]
            if bytes.as_bytes().is_ascii()
                && (*quoted
                    || (!bytes.as_bytes().starts_with(b"=")
                        && !ctx.state.hot_opt(osh_state::HotOptions::GLOB_ASSIGN))) =>
        {
            bytes.clone()
        }
        _ => return None,
    };
    ctx.state
        .scopes
        .try_push_simple_temp_env(sym, val, &ctx.state.policy)
        .then_some(())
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
            let cmd = match &err {
                VmError::Arith(msg)
                    if ctx.state.policy.dialect == DialectId::Bash
                        && unit
                            .arith(expr)
                            .and_then(|(_, span)| unit.source_slice(*span))
                            .is_some_and(|src| is_subscript_arith_err(src, msg)) =>
                {
                    ""
                }
                VmError::Arith(msg)
                    if ctx.state.policy.dialect == DialectId::Bash
                        && is_subscript_arith_err(b"", msg) =>
                {
                    ""
                }
                _ => "((",
            };
            report_arith_error(ctx.state, ctx.world, cmd, err)?;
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
        if !assign_bash_or_zsh_for_var(state, world, host, var, chosen)? {
            if let Some(active) = frame.loop_stack.last_mut() {
                active.ran_body = true;
                active.last_body_status = ExitStatus::FAILURE;
            }
            frame.pc = exit_pc as usize;
        }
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
            if !assign_bash_or_zsh_for_var(state, world, host, var, first_v)? {
                if let Some(active) = frame.loop_stack.last_mut() {
                    active.ran_body = true;
                    active.last_body_status = ExitStatus::FAILURE;
                }
                frame.pc = exit_pc as usize;
                return Ok(());
            }
            for (&ev_sym, ev_val) in extra_vars.iter().zip(vals) {
                trace_loop_value(state, world, host, ev_sym, ev_val.as_bytes());
                if !assign_bash_or_zsh_for_var(state, world, host, ev_sym, ev_val)? {
                    if let Some(active) = frame.loop_stack.last_mut() {
                        active.ran_body = true;
                        active.last_body_status = ExitStatus::FAILURE;
                    }
                    frame.pc = exit_pc as usize;
                    return Ok(());
                }
            }
        }
        None => frame.pc = exit_pc as usize,
    }
    Ok(())
}

pub(crate) fn validate_bash_loop_ident<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    unit: &HirUnit,
    stmt: StmtId,
) -> Result<(), VmError> {
    if state.policy.dialect != DialectId::Bash {
        return Ok(());
    }
    let (var, is_select) = match unit.stmt(stmt).map(|(s, _)| s) {
        Some(Stmt::Loop(osh_hir::LoopStmt::ForIn { var, .. })) => (*var, false),
        Some(Stmt::Loop(osh_hir::LoopStmt::Select { var, .. })) => (*var, true),
        _ => return Ok(()),
    };
    if let Some(name) = state.interner.try_resolve(var) {
        let valid = !name.is_empty()
            && !name[0].is_ascii_digit()
            && name.iter().all(|&b| b.is_ascii_alphanumeric() || b == b'_');
        if !valid {
            let s = String::from_utf8_lossy(name);
            let msg = format!("`{s}': not a valid identifier");
            let fn_body_line = is_select
                .then(|| {
                    state
                        .scopes
                        .frames
                        .iter()
                        .rev()
                        .find_map(|f| match f.kind {
                            ScopeKind::Function { name, .. } => state.functions.get(name),
                            _ => None,
                        })
                        .and_then(|entry| {
                            let hir = entry.try_hir().ok()?;
                            let (_, sp) = hir.stmt(entry.root)?;
                            hir.file_line_at_offset(sp.start)
                        })
                })
                .flatten();
            let saved_ln = state.current_lineno;
            if let Some(ln) = fn_body_line {
                state.current_lineno = ln;
            }
            crate::vm::diag::write_diag_stderr(state, world, None, msg.as_bytes());
            state.current_lineno = saved_ln;
            state.last_status = ExitStatus::FAILURE;
            if state.extra_option("posix", false) && !state.interactive {
                return Err(VmError::Exit(ExitStatus::FAILURE));
            }
            return Err(VmError::Aborted(ExitStatus::FAILURE));
        }
    }
    Ok(())
}

fn assign_bash_or_zsh_for_var<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    host: &mut dyn EvalHost<W>,
    var: osh_core::Symbol,
    val: SmallBytes,
) -> Result<bool, VmError> {
    if state.policy.dialect == DialectId::Bash {
        if let Some(name) = state.interner.try_resolve(var) {
            let valid = !name.is_empty()
                && !name[0].is_ascii_digit()
                && name.iter().all(|&b| b.is_ascii_alphanumeric() || b == b'_');
            if !valid {
                let s = String::from_utf8_lossy(name);
                let msg = format!("`{s}': not a valid identifier");
                crate::vm::diag::write_diag_stderr(state, world, None, msg.as_bytes());
                state.last_status = ExitStatus::FAILURE;
                if state.extra_option("posix", false) && !state.interactive {
                    return Err(VmError::Exit(ExitStatus::FAILURE));
                }
                return Err(VmError::Aborted(ExitStatus::FAILURE));
            }
        }
        if let Some((frame_idx, _, _, _, flags)) = state
            .scopes
            .lookup_nameref_cell(var, state.policy.scope_mode)
        {
            let b = val.as_bytes();
            let valid_target = if let Some(lb) = b.iter().position(|&c| c == b'[')
                && b.ends_with(b"]")
            {
                let base = &b[..lb];
                let sub = &b[lb + 1..b.len() - 1];
                osh_core::is_valid_ident(base) && !sub.is_empty()
            } else {
                osh_core::is_valid_ident(b)
            };
            if !valid_target {
                let s = String::from_utf8_lossy(b);
                let msg = format!("`{s}': not a valid identifier");
                crate::vm::diag::write_diag_stderr(state, world, None, msg.as_bytes());
                state.last_status = ExitStatus::FAILURE;
                return Ok(false);
            }
            let (target_sym, sub) = if let Some(lb) = b.iter().position(|&c| c == b'[')
                && b.ends_with(b"]")
            {
                let base = state.intern(&b[..lb]);
                let sub = SmallBytes::from_slice(&b[lb + 1..b.len() - 1]);
                (base, Some(sub))
            } else {
                (state.intern(b), None)
            };
            state
                .scopes
                .declare_nameref_in_frame(frame_idx, var, target_sym, sub, flags);
            return Ok(true);
        }
    }
    assign_for_var(state, world, host, var, val)?;
    Ok(true)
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
    let def_start_lineno = if state.policy.dialect == DialectId::Bash {
        vm.file_line_at_offset_cached(unit, span.start)
            .map_or(state.current_lineno, |ln| state.text_line_base + ln)
    } else {
        state.current_lineno
    };
    if state.policy.dialect == DialectId::Bash
        && state.subshell_depth == 0
        && let Some(ln) = vm.file_line_at_offset_cached(unit, span.end)
    {
        state.current_lineno = state.text_line_base + ln;
    }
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
    let bash_posix = state.policy.dialect == DialectId::Bash && state.extra_option("posix", false);
    let raw_name = (state.policy.dialect == DialectId::Bash && names.len() == 1)
        .then(|| {
            unit.word(names[0])
                .and_then(|(_, ws)| unit.source_slice(*ws))
        })
        .flatten();
    let mut def_status = ExitStatus::SUCCESS;
    for name in expanded_names {
        if state.policy.dialect == DialectId::Bash {
            if bash_posix && builtins.is_special_builtin(name.as_bytes(), DialectId::Bash) {
                let fname = String::from_utf8_lossy(name.as_bytes());
                crate::vm::diag::write_diag_stderr(
                    state,
                    world,
                    None,
                    format!("`{fname}': is a special builtin").as_bytes(),
                );
                state.last_status = ExitStatus::MISUSE;
                if state.interactive {
                    return Err(VmError::Aborted(ExitStatus::MISUSE));
                }
                return Err(VmError::Exit(ExitStatus::MISUSE));
            }
            if !bash_posix {
                let check = raw_name.unwrap_or_else(|| name.as_bytes());
                let bad_bash_fn_name = check.is_empty()
                    || check.iter().any(|&b| {
                        matches!(
                            b,
                            b'$' | b'\''
                                | b'"'
                                | b'\\'
                                | b'<'
                                | b'>'
                                | b'('
                                | b')'
                                | b' '
                                | b'\t'
                                | b'\n'
                                | b'\r'
                        )
                    });
                if bad_bash_fn_name {
                    let fname = String::from_utf8_lossy(check);
                    crate::vm::diag::write_diag_stderr(
                        state,
                        world,
                        None,
                        format!("`{fname}': not a valid identifier").as_bytes(),
                    );
                    def_status = ExitStatus::FAILURE;
                    continue;
                }
            }
        }
        let sym = state.intern(name.as_bytes());
        if state.policy.dialect == DialectId::Bash && state.scopes.is_readonly_bash_func(sym) {
            let fname = String::from_utf8_lossy(name.as_bytes());
            crate::vm::diag::write_diag_stderr(
                state,
                world,
                None,
                format!("{fname}: readonly function").as_bytes(),
            );
            def_status = ExitStatus::FAILURE;
            continue;
        }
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
            (state.current_source_file.clone(), def_start_lineno)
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
    state.last_status = def_status;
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
