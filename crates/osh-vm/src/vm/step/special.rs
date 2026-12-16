//! Special simple-command handling (`exec` permanent redirs/`-a`/`-c`/`-l`, Zsh `NULLCMD`/`READNULLCMD`, and `XTRACE`).

use std::sync::Arc;

use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_hir::{HirUnit, OpenMode, RedirKind, Stmt, StmtId, WordId, WordPart};
use osh_state::{ScopeFrame, ScopeKind, ShellState};
use osh_sys::{OsWorld, SignalSet, SpawnSpec};
use smallvec::SmallVec;

use crate::bytecode::compile_hir;
use crate::error::VmError;
use crate::expand::{expand_word_fields, expand_word_scalar};
use crate::redir::{SavedFdFrame, apply_redirs, write_all_fd};
use crate::traits::{BuiltinDispatcher, EvalHost};
use crate::vm::assign::apply_assignments;
use crate::vm::exec::resolve_command_path;
use crate::vm::pipeline::{sub_unit_for_stmt, wait_for_exit_status};
use crate::vm::{CallFrame, ExecCtx, ShellVm};

fn is_literal_exec_word(unit: &HirUnit, wid: WordId) -> bool {
    let Some((word, _)) = unit.word(wid) else {
        return false;
    };
    let mut buf: SmallVec<[u8; 8]> = SmallVec::new();
    for part in &word.parts {
        match part {
            WordPart::Literal { bytes, .. } => {
                if buf.len() + bytes.len() > 8 {
                    return false;
                }
                buf.extend_from_slice(bytes.as_bytes());
            }
            _ => return false,
        }
    }
    buf.as_slice() == b"exec"
}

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
        return try_exec_nullcmd(ctx, unit, &cmd.redirs);
    }

    if !cmd
        .args
        .first()
        .is_some_and(|&w| is_literal_exec_word(unit, w))
    {
        return Ok(None);
    }

    let mut argv: Vec<SmallBytes> = Vec::with_capacity(cmd.args.len());
    for &wid in &cmd.args {
        argv.extend(expand_word_fields(ctx, unit, wid)?);
    }
    if argv.first().map(SmallBytes::as_bytes) != Some(b"exec") {
        return Ok(None);
    }

    let mut clear_env = false;
    let mut login_dash = false;
    let mut argv0_override: Option<SmallBytes> = None;
    let mut idx = 1usize;
    while idx < argv.len() {
        let arg = argv[idx].as_bytes();
        if arg == b"--" || arg == b"-" {
            idx += 1;
            break;
        }
        if !arg.starts_with(b"-") || arg.len() == 1 {
            break;
        }
        let mut j = 1usize;
        let mut bad_opt = false;
        while j < arg.len() {
            match arg[j] {
                b'c' => clear_env = true,
                b'l' => login_dash = true,
                b'a' => {
                    if j + 1 < arg.len() {
                        argv0_override = Some(SmallBytes::from_slice(&arg[j + 1..]));
                    } else if idx + 1 < argv.len() {
                        idx += 1;
                        argv0_override = Some(argv[idx].clone());
                    }
                    break;
                }
                _ => {
                    bad_opt = true;
                    break;
                }
            }
            j += 1;
        }
        if bad_opt {
            break;
        }
        idx += 1;
    }

    let saved = match apply_redirs(ctx, unit, &cmd.redirs) {
        Ok(s) => s,
        Err(err @ (VmError::Exit(_) | VmError::Control(_))) => return Err(err),
        Err(err) => {
            let msg = format!("osh: {err}\n");
            let _ = write_all_fd(ctx.world, Fd::STDERR, msg.as_bytes());
            ctx.state.last_status = ExitStatus::FAILURE;
            return Ok(Some(ExitStatus::FAILURE));
        }
    };

    let rest = &argv[idx..];
    if rest.is_empty() {
        if !cmd.assigns.is_empty() {
            if ctx.state.extra_option("posixbuiltins", false) {
                apply_assignments(ctx, unit, &cmd.assigns, false)?;
            } else {
                ctx.state
                    .scopes
                    .push_frame(ScopeFrame::new(ScopeKind::TempEnv));
                let assign_res = apply_assignments(ctx, unit, &cmd.assigns, true);
                let _ = ctx.state.scopes.pop_frame();
                assign_res?;
            }
        }
        saved.commit_permanent(ctx.world);
        ctx.state.last_status = ExitStatus::SUCCESS;
        return Ok(Some(ExitStatus::SUCCESS));
    }

    let envp = if clear_env {
        Vec::new()
    } else if !cmd.assigns.is_empty() {
        ctx.state
            .scopes
            .push_frame(ScopeFrame::new(ScopeKind::TempEnv));
        let assign_res = apply_assignments(ctx, unit, &cmd.assigns, true);
        let pairs = ctx.state.scopes.export_env_pairs(&ctx.state.interner);
        let _ = ctx.state.scopes.pop_frame();
        if let Err(err) = assign_res {
            let _ = saved.restore(ctx.world);
            return Err(err);
        }
        pairs
    } else {
        ctx.state.scopes.export_env_pairs(&ctx.state.interner)
    };

    let Some(program) = resolve_command_path(ctx, rest[0].as_bytes()) else {
        let _ = saved.restore(ctx.world);
        let msg = format!(
            "osh: exec: command not found: {}\n",
            String::from_utf8_lossy(rest[0].as_bytes())
        );
        let _ = write_all_fd(ctx.world, Fd::STDERR, msg.as_bytes());
        ctx.state.last_status = ExitStatus::NOT_FOUND;
        return Err(VmError::Exit(ExitStatus::NOT_FOUND));
    };

    let mut c_argv = Vec::with_capacity(rest.len());
    let first_arg = if let Some(ov) = argv0_override {
        ov
    } else if login_dash {
        let mut v = Vec::with_capacity(rest[0].len() + 1);
        v.push(b'-');
        v.extend_from_slice(rest[0].as_bytes());
        SmallBytes::from(v)
    } else {
        rest[0].clone()
    };
    let push_arg = |out: &mut Vec<NulFreeBytes>, raw: &[u8]| -> Result<(), VmError> {
        let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
        out.push(
            NulFreeBytes::new(&raw[..end])
                .map_err(|_| VmError::Runtime("argument contains NUL".to_owned()))?,
        );
        Ok(())
    };
    push_arg(&mut c_argv, first_arg.as_bytes())?;
    for a in &rest[1..] {
        push_arg(&mut c_argv, a.as_bytes())?;
    }

    let spec = SpawnSpec {
        program,
        argv: c_argv,
        envp,
        cwd: None,
        fd_actions: Vec::new(),
        pgid: None,
        reset_signals: SignalSet::EMPTY,
    };
    let status = match ctx.world.spawn_external(&spec) {
        Ok(pid) => wait_for_exit_status(ctx.world, pid),
        Err(_) => ExitStatus::NOT_FOUND,
    };
    let _ = saved.restore(ctx.world);
    ctx.state.last_status = status;
    Err(VmError::Exit(status))
}

fn try_exec_nullcmd<W: OsWorld, B: BuiltinDispatcher<W>>(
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
    let status = if let Some(prog) = resolve_command_path(ctx, null_cmd.as_bytes()) {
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

/// Evaluates `(( expr ))` or `for (( ... ))` arithmetic clause, printing runtime math errors
/// to stderr and setting `$? = 1` without aborting the enclosing script (matching Zsh).
pub(crate) fn run_arith_op<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    arith_id: osh_hir::ArithId,
    update_status: bool,
) -> Result<(), VmError> {
    match crate::arith::eval_arith(ctx, unit, arith_id) {
        Ok(val) => {
            ctx.state.last_arith_val = match val {
                crate::arith::ArithVal::Float(f) => (val.to_int(), true, f),
                _ => (val.to_int(), false, val.to_float()),
            };
            if update_status {
                ctx.state.last_status = if val.is_truthy() {
                    ExitStatus::SUCCESS
                } else {
                    ExitStatus::FAILURE
                };
            }
            Ok(())
        }
        Err(VmError::Runtime(msg))
            if msg.starts_with("unknown function:")
                || msg.starts_with("bad math expression:")
                || msg.ends_with(": assignment to invalid subscript range")
                || msg.ends_with(": parameter not set") =>
        {
            let line = format!("osh: {msg}\n");
            let _ = write_all_fd(ctx.world, Fd::STDERR, line.as_bytes());
            ctx.state.last_status = ExitStatus(2);
            Ok(())
        }
        Err(other) => Err(other),
    }
}

/// Prompts on stderr, reads `REPLY` from stdin, and assigns the selected menu item to `var`.
pub(crate) fn step_select_next<W: OsWorld>(
    frame: &mut crate::vm::CallFrame,
    state: &mut ShellState,
    world: &mut W,
    var: osh_core::Symbol,
    exit_pc: u32,
) -> Result<(), VmError> {
    let items = match frame.iter_stack.last() {
        Some(crate::vm::IterState::Select { items, .. }) => items.clone(),
        _ => {
            frame.pc = exit_pc as usize;
            return Ok(());
        }
    };
    if items.is_empty() {
        frame.pc = exit_pc as usize;
        return Ok(());
    }
    let ps3 = state
        .interner
        .lookup(b"PS3")
        .and_then(|sym| state.scopes.get(sym, state.policy.scope_mode))
        .and_then(|slot| slot.value.as_ref())
        .map(|val| val.to_scalar_bytes(b' '))
        .unwrap_or_else(|| SmallBytes::from_slice(b"?# "));

    loop {
        let need_menu = match frame.iter_stack.last_mut() {
            Some(crate::vm::IterState::Select { printed_menu, .. }) => {
                let need = !*printed_menu;
                *printed_menu = true;
                need
            }
            _ => false,
        };
        if need_menu {
            let mut menu = Vec::new();
            for (i, item) in items.iter().enumerate() {
                let entry = format!("{}) {}", i + 1, String::from_utf8_lossy(item.as_bytes()));
                menu.extend_from_slice(entry.as_bytes());
                menu.push(b'\n');
            }
            let _ = write_all_fd(world, Fd::STDERR, &menu);
        }
        let _ = write_all_fd(world, Fd::STDERR, ps3.as_bytes());
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        let mut got_any = false;
        loop {
            match world.read_fd(Fd::STDIN, &mut byte) {
                Ok(0) => break,
                Ok(_) => {
                    got_any = true;
                    if byte[0] == b'\n' {
                        break;
                    }
                    line.push(byte[0]);
                }
                Err(_) => break,
            }
        }
        if !got_any {
            let _ = write_all_fd(world, Fd::STDERR, b"\n");
            frame.pc = exit_pc as usize;
            return Ok(());
        }
        let reply_sym = state.intern_str("REPLY");
        let policy = state.policy.clone();
        let _ = state.scopes.set_var(
            reply_sym,
            osh_state::Value::Scalar(SmallBytes::from(line.clone())),
            osh_hir::AssignScope::Default,
            &policy,
        );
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
        assign_for_var(state, var, chosen, &policy)?;
        return Ok(());
    }
}

/// Advances the top `ForIn` iterator into `var` (plus any extra Zsh multi-var loop variables).
pub(crate) fn step_for_in_next(
    frame: &mut crate::vm::CallFrame,
    chunk: &crate::bytecode::BytecodeChunk,
    unit: &HirUnit,
    state: &mut osh_state::ShellState,
    var: osh_core::Symbol,
    exit_pc: u32,
) -> Result<(), VmError> {
    let extra_vars = if !unit.for_extra_vars.is_empty()
        && let Some(crate::bytecode::Op::ForInInit { stmt, .. }) =
            chunk.ops.get(frame.pc.wrapping_sub(2))
    {
        unit.for_extra_vars_for(*stmt)
    } else {
        &[]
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
            let policy = state.policy.clone();
            let first_v = vals.remove(0);
            assign_for_var(state, var, first_v, &policy)?;
            for (&ev_sym, ev_val) in extra_vars.iter().zip(vals) {
                assign_for_var(state, ev_sym, ev_val, &policy)?;
            }
        }
        None => frame.pc = exit_pc as usize,
    }
    Ok(())
}

fn assign_for_var(
    state: &mut ShellState,
    var: osh_core::Symbol,
    val: SmallBytes,
    policy: &osh_core::SemanticsPolicy,
) -> Result<(), VmError> {
    if let Some(name) = state.interner.try_resolve(var)
        && !name.is_empty()
        && name.iter().all(u8::is_ascii_digit)
        && let Ok(s) = std::str::from_utf8(name)
        && let Ok(n) = s.parse::<usize>()
    {
        if n == 0 {
            state.arg0 = val;
        } else {
            let mut params = state.scopes.positional_params().to_vec();
            if params.len() < n {
                params.resize(n, SmallBytes::empty());
            }
            params[n - 1] = val;
            state.scopes.set_positional_params(params);
        }
        return Ok(());
    }
    state.scopes.set_var(
        var,
        osh_state::Value::Scalar(val),
        osh_hir::AssignScope::Default,
        policy,
    )?;
    Ok(())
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
    let mut fn_unit = (**unit).clone();
    fn_unit.dialect = dialect;
    fn_unit.func_line_base = unit.file_line_at_offset(span.start);
    fn_unit.set_root(*body);
    let fn_hir = Arc::new(fn_unit);

    let mut expanded_names = Vec::with_capacity(names.len());
    {
        let mut ctx = ExecCtx {
            state,
            world,
            builtins,
            host,
            vm,
        };
        for &w in names {
            expanded_names.push(expand_word_scalar(&mut ctx, unit, w)?);
        }
    }
    let source_text: Option<Arc<str>> = attrs
        .source_text
        .as_ref()
        .map(|b| Arc::from(String::from_utf8_lossy(b.as_bytes()).into_owned()));
    let posix_traps = state.extra_option("posixtraps", false);
    let in_fn = state.in_function();
    for name in expanded_names {
        let sym = state.intern(name.as_bytes());
        if name.as_bytes() == b"TRAPEXIT" && in_fn && !posix_traps {
            let entry_id = state.functions_mut().alloc_id();
            let entry = Arc::new(osh_state::FunctionEntry {
                id: entry_id,
                name: sym,
                dialect,
                hir: Arc::clone(&fn_hir),
                mir: None,
                call_count: 0,
                defined_at: *span,
                source_text: source_text.clone(),
                source_file: state.current_source_file.clone(),
                source_line: state.current_lineno,
                traced: attrs.traced,
                trace_local: attrs.traced,
                sticky_emulation: state.active_sticky.clone(),
            });
            state.func_exit_trap = Some(osh_state::FuncExitTrap::Fn(entry));
            continue;
        }
        if let Some(trigger) = crate::vm::traps::parse_trap_fn_trigger(name.as_bytes()) {
            state.traps.remove(trigger);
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
        let _ = state.functions_mut().define(
            sym,
            dialect,
            Arc::clone(&fn_hir),
            *span,
            source_text.clone(),
        );
        if attrs.traced {
            let _ = state.functions_mut().set_trace(sym, true, true);
        } else if let Some((t, tl)) = prev_trace
            && t
        {
            let _ = state.functions_mut().set_trace(sym, t, tl);
        }
        if state.current_source_file.is_some() || state.current_lineno > 0 {
            let source_file = state.current_source_file.clone();
            let source_line = state.current_lineno;
            let _ = state
                .functions_mut()
                .set_source(sym, source_file, source_line);
        }
    }
    state.last_status = ExitStatus::SUCCESS;
    Ok(())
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
    let depth = frames.iter().filter(|f| f.is_function).count();
    if depth >= state.max_call_depth as usize {
        return Err(VmError::MaxCallDepth);
    }
    let mut expanded_args = Vec::with_capacity(args.len());
    {
        let mut ctx = ExecCtx {
            state,
            world,
            builtins,
            host,
            vm,
        };
        for &w in args {
            expanded_args.extend(expand_word_fields(&mut ctx, unit, w)?);
        }
    }
    crate::vm::xtrace::emit_xtrace_line(state, world, b"'(anon)'");
    let saved_xtrace = if anon_traced {
        let prev = (state.extra_option("xtrace", false), state.xtrace_local);
        let _ = state.set_zsh_option("xtrace", true);
        state.xtrace_local = true;
        Some(prev)
    } else {
        None
    };
    let anon_unit = sub_unit_for_stmt(unit, *body);
    let anon_chunk = compile_hir(anon_unit)?;
    let anon_sym = state.intern_str("(anon)");
    state.push_function_frame(anon_sym, unit.dialect, expanded_args);
    let mut call_frame = CallFrame::new_function(anon_chunk, SavedFdFrame::new(), false);
    call_frame.saved_xtrace = saved_xtrace;
    frames.push(call_frame);
    Ok(())
}
