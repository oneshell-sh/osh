//! Zsh `MULTIOS` tee/cat fan-out and fan-in redirection orchestration.

use osh_core::Fd;
use osh_hir::{HirUnit, OpenMode, Redir, RedirFd, RedirId, RedirKind};
use osh_sys::OsWorld;
use rustc_hash::FxHashMap;

use crate::error::VmError;
use crate::redir::{SavedFdFrame, apply_single_redir, open_redir_source_fd};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

#[derive(Copy, Clone, Eq, PartialEq)]
pub(super) enum RedirDir {
    Input,
    Output,
    Other,
}

pub(super) fn classify_redir_dir(kind: &RedirKind) -> RedirDir {
    match kind {
        RedirKind::File {
            mode: OpenMode::Read,
            ..
        }
        | RedirKind::HereDoc { .. }
        | RedirKind::HereString(_) => RedirDir::Input,
        RedirKind::File {
            mode:
                OpenMode::Write | OpenMode::WriteClobber | OpenMode::Append | OpenMode::AppendClobber,
            ..
        } => RedirDir::Output,
        _ => RedirDir::Other,
    }
}

pub(super) fn default_fd_for(kind: &RedirKind) -> Fd {
    match classify_redir_dir(kind) {
        RedirDir::Input => Fd::STDIN,
        RedirDir::Output | RedirDir::Other => Fd::STDOUT,
    }
}

fn fixed_target_fd(redir: &Redir) -> Option<Fd> {
    match redir.fd {
        RedirFd::Default => Some(default_fd_for(&redir.kind)),
        RedirFd::Explicit(fd) => Some(fd),
        RedirFd::VarAlloc(_) => None,
    }
}

pub(super) fn apply_redirs_multios<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    redirs: &[RedirId],
    frame: &mut SavedFdFrame,
) -> Result<(), VmError> {
    let mut out_counts: FxHashMap<Fd, usize> = FxHashMap::default();
    let mut in_counts: FxHashMap<Fd, usize> = FxHashMap::default();
    let mut nodes: Vec<Redir> = Vec::with_capacity(redirs.len());

    for &redir_id in redirs {
        let redir = unit
            .redir(redir_id)
            .ok_or_else(|| VmError::Runtime(format!("invalid redir handle {redir_id}")))?
            .0
            .clone();
        if let Some(fd) = fixed_target_fd(&redir) {
            match classify_redir_dir(&redir.kind) {
                RedirDir::Output => *out_counts.entry(fd).or_insert(0) += 1,
                RedirDir::Input => *in_counts.entry(fd).or_insert(0) += 1,
                RedirDir::Other => {}
            }
        }
        nodes.push(redir);
    }

    let has_multi_out = out_counts.values().any(|&c| c > 1);
    let has_multi_in = in_counts.values().any(|&c| c > 1);
    if !has_multi_out && !has_multi_in {
        for redir in &nodes {
            apply_single_redir(ctx, unit, redir, frame)?;
        }
        return Ok(());
    }

    let mut out_groups: FxHashMap<Fd, Vec<Fd>> = FxHashMap::default();
    let mut in_groups: FxHashMap<Fd, Vec<Fd>> = FxHashMap::default();

    for redir in &nodes {
        if let Some(fd) = fixed_target_fd(redir) {
            let dir = classify_redir_dir(&redir.kind);
            if dir == RedirDir::Output && out_counts.get(&fd).copied().unwrap_or(0) > 1 {
                let opened = open_redir_source_fd(ctx, unit, &redir.kind)?;
                out_groups.entry(fd).or_default().push(opened);
                continue;
            }
            if dir == RedirDir::Input && in_counts.get(&fd).copied().unwrap_or(0) > 1 {
                let opened = open_redir_source_fd(ctx, unit, &redir.kind)?;
                in_groups.entry(fd).or_default().push(opened);
                continue;
            }
        }
        apply_single_redir(ctx, unit, redir, frame)?;
    }

    for (target_fd, outputs) in out_groups {
        frame.save_fd(ctx.world, target_fd)?;
        let (pipe_r, pipe_w) = ctx.world.pipe_cloexec()?;
        let tee_pid = ctx.world.spawn_multio_tee(pipe_r, &outputs);
        let _ = ctx.world.close_fd(pipe_r);
        for out_fd in outputs {
            let _ = ctx.world.close_fd(out_fd);
        }
        let pid = match tee_pid {
            Ok(pid) => pid,
            Err(err) => {
                let _ = ctx.world.close_fd(pipe_w);
                return Err(VmError::Sys(err));
            }
        };
        frame.push_multio_child(pid);
        ctx.world.dup2(pipe_w, target_fd)?;
        let _ = ctx.world.close_fd(pipe_w);
    }

    for (target_fd, inputs) in in_groups {
        frame.save_fd(ctx.world, target_fd)?;
        let (pipe_r, pipe_w) = ctx.world.pipe_cloexec()?;
        let cat_pid = ctx.world.spawn_multio_cat(&inputs, pipe_w);
        for in_fd in inputs {
            let _ = ctx.world.close_fd(in_fd);
        }
        let _ = ctx.world.close_fd(pipe_w);
        let pid = match cat_pid {
            Ok(pid) => pid,
            Err(err) => {
                let _ = ctx.world.close_fd(pipe_r);
                return Err(VmError::Sys(err));
            }
        };
        frame.push_multio_child(pid);
        ctx.world.dup2(pipe_r, target_fd)?;
        let _ = ctx.world.close_fd(pipe_r);
    }

    Ok(())
}
