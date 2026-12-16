//! Simple command dispatch, variable assignment application, PATH lookup caching, and signal traps.

use std::io;
use std::sync::Arc;

use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_hir::{
    ArrayInitItem, AssignRhs, AssignScope, AssignTarget, Assignment, HirUnit, Stmt, StmtId, WordId,
    WordPart,
};
use osh_state::{ScopeFrame, ScopeKind, TrapAction, TrapTrigger, Value};
use osh_sys::{OsWorld, SignalSet, SpawnSpec};
use rustc_hash::FxHashMap;

use crate::arith::coerce_scalar_to_arith;
use crate::error::VmError;
use crate::expand::{
    GlobMode, expand_word_fields, expand_word_fields_with_glob, expand_word_scalar,
};
use crate::redir::{SavedFdFrame, apply_redirs, write_all_fd};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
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
    let cmd = match unit.stmt(stmt_id).map(|(s, _)| s) {
        Some(Stmt::Simple(sc)) => sc,
        _ => {
            return Err(VmError::Runtime(format!(
                "expected simple cmd at {stmt_id}"
            )));
        }
    };

    // Fast path: assignment-only simple command with no argv and no redirs.
    if cmd.args.is_empty() && cmd.redirs.is_empty() {
        apply_assignments(ctx, unit, &cmd.assigns, false)?;
        ctx.state.last_status = ExitStatus::SUCCESS;
        return Ok(SimpleOutcome::Done(ExitStatus::SUCCESS));
    }

    // 1. Expand argv words left-to-right, honoring Zsh `noglob`/`nocorrect` precommand modifiers
    //    and suppressing pathname globbing on `=` args of declaration builtins when `GLOB_ASSIGN`
    //    is off (Zsh default).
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
            && !ctx.state.get_zsh_option("globassign").unwrap_or(false)
        {
            decl_suppress_assign_glob = true;
        }
    }

    // 2. Assignment-only or redirection-only command (no argv).
    if argv.is_empty() {
        let saved = apply_redirs(ctx, unit, &cmd.redirs)?;
        let assign_res = apply_assignments(ctx, unit, &cmd.assigns, false);
        let restore_res = saved.restore(ctx.world);
        assign_res?;
        restore_res?;
        ctx.state.last_status = ExitStatus::SUCCESS;
        return Ok(SimpleOutcome::Done(ExitStatus::SUCCESS));
    }

    let cmd_name = argv[0].clone();
    let args = &argv[1..];

    // Track `$_` last argument.
    let sym_underscore = ctx.state.intern_str("_");
    let last_arg = argv.last().cloned().unwrap_or_default();
    let policy = ctx.state.policy.clone();
    let _ = ctx.state.scopes.set_var(
        sym_underscore,
        Value::Scalar(last_arg),
        AssignScope::Default,
        &policy,
    );

    let is_posix_special = dialect == DialectId::Posix
        && ctx
            .builtins
            .is_special_builtin(cmd_name.as_bytes(), dialect);
    let mut func_entry = if is_posix_special {
        None
    } else {
        ctx.state
            .interner
            .lookup(cmd_name.as_bytes())
            .and_then(|sym| ctx.state.functions.get(sym).cloned())
    };

    // 2b. Lazy `$fpath` autoload dispatch (`autoload -Uz`).
    if func_entry.is_none()
        && !is_posix_special
        && let Some(sym) = ctx.state.interner.lookup(cmd_name.as_bytes())
        && let Some(spec) = ctx.state.autoloads.get(sym).copied()
    {
        match load_autoloaded_function(ctx, sym, cmd_name.as_bytes(), spec)? {
            AutoloadOutcome::Loaded(entry) => {
                func_entry = Some(entry);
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

    // 3. Apply redirections before dispatch; restore on any failure.
    let saved_redirs = apply_redirs(ctx, unit, &cmd.redirs)?;

    // 4. Shell function dispatch -> push onto explicit VM heap frame stack (zero Rust recursion!).
    if let Some(entry) = func_entry {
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
        let func_sym = entry.name;
        let _ = ctx.state.functions_mut().record_call(func_sym);
        return Ok(SimpleOutcome::PushFunctionCall {
            func_id: entry.id,
            func_name: func_sym,
            func_dialect: entry.dialect,
            hir: Arc::clone(&entry.hir),
            args: args.to_vec(),
            saved_redirs,
            has_temp_env,
        });
    }

    // 5. Builtin dispatch.
    if ctx.builtins.is_builtin(cmd_name.as_bytes(), dialect) {
        let temp_env = !cmd.assigns.is_empty() && !is_posix_special;
        if temp_env {
            ctx.state
                .scopes
                .push_frame(ScopeFrame::new(ScopeKind::TempEnv));
        }
        let assign_res = apply_assignments(ctx, unit, &cmd.assigns, temp_env);
        let run_res = match assign_res {
            Ok(()) => {
                ctx.builtins
                    .run_builtin(cmd_name.as_bytes(), args, ctx.state, ctx.world, ctx.host)
            }
            Err(err) => Err(err),
        };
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

/// Applies variable assignments, either permanently or into the active `TempEnv` frame.
pub(crate) fn apply_assignments<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    assigns: &[Assignment],
    env_prefix: bool,
) -> Result<(), VmError> {
    for assign in assigns {
        let scope = if env_prefix {
            AssignScope::EnvPrefix
        } else {
            assign.scope
        };
        match &assign.target {
            AssignTarget::Var(sym) => {
                if let Some(name) = ctx.state.interner.try_resolve(*sym)
                    && !name.is_empty()
                    && name.iter().all(u8::is_ascii_digit)
                {
                    let name_owned = name.to_vec();
                    let val = eval_assign_rhs(ctx, unit, &assign.rhs, assign.scope, false)?;
                    let scalar = val.to_scalar_bytes(b' ');
                    if !env_prefix {
                        assign_numeric_param(ctx, &name_owned, scalar, assign.append);
                    }
                    continue;
                }
                let existing_is_assoc = matches!(assign.rhs, AssignRhs::Array(_))
                    && ctx
                        .state
                        .scopes
                        .try_get(*sym, ctx.state.policy.scope_mode)?
                        .is_some_and(|slot| matches!(slot.value, Some(Value::AssocArray(_))));
                let val = eval_assign_rhs(ctx, unit, &assign.rhs, assign.scope, existing_is_assoc)?;
                let final_val = if assign.append {
                    append_value(ctx, *sym, val)?
                } else {
                    val
                };
                let policy = ctx.state.policy.clone();
                ctx.state.scopes.set_var(*sym, final_val, scope, &policy)?;
                if ctx.state.interner.try_resolve(*sym) == Some(b"PATH") {
                    ctx.state.path_cache.clear();
                }
            }
            AssignTarget::Subscript { var, index } => {
                let key = expand_word_scalar(ctx, unit, *index)?;
                let rhs = match &assign.rhs {
                    AssignRhs::Scalar(w) => expand_word_scalar(ctx, unit, *w)?,
                    AssignRhs::Array(items) => {
                        let mut parts = Vec::new();
                        for item in items {
                            if let ArrayInitItem::Value(w) = item {
                                parts.extend(expand_word_fields(ctx, unit, *w)?);
                            }
                        }
                        Value::DenseArray(parts).to_scalar_bytes(b' ')
                    }
                };
                let policy = ctx.state.policy.clone();
                let mut container = ctx
                    .state
                    .scopes
                    .try_get(*var, policy.scope_mode)?
                    .and_then(|s| s.value.clone())
                    .unwrap_or_else(|| {
                        if scope == AssignScope::Assoc {
                            Value::AssocArray(FxHashMap::default())
                        } else {
                            Value::DenseArray(Vec::new())
                        }
                    });
                match &mut container {
                    Value::AssocArray(_) => {
                        let next_val = if assign.append {
                            let mut buf = container
                                .get_assoc(key.as_bytes())
                                .map(|b| b.as_bytes().to_vec())
                                .unwrap_or_default();
                            buf.extend_from_slice(rhs.as_bytes());
                            SmallBytes::from(buf)
                        } else {
                            rhs
                        };
                        container.set_assoc(key, next_val);
                    }
                    _ => {
                        let idx = coerce_scalar_to_arith(ctx, key.as_bytes(), 0)?.to_int();
                        let next_val = if assign.append {
                            let mut buf = container
                                .get_indexed(idx, policy.array_base)
                                .map(|b| b.as_bytes().to_vec())
                                .unwrap_or_default();
                            buf.extend_from_slice(rhs.as_bytes());
                            SmallBytes::from(buf)
                        } else {
                            rhs
                        };
                        container.set_indexed(idx, policy.array_base, next_val);
                    }
                }
                ctx.state.scopes.set_var(*var, container, scope, &policy)?;
            }
        }
    }
    Ok(())
}

fn assign_numeric_param<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    name: &[u8],
    scalar: SmallBytes,
    append: bool,
) {
    let Some(idx) = std::str::from_utf8(name)
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
    else {
        return;
    };
    if idx == 0 {
        if append {
            let mut buf = Vec::with_capacity(ctx.state.arg0.len() + scalar.len());
            buf.extend_from_slice(ctx.state.arg0.as_bytes());
            buf.extend_from_slice(scalar.as_bytes());
            ctx.state.arg0 = SmallBytes::from(buf);
        } else {
            ctx.state.arg0 = scalar;
        }
        return;
    }
    let mut params = ctx.state.scopes.positional_params().to_vec();
    if params.len() < idx {
        params.resize(idx, SmallBytes::empty());
    }
    let slot = &mut params[idx - 1];
    if append {
        let mut buf = Vec::with_capacity(slot.len() + scalar.len());
        buf.extend_from_slice(slot.as_bytes());
        buf.extend_from_slice(scalar.as_bytes());
        *slot = SmallBytes::from(buf);
    } else {
        *slot = scalar;
    }
    ctx.state.scopes.set_positional_params(params);
}

fn eval_assign_rhs<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    rhs: &AssignRhs,
    scope: AssignScope,
    existing_is_assoc: bool,
) -> Result<Value, VmError> {
    match rhs {
        AssignRhs::Scalar(word_id) => Ok(Value::Scalar(expand_word_scalar(ctx, unit, *word_id)?)),
        AssignRhs::Array(items) => {
            let is_assoc = scope == AssignScope::Assoc
                || (scope != AssignScope::Array && existing_is_assoc)
                || items
                    .iter()
                    .any(|i| matches!(i, ArrayInitItem::Keyed { .. }));
            if is_assoc {
                let mut map = FxHashMap::default();
                let mut flat: Vec<SmallBytes> = Vec::new();
                for item in items {
                    match item {
                        ArrayInitItem::Keyed { key, value } => {
                            let k = expand_word_scalar(ctx, unit, *key)?;
                            let v = expand_word_scalar(ctx, unit, *value)?;
                            map.insert(k, v);
                        }
                        ArrayInitItem::Value(w) => {
                            flat.extend(expand_word_fields(ctx, unit, *w)?);
                        }
                    }
                }
                for [k, v] in flat.as_chunks::<2>().0 {
                    map.insert(k.clone(), v.clone());
                }
                Ok(Value::AssocArray(map))
            } else {
                let mut elems = Vec::with_capacity(items.len());
                for item in items {
                    match item {
                        ArrayInitItem::Value(w) => {
                            elems.extend(expand_word_fields(ctx, unit, *w)?);
                        }
                        ArrayInitItem::Keyed { value, .. } => {
                            elems.push(expand_word_scalar(ctx, unit, *value)?);
                        }
                    }
                }
                Ok(Value::DenseArray(elems))
            }
        }
    }
}

fn append_value<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    sym: osh_core::Symbol,
    rhs: Value,
) -> Result<Value, VmError> {
    let existing = ctx
        .state
        .scopes
        .try_get(sym, ctx.state.policy.scope_mode)?
        .and_then(|s| s.value.clone());
    let Some(old) = existing else {
        return Ok(rhs);
    };
    match (old, rhs) {
        (Value::DenseArray(mut a), Value::DenseArray(b)) => {
            a.extend(b);
            Ok(Value::DenseArray(a))
        }
        (Value::DenseArray(mut a), other) => {
            a.push(other.to_scalar_bytes(b' '));
            Ok(Value::DenseArray(a))
        }
        (Value::AssocArray(mut a), Value::AssocArray(b)) => {
            a.extend(b);
            Ok(Value::AssocArray(a))
        }
        (old_scalar, new_scalar) => {
            let a = old_scalar.to_scalar_bytes(b' ');
            let b = new_scalar.to_scalar_bytes(b' ');
            let mut out = Vec::with_capacity(a.len() + b.len());
            out.extend_from_slice(a.as_bytes());
            out.extend_from_slice(b.as_bytes());
            Ok(Value::Scalar(SmallBytes::from(out)))
        }
    }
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
    let program = if cmd.contains(&b'/') {
        let Ok(nfb) = NulFreeBytes::new(cmd) else {
            return Ok(ExitStatus::NOT_FOUND);
        };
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
    } else if let Some(found) = resolve_command_path(ctx, cmd) {
        found
    } else {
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

    let envp = ctx.state.scopes.export_env_pairs(&ctx.state.interner);
    let spec = SpawnSpec {
        program,
        argv: c_argv,
        envp,
        cwd: None,
        fd_actions: Vec::new(),
        pgid: None,
        reset_signals: SignalSet::EMPTY,
    };

    match ctx.world.spawn_external(&spec) {
        Ok(pid) => Ok(wait_for_exit_status(ctx.world, pid)),
        Err(err) if err.to_io_error().kind() == io::ErrorKind::NotFound => {
            let _ = write_stderr_msg(ctx.world, cmd, "command not found");
            Ok(ExitStatus::NOT_FOUND)
        }
        Err(err) if err.to_io_error().kind() == io::ErrorKind::PermissionDenied => {
            let _ = write_stderr_msg(ctx.world, cmd, "permission denied");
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
