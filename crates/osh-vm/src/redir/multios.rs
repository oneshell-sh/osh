//! Zsh `MULTIOS` tee/cat fan-out and fan-in redirection orchestration (including globbing and pipe+file multios).

use osh_core::{DialectId, Fd, SmallBytes};
use osh_hir::{HirUnit, OpenMode, Redir, RedirFd, RedirId, RedirKind};
use osh_sys::OsWorld;
use rustc_hash::FxHashMap;

use crate::error::VmError;
use crate::expand::{expand_word_fields, expand_word_scalar};
use crate::redir::{SavedFdFrame, apply_single_redir, open_file_for_mode, open_redir_source_fd};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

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

fn parse_dup_fd(raw: &[u8]) -> Option<Fd> {
    if raw.is_empty() || !raw.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(raw)
        .ok()
        .and_then(|s| s.parse::<i32>().ok())
        .and_then(|n| Fd::new(n).ok())
}

pub(super) fn apply_redirs_multios<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    redirs: &[RedirId],
    frame: &mut SavedFdFrame,
) -> Result<(), VmError> {
    let pipe_in = std::mem::replace(&mut ctx.vm.pipe_multio_in, false);
    let pipe_out = std::mem::replace(&mut ctx.vm.pipe_multio_out, false);
    let glob_redirs = ctx.state.policy.dialect == DialectId::Zsh;

    let mut out_counts: FxHashMap<Fd, usize> = FxHashMap::default();
    let mut in_counts: FxHashMap<Fd, usize> = FxHashMap::default();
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
                    frame.save_user_fd(ctx.state, ctx.world, *fd)?;
                    if opened != *fd {
                        let dup_res = ctx.world.dup2(opened, *fd);
                        let _ = ctx.world.close_fd(opened);
                        dup_res?;
                    }
                }
                ExpandedRedir::DupOutMulti { redir, .. } | ExpandedRedir::Single(redir) => {
                    apply_single_redir(ctx, unit, redir, frame)?;
                }
            }
        }
        return Ok(());
    }

    let mut out_groups: FxHashMap<Fd, Vec<Fd>> = FxHashMap::default();
    let mut in_groups: FxHashMap<Fd, Vec<Fd>> = FxHashMap::default();
    let min_fd = Fd::new(MIN_DUP_FD).expect("MIN_DUP_FD is non-negative");

    let open_res = (|| -> Result<(), VmError> {
        if add_pipe_in {
            let dup_in = ctx.world.dup_high_cloexec(Fd::STDIN, min_fd)?;
            in_groups.entry(Fd::STDIN).or_default().push(dup_in);
        }
        if add_pipe_out {
            let dup_out = ctx.world.dup_high_cloexec(Fd::STDOUT, min_fd)?;
            out_groups.entry(Fd::STDOUT).or_default().push(dup_out);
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
                        for p in paths {
                            let opened = open_file_for_mode(ctx, p.as_bytes(), *mode)?;
                            if *dir == RedirDir::Output {
                                out_groups.entry(*fd).or_default().push(opened);
                            } else {
                                in_groups.entry(*fd).or_default().push(opened);
                            }
                        }
                    } else {
                        let path = paths.first().map_or(b"".as_slice(), SmallBytes::as_bytes);
                        let opened = open_file_for_mode(ctx, path, *mode)?;
                        frame.save_user_fd(ctx.state, ctx.world, *fd)?;
                        if opened != *fd {
                            let dup_res = ctx.world.dup2(opened, *fd);
                            let _ = ctx.world.close_fd(opened);
                            dup_res?;
                        }
                    }
                }
                ExpandedRedir::DupOutMulti { fd, src_fd, redir } => {
                    if out_counts.get(fd).copied().unwrap_or(0) > 1 {
                        crate::vm::tempfile::relocate_live_temp_dirfd(
                            ctx.state, ctx.world, *src_fd,
                        )?;
                        let dup_copy = ctx.world.dup_high_cloexec(*src_fd, min_fd)?;
                        out_groups.entry(*fd).or_default().push(dup_copy);
                    } else {
                        apply_single_redir(ctx, unit, redir, frame)?;
                    }
                }
                ExpandedRedir::Single(redir) => {
                    if let Some(fd) = fixed_target_fd(redir) {
                        let dir = classify_redir_dir(&redir.kind);
                        if dir == RedirDir::Output && out_counts.get(&fd).copied().unwrap_or(0) > 1
                        {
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
            }
        }
        Ok(())
    })();

    if let Err(err) = open_res {
        for fds in out_groups.into_values().chain(in_groups.into_values()) {
            for fd in fds {
                let _ = ctx.world.close_fd(fd);
            }
        }
        return Err(err);
    }

    for (target_fd, outputs) in out_groups {
        frame.save_user_fd(ctx.state, ctx.world, target_fd)?;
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
        if pipe_w == target_fd {
            let _ = ctx.world.set_cloexec(pipe_w, false);
        } else {
            ctx.world.dup2(pipe_w, target_fd)?;
            let _ = ctx.world.close_fd(pipe_w);
        }
    }

    for (target_fd, inputs) in in_groups {
        frame.save_user_fd(ctx.state, ctx.world, target_fd)?;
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
        if pipe_r == target_fd {
            let _ = ctx.world.set_cloexec(pipe_r, false);
        } else {
            ctx.world.dup2(pipe_r, target_fd)?;
            let _ = ctx.world.close_fd(pipe_r);
        }
    }

    Ok(())
}
