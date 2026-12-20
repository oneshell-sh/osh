//! Zero-fork `posix_spawn` fast path for multi-stage external command pipelines.

use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, Pid, SmallBytes};
use osh_hir::{HirUnit, OpenMode, RedirFd, RedirKind, Stmt, StmtId};
use osh_state::{OptId, TrapTrigger};
use osh_sys::{FdAction, OpenFlags, OsWorld};

use crate::error::VmError;
use crate::expand::{expand_word_fields, expand_word_scalar};
use crate::redir::{SavedFdFrame, is_enosys};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::cmd_subst_fast::{MAX_INPROC_BUILTIN_ARG_BYTES, word_is_pure_no_side_effect};
use crate::vm::exec::{build_external_spawn_spec, is_safe_print_inproc, resolve_command_path};
use crate::vm::pipeline::{
    FgJobControl, read_all_fd, strip_trailing_newlines, wait_for_exit_status,
};

struct PreparedStage {
    program: NulFreeBytes,
    argv: Vec<NulFreeBytes>,
    fd_actions: Vec<FdAction>,
    last_arg: SmallBytes,
}

#[derive(Clone, Copy)]
struct PipeLayout<'a> {
    stage_count: usize,
    pipe_stderr: &'a [bool],
    pipes: &'a [(Fd, Fd)],
}

struct InProcProducer {
    cmd: SmallBytes,
    args: Vec<SmallBytes>,
}

enum Stage0Plan {
    External(PreparedStage),
    InProc(InProcProducer),
}

struct PipeSet(Vec<(Option<Fd>, Option<Fd>)>);

impl PipeSet {
    fn open<W: OsWorld>(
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

    fn pairs(&self) -> Vec<(Fd, Fd)> {
        self.0.iter().filter_map(|&(r, w)| Some((r?, w?))).collect()
    }

    fn close_end<W: OsWorld>(&mut self, world: &mut W, idx: usize, write: bool) {
        if let Some((r, w)) = self.0.get_mut(idx)
            && let Some(fd) = if write { w.take() } else { r.take() }
        {
            let _ = world.close_fd(fd);
        }
    }

    fn close_all<W: OsWorld>(&mut self, world: &mut W) {
        for (r, w) in &mut self.0 {
            for fd in [r.take(), w.take()].into_iter().flatten() {
                let _ = world.close_fd(fd);
            }
        }
    }
}

fn with_subshell_depth<W: OsWorld, B: BuiltinDispatcher<W>, T>(
    ctx: &mut ExecCtx<'_, W, B>,
    inc: bool,
    f: impl FnOnce(&mut ExecCtx<'_, W, B>) -> T,
) -> T {
    let saved = ctx.state.core.subshell_depth;
    if inc {
        ctx.state.core.subshell_depth = saved.saturating_add(1);
    }
    let res = f(ctx);
    ctx.state.core.subshell_depth = saved;
    res
}

fn spawn_prepared_stages<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    stages: Vec<(usize, PreparedStage)>,
    start_idx: usize,
    mut fg: Option<&mut FgJobControl>,
    mut on_stage_pipes: impl FnMut(&mut W, usize),
) -> Option<Vec<Result<Pid, ExitStatus>>> {
    let core = &mut ctx.state.core;
    let envp = core.scopes.export_env_pairs_cached(&core.interner);
    if crate::vm::unwind::needs_zsh_argv0_strip(ctx.state, &envp) {
        return None;
    }
    let mut stage_envp = Vec::new();
    let is_bash = ctx.state.core.options.dialect == DialectId::Bash;
    let mut children = Vec::with_capacity(stages.len());
    for (stage_idx, stage) in stages {
        let pgid = fg.as_deref().map(FgJobControl::next_spawn_pgid);
        let env_slice: &[NulFreeBytes] = if is_bash
            && let Ok(under) = NulFreeBytes::new([b"_=", stage.program.as_bytes()].concat())
        {
            stage_envp.clear();
            stage_envp.extend_from_slice(&envp);
            match stage_envp
                .iter_mut()
                .find(|e| e.as_bytes().starts_with(b"_="))
            {
                Some(slot) => *slot = under,
                None => stage_envp.push(under),
            }
            &stage_envp
        } else {
            &envp
        };
        let spec = build_external_spawn_spec(
            ctx.state,
            stage.program,
            stage.argv,
            Vec::new(),
            stage.fd_actions,
            pgid,
        );
        match ctx.world.spawn_external_with_envp(&spec, env_slice) {
            Ok(pid) => {
                if let Some(job) = fg.as_deref_mut() {
                    job.attach_child(ctx.world, pid, true);
                }
                on_stage_pipes(ctx.world, stage_idx);
                children.push(Ok(pid));
            }
            Err(err) if stage_idx == start_idx && (is_enosys(err) || err.errno() != 0) => {
                return None;
            }
            Err(err) => {
                on_stage_pipes(ctx.world, stage_idx);
                crate::vm::diag::write_diag_stderr(
                    ctx.state,
                    ctx.world,
                    None,
                    err.to_string().as_bytes(),
                );
                children.push(Err(ExitStatus::FAILURE));
            }
        }
    }
    Some(children)
}

/// Attempts to execute a multi-stage external pipeline via `posix_spawn` without `fork()`.
///
/// Returns `Ok(Some(statuses))` when every stage is a pure external command with simple
/// redirections; returns `Ok(None)` without side effects to fall back to `exec_pipeline_forked`.
pub(super) fn try_exec_pipeline_posix_spawn<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stmt_id: StmtId,
    stages: &[StmtId],
    pipe_stderr: &[bool],
    pipes: &[(Fd, Fd)],
) -> Result<Option<Vec<ExitStatus>>, VmError> {
    let n = stages.len();
    if n < 2
        || ctx.vm.pipe_multio_in
        || ctx.vm.pipe_multio_out
        || ctx.state.core.options.get(OptId::Xtrace)
        || ctx.state.core.traps.get(TrapTrigger::Debug).is_some()
        || !pipes.iter().all(|&(r, w)| r.as_raw() > 2 && w.as_raw() > 2)
    {
        return Ok(None);
    }

    let layout = PipeLayout {
        stage_count: n,
        pipe_stderr,
        pipes,
    };
    let mut prepared = Vec::with_capacity(n);
    let lastpipe = ctx.state.core.options.lastpipe();
    for (i, &stage_id) in stages.iter().enumerate() {
        let in_subshell = i + 1 < n || !lastpipe;
        let Some(stage) = with_subshell_depth(ctx, in_subshell, |c| {
            prepare_stage(c, unit, stage_id, i, layout)
        }) else {
            return Ok(None);
        };
        prepared.push((i, stage));
    }

    let last_arg = prepared.last().map(|(_, s)| s.last_arg.clone());
    let mut fg = ctx.vm.enter_fg_job(ctx.state, ctx.world);
    let Some(children) = spawn_prepared_stages(ctx, prepared, 0, fg.as_mut(), |world, i| {
        if i > 0 {
            let _ = world.close_fd(pipes[i - 1].0);
        }
        if i + 1 < n {
            let _ = world.close_fd(pipes[i].1);
        }
    }) else {
        return Ok(None);
    };

    if ctx.state.core.options.lastpipe()
        && let Some(arg) = last_arg
    {
        let sym_underscore = *ctx
            .vm
            .sym_underscore
            .get_or_insert_with(|| ctx.state.intern_str("_"));
        let core = &mut ctx.state.core;
        core.scopes
            .set_global_underscore(sym_underscore, arg, &core.options);
    }

    let statuses = match fg.as_mut() {
        Some(job) => job.wait_children(ctx.state, ctx.world, &children, false, |st| {
            SmallBytes::from(osh_hir::format_zsh_stmt(unit, stmt_id, &st.core.interner))
        }),
        None => children
            .into_iter()
            .map(|entry| match entry {
                Ok(pid) => wait_for_exit_status(ctx.world, pid),
                Err(st) => st,
            })
            .collect(),
    };
    Ok(Some(statuses))
}

/// Executes a multi-stage `$(cmd1 | cmd2 [| ...])` pipeline via `posix_spawn` without `fork()`.
///
/// Accepts either pure external stages `0..n` or a pure in-process stage-0 producer (`echo` or
/// `print` with safe flags and bounded args) feeding external stages `1..n`. Returns `Ok(None)`
/// without side effects or leaked descriptors when any stage requires the forked subshell path.
pub(crate) fn try_exec_pipeline_capture_posix_spawn<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stages: &[StmtId],
    pipe_stderr: &[bool],
) -> Result<Option<SmallBytes>, VmError> {
    let n = stages.len();
    if n < 2
        || ctx.state.core.options.get(OptId::Xtrace)
        || ctx.state.core.traps.get(TrapTrigger::Debug).is_some()
        || ctx.state.core.traps.get(TrapTrigger::Zerr).is_some()
        || !stages.iter().all(|&sid| {
            matches!(
                unit.stmt(sid),
                Some((Stmt::Simple(s), _)) if s.assigns.is_empty() && !s.args.is_empty()
            )
        })
    {
        return Ok(None);
    }

    let mut pipe_set = PipeSet::open(ctx.world, ctx.vm.pipe_observer.as_ref(), n)?;
    let result = exec_pipeline_capture_with_pipes(ctx, unit, stages, pipe_stderr, &mut pipe_set);
    pipe_set.close_all(ctx.world);
    result
}

fn exec_pipeline_capture_with_pipes<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stages: &[StmtId],
    pipe_stderr: &[bool],
    pipe_set: &mut PipeSet,
) -> Result<Option<SmallBytes>, VmError> {
    let n = stages.len();
    let raw_pipes = pipe_set.pairs();
    debug_assert_eq!(raw_pipes.len(), n);
    let layout = PipeLayout {
        stage_count: n,
        pipe_stderr,
        pipes: &raw_pipes,
    };

    let Some(stage0) =
        with_subshell_depth(ctx, true, |c| prepare_stage0(c, unit, stages[0], layout))
    else {
        return Ok(None);
    };
    let (inproc_stage0, mut external_stages) = match stage0 {
        Stage0Plan::External(ext) => {
            let mut list = Vec::with_capacity(n);
            list.push((0usize, ext));
            (None, list)
        }
        Stage0Plan::InProc(prod) => (Some(prod), Vec::with_capacity(n - 1)),
    };
    let start_idx = usize::from(inproc_stage0.is_some());

    let lastpipe = ctx.state.core.options.lastpipe();
    for (i, &stage_id) in stages.iter().enumerate().skip(1) {
        let in_subshell = i + 1 < n || !lastpipe;
        let Some(stage) = with_subshell_depth(ctx, in_subshell, |c| {
            prepare_stage(c, unit, stage_id, i, layout)
        }) else {
            return Ok(None);
        };
        external_stages.push((i, stage));
    }

    // Spawn downstream external stages FIRST so consumers actively drain `pipe_0`'s read end
    // before stage 0 writes in-process; if stage `start_idx` fails to spawn, fall back cleanly.
    let Some(children) =
        spawn_prepared_stages(ctx, external_stages, start_idx, None, |world, i| {
            if i > 0 {
                pipe_set.close_end(world, i - 1, false);
            }
            pipe_set.close_end(world, i, true);
        })
    else {
        return Ok(None);
    };

    let stage0_status = match inproc_stage0 {
        Some(prod) => match with_subshell_depth(ctx, true, |c| {
            run_inproc_stage0(
                c,
                &prod,
                pipe_set,
                pipe_stderr.first().copied().unwrap_or(false),
            )
        }) {
            Ok(st) => Some(st),
            Err(err) => {
                pipe_set.close_all(ctx.world);
                for pid in children.into_iter().flatten() {
                    let _ = wait_for_exit_status(ctx.world, pid);
                }
                return Err(err);
            }
        },
        None => None,
    };

    let capture_rfd = pipe_set.0[n - 1].0.expect("capture read pipe must be open");
    let raw = read_all_fd(ctx.world, capture_rfd);
    pipe_set.close_end(ctx.world, n - 1, false);

    let mut statuses = Vec::with_capacity(n);
    if let Some(st0) = stage0_status {
        statuses.push(st0);
    }
    for entry in children {
        statuses.push(match entry {
            Ok(pid) => wait_for_exit_status(ctx.world, pid),
            Err(st) => st,
        });
    }

    let final_st = if ctx.state.core.options.get(OptId::PipeFail) {
        statuses.iter().rev().find(|st| !st.is_success())
    } else {
        statuses.last()
    }
    .copied()
    .unwrap_or(ExitStatus::SUCCESS);
    ctx.state.core.last_status = final_st;
    Ok(Some(strip_trailing_newlines(raw)))
}

fn run_inproc_stage0<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    prod: &InProcProducer,
    pipe_set: &mut PipeSet,
    pipe_err: bool,
) -> Result<ExitStatus, VmError> {
    let pipe0_w = pipe_set.0[0].1.expect("stage 0 write pipe must be open");
    let mut saved = SavedFdFrame::new();
    let targets = if pipe_err {
        [Fd::STDOUT, Fd::STDERR].as_slice()
    } else {
        [Fd::STDOUT].as_slice()
    };
    for &dst in targets {
        if let Err(err) = saved
            .save_fd(ctx.state, ctx.world, dst)
            .and_then(|()| ctx.world.dup2(pipe0_w, dst).map_err(VmError::Sys))
        {
            let _ = saved.restore(ctx.state, ctx.world);
            return Err(err);
        }
    }
    pipe_set.close_end(ctx.world, 0, true);

    let run_res = ctx.builtins.run_builtin(
        prod.cmd.as_bytes(),
        &prod.args,
        ctx.state,
        ctx.world,
        ctx.host,
    );
    let _ = saved.restore(ctx.state, ctx.world);
    crate::vm::pipeline::unwrap_isolated_status(run_res)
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
            .all(|&w| word_is_pure_no_side_effect(unit, w))
    {
        return None;
    }
    let mut argv = Vec::with_capacity(simple.args.len());
    for &w in &simple.args {
        argv.extend(expand_word_fields(ctx, unit, w).ok()?);
    }
    (!argv.is_empty()).then_some((simple, argv))
}

fn prepare_stage0<W: OsWorld, B: BuiltinDispatcher<W>>(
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

fn try_match_inproc_producer<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    argv: &[SmallBytes],
) -> Option<InProcProducer> {
    let (slice, forced_builtin) = if argv[0].as_bytes() == b"builtin" {
        let ok = crate::vm::assign::special::is_unshadowed_builtin_cmd(ctx.state);
        (argv.get(1..).filter(|s| ok && !s.is_empty())?, true)
    } else {
        (argv, false)
    };
    let cmd = slice[0].as_bytes();
    if !matches!(cmd, b"echo" | b"print")
        || (!forced_builtin
            && ctx.state.core.interner.lookup(cmd).is_some_and(|sym| {
                ctx.state.core.functions.contains(sym) || ctx.state.session.autoloads.contains(sym)
            }))
        || ctx.state.core.disabled_builtins.contains(cmd)
        || !ctx.builtins.is_builtin(cmd, ctx.state.core.options.dialect)
    {
        return None;
    }
    let args = &slice[1..];
    let est_bytes: usize = args
        .iter()
        .map(|a| a.as_bytes().len())
        .sum::<usize>()
        .saturating_add(args.len());
    if est_bytes > MAX_INPROC_BUILTIN_ARG_BYTES || (cmd == b"print" && !is_safe_print_inproc(args))
    {
        return None;
    }
    Some(InProcProducer {
        cmd: slice[0].clone(),
        args: args.to_vec(),
    })
}

fn prepare_stage<W: OsWorld, B: BuiltinDispatcher<W>>(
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
    let val = word_is_pure_no_side_effect(unit, word)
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
                if *mode != OpenMode::Read
                    && ctx.state.core.options.get(osh_core::OptId::Restricted)
                {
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
                    || ctx.state.core.options.get(osh_core::OptId::Restricted)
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
                let val = word_is_pure_no_side_effect(unit, *target)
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
pub(super) fn resolve_external_stage<W: OsWorld, B: BuiltinDispatcher<W>>(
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
