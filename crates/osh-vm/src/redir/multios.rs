//! Zsh `MULTIOS` tee/cat fan-out and fan-in redirection orchestration (including globbing and
//! pipe+file multios) with deterministic save-before-open isolation and leak-free error rollback.

use std::collections::BTreeMap;

use osh_core::{DialectId, Fd, SmallBytes};
use osh_hir::{HirUnit, OpenMode, Redir, RedirFd, RedirId, RedirKind};
use osh_state::{PrivateFdHandle, PrivateFdKind, ShellState};
use osh_sys::OsWorld;
use smallvec::SmallVec;

use crate::error::VmError;
use crate::expand::{expand_word_fields, expand_word_scalar};
use crate::redir::{
    SavedFdFrame, apply_single_redir, install_opened_fd, is_ebadf, open_file_for_mode,
    open_redir_source_fd,
};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::fd_ops::{
    check_user_fd, close_private_handle, dup_high_unreserved, ensure_target_relocatable,
    promote_private_fd,
};

const MIN_DUP_FD: i32 = 10;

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

enum ExpandedRedir {
    FileMulti {
        fd: Fd,
        dir: RedirDir,
        mode: OpenMode,
        paths: Vec<SmallBytes>,
    },
    DupOutMulti {
        fd: Fd,
        src_fd: Fd,
        redir: Redir,
    },
    Single(Redir),
}

/// Owns all staged MULTIOS descriptors as relocatable `PrivateFdKind::MultioStage` handles
/// until handed off to helper forks, guaranteeing cleanup on any error and automatic relocation
/// if a mixed single redirection in the same command claims a staged slot.
#[derive(Default)]
struct MultioStaging {
    out_groups: BTreeMap<Fd, Vec<PrivateFdHandle>>,
    in_groups: BTreeMap<Fd, Vec<PrivateFdHandle>>,
}

impl MultioStaging {
    fn close_all<W: OsWorld>(&mut self, state: &mut ShellState, world: &mut W) {
        for handles in std::mem::take(&mut self.out_groups)
            .into_values()
            .chain(std::mem::take(&mut self.in_groups).into_values())
        {
            for h in &handles {
                close_private_handle(state, world, h);
            }
        }
    }
}

fn parse_dup_fd(raw: &[u8]) -> Option<Fd> {
    if raw.is_empty() || !raw.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(raw)
        .ok()
        .and_then(|s| s.parse::<i32>().ok())
        .and_then(|n| Fd::new(n).ok())
}

/// Promotes a newly opened multios staging FD into an unreserved `PrivateFdKind::MultioStage`
/// handle so it never collides with command targets and relocates automatically if targeted.
fn stage_opened_fd<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    opened: Fd,
) -> Result<PrivateFdHandle, VmError> {
    promote_private_fd(state, world, opened, PrivateFdKind::MultioStage)
}

pub(super) fn apply_redirs_multios<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    redirs: &[RedirId],
    frame: &mut SavedFdFrame,
) -> Result<(), VmError> {
    let pipe_in = std::mem::replace(&mut ctx.vm.pipe_multio_in, false);
    let pipe_out = std::mem::replace(&mut ctx.vm.pipe_multio_out, false);
    let glob_redirs = ctx.state.core.options.dialect == DialectId::Zsh;

    let mut out_counts: BTreeMap<Fd, usize> = BTreeMap::new();
    let mut in_counts: BTreeMap<Fd, usize> = BTreeMap::new();
    let mut expanded: Vec<ExpandedRedir> = Vec::with_capacity(redirs.len());

    for &redir_id in redirs {
        let redir = unit
            .redir(redir_id)
            .ok_or_else(|| VmError::Runtime(format!("invalid redir handle {redir_id}")))?
            .0
            .clone();
        if let Some(fd) = fixed_target_fd(&redir) {
            let dir = classify_redir_dir(&redir.kind);
            if glob_redirs
                && dir != RedirDir::Other
                && let RedirKind::File { mode, target } = redir.kind
            {
                let paths = expand_word_fields(ctx, unit, target)?;
                if paths.is_empty() {
                    let raw_target = expand_word_scalar(ctx, unit, target)?;
                    if !raw_target.is_empty() {
                        return Err(VmError::Runtime(format!(
                            "redirection failed (no match): {}",
                            String::from_utf8_lossy(raw_target.as_bytes())
                        )));
                    }
                }
                let count = paths.len().max(1);
                match dir {
                    RedirDir::Output => *out_counts.entry(fd).or_insert(0) += count,
                    RedirDir::Input => *in_counts.entry(fd).or_insert(0) += count,
                    RedirDir::Other => {}
                }
                expanded.push(ExpandedRedir::FileMulti {
                    fd,
                    dir,
                    mode,
                    paths,
                });
                continue;
            }
            if fd != Fd::STDIN
                && let RedirKind::Dup {
                    target,
                    move_fd: false,
                } = redir.kind
            {
                let target_bytes = expand_word_scalar(ctx, unit, target)?;
                if let Some(src_fd) = parse_dup_fd(target_bytes.as_bytes()) {
                    *out_counts.entry(fd).or_insert(0) += 1;
                    expanded.push(ExpandedRedir::DupOutMulti { fd, src_fd, redir });
                    continue;
                }
            }
            match dir {
                RedirDir::Output => *out_counts.entry(fd).or_insert(0) += 1,
                RedirDir::Input => *in_counts.entry(fd).or_insert(0) += 1,
                RedirDir::Other => {}
            }
        }
        expanded.push(ExpandedRedir::Single(redir));
    }

    let add_pipe_in = pipe_in && in_counts.get(&Fd::STDIN).copied().unwrap_or(0) >= 1;
    let add_pipe_out = pipe_out && out_counts.get(&Fd::STDOUT).copied().unwrap_or(0) >= 1;
    if add_pipe_in {
        *in_counts.entry(Fd::STDIN).or_insert(0) += 1;
    }
    if add_pipe_out {
        *out_counts.entry(Fd::STDOUT).or_insert(0) += 1;
    }

    // Preflight all static target FDs BEFORE opening or truncating any redirection file so a
    // non-relocatable private descriptor (e.g. POSIX `FlockLock`) fails closed with zero side effects.
    for item in &expanded {
        let fd_opt = match item {
            ExpandedRedir::FileMulti { fd, .. } | ExpandedRedir::DupOutMulti { fd, .. } => {
                Some(*fd)
            }
            ExpandedRedir::Single(r) => fixed_target_fd(r),
        };
        if let Some(fd) = fd_opt {
            ensure_target_relocatable(ctx.state, fd)?;
        }
    }

    let has_multi_out = out_counts.values().any(|&c| c > 1);
    let has_multi_in = in_counts.values().any(|&c| c > 1);
    if !has_multi_out && !has_multi_in {
        for item in &expanded {
            match item {
                ExpandedRedir::FileMulti {
                    fd, mode, paths, ..
                } => {
                    let path = paths.first().map_or(b"".as_slice(), SmallBytes::as_bytes);
                    let opened = open_file_for_mode(ctx, path, *mode)?;
                    install_opened_fd(ctx.state, ctx.world, frame, opened, *fd)?;
                }
                ExpandedRedir::DupOutMulti { redir, .. } | ExpandedRedir::Single(redir) => {
                    apply_single_redir(ctx, unit, None, redir, frame)?;
                }
            }
        }
        return Ok(());
    }

    // Reserve & snapshot every multi-group target FD BEFORE opening any group members, AND
    // temporarily reserve every single-redirection explicit target & numeric dup source FD so
    // staged `MultioStage` descriptors never land on any FD touched by the same command.
    for (&fd, &cnt) in &out_counts {
        if cnt > 1 {
            frame.save_user_fd(ctx.state, ctx.world, fd)?;
        }
    }
    for (&fd, &cnt) in &in_counts {
        if cnt > 1 {
            frame.save_user_fd(ctx.state, ctx.world, fd)?;
        }
    }
    let mut temp_reserved: SmallVec<[Fd; 4]> = SmallVec::new();
    let mut reserve_once = |state: &mut ShellState, fd: Fd| {
        if !temp_reserved.contains(&fd) {
            state.core.private_fds.reserve_pending_target(fd);
            temp_reserved.push(fd);
        }
    };
    for item in &expanded {
        match item {
            ExpandedRedir::FileMulti { fd, .. } => reserve_once(ctx.state, *fd),
            ExpandedRedir::DupOutMulti { fd, src_fd, .. } => {
                reserve_once(ctx.state, *fd);
                reserve_once(ctx.state, *src_fd);
            }
            ExpandedRedir::Single(r) => {
                if let Some(fd) = fixed_target_fd(r) {
                    reserve_once(ctx.state, fd);
                }
            }
        }
    }

    let mut staging = MultioStaging::default();
    let min_fd = Fd::new(MIN_DUP_FD).expect("MIN_DUP_FD is non-negative");

    let stage_res = (|| -> Result<(), VmError> {
        if add_pipe_in {
            let dup_in = dup_high_unreserved(ctx.state, ctx.world, Fd::STDIN, min_fd, None)?;
            let h = ctx
                .state
                .core
                .private_fds
                .register(PrivateFdKind::MultioStage, dup_in);
            staging.in_groups.entry(Fd::STDIN).or_default().push(h);
        }
        if add_pipe_out {
            let dup_out = dup_high_unreserved(ctx.state, ctx.world, Fd::STDOUT, min_fd, None)?;
            let h = ctx
                .state
                .core
                .private_fds
                .register(PrivateFdKind::MultioStage, dup_out);
            staging.out_groups.entry(Fd::STDOUT).or_default().push(h);
        }
        for item in &expanded {
            match item {
                ExpandedRedir::FileMulti {
                    fd,
                    dir,
                    mode,
                    paths,
                } => {
                    let is_multi = match dir {
                        RedirDir::Output => out_counts.get(fd).copied().unwrap_or(0) > 1,
                        RedirDir::Input => in_counts.get(fd).copied().unwrap_or(0) > 1,
                        RedirDir::Other => false,
                    };
                    if is_multi {
                        let iter_paths: &[SmallBytes] = if paths.is_empty() {
                            &[SmallBytes::empty()]
                        } else {
                            paths.as_slice()
                        };
                        for p in iter_paths {
                            let opened = open_file_for_mode(ctx, p.as_bytes(), *mode)?;
                            let staged = stage_opened_fd(ctx.state, ctx.world, opened)?;
                            if *dir == RedirDir::Output {
                                staging.out_groups.entry(*fd).or_default().push(staged);
                            } else {
                                staging.in_groups.entry(*fd).or_default().push(staged);
                            }
                        }
                    } else {
                        let path = paths.first().map_or(b"".as_slice(), SmallBytes::as_bytes);
                        let opened = open_file_for_mode(ctx, path, *mode)?;
                        install_opened_fd(ctx.state, ctx.world, frame, opened, *fd)?;
                    }
                }
                ExpandedRedir::DupOutMulti { fd, src_fd, redir } => {
                    if out_counts.get(fd).copied().unwrap_or(0) > 1 {
                        if !check_user_fd(ctx.state, *src_fd) {
                            return Err(VmError::Runtime(format!(
                                "{}: bad file descriptor",
                                src_fd.as_raw()
                            )));
                        }
                        let dup_copy =
                            dup_high_unreserved(ctx.state, ctx.world, *src_fd, min_fd, None)
                                .map_err(|err| match err {
                                    VmError::Sys(se) if is_ebadf(se) => VmError::Runtime(format!(
                                        "{}: bad file descriptor",
                                        src_fd.as_raw()
                                    )),
                                    other => other,
                                })?;
                        let h = ctx
                            .state
                            .core
                            .private_fds
                            .register(PrivateFdKind::MultioStage, dup_copy);
                        staging.out_groups.entry(*fd).or_default().push(h);
                    } else {
                        apply_single_redir(ctx, unit, None, redir, frame)?;
                    }
                }
                ExpandedRedir::Single(redir) => {
                    if let Some(fd) = fixed_target_fd(redir) {
                        let dir = classify_redir_dir(&redir.kind);
                        if dir == RedirDir::Output && out_counts.get(&fd).copied().unwrap_or(0) > 1
                        {
                            let opened = open_redir_source_fd(ctx, unit, &redir.kind)?;
                            let staged = stage_opened_fd(ctx.state, ctx.world, opened)?;
                            staging.out_groups.entry(fd).or_default().push(staged);
                            continue;
                        }
                        if dir == RedirDir::Input && in_counts.get(&fd).copied().unwrap_or(0) > 1 {
                            let opened = open_redir_source_fd(ctx, unit, &redir.kind)?;
                            let staged = stage_opened_fd(ctx.state, ctx.world, opened)?;
                            staging.in_groups.entry(fd).or_default().push(staged);
                            continue;
                        }
                    }
                    apply_single_redir(ctx, unit, None, redir, frame)?;
                }
            }
        }
        Ok(())
    })();

    for fd in temp_reserved {
        ctx.state.core.private_fds.release_pending_target(fd);
    }

    if let Err(err) = stage_res {
        staging.close_all(ctx.state, ctx.world);
        return Err(err);
    }

    let install_res = (|| -> Result<(), VmError> {
        while let Some((target_fd, outputs)) = staging.out_groups.pop_first() {
            let pipe_res = ctx.world.pipe_cloexec();
            let (pipe_r, pipe_w) = match pipe_res {
                Ok(pair) => pair,
                Err(err) => {
                    for h in &outputs {
                        close_private_handle(ctx.state, ctx.world, h);
                    }
                    return Err(VmError::Sys(err));
                }
            };
            let out_fds: Vec<Fd> = outputs
                .iter()
                .filter_map(PrivateFdHandle::current)
                .collect();
            let tee_pid = ctx.world.spawn_multio_tee(pipe_r, &out_fds);
            let _ = ctx.world.close_fd(pipe_r);
            for h in &outputs {
                close_private_handle(ctx.state, ctx.world, h);
            }
            let pid = match tee_pid {
                Ok(pid) => pid,
                Err(err) => {
                    let _ = ctx.world.close_fd(pipe_w);
                    return Err(VmError::Sys(err));
                }
            };
            frame.push_multio_child(pid);
            if pipe_w == target_fd {
                if let Err(err) = ctx.world.set_cloexec(pipe_w, false) {
                    let _ = ctx.world.close_fd(pipe_w);
                    return Err(VmError::Sys(err));
                }
            } else {
                let dup_res = ctx.world.dup2(pipe_w, target_fd);
                let _ = ctx.world.close_fd(pipe_w);
                dup_res?;
            }
        }

        while let Some((target_fd, inputs)) = staging.in_groups.pop_first() {
            let pipe_res = ctx.world.pipe_cloexec();
            let (pipe_r, pipe_w) = match pipe_res {
                Ok(pair) => pair,
                Err(err) => {
                    for h in &inputs {
                        close_private_handle(ctx.state, ctx.world, h);
                    }
                    return Err(VmError::Sys(err));
                }
            };
            let in_fds: Vec<Fd> = inputs.iter().filter_map(PrivateFdHandle::current).collect();
            let cat_pid = ctx.world.spawn_multio_cat(&in_fds, pipe_w);
            for h in &inputs {
                close_private_handle(ctx.state, ctx.world, h);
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
            if pipe_r == target_fd {
                if let Err(err) = ctx.world.set_cloexec(pipe_r, false) {
                    let _ = ctx.world.close_fd(pipe_r);
                    return Err(VmError::Sys(err));
                }
            } else {
                let dup_res = ctx.world.dup2(pipe_r, target_fd);
                let _ = ctx.world.close_fd(pipe_r);
                dup_res?;
            }
        }
        Ok(())
    })();

    if let Err(err) = install_res {
        staging.close_all(ctx.state, ctx.world);
        return Err(err);
    }

    Ok(())
}
