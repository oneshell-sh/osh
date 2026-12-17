//! Zero-fork `posix_spawn` fast path for multi-stage external command pipelines.

use osh_core::{ExitStatus, Fd, NulFreeBytes, Pid, SmallBytes};
use osh_hir::{AssignScope, HirUnit, OpenMode, RedirFd, RedirKind, Stmt, StmtId};
use osh_state::{HotOptions, TrapTrigger, Value};
use osh_sys::{FdAction, OpenFlags, OsWorld, SignalSet, SpawnSpec};

use crate::error::VmError;
use crate::expand::{expand_word_fields, expand_word_scalar};
use crate::redir::{SavedFdFrame, is_enosys, write_all_fd};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::cmd_subst_fast::{
    MAX_INPROC_BUILTIN_ARG_BYTES, resolve_external_stage, word_is_pure_no_side_effect,
};
use crate::vm::pipeline::{read_all_fd, strip_trailing_newlines, wait_for_exit_status};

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
    fn open<W: OsWorld>(world: &mut W, count: usize) -> Result<Self, VmError> {
        let mut set = Self(Vec::with_capacity(count));
        for _ in 0..count {
            match world.pipe_cloexec() {
                Ok((r, w)) => set.0.push((Some(r), Some(w))),
                Err(err) => {
                    set.close_all(world);
                    return Err(VmError::Sys(err));
                }
            }
        }
        Ok(set)
    }

    fn all_above_stdio(&self) -> bool {
        self.0
            .iter()
            .all(|&(r, w)| r.is_some_and(|f| f.as_raw() > 2) && w.is_some_and(|f| f.as_raw() > 2))
    }

    fn pairs(&self) -> Vec<(Fd, Fd)> {
        self.0.iter().filter_map(|&(r, w)| Some((r?, w?))).collect()
    }

    fn close_read<W: OsWorld>(&mut self, world: &mut W, idx: usize) {
        if let Some(slot) = self.0.get_mut(idx) {
            close_opt_fd(world, &mut slot.0);
        }
    }

    fn close_write<W: OsWorld>(&mut self, world: &mut W, idx: usize) {
        if let Some(slot) = self.0.get_mut(idx) {
            close_opt_fd(world, &mut slot.1);
        }
    }

    fn close_all<W: OsWorld>(&mut self, world: &mut W) {
        for (r, w) in &mut self.0 {
            close_opt_fd(world, r);
            close_opt_fd(world, w);
        }
    }
}

fn close_opt_fd<W: OsWorld>(world: &mut W, slot: &mut Option<Fd>) {
    if let Some(fd) = slot.take() {
        let _ = world.close_fd(fd);
    }
}

fn spawn_prepared_stages<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    stages: Vec<(usize, PreparedStage)>,
    start_idx: usize,
    mut on_stage_pipes: impl FnMut(&mut W, usize),
) -> Option<Vec<Result<Pid, ExitStatus>>> {
    let envp = ctx
        .state
        .scopes
        .export_env_pairs_cached(&ctx.state.interner);
    let mut children = Vec::with_capacity(stages.len());
    for (stage_idx, stage) in stages {
        let spec = SpawnSpec {
            program: stage.program,
            argv: stage.argv,
            envp: Vec::new(),
            cwd: None,
            fd_actions: stage.fd_actions,
            pgid: None,
            reset_signals: SignalSet::EMPTY,
        };
        match ctx.world.spawn_external_with_envp(&spec, &envp) {
            Ok(pid) => {
                on_stage_pipes(ctx.world, stage_idx);
                children.push(Ok(pid));
            }
            Err(err) if stage_idx == start_idx && (is_enosys(err) || err.errno() != 0) => {
                return None;
            }
            Err(err) => {
                on_stage_pipes(ctx.world, stage_idx);
                let msg = format!("osh: {err}\n");
                let _ = write_all_fd(ctx.world, Fd::STDERR, msg.as_bytes());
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
    stages: &[StmtId],
    pipe_stderr: &[bool],
    pipes: &[(Fd, Fd)],
) -> Result<Option<Vec<ExitStatus>>, VmError> {
    let n = stages.len();
    if n < 2
        || ctx.vm.pipe_multio_in
        || ctx.vm.pipe_multio_out
        || ctx.state.hot_opt(HotOptions::XTRACE)
        || ctx.state.traps.get(TrapTrigger::Debug).is_some()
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
    for (i, &stage_id) in stages.iter().enumerate() {
        let Some(stage) = prepare_stage(ctx, unit, stage_id, i, layout)? else {
            return Ok(None);
        };
        prepared.push((i, stage));
    }

    let last_arg = prepared.last().map(|(_, s)| s.last_arg.clone());
    let Some(children) = spawn_prepared_stages(ctx, prepared, 0, |world, i| {
        if i > 0 {
            let _ = world.close_fd(pipes[i - 1].0);
        }
        if i + 1 < n {
            let _ = world.close_fd(pipes[i].1);
        }
    }) else {
        return Ok(None);
    };

    if ctx.state.policy.lastpipe
        && let Some(arg) = last_arg
    {
        let sym_underscore = *ctx
            .vm
            .sym_underscore
            .get_or_insert_with(|| ctx.state.intern_str("_"));
        let _ = ctx.state.scopes.set_var(
            sym_underscore,
            Value::Scalar(arg),
            AssignScope::Global,
            &ctx.state.policy,
        );
    }

    let statuses = children
        .into_iter()
        .map(|entry| match entry {
            Ok(pid) => wait_for_exit_status(ctx.world, pid),
            Err(st) => st,
        })
        .collect();
    Ok(Some(statuses))
}

/// Executes a multi-stage `$(cmd1 | cmd2 [| ...])` pipeline via `posix_spawn` without `fork()`.
///
/// Accepts either pure external stages `0..n` or a pure in-process stage-0 producer (`echo` or
/// `print` with safe flags and bounded args) feeding external stages `1..n`. Returns `Ok(None)`
/// without side effects or leaked descriptors when any stage requires the forked subshell path.
pub(super) fn try_exec_pipeline_capture_posix_spawn<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stages: &[StmtId],
    pipe_stderr: &[bool],
) -> Result<Option<SmallBytes>, VmError> {
    let n = stages.len();
    if n < 2
        || ctx.state.hot_opt(HotOptions::XTRACE)
        || ctx.state.traps.get(TrapTrigger::Debug).is_some()
        || ctx.state.traps.get(TrapTrigger::Zerr).is_some()
        || !stages.iter().all(|&sid| {
            matches!(
                unit.stmt(sid),
                Some((Stmt::Simple(s), _)) if s.assigns.is_empty() && !s.args.is_empty()
            )
        })
    {
        return Ok(None);
    }

    let mut pipe_set = PipeSet::open(ctx.world, n)?;
    let result = if pipe_set.all_above_stdio() {
        exec_pipeline_capture_with_pipes(ctx, unit, stages, pipe_stderr, &mut pipe_set)
    } else {
        Ok(None)
    };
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

    let Some(stage0) = prepare_stage0(ctx, unit, stages[0], layout)? else {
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

    for (i, &stage_id) in stages.iter().enumerate().skip(1) {
        let Some(stage) = prepare_stage(ctx, unit, stage_id, i, layout)? else {
            return Ok(None);
        };
        external_stages.push((i, stage));
    }

    let stage0_status = match inproc_stage0 {
        Some(prod) => Some(run_inproc_stage0(
            ctx,
            &prod,
            pipe_set,
            pipe_stderr.first().copied().unwrap_or(false),
        )?),
        None => None,
    };

    let Some(children) = spawn_prepared_stages(ctx, external_stages, start_idx, |world, i| {
        if i > 0 {
            pipe_set.close_read(world, i - 1);
        }
        pipe_set.close_write(world, i);
    }) else {
        return Ok(None);
    };

    let capture_rfd = pipe_set.0[n - 1].0.expect("capture read pipe must be open");
    let raw = read_all_fd(ctx.world, capture_rfd);
    pipe_set.close_read(ctx.world, n - 1);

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

    let final_st = if ctx.state.policy.pipefail {
        statuses
            .iter()
            .rev()
            .find(|st| !st.is_success())
            .copied()
            .unwrap_or(ExitStatus::SUCCESS)
    } else {
        statuses.last().copied().unwrap_or(ExitStatus::SUCCESS)
    };
    ctx.state.last_status = final_st;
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
    let targets: &[Fd] = if pipe_err {
        &[Fd::STDOUT, Fd::STDERR]
    } else {
        &[Fd::STDOUT]
    };
    for &dst in targets {
        if let Err(err) = saved
            .save_fd(ctx.world, dst)
            .and_then(|()| ctx.world.dup2(pipe0_w, dst).map_err(VmError::Sys))
        {
            let _ = saved.restore(ctx.world);
            return Err(err);
        }
    }
    pipe_set.close_write(ctx.world, 0);

    let run_res = ctx.builtins.run_builtin(
        prod.cmd.as_bytes(),
        &prod.args,
        ctx.state,
        ctx.world,
        ctx.host,
    );
    let _ = saved.restore(ctx.world);
    match run_res {
        Ok(st) => Ok(st),
        Err(
            VmError::Exit(st)
            | VmError::Control(
                crate::error::ControlFlow::Exit(st) | crate::error::ControlFlow::Return(st),
            ),
        ) => Ok(st),
        Err(err) => Err(err),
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
) -> Result<Option<Stage0Plan>, VmError> {
    let Some((simple, argv)) = expand_pure_simple_stage(ctx, unit, stage_id) else {
        return Ok(None);
    };
    if simple.redirs.is_empty()
        && let Some(prod) = try_match_inproc_producer(ctx, &argv)
    {
        return Ok(Some(Stage0Plan::InProc(prod)));
    }
    Ok(finish_external_stage(ctx, unit, simple, argv, 0, layout)?.map(Stage0Plan::External))
}

fn try_match_inproc_producer<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &ExecCtx<'_, W, B>,
    argv: &[SmallBytes],
) -> Option<InProcProducer> {
    let mut slice = argv;
    let mut forced_builtin = false;
    if slice[0].as_bytes() == b"builtin" {
        if slice.len() < 2 {
            return None;
        }
        slice = &slice[1..];
        forced_builtin = true;
    }
    let cmd = slice[0].as_bytes();
    if !matches!(cmd, b"echo" | b"print") {
        return None;
    }
    if !forced_builtin
        && let Some(sym) = ctx.state.interner.lookup(cmd)
        && (ctx.state.functions.contains(sym) || ctx.state.autoloads.contains(sym))
    {
        return None;
    }
    if ctx.state.disabled_builtins.contains(cmd)
        || !ctx.builtins.is_builtin(cmd, ctx.state.policy.dialect)
    {
        return None;
    }
    let args = &slice[1..];
    let est_bytes: usize = args
        .iter()
        .map(|a| a.as_bytes().len())
        .sum::<usize>()
        .saturating_add(args.len());
    if est_bytes > MAX_INPROC_BUILTIN_ARG_BYTES {
        return None;
    }
    if cmd == b"print" && !is_safe_inproc_stage0_print(args) {
        return None;
    }
    Some(InProcProducer {
        cmd: slice[0].clone(),
        args: args.to_vec(),
    })
}

fn is_safe_inproc_stage0_print(args: &[SmallBytes]) -> bool {
    for arg in args {
        let bytes = arg.as_bytes();
        if bytes == b"--" || bytes == b"-" {
            break;
        }
        if bytes.len() < 2 || bytes[0] != b'-' || bytes[1].is_ascii_digit() {
            break;
        }
        if !bytes[1..].iter().all(|&flag| {
            matches!(
                flag,
                b'r' | b'R' | b'n' | b'l' | b'N' | b'o' | b'O' | b'i' | b'm' | b'D'
            )
        }) {
            return false;
        }
    }
    true
}

fn prepare_stage<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    stage_id: StmtId,
    stage_idx: usize,
    layout: PipeLayout<'_>,
) -> Result<Option<PreparedStage>, VmError> {
    let Some((simple, argv)) = expand_pure_simple_stage(ctx, unit, stage_id) else {
        return Ok(None);
    };
    finish_external_stage(ctx, unit, simple, argv, stage_idx, layout)
}

fn finish_external_stage<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    simple: &osh_hir::SimpleCmd,
    argv: Vec<SmallBytes>,
    stage_idx: usize,
    layout: PipeLayout<'_>,
) -> Result<Option<PreparedStage>, VmError> {
    let last_arg = argv.last().cloned().unwrap_or_default();
    let Some((program, c_argv)) = resolve_external_stage(ctx, &argv) else {
        return Ok(None);
    };
    let Some(fd_actions) = build_stage_fd_actions(ctx, unit, &simple.redirs, stage_idx, layout)?
    else {
        return Ok(None);
    };
    Ok(Some(PreparedStage {
        program,
        argv: c_argv,
        fd_actions,
        last_arg,
    }))
}

fn claim_fd(seen_fds: &mut u64, fd: Fd) -> bool {
    let raw = fd.as_raw();
    if !(0..64).contains(&raw) || (*seen_fds & (1u64 << raw)) != 0 {
        return false;
    }
    *seen_fds |= 1u64 << raw;
    true
}

fn expand_pure_scalar<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    word: osh_hir::WordId,
) -> Option<SmallBytes> {
    word_is_pure_no_side_effect(unit, word)
        .then(|| expand_word_scalar(ctx, unit, word).ok())
        .flatten()
}

fn expand_pure_nfb<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    word: osh_hir::WordId,
) -> Option<NulFreeBytes> {
    NulFreeBytes::new(expand_pure_scalar(ctx, unit, word)?.as_bytes()).ok()
}

fn build_stage_fd_actions<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    redirs: &[osh_hir::RedirId],
    stage_idx: usize,
    layout: PipeLayout<'_>,
) -> Result<Option<Vec<FdAction>>, VmError> {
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
        let Some((redir, _)) = unit.redir(rid) else {
            return Ok(None);
        };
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
                    RedirFd::VarAlloc(_) => return Ok(None),
                };
                if !claim_fd(&mut seen_fds, dst) {
                    return Ok(None);
                }

                let mut flags = match mode {
                    OpenMode::Read => OpenFlags::READ_ONLY,
                    OpenMode::Write if ctx.state.policy.noclobber => return Ok(None),
                    OpenMode::Write | OpenMode::WriteClobber => OpenFlags::WRITE_TRUNC,
                    OpenMode::Append | OpenMode::AppendClobber => OpenFlags::WRITE_APPEND,
                    OpenMode::ReadWrite => OpenFlags {
                        read: true,
                        write: true,
                        create: true,
                        trunc: false,
                        append: false,
                        excl: false,
                        cloexec: false,
                    },
                };
                flags.cloexec = false;

                let Some(nfb) = expand_pure_nfb(ctx, unit, *target) else {
                    return Ok(None);
                };
                if *mode == OpenMode::Read && ctx.world.stat(&nfb).is_err() {
                    return Ok(None);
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
                    || (!*clobber && !*append && ctx.state.policy.noclobber)
                {
                    return Ok(None);
                }
                seen_fds |= both_mask;
                let Some(nfb) = expand_pure_nfb(ctx, unit, *target) else {
                    return Ok(None);
                };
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
                    return Ok(None);
                };
                if !claim_fd(&mut seen_fds, dst) {
                    return Ok(None);
                }
                let Some(val) = expand_pure_scalar(ctx, unit, *target) else {
                    return Ok(None);
                };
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
                    return Ok(None);
                }
            }
            RedirKind::Close => {
                let RedirFd::Explicit(dst) = redir.fd else {
                    return Ok(None);
                };
                if !claim_fd(&mut seen_fds, dst) {
                    return Ok(None);
                }
                actions.push(FdAction::Close(dst));
            }
            RedirKind::HereDoc { .. } | RedirKind::HereString(_) => return Ok(None),
        }
    }

    Ok(Some(actions))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::tests::{TestBuiltins, simple_words};
    use crate::traits::NoopEvalHost;
    use crate::vm::ShellVm;

    #[test]
    fn capture_fast_path_executes_without_fork_and_falls_back_on_builtin_stage1() {
        let mut state = osh_state::ShellState::new(osh_core::DialectId::Zsh, false);
        let sym = state.intern_str("PATH");
        let pol = state.policy.clone();
        let val = Value::Scalar("/usr/bin:/bin".into());
        state
            .scopes
            .set_var(sym, val, AssignScope::Export, &pol)
            .unwrap();
        let mut world = osh_sys::UnixWorld::new();
        let mut builtins = TestBuiltins;
        let mut host = NoopEvalHost;
        let mut vm = ShellVm::new(None);
        let mut ctx = ExecCtx {
            state: &mut state,
            world: &mut world,
            builtins: &mut builtins,
            host: &mut host,
            vm: &mut vm,
        };

        let mut unit = HirUnit::new(osh_core::DialectId::Zsh);
        let ext0 = simple_words(&mut unit, &["/bin/echo", "hello-fast"]);
        let ext1 = simple_words(&mut unit, &["tr", "a-z", "A-Z"]);
        let inproc0 = simple_words(&mut unit, &["echo", "inproc-fast"]);
        let builtin1 = simple_words(&mut unit, &["cat"]);
        let ps = [false, false];

        let r1 = try_exec_pipeline_capture_posix_spawn(&mut ctx, &unit, &[ext0, ext1], &ps);
        assert_eq!(r1.unwrap(), Some(SmallBytes::from("HELLO-FAST")));
        let r2 = try_exec_pipeline_capture_posix_spawn(&mut ctx, &unit, &[inproc0, ext1], &ps);
        assert_eq!(r2.unwrap(), Some(SmallBytes::from("INPROC-FAST")));
        let r3 = try_exec_pipeline_capture_posix_spawn(&mut ctx, &unit, &[inproc0, builtin1], &ps);
        assert_eq!(r3.unwrap(), None);
    }
}
