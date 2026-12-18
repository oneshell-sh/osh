//! Zero-fork fast paths for command substitution:
//! - `$(< file)` direct in-process file read without fork or pipe.
//! - Pure read-only builtins (`:`, `true`, `false`, `echo`, `print`, `printf`, `pwd`,
//!   `whence`/`type`/`which`, `command -v`/`-V`, `zstat`/`stat`) captured in-process via a pipe.
//! - Direct `posix_spawn` for simple external commands with optional scalar env overrides,
//!   `< file`, `2> file`, and `2>&1` redirections without an intermediate `fork_subshell()`.

use osh_core::{ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_hir::{
    AssignRhs, AssignTarget, HirUnit, OpenMode, ParamOp, Redir, RedirFd, RedirKind, SimpleCmd,
    Stmt, StmtId, Subscript, WordId, WordPart, ZshModifier, ZshParamFlag,
};
use osh_sys::{FdAction, OpenFlags, OsWorld};

use crate::error::VmError;
use crate::expand::{expand_word_fields, expand_word_scalar};
use crate::redir::SavedFdFrame;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::assign::special::is_unshadowed_builtin_cmd;
use crate::vm::exec::{build_external_spawn_spec, is_safe_print_inproc, pipe_above_stdio};
use crate::vm::pipeline::{read_all_fd, strip_trailing_newlines, wait_for_exit_status};
use crate::vm::pipeline_fast::{resolve_external_stage, try_exec_pipeline_capture_posix_spawn};

/// Upper bound on worst-case output bytes for in-process builtin pipe capture so writes
/// always fit inside any POSIX/BSD/Linux OS pipe buffer without deadlocking on one thread.
pub(super) const MAX_INPROC_BUILTIN_ARG_BYTES: usize = 4096;

/// Returns `true` when `body` contains a literal command or global-alias word matching a live
/// entry in `state.aliases`, so `$(...)` re-parses with runtime aliases (`C01 #36`, `C04 #26`, `D06 #33`).
pub(super) fn cmd_subst_needs_alias_reparse(
    unit: &HirUnit,
    body: StmtId,
    state: &osh_state::ShellState,
) -> bool {
    if state.aliases.is_empty() || state.syntax.alias_mode == osh_core::AliasMode::Disabled {
        return false;
    }
    stmt_matches_live_alias(unit, body, state)
}

fn stmt_matches_live_alias(unit: &HirUnit, stmt_id: StmtId, state: &osh_state::ShellState) -> bool {
    let Some((stmt, _)) = unit.stmt(stmt_id) else {
        return false;
    };
    match stmt {
        Stmt::Simple(sc) => sc.args.iter().enumerate().any(|(idx, &wid)| {
            unit.word(wid).is_some_and(|(w, _)| {
                matches!(w.parts.as_slice(), [WordPart::Literal { bytes, quoted: false }]
                if state.interner.lookup(bytes.as_bytes()).is_some_and(|sym| {
                    (idx == 0 && state.aliases.get_normal(sym).is_some())
                        || state.aliases.get_global(sym).is_some()
                }))
            })
        }),
        Stmt::List { first, second, .. } => {
            stmt_matches_live_alias(unit, *first, state)
                || stmt_matches_live_alias(unit, *second, state)
        }
        Stmt::Pipeline { stages, .. } => stages
            .iter()
            .any(|&s| stmt_matches_live_alias(unit, s, state)),
        Stmt::Subshell { body, .. } | Stmt::Block { body, .. } => {
            stmt_matches_live_alias(unit, *body, state)
        }
        _ => false,
    }
}

/// Attempts to execute a `$(...)` body without calling `fork_subshell()`.
///
/// Returns `Ok(Some(output))` when handled directly, or `Ok(None)` to fall back to the
/// general forked subshell path.
pub(super) fn try_exec_cmd_subst_fast<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    body: StmtId,
) -> Result<Option<SmallBytes>, VmError> {
    let saved_depth = ctx.state.subshell_depth;
    ctx.state.subshell_depth = saved_depth.saturating_add(1);
    let res = try_exec_cmd_subst_fast_inner(ctx, unit, body);
    ctx.state.subshell_depth = saved_depth;
    res
}

fn try_exec_cmd_subst_fast_inner<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    body: StmtId,
) -> Result<Option<SmallBytes>, VmError> {
    if let Some((
        Stmt::Pipeline {
            stages,
            pipe_stderr,
            negated: false,
            timed: false,
        },
        _,
    )) = unit.stmt(body)
        && stages.len() >= 2
    {
        return try_exec_pipeline_capture_posix_spawn(ctx, unit, stages, pipe_stderr);
    }
    let Some(simple) = unwrap_simple_cmd(unit, body) else {
        return Ok(None);
    };

    // Fast Path A: Zsh `$(< file)` direct file read without fork or pipe.
    if simple.assigns.is_empty() && simple.args.is_empty() && simple.redirs.len() == 1 {
        let Some((redir, _)) = unit.redir(simple.redirs[0]) else {
            return Ok(None);
        };
        return try_read_file_subst(ctx, unit, redir);
    }

    if simple.args.is_empty()
        || !simple
            .args
            .iter()
            .all(|&w| word_is_pure_no_side_effect(unit, w))
        || !simple.assigns.iter().all(|a| {
            !a.append
                && matches!(a.target, AssignTarget::Var(_))
                && matches!(a.rhs, AssignRhs::Scalar(w) if word_is_pure_no_side_effect(unit, w))
        })
    {
        return Ok(None);
    }

    let Some(parsed_redirs) = parse_fast_redirs(ctx, unit, &simple.redirs)? else {
        return Ok(None);
    };
    let mut argv: Vec<SmallBytes> = Vec::with_capacity(simple.args.len());
    for &w in &simple.args {
        let Ok(fields) = expand_word_fields(ctx, unit, w) else {
            return Ok(None);
        };
        argv.extend(fields);
    }
    if argv.is_empty() {
        return Ok(None);
    }

    // Fast Path C: pure read-only builtins captured in-process without fork().
    if simple.assigns.is_empty()
        && parsed_redirs.stdin_open.is_none()
        && let Some(out) = try_exec_pure_builtin_subst(ctx, &argv, &parsed_redirs)?
    {
        return Ok(Some(out));
    }

    // Fast Path B: direct `posix_spawn` for pure external commands.
    let Some((program, c_argv)) = resolve_external_stage(ctx, &argv) else {
        return Ok(None);
    };
    // Expand inline env assignments BEFORE opening any pipe so errors (e.g. `nounset`) never leak FDs.
    let base_envp = ctx
        .state
        .scopes
        .export_env_pairs_cached(&ctx.state.interner);
    let custom_envp = if simple.assigns.is_empty() {
        None
    } else {
        match build_custom_envp(ctx, unit, &simple.assigns, &base_envp)? {
            Some(merged) => Some(merged),
            None => return Ok(None),
        }
    };
    let envp_slice: &[NulFreeBytes] = custom_envp.as_deref().unwrap_or(&base_envp);
    if crate::vm::unwind::needs_zsh_argv0_strip(ctx.state, envp_slice) {
        return Ok(None);
    }

    let (rfd, wfd) = pipe_above_stdio(ctx.world)?;
    let mut fd_actions = Vec::with_capacity(parsed_redirs.stderr_actions.len() + 4);
    if let Some((path, flags)) = parsed_redirs.stdin_open {
        fd_actions.push(FdAction::Open {
            fd: Fd::STDIN,
            path,
            flags,
            mode: 0,
        });
    }
    // Redirect stdout to the capture pipe BEFORE applying `2>&1` so `2>&1` targets the pipe.
    fd_actions.push(FdAction::Dup2 {
        from: wfd,
        to: Fd::STDOUT,
    });
    fd_actions.extend(parsed_redirs.stderr_actions);
    fd_actions.push(FdAction::Close(rfd));
    fd_actions.push(FdAction::Close(wfd));

    let spec = build_external_spawn_spec(ctx.state, program, c_argv, Vec::new(), fd_actions, None);
    match ctx.world.spawn_external_with_envp(&spec, envp_slice) {
        Ok(pid) => {
            let _ = ctx.world.close_fd(wfd);
            let raw = read_all_fd(ctx.world, rfd);
            let _ = ctx.world.close_fd(rfd);
            ctx.state.last_status = wait_for_exit_status(ctx.world, pid);
            Ok(Some(strip_trailing_newlines(raw)))
        }
        Err(_) => {
            let _ = ctx.world.close_fd(rfd);
            let _ = ctx.world.close_fd(wfd);
            Ok(None)
        }
    }
}

fn build_custom_envp<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    assigns: &[osh_hir::Assignment],
    base_envp: &[NulFreeBytes],
) -> Result<Option<Vec<NulFreeBytes>>, VmError> {
    let mut merged = base_envp.to_vec();
    for assign in assigns {
        let (AssignTarget::Var(sym), AssignRhs::Scalar(wid)) = (&assign.target, &assign.rhs) else {
            continue;
        };
        let val = expand_word_scalar(ctx, unit, *wid)?;
        let name = ctx.state.interner.resolve_small(*sym);
        let mut entry = Vec::with_capacity(name.as_bytes().len() + 1 + val.as_bytes().len());
        entry.extend_from_slice(name.as_bytes());
        entry.push(b'=');
        entry.extend_from_slice(val.as_bytes());
        let Ok(nfb) = NulFreeBytes::new(entry) else {
            return Ok(None);
        };
        let prefix = &nfb.as_bytes()[..name.as_bytes().len() + 1];
        if let Some(slot) = merged.iter_mut().find(|e| e.as_bytes().starts_with(prefix)) {
            *slot = nfb;
        } else {
            merged.push(nfb);
        }
    }
    Ok(Some(merged))
}

struct FastRedirs {
    stdin_open: Option<(NulFreeBytes, OpenFlags)>,
    stderr_actions: Vec<FdAction>,
}

fn expand_pure_path<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    target: WordId,
) -> Result<Option<NulFreeBytes>, VmError> {
    if !word_is_pure_no_side_effect(unit, target) {
        return Ok(None);
    }
    let path_sb = expand_word_scalar(ctx, unit, target)?;
    Ok(NulFreeBytes::new(path_sb.as_bytes()).ok())
}

fn parse_fast_redirs<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    redirs: &[osh_hir::RedirId],
) -> Result<Option<FastRedirs>, VmError> {
    let mut stdin_open = None;
    let mut stderr_actions = Vec::new();
    for &rid in redirs {
        let Some((redir, _)) = unit.redir(rid) else {
            return Ok(None);
        };
        match (redir.fd, &redir.kind) {
            (
                RedirFd::Default | RedirFd::Explicit(Fd::STDIN),
                RedirKind::File {
                    mode: OpenMode::Read,
                    target,
                },
            ) => {
                let Some(nfb) = expand_pure_path(ctx, unit, *target)? else {
                    return Ok(None);
                };
                let mut flags = OpenFlags::READ_ONLY;
                flags.cloexec = false;
                stdin_open = Some((nfb, flags));
            }
            (RedirFd::Explicit(Fd::STDERR), RedirKind::File { mode, target }) => {
                let mut flags = match mode {
                    OpenMode::Write if !ctx.state.policy.noclobber => OpenFlags::WRITE_TRUNC,
                    OpenMode::WriteClobber => OpenFlags::WRITE_TRUNC,
                    OpenMode::Append | OpenMode::AppendClobber => OpenFlags::WRITE_APPEND,
                    _ => return Ok(None),
                };
                flags.cloexec = false;
                let Some(nfb) = expand_pure_path(ctx, unit, *target)? else {
                    return Ok(None);
                };
                stderr_actions.push(FdAction::Open {
                    fd: Fd::STDERR,
                    path: nfb,
                    flags,
                    mode: 0o666,
                });
            }
            (
                RedirFd::Explicit(Fd::STDERR),
                RedirKind::Dup {
                    target,
                    move_fd: false,
                },
            ) => {
                if !word_is_pure_no_side_effect(unit, *target)
                    || expand_word_scalar(ctx, unit, *target)?.as_bytes() != b"1"
                {
                    return Ok(None);
                }
                stderr_actions.push(FdAction::Dup2 {
                    from: Fd::STDOUT,
                    to: Fd::STDERR,
                });
            }
            _ => return Ok(None),
        }
    }
    Ok(Some(FastRedirs {
        stdin_open,
        stderr_actions,
    }))
}

fn try_exec_pure_builtin_subst<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    argv: &[SmallBytes],
    redirs: &FastRedirs,
) -> Result<Option<SmallBytes>, VmError> {
    let (slice, forced_builtin) = if argv[0].as_bytes() == b"builtin" {
        if argv.len() < 2 || !is_unshadowed_builtin_cmd(ctx.state) {
            return Ok(None);
        }
        (&argv[1..], true)
    } else {
        (argv, false)
    };
    let (cmd, args) = (slice[0].as_bytes(), &slice[1..]);

    // Respect user function / autoload shadowing unless `builtin` prefix was explicit.
    let shadowed =
        !forced_builtin
            && ctx.state.interner.lookup(cmd).is_some_and(|s| {
                ctx.state.functions.contains(s) || ctx.state.autoloads.contains(s)
            });
    if shadowed
        || ctx.state.disabled_builtins.contains(cmd)
        || !ctx.builtins.is_builtin(cmd, ctx.state.policy.dialect)
        || !ctx.state.modules.is_builtin_enabled(cmd)
    {
        return Ok(None);
    }

    // Zero-syscall fast path for `:` / `true` / `false`.
    if redirs.stderr_actions.is_empty() && matches!(cmd, b":" | b"true" | b"false") {
        ctx.state.last_status = if cmd == b"false" {
            ExitStatus::FAILURE
        } else {
            ExitStatus::SUCCESS
        };
        return Ok(Some(SmallBytes::empty()));
    }

    let est_bytes: usize = args
        .iter()
        .map(|a| a.as_bytes().len())
        .sum::<usize>()
        .saturating_add(args.len());
    if est_bytes > MAX_INPROC_BUILTIN_ARG_BYTES
        || !is_pure_capture_builtin(ctx, cmd, args, !redirs.stderr_actions.is_empty())
    {
        return Ok(None);
    }

    let (rfd, wfd) = pipe_above_stdio(ctx.world)?;
    let mut saved = SavedFdFrame::new();
    let setup = saved
        .save_fd(ctx.state, ctx.world, Fd::STDOUT)
        .and_then(|()| ctx.world.dup2(wfd, Fd::STDOUT).map_err(VmError::Sys))
        .and_then(|()| {
            if redirs.stderr_actions.is_empty() {
                Ok(true)
            } else {
                saved.save_fd(ctx.state, ctx.world, Fd::STDERR)?;
                Ok(apply_inproc_stderr_actions(
                    ctx.world,
                    &redirs.stderr_actions,
                ))
            }
        });
    let _ = ctx.world.close_fd(wfd);
    if !matches!(setup, Ok(true)) {
        let _ = saved.restore(ctx.state, ctx.world);
        let _ = ctx.world.close_fd(rfd);
        return setup.map(|_| None);
    }

    let res = ctx
        .builtins
        .run_builtin(cmd, args, ctx.state, ctx.world, ctx.host);
    let _ = saved.restore(ctx.state, ctx.world);
    let raw = read_all_fd(ctx.world, rfd);
    let _ = ctx.world.close_fd(rfd);

    ctx.state.last_status = match res {
        Ok(st) => st,
        Err(
            VmError::Exit(st)
            | VmError::Aborted(st)
            | VmError::Control(
                crate::error::ControlFlow::Exit(st) | crate::error::ControlFlow::Return(st),
            ),
        ) => st,
        Err(err) => return Err(err),
    };
    Ok(Some(strip_trailing_newlines(raw)))
}

fn apply_inproc_stderr_actions<W: OsWorld>(world: &mut W, actions: &[FdAction]) -> bool {
    for action in actions {
        match action {
            FdAction::Open {
                fd,
                path,
                flags,
                mode,
            } => {
                let Ok(opened) = world.open_fd(path, *flags, *mode) else {
                    return false;
                };
                if opened != *fd {
                    let ok = world.dup2(opened, *fd).is_ok();
                    let _ = world.close_fd(opened);
                    if !ok {
                        return false;
                    }
                }
            }
            FdAction::Dup2 { from, to } if world.dup2(*from, *to).is_ok() => {}
            _ => return false,
        }
    }
    true
}

fn is_pure_capture_builtin<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    cmd: &[u8],
    args: &[SmallBytes],
    merge_stderr: bool,
) -> bool {
    if merge_stderr && !matches!(cmd, b"echo" | b"print") {
        return false;
    }
    match cmd {
        b"echo" => true,
        b"pwd" => ctx
            .world
            .getcwd()
            .is_ok_and(|p| p.as_bytes().len() <= MAX_INPROC_BUILTIN_ARG_BYTES),
        b"print" => is_safe_print_inproc(args),
        b"printf" => is_safe_printf_inproc(args),
        b"whence" | b"type" | b"which" => {
            lookup_args_bounded(ctx.state, args)
                && args
                    .iter()
                    .take_while(|a| a.as_bytes() != b"--" && a.as_bytes().starts_with(b"-"))
                    .all(|a| !a.as_bytes()[1..].iter().any(|&f| matches!(f, b'f' | b'm')))
        }
        b"zstat" | b"stat" => is_safe_zstat_inproc(args),
        b"command" => {
            matches!(args.first().map(SmallBytes::as_bytes), Some(b"-v" | b"-V"))
                && lookup_args_bounded(ctx.state, &args[1..])
        }
        _ => false,
    }
}

fn is_safe_zstat_inproc(args: &[SmallBytes]) -> bool {
    if args.len() > 8 {
        return false;
    }
    let mut i = 0usize;
    while let Some(arg) = args.get(i) {
        let b = arg.as_bytes();
        if !b.starts_with(b"+") {
            if b == b"--" || b.len() < 2 || b[0] != b'-' {
                break;
            }
            for (ci, &f) in b[1..].iter().enumerate() {
                if matches!(f, b'A' | b'H') {
                    return false;
                }
                if f == b'F' {
                    let fmt_len = if ci + 2 < b.len() {
                        b.len() - (ci + 2)
                    } else {
                        i += 1;
                        args.get(i).map_or(usize::MAX, |a| a.as_bytes().len())
                    };
                    if fmt_len > 32 {
                        return false;
                    }
                    break;
                }
            }
        }
        i += 1;
    }
    true
}

fn lookup_args_bounded(state: &osh_state::ShellState, args: &[SmallBytes]) -> bool {
    args.len() <= 16
        && args.iter().all(|a| {
            let b = a.as_bytes();
            b.starts_with(b"-")
                || state.interner.lookup(b).is_none_or(|sym| {
                    state
                        .aliases
                        .get_normal(sym)
                        .or_else(|| state.aliases.get_global(sym))
                        .is_none_or(|v| v.as_bytes().len() <= 256)
                })
        })
}

fn take_printf_num(fmt: &[u8], i: &mut usize) -> Option<usize> {
    if fmt.get(*i) == Some(&b'*') {
        return None;
    }
    let mut val = 0usize;
    while let Some(&b) = fmt.get(*i).filter(|b| b.is_ascii_digit()) {
        val = val.checked_mul(10)?.checked_add(usize::from(b - b'0'))?;
        if val > MAX_INPROC_BUILTIN_ARG_BYTES {
            return None;
        }
        *i += 1;
    }
    Some(val)
}

fn scan_printf_spec(fmt: &[u8], i: &mut usize, max_arg: usize) -> Option<(usize, bool)> {
    let skip_while = |i: &mut usize, pred: fn(u8) -> bool| {
        while fmt.get(*i).is_some_and(|&b| pred(b)) {
            *i += 1;
        }
    };
    let pos_start = *i;
    skip_while(i, |b| b.is_ascii_digit());
    let has_pos = if *i > pos_start && fmt.get(*i) == Some(&b'$') {
        if fmt[pos_start..*i].iter().all(|&d| d == b'0') {
            return None;
        }
        *i += 1;
        true
    } else {
        *i = pos_start;
        false
    };
    skip_while(i, |b| matches!(b, b'-' | b'+' | b' ' | b'#' | b'0' | b'\''));
    let width = take_printf_num(fmt, i)?;
    let prec = if fmt.get(*i) == Some(&b'.') {
        *i += 1;
        take_printf_num(fmt, i)?
    } else {
        0
    };
    skip_while(i, |b| matches!(b, b'l' | b'h' | b'z' | b'j' | b't'));
    let &conv = fmt.get(*i)?;
    *i += 1;
    // Strict allowlist of pure output conversions; rejects `%n` and unknown directives.
    let bound = match conv {
        b's' | b'b' => width.max(max_arg),
        b'q' => width.max(max_arg.saturating_mul(6)),
        b'c' => width.max(1),
        b'd' | b'i' | b'u' | b'o' | b'x' | b'X' => width.max(prec.saturating_add(2)).max(24),
        b'f' | b'F' | b'e' | b'E' | b'g' | b'G' | b'a' | b'A' => {
            width.max(prec.saturating_add(320))
        }
        _ => return None,
    };
    Some((bound, has_pos))
}

fn is_safe_printf_inproc(args: &[SmallBytes]) -> bool {
    let idx = match args.first().map(SmallBytes::as_bytes) {
        Some(b"--") => 1,
        Some(a) if a.starts_with(b"-v") => return false,
        Some(_) => 0,
        None => return false,
    };
    let Some(fmt) = args.get(idx).map(SmallBytes::as_bytes) else {
        return false;
    };
    let val_args = &args[idx + 1..];
    let max_arg = val_args
        .iter()
        .map(|a| a.as_bytes().len())
        .max()
        .unwrap_or(0);
    let (mut i, mut lit, mut specs, mut spec_sum, mut has_pos) = (0, 0usize, 0usize, 0usize, false);
    while i < fmt.len() {
        match fmt[i] {
            b'\\' => {
                i += if i + 1 < fmt.len() { 2 } else { 1 };
                lit = lit.saturating_add(2);
            }
            b'%' => {
                i += 1;
                if fmt.get(i) == Some(&b'%') {
                    i += 1;
                    lit = lit.saturating_add(1);
                    continue;
                }
                let Some((bound, pos)) = scan_printf_spec(fmt, &mut i, max_arg) else {
                    return false;
                };
                has_pos |= pos;
                specs += 1;
                spec_sum = spec_sum.saturating_add(bound);
            }
            _ => {
                i += 1;
                lit = lit.saturating_add(1);
            }
        }
    }
    let passes = if specs == 0 || val_args.is_empty() {
        1
    } else if has_pos {
        val_args.len()
    } else {
        val_args.len().div_ceil(specs)
    };
    let per_pass = lit.saturating_add(spec_sum);
    passes.saturating_mul(per_pass) <= MAX_INPROC_BUILTIN_ARG_BYTES
}

fn try_read_file_subst<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    redir: &Redir,
) -> Result<Option<SmallBytes>, VmError> {
    let (
        RedirFd::Default | RedirFd::Explicit(Fd::STDIN),
        RedirKind::File {
            mode: OpenMode::Read,
            target,
        },
    ) = (redir.fd, &redir.kind)
    else {
        return Ok(None);
    };
    let Some(nfb) = expand_pure_path(ctx, unit, *target)? else {
        return Ok(None);
    };
    let Ok(fd) = ctx.world.open_fd(&nfb, OpenFlags::READ_ONLY, 0) else {
        return Ok(None);
    };
    let raw = read_all_fd(ctx.world, fd);
    let _ = ctx.world.close_fd(fd);
    ctx.state.last_status = ExitStatus::SUCCESS;
    Ok(Some(strip_trailing_newlines(raw)))
}

fn unwrap_simple_cmd(unit: &HirUnit, mut id: StmtId) -> Option<&SimpleCmd> {
    for _ in 0..8 {
        match &unit.stmt(id)?.0 {
            Stmt::Simple(simple) => return Some(simple),
            Stmt::Pipeline {
                stages,
                negated: false,
                timed: false,
                ..
            } if stages.len() == 1 => id = stages[0],
            _ => return None,
        }
    }
    None
}

pub(super) fn word_is_pure_no_side_effect(unit: &HirUnit, word_id: WordId) -> bool {
    unit.word(word_id).is_some_and(|(w, _)| {
        w.parts
            .iter()
            .all(|part| part_is_pure_no_side_effect(unit, part))
    })
}

fn modifier_is_pure(unit: &HirUnit, modifier: &ZshModifier) -> bool {
    match modifier {
        ZshModifier::Repeat { inner, .. } | ZshModifier::WordApply { inner, .. } => {
            modifier_is_pure(unit, inner)
        }
        ZshModifier::Substitute {
            pattern,
            replacement,
            ..
        } => {
            word_is_pure_no_side_effect(unit, *pattern)
                && word_is_pure_no_side_effect(unit, *replacement)
        }
        _ => true,
    }
}

fn part_is_pure_no_side_effect(unit: &HirUnit, part: &WordPart) -> bool {
    match part {
        WordPart::Literal { .. } | WordPart::Tilde(_) | WordPart::Glob(_) => true,
        WordPart::DoubleQuoted(inner) => inner.iter().all(|p| part_is_pure_no_side_effect(unit, p)),
        WordPart::Param(p) => {
            let sub_ok = match &p.subscript {
                None | Some(Subscript::At | Subscript::Star) => true,
                Some(Subscript::Key(w)) => word_is_pure_no_side_effect(unit, *w),
                _ => false,
            };
            sub_ok
                && !p
                    .zsh_flags
                    .iter()
                    .any(|f| matches!(f, ZshParamFlag::EvalParam | ZshParamFlag::Raw(_)))
                && p.modifiers.iter().all(|m| modifier_is_pure(unit, m))
                && match &p.op {
                    ParamOp::None | ParamOp::Length | ParamOp::Keys { .. } => true,
                    ParamOp::Default { word, .. }
                    | ParamOp::Alternate { word, .. }
                    | ParamOp::Trim { pattern: word, .. } => {
                        word_is_pure_no_side_effect(unit, *word)
                    }
                    ParamOp::Replace {
                        pattern,
                        replacement,
                        ..
                    } => {
                        word_is_pure_no_side_effect(unit, *pattern)
                            && word_is_pure_no_side_effect(unit, *replacement)
                    }
                    _ => false,
                }
        }
        _ => false,
    }
}
