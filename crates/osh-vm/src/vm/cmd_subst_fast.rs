//! Zero-fork fast paths for command substitution (`$(< file)` and direct `posix_spawn`
//! of simple external commands without an intermediate `fork_subshell()`).

use osh_core::{ExitStatus, Fd, NulFreeBytes, SmallBytes};
use osh_hir::{
    HirUnit, OpenMode, ParamOp, Redir, RedirFd, RedirKind, SimpleCmd, Stmt, StmtId, WordId,
    WordPart, ZshModifier, ZshParamFlag,
};
use osh_sys::{FdAction, OpenFlags, OsWorld, SignalSet, SpawnSpec};

use crate::error::VmError;
use crate::expand::{expand_word_fields, expand_word_scalar};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::exec::resolve_command_path;
use crate::vm::pipeline::{read_all_fd, strip_trailing_newlines, wait_for_exit_status};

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
    let Some(simple) = unwrap_simple_cmd(unit, body) else {
        return Ok(None);
    };
    if !simple.assigns.is_empty() {
        return Ok(None);
    }

    // Fast Path A: Zsh `$(< file)` direct file read without fork or pipe.
    if simple.args.is_empty() && simple.redirs.len() == 1 {
        let Some((redir, _)) = unit.redir(simple.redirs[0]) else {
            return Ok(None);
        };
        return try_read_file_subst(ctx, unit, redir);
    }

    // Fast Path B: direct `posix_spawn` for pure external `$(cmd args... [2>/dev/null])`.
    if simple.args.is_empty() {
        return Ok(None);
    }
    for &w in &simple.args {
        if !word_is_pure_no_side_effect(unit, w) {
            return Ok(None);
        }
    }

    let mut stderr_actions: Vec<FdAction> = Vec::new();
    for &rid in &simple.redirs {
        let Some((redir, _)) = unit.redir(rid) else {
            return Ok(None);
        };
        if redir.fd != RedirFd::Explicit(Fd::STDERR) {
            return Ok(None);
        }
        let RedirKind::File { mode, target } = redir.kind else {
            return Ok(None);
        };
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
        if !word_is_pure_no_side_effect(unit, target) {
            return Ok(None);
        }
        let path_sb = expand_word_scalar(ctx, unit, target)?;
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

    let mut slice = argv.as_slice();
    let mut bypass_fn_builtin = false;
    if slice[0].as_bytes() == b"command" {
        let rest = &slice[1..];
        if rest.is_empty() {
            return Ok(None);
        }
        let rest = if rest[0].as_bytes() == b"--" {
            &rest[1..]
        } else if rest[0].as_bytes().starts_with(b"-") {
            return Ok(None);
        } else {
            rest
        };
        if rest.is_empty() {
            return Ok(None);
        }
        slice = rest;
        bypass_fn_builtin = true;
    }

    let cmd = slice[0].as_bytes();
    if cmd.is_empty() || is_shell_prefix_or_special(cmd) {
        return Ok(None);
    }
    if !bypass_fn_builtin {
        if let Some(sym) = ctx.state.interner.lookup(cmd)
            && (ctx.state.functions.contains(sym) || ctx.state.autoloads.contains(sym))
        {
            return Ok(None);
        }
        if !ctx.state.disabled_builtins.contains(cmd)
            && ctx.builtins.is_builtin(cmd, ctx.state.policy.dialect)
        {
            return Ok(None);
        }
    }

    let program = if cmd.contains(&b'/') {
        let Ok(nfb) = NulFreeBytes::new(cmd) else {
            return Ok(None);
        };
        match ctx.world.stat(&nfb) {
            Ok(meta) if !meta.is_dir && (meta.mode & 0o111) != 0 => nfb,
            _ => return Ok(None),
        }
    } else if let Some(found) = resolve_command_path(ctx, cmd) {
        found
    } else {
        return Ok(None);
    };

    let mut c_argv = Vec::with_capacity(slice.len());
    for arg in slice {
        let bytes = arg.as_bytes();
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        let Ok(nfb) = NulFreeBytes::new(&bytes[..end]) else {
            return Ok(None);
        };
        c_argv.push(nfb);
    }

    let (rfd, wfd) = ctx.world.pipe_cloexec()?;
    let mut fd_actions = Vec::with_capacity(stderr_actions.len() + 3);
    fd_actions.extend(stderr_actions);
    fd_actions.push(FdAction::Dup2 {
        from: wfd,
        to: Fd::STDOUT,
    });
    fd_actions.push(FdAction::Close(rfd));
    fd_actions.push(FdAction::Close(wfd));

    let envp = ctx
        .state
        .scopes
        .export_env_pairs_cached(&ctx.state.interner);
    let spec = SpawnSpec {
        program,
        argv: c_argv,
        envp: Vec::new(),
        cwd: None,
        fd_actions,
        pgid: None,
        reset_signals: SignalSet::EMPTY,
    };

    match ctx.world.spawn_external_with_envp(&spec, &envp) {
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
            if p.subscript.is_some() {
                return false;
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
                ParamOp::None | ParamOp::Length => true,
                ParamOp::Default { word, .. }
                | ParamOp::Alternate { word, .. }
                | ParamOp::Trim { pattern: word, .. } => word_is_pure_no_side_effect(unit, *word),
                _ => false,
            }
        }
        _ => false,
    }
}

pub(super) fn is_shell_prefix_or_special(cmd: &[u8]) -> bool {
    matches!(
        cmd,
        b"builtin" | b"noglob" | b"nocorrect" | b"exec" | b"eval" | b"source" | b"." | b"-"
    )
}
