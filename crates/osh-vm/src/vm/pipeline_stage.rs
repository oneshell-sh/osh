//! Stage preparation, pipe-set management, and external command resolution for zero-fork
//! `posix_spawn` pipelines.

use osh_core::{Fd, NulFreeBytes, SmallBytes};
use osh_hir::{HirUnit, OpenMode, RedirFd, RedirKind, Stmt, StmtId};
use osh_state::OptId;
use osh_sys::{FdAction, OpenFlags, OsWorld};

use crate::error::VmError;
use crate::expand::{expand_word_fields, expand_word_scalar};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::exec::resolve_command_path;
use crate::vm::inproc::{
    BuiltinEffect, MAX_INPROC_BUILTIN_ARG_BYTES, classify_builtin, resolve_builtin,
};
use crate::vm::word_is_pure_in_subshell;

pub(super) struct PreparedStage {
    pub(super) program: NulFreeBytes,
    pub(super) argv: Vec<NulFreeBytes>,
    pub(super) fd_actions: Vec<FdAction>,
    pub(super) last_arg: SmallBytes,
}

#[derive(Clone, Copy)]
pub(super) struct PipeLayout<'a> {
    pub(super) stage_count: usize,
    pub(super) pipe_stderr: &'a [bool],
    pub(super) pipes: &'a [(Fd, Fd)],
}

pub(super) struct InProcProducer {
    pub(super) cmd: SmallBytes,
    pub(super) args: Vec<SmallBytes>,
}

pub(super) enum Stage0Plan {
    External(PreparedStage),
    InProc(InProcProducer),
}

pub(super) struct PipeSet(pub(super) Vec<(Option<Fd>, Option<Fd>)>);

impl PipeSet {
    pub(super) fn open<W: OsWorld>(
        world: &mut W,
        obs: Option<&crate::vm::trace::PipeObserver>,
        n: usize,
    ) -> Result<Self, VmError> {
        let mut set = Self(Vec::with_capacity(n));
        for _ in 0..n {
            match crate::vm::fd_ops::pipe_above_stdio_observed(world, obs) {
                Ok((r, w)) => set.0.push((Some(r), Some(w))),
                Err(err) => {
                    set.close_all(world);
                    return Err(err);
                }
            }
        }
        Ok(set)
    }

    pub(super) fn from_raw(pipes: &[(Fd, Fd)]) -> Self {
        Self(pipes.iter().map(|&(r, w)| (Some(r), Some(w))).collect())
    }

    pub(super) fn pairs(&self) -> Vec<(Fd, Fd)> {
        self.0.iter().filter_map(|&(r, w)| Some((r?, w?))).collect()
    }

    pub(super) fn take_end(&mut self, idx: usize, write: bool) -> Option<Fd> {
        let (r, w) = self.0.get_mut(idx)?;
        if write { w.take() } else { r.take() }
    }

    pub(super) fn close_end<W: OsWorld>(&mut self, world: &mut W, idx: usize, write: bool) {
        if let Some(fd) = self.take_end(idx, write) {
            let _ = world.close_fd(fd);
        }
    }

    pub(super) fn close_all<W: OsWorld>(&mut self, world: &mut W) {
        for (r, w) in &mut self.0 {
            for fd in [r.take(), w.take()].into_iter().flatten() {
                let _ = world.close_fd(fd);
            }
        }
    }
}

/// Matches a pure bounded stage-0 builtin producer whose entire worst-case stdout fits inside
/// the OS pipe buffer without deadlocking on one thread.
fn try_match_inproc_producer<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    argv: &[SmallBytes],
) -> Option<InProcProducer> {
    let resolved = resolve_builtin(ctx.state, ctx.builtins, argv)?;
    match classify_builtin(
        ctx.state,
        ctx.world,
        resolved.name.as_bytes(),
        resolved.args,
    ) {
        BuiltinEffect::ReadOnly {
            max_output_bytes: Some(n),
        } if n <= MAX_INPROC_BUILTIN_ARG_BYTES => Some(InProcProducer {
            cmd: resolved.name.clone(),
            args: resolved.args.to_vec(),
        }),
        _ => None,
    }
}

fn expand_pure_simple_stage<'a, W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &'a HirUnit,
    stage_id: StmtId,
) -> Option<(&'a osh_hir::SimpleCmd, Vec<SmallBytes>)> {
    let (Stmt::Simple(simple), _) = unit.stmt(stage_id)? else {
        return None;
    };
    if !simple.assigns.is_empty()
        || simple.args.is_empty()
        || !simple
            .args
            .iter()
            .all(|&w| word_is_pure_in_subshell(unit, w, ctx.state))
    {
        return None;
    }
    let mut argv = Vec::with_capacity(simple.args.len());
    for &w in &simple.args {
        argv.extend(expand_word_fields(ctx, unit, w).ok()?);
    }
    (!argv.is_empty()).then_some((simple, argv))
}

pub(super) fn prepare_stage0<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stage_id: StmtId,
    layout: PipeLayout<'_>,
) -> Option<Stage0Plan> {
    let (simple, argv) = expand_pure_simple_stage(ctx, unit, stage_id)?;
    if simple.redirs.is_empty()
        && let Some(prod) = try_match_inproc_producer(ctx, &argv)
    {
        return Some(Stage0Plan::InProc(prod));
    }
    finish_external_stage(ctx, unit, simple, argv, 0, layout).map(Stage0Plan::External)
}

pub(super) fn prepare_stage<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stage_id: StmtId,
    stage_idx: usize,
    layout: PipeLayout<'_>,
) -> Option<PreparedStage> {
    let (simple, argv) = expand_pure_simple_stage(ctx, unit, stage_id)?;
    finish_external_stage(ctx, unit, simple, argv, stage_idx, layout)
}

fn finish_external_stage<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    simple: &osh_hir::SimpleCmd,
    argv: Vec<SmallBytes>,
    stage_idx: usize,
    layout: PipeLayout<'_>,
) -> Option<PreparedStage> {
    let last_arg = argv.last().cloned().unwrap_or_default();
    let (program, c_argv) = resolve_external_stage(ctx, &argv)?;
    let fd_actions = build_stage_fd_actions(ctx, unit, &simple.redirs, stage_idx, layout)?;
    Some(PreparedStage {
        program,
        argv: c_argv,
        fd_actions,
        last_arg,
    })
}

fn claim_fd(seen_fds: &mut u64, fd: Fd) -> bool {
    let raw = fd.as_raw();
    if !(0..64).contains(&raw) || (*seen_fds & (1u64 << raw)) != 0 {
        return false;
    }
    *seen_fds |= 1u64 << raw;
    true
}

fn expand_pure_nfb<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    word: osh_hir::WordId,
) -> Option<NulFreeBytes> {
    let val = word_is_pure_in_subshell(unit, word, ctx.state)
        .then(|| expand_word_scalar(ctx, unit, word).ok())??;
    NulFreeBytes::new(val.as_bytes()).ok()
}

fn build_stage_fd_actions<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    redirs: &[osh_hir::RedirId],
    stage_idx: usize,
    layout: PipeLayout<'_>,
) -> Option<Vec<FdAction>> {
    let mut actions = Vec::with_capacity(redirs.len() + 3);
    let mut seen_fds = 0u64;

    if stage_idx > 0 {
        actions.push(FdAction::Dup2 {
            from: layout.pipes[stage_idx - 1].0,
            to: Fd::STDIN,
        });
        seen_fds |= 1u64 << Fd::STDIN.as_raw();
    }
    if stage_idx < layout.pipes.len() {
        actions.push(FdAction::Dup2 {
            from: layout.pipes[stage_idx].1,
            to: Fd::STDOUT,
        });
        seen_fds |= 1u64 << Fd::STDOUT.as_raw();
        if stage_idx + 1 < layout.stage_count
            && layout.pipe_stderr.get(stage_idx).copied().unwrap_or(false)
        {
            actions.push(FdAction::Dup2 {
                from: layout.pipes[stage_idx].1,
                to: Fd::STDERR,
            });
            seen_fds |= 1u64 << Fd::STDERR.as_raw();
        }
    }

    for &rid in redirs {
        let (redir, _) = unit.redir(rid)?;
        match &redir.kind {
            RedirKind::File { mode, target } => {
                let dst = match redir.fd {
                    RedirFd::Default => {
                        if matches!(mode, OpenMode::Read | OpenMode::ReadWrite) {
                            Fd::STDIN
                        } else {
                            Fd::STDOUT
                        }
                    }
                    RedirFd::Explicit(fd) => fd,
                    RedirFd::VarAlloc(_) => return None,
                };
                if *mode != OpenMode::Read && ctx.state.core.options.get(OptId::Restricted) {
                    return None;
                }
                if !claim_fd(&mut seen_fds, dst) {
                    return None;
                }
                let mut flags = match mode {
                    OpenMode::Read => OpenFlags::READ_ONLY,
                    OpenMode::Write if !ctx.state.core.options.get(OptId::Clobber) => return None,
                    OpenMode::Write | OpenMode::WriteClobber => OpenFlags::WRITE_TRUNC,
                    OpenMode::Append | OpenMode::AppendClobber => OpenFlags::WRITE_APPEND,
                    OpenMode::ReadWrite => OpenFlags {
                        read: true,
                        write: true,
                        create: true,
                        ..OpenFlags::default()
                    },
                };
                flags.cloexec = false;
                let nfb = expand_pure_nfb(ctx, unit, *target)?;
                if *mode == OpenMode::Read && ctx.world.stat(&nfb).is_err() {
                    return None;
                }
                actions.push(FdAction::Open {
                    fd: dst,
                    path: nfb,
                    flags,
                    mode: 0o666,
                });
            }
            RedirKind::BothOut {
                append,
                clobber,
                target,
            } => {
                let both_mask = (1u64 << Fd::STDOUT.as_raw()) | (1u64 << Fd::STDERR.as_raw());
                if (seen_fds & both_mask) != 0
                    || ctx.state.core.options.get(OptId::Restricted)
                    || (!*clobber && !*append && !ctx.state.core.options.get(OptId::Clobber))
                {
                    return None;
                }
                seen_fds |= both_mask;
                let nfb = expand_pure_nfb(ctx, unit, *target)?;
                let mut flags = if *append {
                    OpenFlags::WRITE_APPEND
                } else {
                    OpenFlags::WRITE_TRUNC
                };
                flags.cloexec = false;
                actions.push(FdAction::Open {
                    fd: Fd::STDOUT,
                    path: nfb,
                    flags,
                    mode: 0o666,
                });
                actions.push(FdAction::Dup2 {
                    from: Fd::STDOUT,
                    to: Fd::STDERR,
                });
            }
            RedirKind::Dup { target, move_fd } => {
                let RedirFd::Explicit(dst) = redir.fd else {
                    return None;
                };
                if !claim_fd(&mut seen_fds, dst) {
                    return None;
                }
                let val = word_is_pure_in_subshell(unit, *target, ctx.state)
                    .then(|| expand_word_scalar(ctx, unit, *target).ok())??;
                if val.as_bytes() == b"-" {
                    actions.push(FdAction::Close(dst));
                } else if let Some(src_num) = std::str::from_utf8(val.as_bytes())
                    .ok()
                    .and_then(|s| s.parse::<i32>().ok())
                    && (0..=2).contains(&src_num)
                    && let Ok(src) = Fd::new(src_num)
                {
                    actions.push(FdAction::Dup2 { from: src, to: dst });
                    if *move_fd && src != dst {
                        actions.push(FdAction::Close(src));
                    }
                } else {
                    return None;
                }
            }
            RedirKind::Close => {
                if let RedirFd::Explicit(dst) = redir.fd
                    && claim_fd(&mut seen_fds, dst)
                {
                    actions.push(FdAction::Close(dst));
                } else {
                    return None;
                }
            }
            RedirKind::HereDoc { .. } | RedirKind::HereString(_) => return None,
        }
    }
    Some(actions)
}

/// Resolves an already-expanded external command `argv` into `(program, c_argv)`.
pub(crate) fn resolve_external_stage<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    argv: &[SmallBytes],
) -> Option<(NulFreeBytes, Vec<NulFreeBytes>)> {
    let (slice, bypass_fn_builtin) = if argv.first()?.as_bytes() == b"command" {
        let rest = match argv.get(1)?.as_bytes() {
            b"--" => &argv[2..],
            first if first.starts_with(b"-") => return None,
            _ => &argv[1..],
        };
        (!rest.is_empty()).then_some((rest, true))?
    } else {
        (argv, false)
    };
    let cmd = slice[0].as_bytes();
    if cmd.is_empty()
        || matches!(
            cmd,
            b"builtin" | b"noglob" | b"nocorrect" | b"exec" | b"eval" | b"source" | b"." | b"-"
        )
    {
        return None;
    }
    if !bypass_fn_builtin {
        let shadowed = ctx.state.core.interner.lookup(cmd).is_some_and(|s| {
            ctx.state.core.functions.contains(s) || ctx.state.session.autoloads.contains(s)
        });
        if shadowed
            || (!ctx.state.core.disabled_builtins.contains(cmd)
                && ctx.builtins.is_builtin(cmd, ctx.state.core.options.dialect)
                && ctx.state.session.modules.is_builtin_enabled(cmd))
        {
            return None;
        }
    }
    let program = if !cmd.contains(&b'/') {
        resolve_command_path(ctx, cmd)?
    } else if ctx.state.core.options.get(OptId::Restricted) {
        return None;
    } else {
        let nfb = NulFreeBytes::new(cmd).ok()?;
        ctx.world
            .stat(&nfb)
            .ok()
            .filter(|m| !m.is_dir && (m.mode & 0o111) != 0)?;
        nfb
    };
    let c_argv = slice
        .iter()
        .map(|arg| {
            let b = arg.as_bytes();
            let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
            NulFreeBytes::new(&b[..end]).ok()
        })
        .collect::<Option<Vec<_>>>()?;
    Some((program, c_argv))
}
