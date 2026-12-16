//! Simple command dispatch, variable assignment application, PATH lookup caching, and signal traps.

use std::io;
use std::sync::Arc;

use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_hir::{AssignScope, HirUnit, Stmt, StmtId, WordId, WordPart};
use osh_state::{ScopeFrame, ScopeKind, TrapAction, TrapTrigger, Value};
use osh_sys::{OsWorld, SignalSet, SpawnSpec};

use crate::error::VmError;
use crate::expand::{GlobMode, expand_word_fields_with_glob};
use crate::redir::{SavedFdFrame, apply_redirs, write_all_fd};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::assign::apply_assignments;
use crate::vm::autoload::{AutoloadOutcome, load_autoloaded_function};
use crate::vm::pipeline::wait_for_exit_status;

/// Result of executing a [`Stmt::Simple`] command: either completed inline or wants a tail-pushed
/// shell function call frame on the VM's explicit heap stack.
pub(crate) enum SimpleOutcome {
    Done(ExitStatus),
    PushFunctionCall {
        func_id: u64,
        func_name: osh_core::Symbol,
        func_dialect: DialectId,
        func_traced: bool,
        func_trace_local: bool,
        hir: Arc<HirUnit>,
        args: Vec<SmallBytes>,
        saved_redirs: SavedFdFrame,
        has_temp_env: bool,
    },
}

/// Executes a [`Stmt::Simple`] command, returning [`SimpleOutcome::PushFunctionCall`] when
/// invoking a shell function so recursion stays strictly on the VM's heap call stack.
pub(crate) fn exec_simple_cmd<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stmt_id: StmtId,
) -> Result<SimpleOutcome, VmError> {
    ctx.vm.push_proc_sub_scope();
    let res = exec_simple_cmd_inner(ctx, unit, stmt_id);
    let psubs = ctx.vm.pop_proc_sub_scope();
    match res {
        Ok(SimpleOutcome::PushFunctionCall {
            func_id,
            func_name,
            func_dialect,
            func_traced,
            func_trace_local,
            hir,
            args,
            mut saved_redirs,
            has_temp_env,
        }) => {
            saved_redirs.extend_proc_subs(psubs);
            Ok(SimpleOutcome::PushFunctionCall {
                func_id,
                func_name,
                func_dialect,
                func_traced,
                func_trace_local,
                hir,
                args,
                saved_redirs,
                has_temp_env,
            })
        }
        other => {
            crate::vm::ShellVm::cleanup_proc_subs(ctx.world, psubs);
            other
        }
    }
}

fn exec_simple_cmd_inner<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stmt_id: StmtId,
) -> Result<SimpleOutcome, VmError> {
    let cmd = match unit.stmt(stmt_id).map(|(s, _)| s) {
        Some(Stmt::Simple(sc)) => sc,
        _ => {
            return Err(VmError::Runtime(format!(
                "expected simple cmd at {stmt_id}"
            )));
        }
    };

    // Save and clear stage-level pipe MULTIO flags so nested word expansions (e.g. `>(...)`)
    // do not inherit them; restore right before applying this command's own redirections.
    let stage_pipe_in = std::mem::replace(&mut ctx.vm.pipe_multio_in, false);
    let stage_pipe_out = std::mem::replace(&mut ctx.vm.pipe_multio_out, false);

    // Fast path: assignment-only simple command with no argv and no redirs.
    if cmd.args.is_empty() && cmd.redirs.is_empty() {
        ctx.vm.cmd_subst_ran = false;
        apply_assignments(ctx, unit, &cmd.assigns, false)?;
        if !ctx.vm.cmd_subst_ran {
            ctx.state.last_status = ExitStatus::SUCCESS;
        }
        return Ok(SimpleOutcome::Done(ctx.state.last_status));
    }

    // 1. Expand argv words left-to-right, honoring Zsh `noglob`/`nocorrect` precommand modifiers
    //    and suppressing pathname globbing on `=` args of declaration builtins when `GLOB_ASSIGN`
    //    is off (Zsh default).
    ctx.vm.cmd_subst_ran = false;
    let dialect = ctx.state.policy.dialect;
    let mut suppress_all_glob = false;
    let mut decl_suppress_assign_glob = false;
    let mut argv: Vec<SmallBytes> = Vec::with_capacity(cmd.args.len());
    for &word_id in &cmd.args {
        if argv.is_empty() && dialect == DialectId::Zsh {
            if is_unquoted_literal(unit, word_id, b"noglob") {
                suppress_all_glob = true;
                continue;
            }
            if is_unquoted_literal(unit, word_id, b"nocorrect") {
                continue;
            }
        }
        let glob_mode = if suppress_all_glob {
            GlobMode::Disabled
        } else if decl_suppress_assign_glob {
            GlobMode::SuppressOnAssign
        } else {
            GlobMode::Normal
        };
        let fields = expand_word_fields_with_glob(ctx, unit, word_id, glob_mode)?;
        let was_empty = argv.is_empty();
        argv.extend(fields);
        if was_empty
            && !argv.is_empty()
            && dialect == DialectId::Zsh
            && is_zsh_decl_builtin(argv[0].as_bytes())
            && !ctx
                .state
                .extra_options
                .get(b"globassign".as_slice())
                .copied()
                .unwrap_or(false)
        {
            decl_suppress_assign_glob = true;
        }
    }

    // 2. Assignment-only or redirection-only command (no argv).
    if argv.is_empty() {
        ctx.vm.pipe_multio_in = stage_pipe_in;
        ctx.vm.pipe_multio_out = stage_pipe_out;
        let saved = match apply_redirs(ctx, unit, &cmd.redirs) {
            Ok(s) => s,
            Err(err @ (VmError::Exit(_) | VmError::Control(_))) => return Err(err),
            Err(err) => {
                let _ = write_redir_error(ctx.world, &err);
                ctx.state.last_status = ExitStatus::FAILURE;
                return Ok(SimpleOutcome::Done(ExitStatus::FAILURE));
            }
        };
        let assign_res = apply_assignments(ctx, unit, &cmd.assigns, false);
        let restore_res = saved.restore(ctx.world);
        assign_res?;
        restore_res?;
        if !ctx.vm.cmd_subst_ran {
            ctx.state.last_status = ExitStatus::SUCCESS;
        }
        return Ok(SimpleOutcome::Done(ctx.state.last_status));
    }

    // Track `$_` last argument without per-command interner lookup or Arc<Policy> clone.
    let sym_underscore = match ctx.vm.sym_underscore {
        Some(sym) => sym,
        None => {
            let sym = ctx.state.intern_str("_");
            ctx.vm.sym_underscore = Some(sym);
            sym
        }
    };
    let last_arg = argv.last().cloned().unwrap_or_default();
    let _ = ctx.state.scopes.set_var(
        sym_underscore,
        Value::Scalar(last_arg),
        AssignScope::Default,
        &ctx.state.policy,
    );

    let is_posix_special =
        dialect == DialectId::Posix && ctx.builtins.is_special_builtin(argv[0].as_bytes(), dialect);
    let mut func_target = if is_posix_special {
        None
    } else {
        ctx.state
            .interner
            .lookup(argv[0].as_bytes())
            .and_then(|sym| ctx.state.functions.get(sym))
            .map(|e| {
                (
                    e.id,
                    e.name,
                    e.dialect,
                    e.traced,
                    e.trace_local,
                    Arc::clone(&e.hir),
                )
            })
    };

    // 2b. Lazy `$fpath` autoload dispatch (`autoload -Uz`).
    if func_target.is_none()
        && !is_posix_special
        && let Some(sym) = ctx.state.interner.lookup(argv[0].as_bytes())
        && let Some(spec) = ctx.state.autoloads.get(sym).cloned()
    {
        let cmd_name = argv[0].clone();
        match load_autoloaded_function(ctx, sym, cmd_name.as_bytes(), &spec)? {
            AutoloadOutcome::Loaded(entry) => {
                func_target = Some((
                    entry.id,
                    entry.name,
                    entry.dialect,
                    entry.traced,
                    entry.trace_local,
                    Arc::clone(&entry.hir),
                ));
            }
            AutoloadOutcome::Returned(st) => {
                ctx.state.last_status = st;
                return Ok(SimpleOutcome::Done(st));
            }
            AutoloadOutcome::NotFound => {
                if !spec.silent {
                    let _ = write_stderr_msg(
                        ctx.world,
                        cmd_name.as_bytes(),
                        "function definition file not found",
                    );
                }
                ctx.state.last_status = ExitStatus::FAILURE;
                return Ok(SimpleOutcome::Done(ExitStatus::FAILURE));
            }
        }
    }

    // 2c. Emit Zsh XTRACE line BEFORE applying simple-command redirections (Zsh semantics:
    // `print foo 2>file` traces to enclosing stderr, whereas `{ print foo } 2>file` traces to file).
    crate::vm::xtrace::emit_xtrace_argv(ctx.state, ctx.world, &argv);

    // 3. Apply redirections before dispatch; restore on any failure.
    ctx.vm.pipe_multio_in = stage_pipe_in;
    ctx.vm.pipe_multio_out = stage_pipe_out;
    let saved_redirs = match apply_redirs(ctx, unit, &cmd.redirs) {
        Ok(s) => s,
        Err(err @ (VmError::Exit(_) | VmError::Control(_))) => return Err(err),
        Err(err) => {
            let _ = write_redir_error(ctx.world, &err);
            ctx.state.last_status = ExitStatus::FAILURE;
            return Ok(SimpleOutcome::Done(ExitStatus::FAILURE));
        }
    };

    // 4. Shell function dispatch -> push onto explicit VM heap frame stack (zero Rust recursion!).
    if let Some((func_id, func_name, func_dialect, func_traced, func_trace_local, hir)) =
        func_target
    {
        let has_temp_env = !cmd.assigns.is_empty();
        if has_temp_env {
            ctx.state
                .scopes
                .push_frame(ScopeFrame::new(ScopeKind::TempEnv));
            if let Err(err) = apply_assignments(ctx, unit, &cmd.assigns, true) {
                let _ = ctx.state.scopes.pop_frame();
                let _ = saved_redirs.restore(ctx.world);
                return Err(err);
            }
        }
        let _ = ctx.state.functions_mut().record_call(func_name);
        argv.remove(0);
        return Ok(SimpleOutcome::PushFunctionCall {
            func_id,
            func_name,
            func_dialect,
            func_traced,
            func_trace_local,
            hir,
            args: argv,
            saved_redirs,
            has_temp_env,
        });
    }

    // 5. Builtin dispatch.
    if ctx.builtins.is_builtin(argv[0].as_bytes(), dialect) {
        let temp_env = !cmd.assigns.is_empty() && !is_posix_special;
        if temp_env {
            ctx.state
                .scopes
                .push_frame(ScopeFrame::new(ScopeKind::TempEnv));
        }
        let assign_res = apply_assignments(ctx, unit, &cmd.assigns, temp_env);
        let run_res = match assign_res {
            Ok(()) => ctx.builtins.run_builtin(
                argv[0].as_bytes(),
                &argv[1..],
                ctx.state,
                ctx.world,
                ctx.host,
            ),
            Err(err) => Err(err),
        };
        if is_env_mutating_builtin(argv[0].as_bytes()) {
            ctx.state.scopes.invalidate_env_cache();
        }
        if temp_env {
            let _ = ctx.state.scopes.pop_frame();
        }
        let restore_res = saved_redirs.restore(ctx.world);
        let status = run_res?;
        restore_res?;
        ctx.state.last_status = status;
        return Ok(SimpleOutcome::Done(status));
    }

    // 6. External command dispatch via cached PATH lookup + `OsWorld::spawn_external`.
    let temp_env = !cmd.assigns.is_empty();
    if temp_env {
        ctx.state
            .scopes
            .push_frame(ScopeFrame::new(ScopeKind::TempEnv));
        if let Err(err) = apply_assignments(ctx, unit, &cmd.assigns, true) {
            let _ = ctx.state.scopes.pop_frame();
            let _ = saved_redirs.restore(ctx.world);
            return Err(err);
        }
    }

    let spawn_res = spawn_external_command(ctx, &argv);
    if temp_env {
        let _ = ctx.state.scopes.pop_frame();
    }
    let restore_res = saved_redirs.restore(ctx.world);
    let status = spawn_res?;
    restore_res?;
    ctx.state.last_status = status;
    Ok(SimpleOutcome::Done(status))
}

/// Resolves an external executable on `$PATH` (using `state.path_cache`) or direct slash path.
pub(crate) fn resolve_command_path<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    cmd: &[u8],
) -> Option<NulFreeBytes> {
    if cmd.is_empty() || cmd.contains(&0) {
        return None;
    }
    if cmd.contains(&b'/') {
        let nfb = NulFreeBytes::new(cmd).ok()?;
        let meta = ctx.world.stat(&nfb).ok()?;
        return (meta.is_file && (meta.mode & 0o111) != 0).then_some(nfb);
    }

    let sym = ctx.state.intern(cmd);
    if let Some(cached) = ctx.state.path_cache.get(&sym)
        && ctx
            .world
            .stat(cached)
            .is_ok_and(|m| m.is_file && (m.mode & 0o111) != 0)
    {
        return Some(cached.clone());
    }

    let path_val = ctx
        .state
        .interner
        .lookup(b"PATH")
        .and_then(|s| ctx.state.scopes.get(s, ctx.state.policy.scope_mode))
        .and_then(|slot| slot.value.as_ref())
        .map(|v| v.to_scalar_bytes(b':'))
        .unwrap_or_else(|| SmallBytes::from("/usr/local/bin:/usr/bin:/bin"));

    for dir in path_val.as_bytes().split(|&b| b == b':') {
        let mut candidate = Vec::with_capacity(dir.len() + 1 + cmd.len());
        if dir.is_empty() {
            candidate.push(b'.');
        } else {
            candidate.extend_from_slice(dir);
        }
        if !candidate.ends_with(b"/") {
            candidate.push(b'/');
        }
        candidate.extend_from_slice(cmd);
        if let Ok(nfb) = NulFreeBytes::new(candidate)
            && ctx
                .world
                .stat(&nfb)
                .is_ok_and(|m| m.is_file && (m.mode & 0o111) != 0)
        {
            ctx.state.path_cache.insert(sym, nfb.clone());
            return Some(nfb);
        }
    }
    None
}

fn spawn_external_command<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    argv: &[SmallBytes],
) -> Result<ExitStatus, VmError> {
    let cmd = argv[0].as_bytes();
    let has_slash = cmd.contains(&b'/');
    let program = if has_slash {
        let Ok(nfb) = NulFreeBytes::new(cmd) else {
            return Ok(ExitStatus::NOT_FOUND);
        };
        if ctx.world.spawn_validates_program() {
            nfb
        } else {
            match ctx.world.stat(&nfb) {
                Ok(meta) if meta.is_dir => {
                    let _ = write_stderr_msg(ctx.world, cmd, "is a directory");
                    return Ok(ExitStatus::NOT_EXECUTABLE);
                }
                Ok(meta) if (meta.mode & 0o111) == 0 => {
                    let _ = write_stderr_msg(ctx.world, cmd, "permission denied");
                    return Ok(ExitStatus::NOT_EXECUTABLE);
                }
                Ok(_) => nfb,
                Err(_) => {
                    let _ = write_stderr_msg(ctx.world, cmd, "no such file or directory");
                    return Ok(ExitStatus::NOT_FOUND);
                }
            }
        }
    } else if let Some(found) = resolve_command_path(ctx, cmd) {
        found
    } else {
        if cmd != b"command_not_found_handler"
            && let Some(sym) = ctx.state.interner.lookup(b"command_not_found_handler")
            && ctx.state.functions.contains(sym)
        {
            let mut invoke = b"command_not_found_handler".to_vec();
            for arg in argv {
                invoke.push(b' ');
                invoke.push(b'\'');
                for &b in arg.as_bytes() {
                    if b == b'\'' {
                        invoke.extend_from_slice(b"'\\''");
                    } else {
                        invoke.push(b);
                    }
                }
                invoke.push(b'\'');
            }
            let dialect = ctx.state.policy.dialect;
            let st = ctx
                .host
                .eval_bytes(ctx.state, ctx.world, dialect, &invoke)?;
            return Ok(st);
        }
        let _ = write_stderr_msg(ctx.world, cmd, "command not found");
        return Ok(ExitStatus::NOT_FOUND);
    };

    let mut c_argv = Vec::with_capacity(argv.len());
    for arg in argv {
        let bytes = arg.as_bytes();
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        let nfb = NulFreeBytes::new(&bytes[..end])
            .map_err(|_| VmError::Runtime("argument contains NUL".to_owned()))?;
        c_argv.push(nfb);
    }

    let envp = ctx
        .state
        .scopes
        .export_env_pairs_cached(&ctx.state.interner);
    let spec = SpawnSpec {
        program,
        argv: c_argv,
        envp: Vec::new(),
        cwd: None,
        fd_actions: Vec::new(),
        pgid: None,
        reset_signals: SignalSet::EMPTY,
    };

    match ctx.world.spawn_external_with_envp(&spec, &envp) {
        Ok(pid) => Ok(wait_for_exit_status(ctx.world, pid)),
        Err(err) if err.to_io_error().kind() == io::ErrorKind::NotFound => {
            let msg = if has_slash {
                "no such file or directory"
            } else {
                "command not found"
            };
            let _ = write_stderr_msg(ctx.world, cmd, msg);
            Ok(ExitStatus::NOT_FOUND)
        }
        Err(err) if err.to_io_error().kind() == io::ErrorKind::PermissionDenied => {
            let msg = if has_slash && ctx.world.stat(&spec.program).is_ok_and(|m| m.is_dir) {
                "is a directory"
            } else {
                "permission denied"
            };
            let _ = write_stderr_msg(ctx.world, cmd, msg);
            Ok(ExitStatus::NOT_EXECUTABLE)
        }
        Err(err) => Err(VmError::Sys(err)),
    }
}

/// Polls async-signal-safe pending signals and runs any registered signal traps.
pub(crate) fn poll_signal_traps<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
) -> Result<(), VmError> {
    let pending = ctx.world.take_pending_signals();
    if pending.is_empty() {
        return Ok(());
    }
    let saved_status = ctx.state.last_status;
    for sig in pending {
        let action = ctx.state.traps.get(TrapTrigger::Signal(sig)).cloned();
        if let Some(TrapAction::Run { source, dialect }) = action {
            let _ = ctx
                .host
                .eval_bytes(ctx.state, ctx.world, dialect, source.as_bytes())?;
        }
    }
    ctx.state.last_status = saved_status;
    Ok(())
}

fn is_unquoted_literal(unit: &HirUnit, word_id: WordId, expected: &[u8]) -> bool {
    unit.word(word_id).is_some_and(|(w, _)| {
        w.parts.len() == 1
            && matches!(
                &w.parts[0],
                WordPart::Literal { bytes, quoted: false } if bytes.as_bytes() == expected
            )
    })
}

fn is_env_mutating_builtin(name: &[u8]) -> bool {
    is_zsh_decl_builtin(name) || matches!(name, b"builtin" | b"unset")
}

fn is_zsh_decl_builtin(name: &[u8]) -> bool {
    matches!(
        name,
        b"export"
            | b"typeset"
            | b"local"
            | b"declare"
            | b"readonly"
            | b"integer"
            | b"float"
            | b"private"
    )
}

fn write_stderr_msg<W: OsWorld>(
    world: &mut W,
    cmd: &[u8],
    msg: &str,
) -> Result<(), osh_sys::SysError> {
    let mut line = Vec::with_capacity(cmd.len() + msg.len() + 8);
    line.extend_from_slice(b"osh: ");
    line.extend_from_slice(cmd);
    line.extend_from_slice(b": ");
    line.extend_from_slice(msg.as_bytes());
    line.push(b'\n');
    write_all_fd(world, Fd::STDERR, &line)
}

fn write_redir_error<W: OsWorld>(world: &mut W, err: &VmError) -> Result<(), osh_sys::SysError> {
    let msg = err.to_string();
    let mut line = Vec::with_capacity(msg.len() + 6);
    line.extend_from_slice(b"osh: ");
    line.extend_from_slice(msg.as_bytes());
    line.push(b'\n');
    write_all_fd(world, Fd::STDERR, &line)
}
