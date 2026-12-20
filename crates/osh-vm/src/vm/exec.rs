//! Simple command dispatch, variable assignment application, PATH lookup caching, and signal traps.

use std::sync::Arc;

use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, Pgid, Signal, SmallBytes};
use osh_hir::{HirUnit, Stmt, StmtId};
use osh_state::zsh_ext::ModuleFeatureKind;
use osh_state::{ScopeFrame, ScopeKind, TrapAction, TrapTrigger};
use osh_sys::{FdAction, OsWorld, SignalSet, SpawnSpec};

use crate::arith::builtin_may_mutate_export_flags;
use crate::error::VmError;
use crate::expand::expand_command_argv_into;
use crate::redir::{SavedFdFrame, apply_redirs_unrestored};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::assign::apply_assignments;
use crate::vm::assign::special::AssignOutcome;
use crate::vm::autoload::{AutoloadOutcome, load_autoloaded_function};
use crate::vm::diag::write_diag_stderr;
use crate::vm::external::spawn_external_command;
use crate::vm::mod_autoload::{ModAutoloadOutcome, try_autoload_module_feature};

/// Returns signals to reset to `SIG_DFL` in spawned external children.
///
/// Interactive shells ignore job-control signals (`Signal::QUIT`, `Signal::TSTP`, `Signal::TTIN`, `Signal::TTOU`)
/// and catch `Signal::INT` for the shell itself, while POSIX requires external children to inherit
/// `SIG_DFL` unless the user explicitly installed `trap '' SIG` (`TrapAction::Ignore`).
pub(crate) fn child_reset_signals(state: &osh_state::ShellState) -> SignalSet {
    if !state.interactive {
        return SignalSet::EMPTY;
    }
    let mut set = SignalSet::EMPTY;
    for sig in [
        Signal::INT,
        Signal::QUIT,
        Signal::TSTP,
        Signal::TTIN,
        Signal::TTOU,
    ] {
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
    let script_shell = (state.policy.dialect == DialectId::Bash)
        .then(bash_script_shell)
        .flatten();
    SpawnSpec {
        program,
        argv,
        envp,
        cwd: None,
        fd_actions,
        pgid,
        reset_signals: child_reset_signals(state),
        script_shell,
    }
}

fn bash_script_shell() -> Option<(NulFreeBytes, NulFreeBytes)> {
    use std::os::unix::ffi::OsStrExt;
    use std::sync::OnceLock;
    static EXE: OnceLock<Option<NulFreeBytes>> = OnceLock::new();
    let exe = EXE.get_or_init(|| {
        let path = std::env::current_exe().ok()?;
        NulFreeBytes::new(path.as_os_str().as_bytes()).ok()
    });
    let flag = NulFreeBytes::new(b"--dialect=bash").ok()?;
    Some((exe.clone()?, flag))
}

pub(crate) use crate::vm::external::resolve_command_path;
pub(crate) use crate::vm::fd_ops::pipe_above_stdio;
pub(crate) use crate::vm::traps::poll_signal_traps;
pub(crate) use osh_hir::is_zsh_decl_builtin;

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
        saved_redirs: Box<SavedFdFrame>,
        temp_files: Vec<crate::vm::tempfile::OwnedTempFile>,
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
    let redirs: &[osh_hir::RedirId] = match unit.stmt(stmt_id).map(|(s, _)| s) {
        Some(Stmt::Simple(sc)) => &sc.redirs,
        _ => &[],
    };
    ctx.vm
        .push_proc_sub_scope_for_redirs(ctx.state, unit, redirs);
    let res = exec_simple_cmd_inner(ctx, unit, stmt_id);
    let (psubs, temps) = ctx.vm.pop_proc_sub_scope(ctx.state);
    match res {
        Ok(SimpleOutcome::PushFunctionCall {
            entry,
            args,
            mut saved_redirs,
            mut temp_files,
            has_temp_env,
        }) => {
            saved_redirs.extend_proc_subs(psubs);
            temp_files.extend(temps);
            Ok(SimpleOutcome::PushFunctionCall {
                entry,
                args,
                saved_redirs,
                temp_files,
                has_temp_env,
            })
        }
        other => {
            if !psubs.is_empty() || !temps.is_empty() {
                ctx.vm
                    .cleanup_proc_subs(ctx.state, ctx.world, (psubs, temps));
            }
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
    let direct_exec = std::mem::take(&mut ctx.vm.direct_exec_in_child);

    if cmd.args.is_empty() && cmd.redirs.is_empty() {
        ctx.vm.cmd_subst_ran = false;
        if crate::vm::assign::try_exec_simple_arith_assign(ctx, unit, &cmd.assigns)? {
            if !ctx.vm.cmd_subst_ran {
                ctx.state.last_status = ExitStatus::SUCCESS;
            }
            return Ok(SimpleOutcome::Done(ctx.state.last_status));
        }
        if apply_assignments(ctx, unit, &cmd.assigns, false)? == AssignOutcome::AbortCommand {
            ctx.state.last_status = ExitStatus::FAILURE;
            if ctx.state.policy.dialect == DialectId::Bash {
                return Err(VmError::Aborted(ExitStatus::FAILURE));
            }
            return Ok(SimpleOutcome::Done(ExitStatus::FAILURE));
        }
        crate::vm::xtrace::end_assigns(ctx, &cmd.assigns);
        if !ctx.vm.cmd_subst_ran {
            ctx.state.last_status = ExitStatus::SUCCESS;
        }
        return Ok(SimpleOutcome::Done(ctx.state.last_status));
    }

    // 1. Expand argv words left-to-right (precommand modifiers, `GLOB_ASSIGN`, `CSH_NULL_GLOB`).
    let dialect = ctx.state.policy.dialect;
    let first_is_non_dash_literal =
        cmd.args
            .first()
            .and_then(|&w| unit.word(w))
            .is_some_and(|(we, _)| {
                matches!(
                    we.parts.as_slice(),
                    [osh_hir::WordPart::Literal { bytes, .. }] if bytes.as_bytes() != b"-"
                )
            });
    let dash_active = !first_is_non_dash_literal
        && crate::vm::assign::special::is_unshadowed_dash_precommand(ctx.state);
    let mut login_dash = dash_active && cmd.args.first().is_some_and(|&w| unit.arg_is(w, b"-"));
    let expand_slice = if login_dash {
        &cmd.args[1..]
    } else {
        cmd.args.as_slice()
    };
    let kw_mode = dialect == DialectId::Bash && ctx.state.extra_option("keyword", false);
    let mut kw_words: Vec<osh_hir::WordId> = Vec::new();
    let mut argv = std::mem::take(&mut ctx.vm.argv_scratch);
    let expand_res = if kw_mode {
        let mut cmd_words = Vec::with_capacity(expand_slice.len());
        for &wid in expand_slice {
            if crate::vm::step::keyword::is_bash_keyword_assign(unit, wid) {
                kw_words.push(wid);
            } else {
                cmd_words.push(wid);
            }
        }
        expand_command_argv_into(ctx, unit, &cmd_words, &mut argv)
    } else {
        expand_command_argv_into(ctx, unit, expand_slice, &mut argv)
    };
    if let Err(err) = expand_res {
        recycle_argv(ctx.vm, argv);
        return crate::vm::diag::handle_bash_argv_expand_err(ctx.state, ctx.world, err)
            .map(SimpleOutcome::Done);
    }
    if !login_dash && dash_active && argv.first().map(SmallBytes::as_bytes) == Some(b"-") {
        login_dash = true;
        argv.remove(0);
    }

    // 2. Assignment-only or redirection-only command (no argv).
    if argv.is_empty() {
        recycle_argv(ctx.vm, argv);
        ctx.vm.pipe_multio_in = stage_pipe_in;
        ctx.vm.pipe_multio_out = stage_pipe_out;
        let saved = match apply_redirs_unrestored(ctx, unit, &cmd.redirs) {
            Ok(s) => s,
            Err(boxed) => {
                let (err, partial) = *boxed;
                crate::vm::diag::finish_redir_err(
                    ctx.vm,
                    ctx.state,
                    ctx.world,
                    unit,
                    &cmd.redirs,
                    err,
                    partial,
                )?;
                ctx.state.last_status = ExitStatus::FAILURE;
                return Ok(SimpleOutcome::Done(ExitStatus::FAILURE));
            }
        };
        let assign_res = if kw_words.is_empty() {
            apply_assignments(ctx, unit, &cmd.assigns, false)
        } else if crate::vm::step::keyword::apply_command_and_keyword_assigns(
            ctx,
            unit,
            &cmd.assigns,
            &kw_words,
            false,
        )? {
            Ok(AssignOutcome::Ok)
        } else {
            Ok(AssignOutcome::AbortCommand)
        };
        if matches!(assign_res, Ok(AssignOutcome::Ok)) {
            crate::vm::xtrace::end_assigns(ctx, &cmd.assigns);
        }
        let restore_res = saved.restore(ctx.state, ctx.world);
        let outcome = assign_res?;
        restore_res?;
        if outcome == AssignOutcome::AbortCommand {
            ctx.state.last_status = ExitStatus::FAILURE;
            if ctx.state.policy.dialect == DialectId::Bash {
                return Err(VmError::Aborted(ExitStatus::FAILURE));
            }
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
    ctx.state
        .scopes
        .set_global_underscore(sym_underscore, last_arg, &ctx.state.policy);

    let is_posix_special = (ctx.builtins.is_special_builtin(argv[0].as_bytes(), dialect)
        || argv[0].as_bytes() == b"times")
        && (dialect == DialectId::Posix
            || ctx.state.hot_opt(osh_state::HotOptions::POSIX_BUILTINS)
            || (dialect == DialectId::Bash && ctx.state.extra_option("posix", false)));
    let outlive_assigns =
        is_posix_special || crate::vm::step::keyword::bash_assigns_outlive(&argv, dialect);
    let cmd_sym = (!is_posix_special)
        .then(|| ctx.state.interner.lookup(argv[0].as_bytes()))
        .flatten();
    let mut func_target: Option<osh_core::Symbol> =
        cmd_sym.filter(|sym| ctx.state.functions.contains(*sym));

    // 2b. Lazy `$fpath` autoload dispatch (`autoload -Uz`).
    if func_target.is_none()
        && let Some(sym) = cmd_sym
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
                    let name = String::from_utf8_lossy(cmd_name.as_bytes());
                    let text = format!("{name}: function definition file not found");
                    write_diag_stderr(ctx.state, ctx.world, None, text.as_bytes());
                }
                ctx.state.last_status = ExitStatus::FAILURE;
                return Ok(SimpleOutcome::Done(ExitStatus::FAILURE));
            }
        }
    }

    // 3. Trace the command, evaluate its assignments and apply its redirections.
    ctx.vm.pipe_multio_in = stage_pipe_in;
    ctx.vm.pipe_multio_out = stage_pipe_out;
    let traced = !std::mem::take(&mut ctx.state.suppress_next_xtrace)
        && crate::vm::xtrace::is_xtrace_active(ctx.state);
    let assigns_first =
        dialect != DialectId::Zsh && (!cmd.assigns.is_empty() || !kw_words.is_empty());
    let keep_pushed = !outlive_assigns
        && kw_words.is_empty()
        && !traced
        && (!assigns_first || cmd.redirs.is_empty());
    let mut has_env = false;
    let mut env = None;
    if assigns_first {
        if kw_words.is_empty() {
            match eval_prefix_assigns(ctx, unit, &cmd.assigns, outlive_assigns, keep_pushed)? {
                PrefixEnv::Aborted => return Ok(SimpleOutcome::Done(ExitStatus::FAILURE)),
                PrefixEnv::KeptPushed => has_env = true,
                PrefixEnv::Detached(frame) => env = Some(frame),
                PrefixEnv::None => {}
            }
        } else if !crate::vm::step::keyword::apply_command_and_keyword_assigns(
            ctx,
            unit,
            &cmd.assigns,
            &kw_words,
            !outlive_assigns,
        )? {
            ctx.state.last_status = ExitStatus::FAILURE;
            return Ok(SimpleOutcome::Done(ExitStatus::FAILURE));
        } else if !outlive_assigns {
            has_env = true;
        }
    }
    if traced && (assigns_first || cmd.assigns.is_empty()) {
        crate::vm::xtrace::emit_argv(ctx.state, ctx.world, ctx.host, &argv);
    }
    let saved_redirs = if cmd.redirs.is_empty() && !stage_pipe_in && !stage_pipe_out {
        SavedFdFrame::default()
    } else {
        match apply_redirs_unrestored(ctx, unit, &cmd.redirs) {
            Ok(s) => s,
            Err(boxed) => {
                let (err, partial) = *boxed;
                let res = crate::vm::diag::finish_redir_err(
                    ctx.vm,
                    ctx.state,
                    ctx.world,
                    unit,
                    &cmd.redirs,
                    err,
                    partial,
                );
                pop_temp_env(ctx, has_env);
                res?;
                ctx.state.last_status = ExitStatus::FAILURE;
                if is_posix_special
                    && !ctx.state.interactive
                    && !ctx.state.hot_opt(osh_state::HotOptions::CONTINUE_ON_ERROR)
                {
                    return Err(VmError::Exit(ExitStatus::FAILURE));
                }
                return Ok(SimpleOutcome::Done(ExitStatus::FAILURE));
            }
        }
    };
    if !cmd.assigns.is_empty() && !assigns_first {
        // The trace goes where stderr went before the redirections.
        let outer_sink = trace_outside_redirs(ctx.state, &saved_redirs);
        let applied = eval_prefix_assigns(ctx, unit, &cmd.assigns, is_posix_special, keep_pushed);
        if traced && !matches!(applied, Ok(PrefixEnv::Aborted) | Err(_)) {
            crate::vm::xtrace::emit_argv(ctx.state, ctx.world, ctx.host, &argv);
        }
        ctx.state.xtrace_fd = outer_sink;
        match applied {
            Ok(PrefixEnv::KeptPushed) => has_env = true,
            Ok(PrefixEnv::Detached(frame)) => env = Some(frame),
            Ok(PrefixEnv::None) => {}
            Ok(PrefixEnv::Aborted) => {
                let _ = saved_redirs.restore(ctx.state, ctx.world);
                return Ok(SimpleOutcome::Done(ExitStatus::FAILURE));
            }
            Err(err) => {
                let _ = saved_redirs.restore(ctx.state, ctx.world);
                return Err(err);
            }
        }
    }
    if let Some(frame) = env {
        ctx.state.scopes.push_frame(*frame);
        has_env = true;
    }
    let target = CommandTarget {
        function: func_target,
        login_dash,
        has_env,
        direct_exec,
    };
    let outcome = dispatch_command(ctx, unit, cmd, &mut argv, target, saved_redirs);
    recycle_argv(ctx.vm, argv);
    pop_temp_env(
        ctx,
        has_env && !matches!(outcome, Ok(SimpleOutcome::PushFunctionCall { .. })),
    );
    outcome
}

#[inline]
fn recycle_argv(vm: &mut crate::vm::ShellVm, mut argv: Vec<SmallBytes>) {
    argv.clear();
    if argv.capacity() <= 32 {
        vm.argv_scratch = argv;
    }
}

/// Outcome of evaluating prefix assignments before a command.
enum PrefixEnv {
    None,
    KeptPushed,
    Detached(Box<ScopeFrame>),
    Aborted,
}

#[inline]
fn pop_temp_env<W: OsWorld, B: BuiltinDispatcher<W>>(ctx: &mut ExecCtx<'_, W, B>, active: bool) {
    if active && let Some(frame) = ctx.state.scopes.pop_frame() {
        ctx.state.scopes.recycle_frame(frame);
    }
}

/// Evaluates prefix assignments. When `keep_pushed` is true (no tracing/reordering hazard),
/// leaves the recycled `TempEnv` frame directly on `ctx.state.scopes` to skip pop+repush.
#[inline(never)]
fn eval_prefix_assigns<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    assigns: &[osh_hir::Assignment],
    outlive_command: bool,
    keep_pushed: bool,
) -> Result<PrefixEnv, VmError> {
    if !outlive_command {
        if keep_pushed && let Some(env_res) = try_eval_simple_temp_env(ctx, unit, assigns) {
            return Ok(env_res);
        }
        let frame = ctx.state.scopes.take_recycled_frame(ScopeKind::TempEnv);
        ctx.state.scopes.push_frame(frame);
    }
    let outcome = apply_assignments(ctx, unit, assigns, !outlive_command);
    if !outlive_command && keep_pushed && matches!(outcome, Ok(AssignOutcome::Ok)) {
        return Ok(PrefixEnv::KeptPushed);
    }
    let frame = if outlive_command {
        None
    } else {
        ctx.state.scopes.pop_frame()
    };
    match outcome {
        Ok(AssignOutcome::Ok) => {
            Ok(frame.map_or(PrefixEnv::None, |f| PrefixEnv::Detached(Box::new(f))))
        }
        Ok(_) => {
            if let Some(f) = frame {
                ctx.state.scopes.recycle_frame(f);
            }
            ctx.state.last_status = ExitStatus::FAILURE;
            Ok(PrefixEnv::Aborted)
        }
        Err(err) => {
            if let Some(f) = frame {
                ctx.state.scopes.recycle_frame(f);
            }
            Err(err)
        }
    }
}

fn try_eval_simple_temp_env<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    assigns: &[osh_hir::Assignment],
) -> Option<PrefixEnv> {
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
        .then_some(PrefixEnv::KeptPushed)
}

/// Sends the trace to the stderr from before `redirs`. Returns where it went until now.
fn trace_outside_redirs(
    state: &mut osh_state::ShellState,
    redirs: &SavedFdFrame,
) -> osh_state::TraceSink {
    let outer = state.xtrace_fd.clone();
    if matches!(outer, osh_state::TraceSink::CurrentStderr)
        && let Some(sink) = redirs.trace_sink_for(Fd::STDERR)
    {
        state.xtrace_fd = sink;
    }
    outer
}

struct CommandTarget {
    /// The function with the name of the command.
    function: Option<osh_core::Symbol>,
    login_dash: bool,
    /// Whether the variables of the command are on top of the scope stack.
    has_env: bool,
    /// Whether this simple command may replace a background child process via `execve`.
    direct_exec: bool,
}

/// Runs a function, a builtin or a program whose redirections are in place.
fn dispatch_command<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    cmd: &osh_hir::SimpleCmd,
    argv: &mut Vec<SmallBytes>,
    target: CommandTarget,
    saved_redirs: SavedFdFrame,
) -> Result<SimpleOutcome, VmError> {
    let dialect = ctx.state.policy.dialect;
    // 4. Shell function dispatch -> native Whole-Function JIT when hot, else heap CallFrame.
    if let Some(func_sym) = target.function
        && let Some(entry) = ctx.state.functions.get(func_sym).cloned()
    {
        let clean = cmd.assigns.is_empty() && saved_redirs.is_empty();
        if let Some(st) = crate::osr::try_fast_func_dispatch(ctx, &entry, &argv[1..], clean)? {
            return Ok(SimpleOutcome::Done(st));
        }
        let mut call_args = std::mem::take(argv);
        call_args.remove(0);
        return Ok(SimpleOutcome::PushFunctionCall {
            entry,
            args: call_args,
            saved_redirs: Box::new(saved_redirs),
            temp_files: Vec::new(),
            has_temp_env: target.has_env,
        });
    }

    // 5. Module builtin autoload check & builtin dispatch.
    match try_autoload_module_feature(ctx, ModuleFeatureKind::Builtin, argv[0].as_bytes()) {
        Ok(ModAutoloadOutcome::Failed) => {
            let _ = saved_redirs.restore(ctx.state, ctx.world);
            ctx.state.last_status = ExitStatus::FAILURE;
            return Err(VmError::Exit(ExitStatus::FAILURE));
        }
        Err(err) => {
            let _ = saved_redirs.restore(ctx.state, ctx.world);
            return Err(err);
        }
        Ok(_) => {}
    }
    let decl_resword_active = is_zsh_decl_builtin(argv[0].as_bytes())
        && !ctx.state.disabled_reswords.contains(argv[0].as_bytes());
    let (is_builtin, direct_handler) =
        match ctx.builtins.resolve_builtin(argv[0].as_bytes(), dialect) {
            crate::traits::BuiltinLookup::Found(h) => (true, Some(h)),
            crate::traits::BuiltinLookup::NotFound => (false, None),
            crate::traits::BuiltinLookup::Fallback => {
                (ctx.builtins.is_builtin(argv[0].as_bytes(), dialect), None)
            }
        };
    if is_builtin
        && ctx.state.modules.is_builtin_enabled(argv[0].as_bytes())
        && (decl_resword_active || !ctx.state.disabled_builtins.contains(argv[0].as_bytes()))
    {
        let run_res = {
            let cmd_name = argv[0].as_bytes();
            let prev_closed_stdout = ctx.state.cmd_closed_stdout;
            ctx.state.cmd_closed_stdout = cmd.redirs.iter().any(|&rid| {
                unit.redir(rid).is_some_and(|(r, _)| {
                    matches!(
                        r.fd,
                        osh_hir::RedirFd::Default | osh_hir::RedirFd::Explicit(Fd::STDOUT)
                    ) && matches!(r.kind, osh_hir::RedirKind::Close)
                })
            });
            let prev_xtrace_fd =
                (!saved_redirs.is_empty()).then(|| trace_outside_redirs(ctx.state, &saved_redirs));
            let pushed_source_trace = matches!(cmd_name, b"." | b"source");
            if pushed_source_trace {
                crate::vm::sticky::push_call_site(ctx.state, None);
            }
            let res = match direct_handler {
                Some(handler) => handler(&argv[1..], ctx.state, ctx.world, ctx.host),
                None => {
                    ctx.builtins
                        .run_builtin(cmd_name, &argv[1..], ctx.state, ctx.world, ctx.host)
                }
            };
            let res = match res {
                Err(VmError::Exit(st))
                    if matches!(cmd_name, b"continue" | b"break") && ctx.state.in_function() =>
                {
                    Err(VmError::Control(crate::error::ControlFlow::Return(st)))
                }
                other => other,
            };
            if pushed_source_trace {
                ctx.state.call_trace.pop();
            }
            if let Some(prev_fd) = prev_xtrace_fd {
                ctx.state.xtrace_fd = prev_fd;
            }
            ctx.state.cmd_closed_stdout = prev_closed_stdout;
            let decl_word = cmd_name == b"autoload" && res.as_ref().is_ok_and(|st| st.is_success());
            if decl_word && let Some(ref sticky) = ctx.state.active_sticky {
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
            res
        };
        if builtin_may_mutate_export_flags(argv) {
            ctx.state.scopes.invalidate_env_cache();
        }
        let restore_res = if saved_redirs.is_empty() {
            Ok(())
        } else {
            saved_redirs.restore(ctx.state, ctx.world)
        };
        let status = run_res?;
        restore_res?;
        ctx.state.last_status = status;
        return Ok(SimpleOutcome::Done(status));
    }

    // 6. Bash jobspec command (`%1`, `%%`, etc.) -> dispatch to `fg`.
    if dialect == DialectId::Bash && argv[0].as_bytes().starts_with(b"%") {
        return Ok(SimpleOutcome::Done(
            crate::vm::step::keyword::exec_bash_jobspec(ctx, &argv[0], saved_redirs)?,
        ));
    }

    // 7. External command dispatch via cached PATH lookup + `OsWorld::spawn_external`.
    let no_pending_sub_cleanup = ctx.vm.proc_sub_scopes.last().is_none_or(Vec::is_empty)
        && ctx.vm.temp_file_scopes.last().is_none_or(Vec::is_empty);
    ctx.vm.direct_exec_in_child = target.direct_exec && no_pending_sub_cleanup;
    let spawn_res = spawn_external_command(ctx, argv, target.login_dash);
    ctx.vm.direct_exec_in_child = false;
    let restore_res = saved_redirs.restore(ctx.state, ctx.world);
    let status = spawn_res?;
    restore_res?;
    ctx.state.last_status = status;
    Ok(SimpleOutcome::Done(status))
}
