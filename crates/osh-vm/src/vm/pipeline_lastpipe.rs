//! Zero-fork `posix_spawn` + in-process stage-0 fast path for `lastpipe` pipelines
//! (such as `alias -g | sort | while read` and `git config | sort | while read`).

use osh_core::{DialectId, ExitStatus, Fd, SmallBytes, Symbol};
use osh_hir::{HirUnit, StmtId};
use osh_state::{OptId, TrapTrigger};
use osh_sys::OsWorld;
use rustc_hash::FxHashMap;

use crate::error::VmError;
use crate::redir::SavedFdFrame;
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::cmd_subst_fast::MAX_INPROC_BUILTIN_ARG_BYTES;
use crate::vm::exec::is_safe_print_inproc;
use crate::vm::pipeline::wait_for_exit_status;
use crate::vm::pipeline_fast::{
    InProcProducer, PipeLayout, PipeSet, Stage0Plan, prepare_stage, prepare_stage0,
    run_inproc_stage0, spawn_prepared_stages, with_subshell_depth,
};

#[derive(Copy, Clone, Eq, PartialEq)]
enum AliasListScope {
    Default,
    Normal,
    Global,
    Suffix,
}

fn estimate_alias_map_bytes(
    map: &FxHashMap<Symbol, SmallBytes>,
    interner: &osh_core::Interner,
) -> usize {
    map.iter().fold(0usize, |acc, (&sym, val)| {
        let klen = interner.resolve(sym).len();
        let vlen = val.as_bytes().len().saturating_mul(4);
        acc.saturating_add(klen)
            .saturating_add(vlen)
            .saturating_add(16)
    })
}

fn is_safe_zsh_alias_list(state: &osh_state::ShellState, args: &[SmallBytes]) -> bool {
    if state.core.options.dialect != DialectId::Zsh {
        return false;
    }
    let mut scope = AliasListScope::Default;
    for arg in args {
        match arg.as_bytes() {
            b"-g" | b"+g" => scope = AliasListScope::Global,
            b"-s" | b"+s" => scope = AliasListScope::Suffix,
            b"-r" | b"+r" => scope = AliasListScope::Normal,
            b"-L" => {}
            _ => return false,
        }
    }
    let aliases = &state.core.aliases;
    let interner = &state.core.interner;
    let est = match scope {
        AliasListScope::Default => estimate_alias_map_bytes(&aliases.normal, interner)
            .saturating_add(estimate_alias_map_bytes(&aliases.global, interner)),
        AliasListScope::Normal => estimate_alias_map_bytes(&aliases.normal, interner),
        AliasListScope::Global => estimate_alias_map_bytes(&aliases.global, interner),
        AliasListScope::Suffix => estimate_alias_map_bytes(&aliases.suffix, interner),
    };
    est <= MAX_INPROC_BUILTIN_ARG_BYTES
}

/// Matches a pure bounded stage-0 builtin producer (`echo`, `print`, or Zsh read-only `alias`)
/// whose entire output fits inside the OS pipe buffer without deadlocking on one thread.
pub(super) fn try_match_inproc_producer<W: OsWorld, B: BuiltinDispatcher<W>>(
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
    if !matches!(cmd, b"echo" | b"print" | b"alias")
        || (!forced_builtin
            && ctx.state.core.interner.lookup(cmd).is_some_and(|sym| {
                ctx.state.core.functions.contains(sym) || ctx.state.session.autoloads.contains(sym)
            }))
        || ctx.state.core.disabled_builtins.contains(cmd)
        || !ctx.builtins.is_builtin(cmd, ctx.state.core.options.dialect)
        || !ctx.state.session.modules.is_builtin_enabled(cmd)
    {
        return None;
    }
    let args = &slice[1..];
    if cmd == b"alias" {
        if !is_safe_zsh_alias_list(ctx.state, args) {
            return None;
        }
    } else {
        let est_bytes: usize = args
            .iter()
            .map(|a| a.as_bytes().len())
            .sum::<usize>()
            .saturating_add(args.len());
        if est_bytes > MAX_INPROC_BUILTIN_ARG_BYTES
            || (cmd == b"print" && !is_safe_print_inproc(args))
        {
            return None;
        }
    }
    Some(InProcProducer {
        cmd: slice[0].clone(),
        args: args.to_vec(),
    })
}

pub(super) fn try_exec_pipeline_fast<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stmt_id: StmtId,
    stages: &[StmtId],
    pipe_stderr: &[bool],
    pipes: &[(Fd, Fd)],
) -> Result<Option<Vec<ExitStatus>>, VmError> {
    if ctx.state.core.options.get(OptId::Restricted) {
        return Ok(None);
    }
    if let Some(sts) = crate::vm::pipeline_fast::try_exec_pipeline_posix_spawn(
        ctx,
        unit,
        stmt_id,
        stages,
        pipe_stderr,
        pipes,
    )? {
        return Ok(Some(sts));
    }
    try_exec_pipeline_lastpipe_posix_spawn(ctx, unit, stmt_id, stages, pipe_stderr, pipes)
}

/// Executes a `lastpipe` pipeline without `fork()` for stages `0..n-1`, running pure bounded
/// stage-0 producers in-process, spawning external stages `0..n-1` via `posix_spawn`, and
/// executing the final stage `n-1` directly in the parent shell.
///
/// Returns `Ok(None)` without side effects or closed descriptors when any stage cannot use
/// this fast path so the caller can fall back to `exec_pipeline_forked`.
pub(super) fn try_exec_pipeline_lastpipe_posix_spawn<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stmt_id: StmtId,
    stages: &[StmtId],
    pipe_stderr: &[bool],
    pipes: &[(Fd, Fd)],
) -> Result<Option<Vec<ExitStatus>>, VmError> {
    let n = stages.len();
    if n < 2
        || !ctx.state.core.options.lastpipe()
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
    let Some(stage0) =
        with_subshell_depth(ctx, true, |c| prepare_stage0(c, unit, stages[0], layout))
    else {
        return Ok(None);
    };
    let (inproc_stage0, mut external_stages) = match stage0 {
        Stage0Plan::External(ext) => {
            let mut list = Vec::with_capacity(n - 1);
            list.push((0usize, ext));
            (None, list)
        }
        Stage0Plan::InProc(prod) => (Some(prod), Vec::with_capacity(n.saturating_sub(2))),
    };
    let start_idx = usize::from(inproc_stage0.is_some());

    for (i, &stage_id) in stages.iter().enumerate().take(n - 1).skip(1) {
        let Some(stage) =
            with_subshell_depth(ctx, true, |c| prepare_stage(c, unit, stage_id, i, layout))
        else {
            return Ok(None);
        };
        external_stages.push((i, stage));
    }

    let mut pipe_set = PipeSet::from_raw(pipes);
    let (mut fg, children) = if !external_stages.is_empty() {
        let mut fg = ctx.vm.enter_fg_job(ctx.state, ctx.world);
        let Some(children) = spawn_prepared_stages(
            ctx,
            external_stages,
            start_idx,
            fg.as_mut(),
            false,
            |world, i| {
                if i > 0 {
                    pipe_set.close_end(world, i - 1, false);
                }
                pipe_set.close_end(world, i, true);
            },
        ) else {
            return Ok(None);
        };
        (fg, children)
    } else {
        (None, Vec::new())
    };

    let stage0_status = match inproc_stage0 {
        Some(prod) => match with_subshell_depth(ctx, true, |c| {
            run_inproc_stage0(
                c,
                &prod,
                &mut pipe_set,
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

    let Some(last_read) = pipe_set.take_end(n - 2, false) else {
        pipe_set.close_all(ctx.world);
        reap_children(ctx, unit, stmt_id, fg.as_mut(), children);
        return Err(VmError::Runtime("last read pipe missing".to_owned()));
    };
    pipe_set.close_all(ctx.world);

    let mut saved = SavedFdFrame::new();
    let setup = saved
        .save_fd(ctx.state, ctx.world, Fd::STDIN)
        .and_then(|()| ctx.world.dup2(last_read, Fd::STDIN).map_err(VmError::Sys));
    let _ = ctx.world.close_fd(last_read);
    if let Err(err) = setup {
        let _ = saved.restore(ctx.state, ctx.world);
        reap_children(ctx, unit, stmt_id, fg.as_mut(), children);
        return Err(err);
    }

    let prev = (ctx.vm.pipe_multio_in, ctx.vm.pipe_multio_out);
    (ctx.vm.pipe_multio_in, ctx.vm.pipe_multio_out) = (true, false);
    let last_res = ctx.exec_substatement_in_current_shell(unit, stages[n - 1]);
    (ctx.vm.pipe_multio_in, ctx.vm.pipe_multio_out) = prev;
    let _ = saved.restore(ctx.state, ctx.world);

    let child_statuses = reap_children(ctx, unit, stmt_id, fg.as_mut(), children);
    let last_st = last_res?;

    let mut statuses = Vec::with_capacity(n);
    if let Some(st0) = stage0_status {
        statuses.push(st0);
    }
    statuses.extend(child_statuses);
    statuses.push(last_st);

    crate::vm::traps::poll_signal_traps(ctx)?;
    Ok(Some(statuses))
}

fn reap_children<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stmt_id: StmtId,
    fg: Option<&mut crate::vm::pipeline::FgJobControl>,
    children: Vec<Result<osh_core::Pid, ExitStatus>>,
) -> Vec<ExitStatus> {
    if children.is_empty() {
        return Vec::new();
    }
    match fg {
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
    }
}
