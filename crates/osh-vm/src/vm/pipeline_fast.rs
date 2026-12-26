//! Unified zero-fork `posix_spawn` engine for external, captured, and `lastpipe` pipelines.

#[path = "pipeline_stage.rs"]
mod pipeline_stage;

use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes, Pid, SmallBytes};
use osh_hir::{HirUnit, Stmt, StmtId};
use osh_state::{OptId, TrapTrigger};
use osh_sys::OsWorld;

use crate::error::VmError;
use crate::redir::{SavedFdFrame, is_enosys};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::exec::build_external_spawn_spec;
use crate::vm::inproc::with_subshell_guard;
use crate::vm::pipeline::{
    FgJobControl, read_all_fd, strip_trailing_newlines, unwrap_isolated_status,
};

pub(super) use pipeline_stage::resolve_external_stage;
use pipeline_stage::{
    InProcProducer, PipeLayout, PipeSet, PreparedStage, Stage0Plan, prepare_stage, prepare_stage0,
};

#[derive(Copy, Clone, Eq, PartialEq)]
enum PipelineSink {
    ExternalLast,
    Capture,
    LastPipe,
}

struct PipelineOutcome {
    statuses: Vec<ExitStatus>,
    captured: Option<SmallBytes>,
}

struct PreparedPipeline<'a> {
    unit: &'a HirUnit,
    stmt_id: StmtId,
    stages: &'a [StmtId],
    pipe_stderr: &'a [bool],
    inproc_stage0: Option<InProcProducer>,
    external_stages: Vec<(usize, PreparedStage)>,
    start_idx: usize,
    last_arg: Option<SmallBytes>,
}

/// Shared lastpipe runner used by both `exec_pipeline_forked` and [`PipelineSink::LastPipe`].
pub(super) fn run_parent_lastpipe_stage<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    last_stmt: StmtId,
    last_read: Fd,
) -> Result<ExitStatus, VmError> {
    let mut saved = SavedFdFrame::new();
    let setup = saved
        .save_fd(ctx.state, ctx.world, Fd::STDIN)
        .and_then(|()| ctx.world.dup2(last_read, Fd::STDIN).map_err(VmError::Sys));
    let _ = ctx.world.close_fd(last_read);
    if let Err(err) = setup {
        let _ = saved.restore(ctx.state, ctx.world);
        return Err(err);
    }
    let prev = (ctx.vm.pipe_multio_in, ctx.vm.pipe_multio_out);
    (ctx.vm.pipe_multio_in, ctx.vm.pipe_multio_out) = (true, false);
    let res = ctx.exec_substatement_in_current_shell(unit, last_stmt);
    (ctx.vm.pipe_multio_in, ctx.vm.pipe_multio_out) = prev;
    let _ = saved.restore(ctx.state, ctx.world);
    res
}

/// Shared child reaper used by `exec_pipeline_forked` and all [`PipelineSink`] variants.
pub(super) fn reap_children<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stmt_id: StmtId,
    fg: Option<&mut FgJobControl>,
    children: Vec<Result<Pid, ExitStatus>>,
) -> Vec<ExitStatus> {
    if children.is_empty() {
        return Vec::new();
    }
    match fg {
        Some(job) => job.wait_children(ctx.state, ctx.world, &children, false, |st| {
            SmallBytes::from(osh_hir::format_zsh_stmt(unit, stmt_id, &st.core.interner))
        }),
        None => {
            let own_pgrp = ctx.state.core.deadline_ns.is_some();
            children
                .into_iter()
                .map(|entry| match entry {
                    Ok(pid) => {
                        crate::vm::traps::wait_pid_deadline(ctx.world, ctx.state, pid, own_pgrp)
                    }
                    Err(st) => st,
                })
                .collect()
        }
    }
}

/// Computes the pipeline exit status honoring `pipefail`.
pub(super) fn pipefail_status(
    state: &osh_state::ShellState,
    statuses: &[ExitStatus],
) -> ExitStatus {
    if state.core.options.get(OptId::PipeFail) {
        statuses.iter().rev().find(|st| !st.is_success())
    } else {
        statuses.last()
    }
    .copied()
    .unwrap_or(ExitStatus::SUCCESS)
}

/// Attempts to execute a multi-stage pipeline without `fork()` for upstream stages.
///
/// Tries [`PipelineSink::ExternalLast`] first (all external downstream stages, optional bounded
/// in-process stage-0 producer), then [`PipelineSink::LastPipe`] when `lastpipe` is enabled.
/// Returns `Ok(None)` without closing any caller-owned `pipes` when falling back to forked exec.
pub(super) fn try_exec_pipeline_fast<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stmt_id: StmtId,
    stages: &[StmtId],
    pipe_stderr: &[bool],
    pipes: &[(Fd, Fd)],
) -> Result<Option<Vec<ExitStatus>>, VmError> {
    if ctx.state.core.deadline_ns.is_some()
        || !can_run_pipeline_fast(ctx, stages.len(), pipes)
        || ctx.state.core.options.get(OptId::Restricted)
    {
        return Ok(None);
    }
    if let Some(outcome) = try_exec_pipeline_with_sink(
        ctx,
        unit,
        stmt_id,
        stages,
        pipe_stderr,
        pipes,
        PipelineSink::ExternalLast,
    )? {
        return Ok(Some(outcome.statuses));
    }
    if ctx.state.core.options.lastpipe()
        && let Some(outcome) = try_exec_pipeline_with_sink(
            ctx,
            unit,
            stmt_id,
            stages,
            pipe_stderr,
            pipes,
            PipelineSink::LastPipe,
        )?
    {
        return Ok(Some(outcome.statuses));
    }
    Ok(None)
}

/// Executes a multi-stage `$(cmd1 | cmd2 [| ...])` pipeline via `posix_spawn` without `fork()`.
///
/// Accepts either pure external stages `0..n` or a pure bounded in-process stage-0 producer
/// feeding external stages `1..n`. Returns `Ok(None)` without side effects or leaked descriptors
/// when any stage requires the forked subshell path.
pub(crate) fn try_exec_pipeline_capture_posix_spawn<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stages: &[StmtId],
    pipe_stderr: &[bool],
) -> Result<Option<SmallBytes>, VmError> {
    let n = stages.len();
    if ctx.state.core.deadline_ns.is_some()
        || n < 2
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
    let raw_pipes = pipe_set.pairs();
    debug_assert_eq!(raw_pipes.len(), n);
    let prepared = prepare_upstream_pipeline(
        ctx,
        unit,
        stages[0],
        stages,
        pipe_stderr,
        &raw_pipes,
        PipelineSink::Capture,
    );
    let result = match prepared {
        Some(plan) => exec_prepared_pipeline(ctx, &mut pipe_set, PipelineSink::Capture, plan)
            .map(|opt| opt.and_then(|outcome| outcome.captured)),
        None => Ok(None),
    };
    pipe_set.close_all(ctx.world);
    result
}

fn can_run_pipeline_fast<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    stage_count: usize,
    pipes: &[(Fd, Fd)],
) -> bool {
    stage_count >= 2
        && !ctx.vm.pipe_multio_in
        && !ctx.vm.pipe_multio_out
        && !ctx.state.core.options.get(OptId::Xtrace)
        && ctx.state.core.traps.get(TrapTrigger::Debug).is_none()
        && pipes.iter().all(|&(r, w)| r.as_raw() > 2 && w.as_raw() > 2)
}

fn try_exec_pipeline_with_sink<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stmt_id: StmtId,
    stages: &[StmtId],
    pipe_stderr: &[bool],
    pipes: &[(Fd, Fd)],
    sink: PipelineSink,
) -> Result<Option<PipelineOutcome>, VmError> {
    let Some(plan) =
        prepare_upstream_pipeline(ctx, unit, stmt_id, stages, pipe_stderr, pipes, sink)
    else {
        return Ok(None);
    };
    let mut pipe_set = PipeSet::from_raw(pipes);
    exec_prepared_pipeline(ctx, &mut pipe_set, sink, plan)
}

fn prepare_upstream_pipeline<'a, W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &'a HirUnit,
    stmt_id: StmtId,
    stages: &'a [StmtId],
    pipe_stderr: &'a [bool],
    raw_pipes: &[(Fd, Fd)],
    sink: PipelineSink,
) -> Option<PreparedPipeline<'a>> {
    let n = stages.len();
    let upstream_end = if sink == PipelineSink::LastPipe {
        n - 1
    } else {
        n
    };
    let layout = PipeLayout {
        stage_count: n,
        pipe_stderr,
        pipes: raw_pipes,
    };
    let stage0 = with_subshell_guard(ctx, true, |c| prepare_stage0(c, unit, stages[0], layout))?;
    let (inproc_stage0, mut external_stages) = match stage0 {
        Stage0Plan::External(ext) => {
            let mut list = Vec::with_capacity(upstream_end);
            list.push((0usize, ext));
            (None, list)
        }
        Stage0Plan::InProc(prod) => (
            Some(prod),
            Vec::with_capacity(upstream_end.saturating_sub(1)),
        ),
    };
    let start_idx = usize::from(inproc_stage0.is_some());
    let lastpipe = ctx.state.core.options.lastpipe();
    for (i, &stage_id) in stages.iter().enumerate().take(upstream_end).skip(1) {
        let in_subshell = sink == PipelineSink::LastPipe || i + 1 < n || !lastpipe;
        let stage = with_subshell_guard(ctx, in_subshell, |c| {
            prepare_stage(c, unit, stage_id, i, layout)
        })?;
        external_stages.push((i, stage));
    }
    let last_arg = (sink == PipelineSink::ExternalLast)
        .then(|| external_stages.last().map(|(_, s)| s.last_arg.clone()))
        .flatten();
    Some(PreparedPipeline {
        unit,
        stmt_id,
        stages,
        pipe_stderr,
        inproc_stage0,
        external_stages,
        start_idx,
        last_arg,
    })
}

fn exec_prepared_pipeline<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    pipe_set: &mut PipeSet,
    sink: PipelineSink,
    prepared: PreparedPipeline<'_>,
) -> Result<Option<PipelineOutcome>, VmError> {
    let PreparedPipeline {
        unit,
        stmt_id,
        stages,
        pipe_stderr,
        inproc_stage0,
        external_stages,
        start_idx,
        last_arg,
    } = prepared;
    let n = stages.len();
    let has_inproc_stage0 = inproc_stage0.is_some();
    let give_tty = !has_inproc_stage0 && sink == PipelineSink::ExternalLast;

    // Spawn downstream external stages FIRST so consumers actively drain `pipe_0`'s read end
    // before stage 0 writes in-process. If stage `start_idx` fails to spawn, no pipes have been
    // closed yet and we fall back cleanly to `exec_pipeline_forked`.
    let (mut fg, children) = if !external_stages.is_empty() {
        let mut fg = (sink != PipelineSink::Capture)
            .then(|| ctx.vm.enter_fg_job(ctx.state, ctx.world))
            .flatten();
        let Some(children) = spawn_prepared_stages(
            ctx,
            external_stages,
            start_idx,
            fg.as_mut(),
            give_tty,
            |world, i| {
                if i > 0 {
                    pipe_set.close_end(world, i - 1, false);
                }
                if i + 1 < n || sink == PipelineSink::Capture {
                    pipe_set.close_end(world, i, true);
                }
            },
        ) else {
            return Ok(None);
        };
        (fg, children)
    } else {
        (None, Vec::new())
    };

    if sink == PipelineSink::ExternalLast
        && ctx.state.core.options.lastpipe()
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

    let stage0_status = match inproc_stage0 {
        Some(prod) => match with_subshell_guard(ctx, true, |c| {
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
                reap_children(ctx, unit, stmt_id, fg.as_mut(), children);
                return Err(err);
            }
        },
        None => None,
    };

    let mut statuses = Vec::with_capacity(n);
    if let Some(st0) = stage0_status {
        statuses.push(st0);
    }

    match sink {
        PipelineSink::ExternalLast => {
            pipe_set.close_all(ctx.world);
            statuses.extend(reap_children(ctx, unit, stmt_id, fg.as_mut(), children));
            Ok(Some(PipelineOutcome {
                statuses,
                captured: None,
            }))
        }
        PipelineSink::Capture => {
            let capture_rfd = pipe_set.0[n - 1].0.expect("capture read pipe must be open");
            let raw = read_all_fd(ctx.world, capture_rfd);
            pipe_set.close_end(ctx.world, n - 1, false);
            statuses.extend(reap_children(ctx, unit, stmt_id, None, children));
            ctx.state.core.last_status = pipefail_status(ctx.state, &statuses);
            Ok(Some(PipelineOutcome {
                statuses,
                captured: Some(strip_trailing_newlines(raw)),
            }))
        }
        PipelineSink::LastPipe => {
            let Some(last_read) = pipe_set.take_end(n - 2, false) else {
                pipe_set.close_all(ctx.world);
                reap_children(ctx, unit, stmt_id, fg.as_mut(), children);
                return Err(VmError::Runtime("last read pipe missing".to_owned()));
            };
            pipe_set.close_all(ctx.world);
            let last_res = run_parent_lastpipe_stage(ctx, unit, stages[n - 1], last_read);
            let child_statuses = reap_children(ctx, unit, stmt_id, fg.as_mut(), children);
            let last_st = last_res?;
            statuses.extend(child_statuses);
            statuses.push(last_st);
            crate::vm::traps::poll_signal_traps(ctx)?;
            Ok(Some(PipelineOutcome {
                statuses,
                captured: None,
            }))
        }
    }
}

fn stage_allowed_by_policy(pol: &osh_state::ExecPolicy, stage: &PreparedStage) -> bool {
    let invoked = stage
        .argv
        .first()
        .map_or(stage.program.as_bytes(), NulFreeBytes::as_bytes);
    if pol
        .check_external_resolved(stage.program.as_bytes(), invoked)
        .is_err()
    {
        return false;
    }
    let check_write = pol.no_write_redir || !pol.allow_write_dirs.is_empty();
    if check_write || pol.no_network {
        for action in &stage.fd_actions {
            if let osh_sys::FdAction::Open { path, flags, .. } = action {
                let raw = path.as_bytes();
                if pol.no_network && osh_state::ExecPolicy::is_network_path(raw) {
                    return false;
                }
                if check_write && flags.write && raw != b"/dev/null" {
                    return false;
                }
            }
        }
    }
    true
}

fn spawn_prepared_stages<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    stages: Vec<(usize, PreparedStage)>,
    start_idx: usize,
    mut fg: Option<&mut FgJobControl>,
    give_tty: bool,
    mut on_stage_pipes: impl FnMut(&mut W, usize),
) -> Option<Vec<Result<Pid, ExitStatus>>> {
    if let Some(pol) = ctx.state.core.exec_policy.as_deref()
        && !stages.iter().all(|(_, s)| stage_allowed_by_policy(pol, s))
    {
        return None;
    }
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
                ctx.state
                    .core
                    .record_spawned(&String::from_utf8_lossy(spec.program.as_bytes()));
                if let Some(job) = fg.as_deref_mut() {
                    job.attach_child(ctx.world, pid, give_tty);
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
    unwrap_isolated_status(run_res)
}
