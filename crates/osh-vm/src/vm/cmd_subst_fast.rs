//! Zero-fork fast paths for command substitution:
//! - `$(< file)` direct in-process file read without fork or pipe.
//! - Pure read-only builtins (`:`, `true`, `false`, `echo`, `print`, `printf`, `pwd`,
//!   `whence`/`type`/`which`, `command -v`/`-V`) captured in-process via a CLOEXEC pipe.
//! - Direct `posix_spawn` for simple external commands with optional scalar env overrides,
//!   `< file`, `2> file`, and `2>&1` redirections without an intermediate `fork_subshell()`.

use osh_core::{ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_hir::{
    AssignRhs, AssignTarget, HirUnit, OpenMode, ParamOp, Redir, RedirFd, RedirKind, SimpleCmd,
    Stmt, StmtId, Subscript, WordId, WordPart, ZshModifier, ZshParamFlag,
};
use osh_sys::{FdAction, OpenFlags, OsWorld, SignalSet, SpawnSpec};

use crate::error::VmError;
use crate::expand::{expand_word_fields, expand_word_scalar};
use crate::redir::SavedFdFrame;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::exec::resolve_command_path;
use crate::vm::pipeline::{read_all_fd, strip_trailing_newlines, wait_for_exit_status};
use crate::vm::pipeline_fast::try_exec_pipeline_capture_posix_spawn;

/// Upper bound on total expanded argument bytes for in-process builtin pipe capture so output
/// stays far below the 64 KiB OS pipe buffer and can never deadlock on a single thread.
pub(super) const MAX_INPROC_BUILTIN_ARG_BYTES: usize = 8192;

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
        Stmt::Simple(sc) => {
            for (idx, &wid) in sc.args.iter().enumerate() {
                let Some((word, _)) = unit.word(wid) else {
                    continue;
                };
                if word.parts.len() == 1
                    && let WordPart::Literal {
                        bytes,
                        quoted: false,
                    } = &word.parts[0]
                    && let Some(sym) = state.interner.lookup(bytes.as_bytes())
                {
                    if idx == 0 && state.aliases.get_normal(sym).is_some() {
                        return true;
                    }
                    if state.aliases.get_global(sym).is_some() {
                        return true;
                    }
                }
            }
            false
        }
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

    if simple.args.is_empty() {
        return Ok(None);
    }

    // Validate all argument words and optional inline scalar env assignments are pure.
    for &w in &simple.args {
        if !word_is_pure_no_side_effect(unit, w) {
            return Ok(None);
        }
    }
    for assign in &simple.assigns {
        if assign.append {
            return Ok(None);
        }
        let AssignTarget::Var(_) = assign.target else {
            return Ok(None);
        };
        let AssignRhs::Scalar(wid) = assign.rhs else {
            return Ok(None);
        };
        if !word_is_pure_no_side_effect(unit, wid) {
            return Ok(None);
        }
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

    let (rfd, wfd) = ctx.world.pipe_cloexec()?;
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

    let base_envp = ctx
        .state
        .scopes
        .export_env_pairs_cached(&ctx.state.interner);
    let custom_envp = if simple.assigns.is_empty() {
        None
    } else {
        let mut merged = base_envp.to_vec();
        for assign in &simple.assigns {
            let AssignTarget::Var(sym) = assign.target else {
                continue;
            };
            let AssignRhs::Scalar(wid) = assign.rhs else {
                continue;
            };
            let val = expand_word_scalar(ctx, unit, wid)?;
            let name = ctx.state.interner.resolve_small(sym);
            let mut entry = Vec::with_capacity(name.as_bytes().len() + 1 + val.as_bytes().len());
            entry.extend_from_slice(name.as_bytes());
            entry.push(b'=');
            entry.extend_from_slice(val.as_bytes());
            let Ok(nfb) = NulFreeBytes::new(entry) else {
                let _ = ctx.world.close_fd(rfd);
                let _ = ctx.world.close_fd(wfd);
                return Ok(None);
            };
            let prefix_len = name.as_bytes().len() + 1;
            if let Some(slot) = merged
                .iter_mut()
                .find(|e| e.as_bytes().starts_with(&nfb.as_bytes()[..prefix_len]))
            {
                *slot = nfb;
            } else {
                merged.push(nfb);
            }
        }
        Some(merged)
    };
    let envp_slice: &[NulFreeBytes] = custom_envp.as_deref().unwrap_or(&base_envp);

    let spec = SpawnSpec {
        program,
        argv: c_argv,
        envp: Vec::new(),
        cwd: None,
        fd_actions,
        pgid: None,
        reset_signals: SignalSet::EMPTY,
    };

    match ctx.world.spawn_external_with_envp(&spec, envp_slice) {
        Ok(pid) => {
            let _ = ctx.world.close_fd(wfd);
            let raw = read_all_fd(ctx.world, rfd);
            let _ = ctx.world.close_fd(rfd);
            let st = wait_for_exit_status(ctx.world, pid);
            ctx.state.last_status = st;
            Ok(Some(strip_trailing_newlines(raw)))
        }
        Err(_) => {
            let _ = ctx.world.close_fd(rfd);
            let _ = ctx.world.close_fd(wfd);
            Ok(None)
        }
    }
}

struct FastRedirs {
    stdin_open: Option<(NulFreeBytes, OpenFlags)>,
    stderr_actions: Vec<FdAction>,
}

fn parse_fast_redirs<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    redirs: &[osh_hir::RedirId],
) -> Result<Option<FastRedirs>, VmError> {
    let mut stdin_open: Option<(NulFreeBytes, OpenFlags)> = None;
    let mut stderr_actions: Vec<FdAction> = Vec::new();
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
                if !word_is_pure_no_side_effect(unit, *target) {
                    return Ok(None);
                }
                let path_sb = expand_word_scalar(ctx, unit, *target)?;
                let Ok(nfb) = NulFreeBytes::new(path_sb.as_bytes()) else {
                    return Ok(None);
                };
                let mut flags = OpenFlags::READ_ONLY;
                flags.cloexec = false;
                stdin_open = Some((nfb, flags));
            }
            (RedirFd::Explicit(Fd::STDERR), RedirKind::File { mode, target }) => {
                let mut flags = match mode {
                    OpenMode::Write => {
                        if ctx.state.policy.noclobber {
                            return Ok(None);
                        }
                        OpenFlags::WRITE_TRUNC
                    }
                    OpenMode::WriteClobber => OpenFlags::WRITE_TRUNC,
                    OpenMode::Append | OpenMode::AppendClobber => OpenFlags::WRITE_APPEND,
                    _ => return Ok(None),
                };
                flags.cloexec = false;
                if !word_is_pure_no_side_effect(unit, *target) {
                    return Ok(None);
                }
                let path_sb = expand_word_scalar(ctx, unit, *target)?;
                let Ok(nfb) = NulFreeBytes::new(path_sb.as_bytes()) else {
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
                if !word_is_pure_no_side_effect(unit, *target) {
                    return Ok(None);
                }
                let tgt = expand_word_scalar(ctx, unit, *target)?;
                if tgt.as_bytes() == b"1" {
                    stderr_actions.push(FdAction::Dup2 {
                        from: Fd::STDOUT,
                        to: Fd::STDERR,
                    });
                } else {
                    return Ok(None);
                }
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
    let mut slice = argv;
    let mut forced_builtin = false;
    if slice[0].as_bytes() == b"builtin" {
        if slice.len() < 2 {
            return Ok(None);
        }
        slice = &slice[1..];
        forced_builtin = true;
    }
    let cmd = slice[0].as_bytes();
    let args = &slice[1..];

    // Respect user function / autoload shadowing unless `builtin` prefix was explicit.
    if !forced_builtin
        && let Some(sym) = ctx.state.interner.lookup(cmd)
        && (ctx.state.functions.contains(sym) || ctx.state.autoloads.contains(sym))
    {
        return Ok(None);
    }
    if ctx.state.disabled_builtins.contains(cmd)
        || !ctx.builtins.is_builtin(cmd, ctx.state.policy.dialect)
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

    let arg_bytes: usize = args.iter().map(|a| a.as_bytes().len()).sum();
    if arg_bytes > MAX_INPROC_BUILTIN_ARG_BYTES {
        return Ok(None);
    }
    if !is_pure_capture_builtin(ctx, cmd, args) {
        return Ok(None);
    }

    let (rfd, wfd) = ctx.world.pipe_cloexec()?;
    let mut saved = SavedFdFrame::new();
    if let Err(err) = saved.save_fd(ctx.world, Fd::STDOUT) {
        let _ = ctx.world.close_fd(rfd);
        let _ = ctx.world.close_fd(wfd);
        return Err(err);
    }
    if let Err(err) = ctx.world.dup2(wfd, Fd::STDOUT) {
        let _ = saved.restore(ctx.world);
        let _ = ctx.world.close_fd(rfd);
        let _ = ctx.world.close_fd(wfd);
        return Err(VmError::Sys(err));
    }
    let _ = ctx.world.close_fd(wfd);

    if !redirs.stderr_actions.is_empty() {
        if let Err(err) = saved.save_fd(ctx.world, Fd::STDERR) {
            let _ = saved.restore(ctx.world);
            let _ = ctx.world.close_fd(rfd);
            return Err(err);
        }
        for action in &redirs.stderr_actions {
            match action {
                FdAction::Open {
                    fd,
                    path,
                    flags,
                    mode,
                } => {
                    let Ok(opened) = ctx.world.open_fd(path, *flags, *mode) else {
                        let _ = saved.restore(ctx.world);
                        let _ = ctx.world.close_fd(rfd);
                        return Ok(None);
                    };
                    let dup_res = ctx.world.dup2(opened, *fd);
                    let _ = ctx.world.close_fd(opened);
                    if dup_res.is_err() {
                        let _ = saved.restore(ctx.world);
                        let _ = ctx.world.close_fd(rfd);
                        return Ok(None);
                    }
                }
                FdAction::Dup2 { from, to } => {
                    if ctx.world.dup2(*from, *to).is_err() {
                        let _ = saved.restore(ctx.world);
                        let _ = ctx.world.close_fd(rfd);
                        return Ok(None);
                    }
                }
                _ => {
                    let _ = saved.restore(ctx.world);
                    let _ = ctx.world.close_fd(rfd);
                    return Ok(None);
                }
            }
        }
    }

    let res = ctx
        .builtins
        .run_builtin(cmd, args, ctx.state, ctx.world, ctx.host);
    let _ = saved.restore(ctx.world);
    let raw = read_all_fd(ctx.world, rfd);
    let _ = ctx.world.close_fd(rfd);

    let status = match res {
        Ok(st) => st,
        Err(
            VmError::Exit(st)
            | VmError::Control(
                crate::error::ControlFlow::Exit(st) | crate::error::ControlFlow::Return(st),
            ),
        ) => st,
        Err(err) => return Err(err),
    };
    ctx.state.last_status = status;
    Ok(Some(strip_trailing_newlines(raw)))
}

fn is_pure_capture_builtin<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    cmd: &[u8],
    args: &[SmallBytes],
) -> bool {
    match cmd {
        b"echo" | b"pwd" => true,
        b"print" => {
            let mut prompt_expand = false;
            let mut idx = 0usize;
            while idx < args.len() {
                let b = args[idx].as_bytes();
                if b == b"--" || b == b"-" {
                    idx += 1;
                    break;
                }
                if !b.starts_with(b"-") || b.len() < 2 {
                    break;
                }
                for &flag in &b[1..] {
                    match flag {
                        // Flags that mutate shell state, write other FDs, or format unbounded tables.
                        b'u' | b'p' | b's' | b'S' | b'z' | b'v' | b'f' => return false,
                        b'P' => prompt_expand = true,
                        _ => {}
                    }
                }
                idx += 1;
            }
            if prompt_expand && ctx.state.get_zsh_option("prompt_subst").unwrap_or(false) {
                // Allow `print -P '%D{%s}'` safely even under PROMPT_SUBST when no `$` or `` ` `` appears.
                for arg in &args[idx..] {
                    let ab = arg.as_bytes();
                    if ab.contains(&b'$') || ab.contains(&b'`') {
                        return false;
                    }
                }
            }
            true
        }
        b"printf" => {
            if args
                .iter()
                .any(|a| a.as_bytes() == b"-v" || a.as_bytes().starts_with(b"-v"))
            {
                return false;
            }
            // Reject dynamic `*` widths or multi-digit widths (>= 100) that could exceed 64 KiB pipe capacity.
            let fmt = match args.first().map(SmallBytes::as_bytes) {
                Some(b"--") => args.get(1).map(SmallBytes::as_bytes),
                other => other,
            };
            if let Some(fmt_bytes) = fmt {
                let mut digits = 0usize;
                for &b in fmt_bytes {
                    if b == b'*' {
                        return false;
                    }
                    if b.is_ascii_digit() {
                        digits += 1;
                        if digits >= 3 {
                            return false;
                        }
                    } else {
                        digits = 0;
                    }
                }
            }
            true
        }
        b"whence" | b"type" | b"which" => {
            for a in args {
                let b = a.as_bytes();
                if b == b"--" {
                    break;
                }
                if !b.starts_with(b"-") {
                    break;
                }
                // `-f` / `-m` can dump large function bodies that could exceed 64 KiB pipe buffer.
                if b[1..].iter().any(|&f| matches!(f, b'f' | b'm')) {
                    return false;
                }
            }
            true
        }
        b"command" => matches!(args.first().map(SmallBytes::as_bytes), Some(b"-v" | b"-V")),
        _ => false,
    }
}

fn try_read_file_subst<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    redir: &Redir,
) -> Result<Option<SmallBytes>, VmError> {
    if !matches!(redir.fd, RedirFd::Default | RedirFd::Explicit(Fd::STDIN)) {
        return Ok(None);
    }
    let RedirKind::File {
        mode: OpenMode::Read,
        target,
    } = redir.kind
    else {
        return Ok(None);
    };
    if !word_is_pure_no_side_effect(unit, target) {
        return Ok(None);
    }
    let path_sb = expand_word_scalar(ctx, unit, target)?;
    let Ok(nfb) = NulFreeBytes::new(path_sb.as_bytes()) else {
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
            } if stages.len() == 1 => {
                id = stages[0];
            }
            _ => return None,
        }
    }
    None
}

pub(super) fn word_is_pure_no_side_effect(unit: &HirUnit, word_id: WordId) -> bool {
    let Some((word, _)) = unit.word(word_id) else {
        return false;
    };
    word.parts
        .iter()
        .all(|part| part_is_pure_no_side_effect(unit, part))
}

fn modifier_is_pure(unit: &HirUnit, modifier: &ZshModifier) -> bool {
    match modifier {
        ZshModifier::Head
        | ZshModifier::HeadCount(_)
        | ZshModifier::Tail
        | ZshModifier::TailCount(_)
        | ZshModifier::Root
        | ZshModifier::Extension
        | ZshModifier::Absolute
        | ZshModifier::Realpath
        | ZshModifier::Physical
        | ZshModifier::Upper
        | ZshModifier::Lower
        | ZshModifier::Quote
        | ZshModifier::Unquote => true,
        ZshModifier::Repeat { inner, .. } => modifier_is_pure(unit, inner),
        ZshModifier::Substitute {
            pattern,
            replacement,
            ..
        } => {
            word_is_pure_no_side_effect(unit, *pattern)
                && word_is_pure_no_side_effect(unit, *replacement)
        }
    }
}

fn part_is_pure_no_side_effect(unit: &HirUnit, part: &WordPart) -> bool {
    match part {
        WordPart::Literal { .. } | WordPart::Tilde(_) | WordPart::Glob(_) => true,
        WordPart::DoubleQuoted(inner) => inner.iter().all(|p| part_is_pure_no_side_effect(unit, p)),
        WordPart::Param(p) => {
            match &p.subscript {
                None | Some(Subscript::At | Subscript::Star) => {}
                Some(Subscript::Key(w)) if word_is_pure_no_side_effect(unit, *w) => {}
                _ => return false,
            }
            if p.zsh_flags
                .iter()
                .any(|f| matches!(f, ZshParamFlag::EvalParam | ZshParamFlag::Raw(_)))
            {
                return false;
            }
            if !p.modifiers.iter().all(|m| modifier_is_pure(unit, m)) {
                return false;
            }
            match &p.op {
                ParamOp::None | ParamOp::Length | ParamOp::Keys { .. } => true,
                ParamOp::Default { word, .. }
                | ParamOp::Alternate { word, .. }
                | ParamOp::Trim { pattern: word, .. } => word_is_pure_no_side_effect(unit, *word),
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

/// Resolves an already-expanded external command `argv` into `(program, c_argv)`.
pub(super) fn resolve_external_stage<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    argv: &[SmallBytes],
) -> Option<(NulFreeBytes, Vec<NulFreeBytes>)> {
    let mut slice = argv;
    let mut bypass_fn_builtin = false;
    if slice.first()?.as_bytes() == b"command" {
        let rest = &slice[1..];
        let rest = match rest.first()?.as_bytes() {
            b"--" => &rest[1..],
            first if first.starts_with(b"-") => return None,
            _ => rest,
        };
        if rest.is_empty() {
            return None;
        }
        slice = rest;
        bypass_fn_builtin = true;
    }

    let cmd = slice[0].as_bytes();
    if cmd.is_empty() || is_shell_prefix_or_special(cmd) {
        return None;
    }
    if !bypass_fn_builtin {
        let shadowed =
            ctx.state.interner.lookup(cmd).is_some_and(|s| {
                ctx.state.functions.contains(s) || ctx.state.autoloads.contains(s)
            });
        if shadowed
            || (!ctx.state.disabled_builtins.contains(cmd)
                && ctx.builtins.is_builtin(cmd, ctx.state.policy.dialect))
        {
            return None;
        }
    }

    let program = if cmd.contains(&b'/') {
        let nfb = NulFreeBytes::new(cmd).ok()?;
        match ctx.world.stat(&nfb) {
            Ok(meta) if !meta.is_dir && (meta.mode & 0o111) != 0 => nfb,
            _ => return None,
        }
    } else {
        resolve_command_path(ctx, cmd)?
    };

    let mut c_argv = Vec::with_capacity(slice.len());
    for arg in slice {
        let b = arg.as_bytes();
        let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
        c_argv.push(NulFreeBytes::new(&b[..end]).ok()?);
    }
    Some((program, c_argv))
}

fn is_shell_prefix_or_special(cmd: &[u8]) -> bool {
    matches!(
        cmd,
        b"builtin" | b"noglob" | b"nocorrect" | b"exec" | b"eval" | b"source" | b"." | b"-"
    )
}
