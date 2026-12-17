//! Simple command dispatch, variable assignment application, PATH lookup caching, and signal traps.

use std::io;
use std::sync::Arc;

use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, Pgid, Signal, SmallBytes};
use osh_hir::{AssignScope, HirUnit, Stmt, StmtId, WordId, WordPart};
use osh_state::zsh_ext::ModuleFeatureKind;
use osh_state::{ScopeFrame, ScopeKind, TrapAction, TrapTrigger, Value};
use osh_sys::{FdAction, OsWorld, SignalSet, SpawnSpec};

use crate::error::VmError;
use crate::expand::{GlobMode, expand_word_fields_with_glob};
use crate::redir::{SavedFdFrame, apply_redirs, write_all_fd};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::assign::apply_assignments;
use crate::vm::assign::special::AssignOutcome;
use crate::vm::autoload::{AutoloadOutcome, load_autoloaded_function};
use crate::vm::mod_autoload::{ModAutoloadOutcome, try_autoload_module_feature};
use crate::vm::pipeline::{FgJobControl, wait_for_exit_status};
use crate::vm::sticky::parse_emulate_c_sticky;

const SIG_INT: Signal = Signal(2);
const SIG_QUIT: Signal = Signal(3);
#[cfg(target_os = "linux")]
const SIG_TSTP: Signal = Signal(20);
#[cfg(not(target_os = "linux"))]
const SIG_TSTP: Signal = Signal(18);
const SIG_TTIN: Signal = Signal(21);
const SIG_TTOU: Signal = Signal(22);

/// Returns signals to reset to `SIG_DFL` in spawned external children.
///
/// Interactive shells ignore job-control signals (`SIGQUIT`, `SIGTSTP`, `SIGTTIN`, `SIGTTOU`)
/// and catch `SIGINT` for the shell itself, while POSIX requires external children to inherit
/// `SIG_DFL` unless the user explicitly installed `trap '' SIG` (`TrapAction::Ignore`).
pub(crate) fn child_reset_signals(state: &osh_state::ShellState) -> SignalSet {
    if !state.interactive {
        return SignalSet::EMPTY;
    }
    let mut set = SignalSet::EMPTY;
    for sig in [SIG_INT, SIG_QUIT, SIG_TSTP, SIG_TTIN, SIG_TTOU] {
        if !matches!(
            state.traps.get(TrapTrigger::Signal(sig)),
            Some(TrapAction::Ignore)
        ) {
            set.insert(sig);
        }
    }
    set
}

/// Builds a [`SpawnSpec`] for an external child with interactive signal resets applied.
pub(crate) fn build_external_spawn_spec(
    state: &osh_state::ShellState,
    program: NulFreeBytes,
    argv: Vec<NulFreeBytes>,
    envp: Vec<NulFreeBytes>,
    fd_actions: Vec<FdAction>,
    pgid: Option<Pgid>,
) -> SpawnSpec {
    SpawnSpec {
        program,
        argv,
        envp,
        cwd: None,
        fd_actions,
        pgid,
        reset_signals: child_reset_signals(state),
    }
}

/// Opens a `FD_CLOEXEC` pipe whose descriptors are guaranteed strictly `> 2`.
pub(crate) fn pipe_above_stdio<W: OsWorld>(world: &mut W) -> Result<(Fd, Fd), VmError> {
    let (r, w) = world.pipe_cloexec()?;
    let min_fd = Fd::new(3).expect("fd 3 is valid");
    let lift = |world: &mut W, fd: Fd| -> Result<Fd, VmError> {
        if fd.as_raw() > 2 {
            return Ok(fd);
        }
        let hi = world.dup_high_cloexec(fd, min_fd).map_err(VmError::Sys)?;
        let _ = world.close_fd(fd);
        Ok(hi)
    };
    let r2 = lift(world, r).inspect_err(|_| {
        let _ = world.close_fd(r);
        let _ = world.close_fd(w);
    })?;
    let w2 = lift(world, w).inspect_err(|_| {
        let _ = world.close_fd(r2);
        let _ = world.close_fd(w);
    })?;
    Ok((r2, w2))
}

/// Returns `true` when `print` arguments use only pure, non-expanding flags.
pub(crate) fn is_safe_print_inproc(args: &[SmallBytes]) -> bool {
    const SAFE: &[u8] = b"rRnlNoOimDca";
    for arg in args {
        let b = arg.as_bytes();
        if b == b"--" || b == b"-" || b.len() < 2 || b[0] != b'-' || b[1].is_ascii_digit() {
            break;
        }
        if !b[1..].iter().all(|f| SAFE.contains(f)) {
            return false;
        }
    }
    true
}

/// Result of executing a [`Stmt::Simple`] command: either completed inline or wants a tail-pushed
/// shell function call frame on the VM's explicit heap stack.
pub(crate) enum SimpleOutcome {
    Done(ExitStatus),
    PushFunctionCall {
        entry: Arc<osh_state::FunctionEntry>,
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
            entry,
            args,
            mut saved_redirs,
            has_temp_env,
        }) => {
            saved_redirs.extend_proc_subs(psubs);
            Ok(SimpleOutcome::PushFunctionCall {
                entry,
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
        if apply_assignments(ctx, unit, &cmd.assigns, false)? == AssignOutcome::AbortCommand {
            ctx.state.last_status = ExitStatus::FAILURE;
            return Ok(SimpleOutcome::Done(ExitStatus::FAILURE));
        }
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
            && (dialect == DialectId::Zsh || ctx.state.syntax.ksh_typeset)
            && is_zsh_decl_builtin(argv[0].as_bytes())
            && !ctx.state.hot_opt(osh_state::HotOptions::GLOB_ASSIGN)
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
        let outcome = assign_res?;
        restore_res?;
        if outcome == AssignOutcome::AbortCommand {
            ctx.state.last_status = ExitStatus::FAILURE;
            return Ok(SimpleOutcome::Done(ExitStatus::FAILURE));
        }
        if !ctx.vm.cmd_subst_ran {
            ctx.state.last_status = ExitStatus::SUCCESS;
        }
        return Ok(SimpleOutcome::Done(ctx.state.last_status));
    }

    // Track `$_` last argument in global scope so local `UnsetShadow` of `_` is never revived.
    let sym_underscore = *ctx
        .vm
        .sym_underscore
        .get_or_insert_with(|| ctx.state.intern_str("_"));
    let last_arg = argv.last().cloned().unwrap_or_default();
    let _ = ctx.state.scopes.set_var(
        sym_underscore,
        Value::Scalar(last_arg),
        AssignScope::Global,
        &ctx.state.policy,
    );

    let is_posix_special = (dialect == DialectId::Posix
        || ctx.state.hot_opt(osh_state::HotOptions::POSIX_BUILTINS))
        && (ctx.builtins.is_special_builtin(argv[0].as_bytes(), dialect)
            || argv[0].as_bytes() == b"times");
    let mut func_target: Option<osh_core::Symbol> = if is_posix_special {
        None
    } else {
        ctx.state
            .interner
            .lookup(argv[0].as_bytes())
            .filter(|sym| ctx.state.functions.contains(*sym))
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
                func_target = Some(entry.name);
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
    if let Some(func_sym) = func_target
        && let Some(entry) = ctx.state.functions.get(func_sym).cloned()
    {
        let has_temp_env = !cmd.assigns.is_empty();
        let Some(saved_redirs) = push_temp_env_assigns(ctx, unit, &cmd.assigns, saved_redirs)?
        else {
            return Ok(SimpleOutcome::Done(ExitStatus::FAILURE));
        };
        let _ = ctx.state.functions_mut().record_call(func_sym);
        argv.remove(0);
        return Ok(SimpleOutcome::PushFunctionCall {
            entry,
            args: argv,
            saved_redirs,
            has_temp_env,
        });
    }

    // 5. Module builtin autoload check & builtin dispatch.
    if try_autoload_module_feature(ctx, ModuleFeatureKind::Builtin, argv[0].as_bytes())?
        == ModAutoloadOutcome::Failed
    {
        let _ = saved_redirs.restore(ctx.world);
        ctx.state.last_status = ExitStatus::FAILURE;
        return Err(VmError::Exit(ExitStatus::FAILURE));
    }
    let decl_resword_active = is_zsh_decl_builtin(argv[0].as_bytes())
        && !ctx.state.disabled_reswords.contains(argv[0].as_bytes());
    if ctx.builtins.is_builtin(argv[0].as_bytes(), dialect)
        && ctx.state.modules.is_builtin_enabled(argv[0].as_bytes())
        && (decl_resword_active || !ctx.state.disabled_builtins.contains(argv[0].as_bytes()))
    {
        let temp_env = !cmd.assigns.is_empty() && !is_posix_special;
        if temp_env {
            ctx.state
                .scopes
                .push_frame(ScopeFrame::new(ScopeKind::TempEnv));
        }
        let assign_res = apply_assignments(ctx, unit, &cmd.assigns, temp_env);
        let run_res = match assign_res {
            Ok(AssignOutcome::Ok) => {
                let cmd_name = argv[0].as_bytes();
                let eval_tag = match cmd_name {
                    b"eval" => Some("eval"),
                    b"." | b"source" => Some("file"),
                    _ => None,
                };
                if let Some(tag) = eval_tag {
                    ctx.state.eval_context.push(SmallBytes::from(tag));
                }
                let saved_lineno = (cmd_name == b"eval").then_some(ctx.state.current_lineno);
                let saved_emulate_sticky = (cmd_name == b"emulate")
                    .then(|| parse_emulate_c_sticky(&argv[1..], ctx.state))
                    .flatten()
                    .map(|sticky| ctx.state.active_sticky.replace(Box::new(sticky)));
                let prev_closed_stdout = ctx.state.cmd_closed_stdout;
                ctx.state.cmd_closed_stdout = cmd.redirs.iter().any(|&rid| {
                    unit.redir(rid).is_some_and(|(r, _)| {
                        matches!(
                            r.fd,
                            osh_hir::RedirFd::Default | osh_hir::RedirFd::Explicit(Fd::STDOUT)
                        ) && matches!(r.kind, osh_hir::RedirKind::Close)
                    })
                });
                let res =
                    ctx.builtins
                        .run_builtin(cmd_name, &argv[1..], ctx.state, ctx.world, ctx.host);
                ctx.state.cmd_closed_stdout = prev_closed_stdout;
                if cmd_name == b"autoload"
                    && res.as_ref().is_ok_and(|st| st.is_success())
                    && let Some(ref sticky) = ctx.state.active_sticky
                {
                    let sticky_clone = (**sticky).clone();
                    for arg in argv[1..]
                        .iter()
                        .map(SmallBytes::as_bytes)
                        .filter(|b| !b.starts_with(b"-") && !b.starts_with(b"+"))
                    {
                        let base = arg.rsplit(|&c| c == b'/').next().unwrap_or(arg);
                        if let Some(sym) = ctx.state.interner.lookup(base)
                            && ctx.state.autoloads.contains(sym)
                        {
                            ctx.state
                                .autoloads
                                .set_sticky_emulation(sym, Some(Box::new(sticky_clone.clone())));
                        }
                    }
                }
                if let Some(prev_sticky) = saved_emulate_sticky {
                    ctx.state.active_sticky = prev_sticky;
                }
                if let Some(ln) = saved_lineno {
                    ctx.state.current_lineno = ln;
                }
                if eval_tag.is_some() {
                    ctx.state.eval_context.pop();
                }
                res
            }
            Ok(AssignOutcome::AbortCommand) => Ok(ExitStatus::FAILURE),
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
    let Some(saved_redirs) = push_temp_env_assigns(ctx, unit, &cmd.assigns, saved_redirs)? else {
        return Ok(SimpleOutcome::Done(ExitStatus::FAILURE));
    };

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

fn push_temp_env_assigns<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    assigns: &[osh_hir::Assignment],
    saved_redirs: SavedFdFrame,
) -> Result<Option<SavedFdFrame>, VmError> {
    if assigns.is_empty() {
        return Ok(Some(saved_redirs));
    }
    ctx.state
        .scopes
        .push_frame(ScopeFrame::new(ScopeKind::TempEnv));
    match apply_assignments(ctx, unit, assigns, true) {
        Ok(AssignOutcome::Ok) => Ok(Some(saved_redirs)),
        Ok(AssignOutcome::AbortCommand) => {
            let _ = ctx.state.scopes.pop_frame();
            let _ = saved_redirs.restore(ctx.world);
            ctx.state.last_status = ExitStatus::FAILURE;
            Ok(None)
        }
        Err(err) => {
            let _ = ctx.state.scopes.pop_frame();
            let _ = saved_redirs.restore(ctx.world);
            Err(err)
        }
    }
}

fn is_exec_file<W: OsWorld>(world: &W, path: &NulFreeBytes) -> bool {
    world
        .stat(path)
        .is_ok_and(|m| m.is_file && (m.mode & 0o111) != 0)
}

/// Resolves an external executable on `$PATH` (using `state.path_cache`) or direct slash path.
pub(crate) fn resolve_command_path<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    cmd: &[u8],
) -> Option<NulFreeBytes> {
    if cmd.is_empty() || cmd.contains(&0) {
        return None;
    }
    let has_slash = cmd.contains(&b'/');
    if has_slash {
        let nfb = NulFreeBytes::new(cmd).ok()?;
        if is_exec_file(ctx.world, &nfb) {
            return Some(nfb);
        }
        if cmd.starts_with(b"/")
            || cmd.starts_with(b"./")
            || cmd.starts_with(b"../")
            || !ctx.state.hot_opt(osh_state::HotOptions::PATH_DIRS)
        {
            return None;
        }
    }

    let sym = (!has_slash).then(|| ctx.state.intern(cmd));
    if let Some(s) = sym
        && let Some(cached) = ctx.state.path_cache.get(&s)
        && is_exec_file(ctx.world, cached)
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
            && is_exec_file(ctx.world, &nfb)
        {
            if let Some(s) = sym {
                ctx.state.path_cache.insert(s, nfb.clone());
            }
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
    if has_slash && ctx.state.hot_opt(osh_state::HotOptions::RESTRICTED) {
        let _ = write_stderr_msg(ctx.world, cmd, "restricted");
        return Ok(ExitStatus::FAILURE);
    }
    let program = if has_slash {
        let Ok(nfb) = NulFreeBytes::new(cmd) else {
            return Ok(ExitStatus::NOT_FOUND);
        };
        let try_pathdirs = !cmd.starts_with(b"/")
            && !cmd.starts_with(b"./")
            && !cmd.starts_with(b"../")
            && ctx.state.hot_opt(osh_state::HotOptions::PATH_DIRS);
        if try_pathdirs {
            if let Some(found) = resolve_command_path(ctx, cmd) {
                found
            } else {
                let _ = write_stderr_msg(ctx.world, cmd, "no such file or directory");
                return Ok(ExitStatus::NOT_FOUND);
            }
        } else if ctx.world.spawn_validates_program() {
            nfb
        } else {
            let err_pair = match ctx.world.stat(&nfb) {
                Ok(m) if m.is_dir => Some(("is a directory", ExitStatus::NOT_EXECUTABLE)),
                Ok(m) if (m.mode & 0o111) == 0 => {
                    Some(("permission denied", ExitStatus::NOT_EXECUTABLE))
                }
                Ok(_) => None,
                Err(_) => Some(("no such file or directory", ExitStatus::NOT_FOUND)),
            };
            if let Some((msg, st)) = err_pair {
                let _ = write_stderr_msg(ctx.world, cmd, msg);
                return Ok(st);
            }
            nfb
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
                invoke.extend_from_slice(b" '");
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
            return ctx.host.eval_bytes(ctx.state, ctx.world, dialect, &invoke);
        }
        let _ = write_stderr_msg(ctx.world, cmd, "command not found");
        return Ok(ExitStatus::NOT_FOUND);
    };

    let c_argv = argv
        .iter()
        .map(|arg| {
            let b = arg.as_bytes();
            let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
            NulFreeBytes::new(&b[..end])
                .map_err(|_| VmError::Runtime("argument contains NUL".to_owned()))
        })
        .collect::<Result<Vec<_>, _>>()?;

    let mut fg = FgJobControl::enter(ctx.state, ctx.world);
    let envp = ctx
        .state
        .scopes
        .export_env_pairs_cached(&ctx.state.interner);
    let spec = build_external_spawn_spec(
        ctx.state,
        program,
        c_argv,
        Vec::new(),
        Vec::new(),
        fg.as_ref().map(FgJobControl::next_spawn_pgid),
    );

    match ctx.world.spawn_external_with_envp(&spec, &envp) {
        Ok(pid) => match fg.as_mut() {
            Some(job) => {
                job.attach_child(ctx.world, pid, true);
                Ok(job.wait_single(ctx.state, ctx.world, pid, |_| format_argv_cmd(argv)))
            }
            None => Ok(wait_for_exit_status(ctx.world, pid)),
        },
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
            let is_dir = has_slash && ctx.world.stat(&spec.program).is_ok_and(|m| m.is_dir);
            let msg = if is_dir {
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

fn format_argv_cmd(argv: &[SmallBytes]) -> SmallBytes {
    SmallBytes::from(
        argv.iter()
            .map(SmallBytes::as_bytes)
            .collect::<Vec<_>>()
            .join(&b' '),
    )
}

fn is_zsh_decl_builtin(name: &[u8]) -> bool {
    const DECLS: &[&[u8]] = &[
        b"export",
        b"typeset",
        b"local",
        b"declare",
        b"readonly",
        b"integer",
        b"float",
        b"private",
    ];
    DECLS.contains(&name)
}

fn write_stderr_msg<W: OsWorld>(
    world: &mut W,
    cmd: &[u8],
    msg: &str,
) -> Result<(), osh_sys::SysError> {
    write_all_fd(
        world,
        Fd::STDERR,
        &[b"osh: ", cmd, b": ", msg.as_bytes(), b"\n"].concat(),
    )
}

fn write_redir_error<W: OsWorld>(world: &mut W, err: &VmError) -> Result<(), osh_sys::SysError> {
    write_all_fd(world, Fd::STDERR, format!("osh: {err}\n").as_bytes())
}
