//! I/O redirection applicator with CLOEXEC FD restoration, heredocs, and Zsh `MULTIOS`.

mod multios;

use std::io;

use osh_core::{ExitStatus, Fd, NulFreeBytes, Pid};
use osh_hir::{AssignScope, HereDocBody, HirUnit, OpenMode, Redir, RedirFd, RedirId, RedirKind};
use osh_state::{Value, VarFlags};
use osh_sys::{ForkOutcome, OpenFlags, OsWorld, SysError, WaitOpts};
use smallvec::SmallVec;

use crate::error::VmError;
use crate::expand::expand_word_scalar;
use crate::redir::multios::{apply_redirs_multios, default_fd_for};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;

/// Minimum descriptor used for shell-internal saved FDs (`fcntl(F_DUPFD_CLOEXEC, 10)`).
const SAVED_FD_MIN: u32 = 10;

/// Maximum heredoc/herestring payload written directly into a pipe without forking a feeder.
const INLINE_HEREDOC_MAX: usize = 32 * 1024;

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
struct SavedFdEntry {
    target: Fd,
    /// `Some(hi)` restores `dup2(hi, target)` + `close(hi)`; `None` closes `target`.
    saved: Option<Fd>,
}

/// RAII-style record of file descriptors saved before applying redirections.
///
/// Always restored via [`Self::restore`] so saved descriptors never leak across commands
/// or child `exec` calls.
#[derive(Default, Debug)]
pub struct SavedFdFrame {
    entries: SmallVec<[SavedFdEntry; 4]>,
    proc_subs: SmallVec<[(Fd, Pid); 2]>,
    multio_children: SmallVec<[Pid; 2]>,
}

impl SavedFdFrame {
    /// Creates an empty saved-FD frame.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` when no descriptors, process substitutions, or multio helpers were recorded.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.proc_subs.is_empty() && self.multio_children.is_empty()
    }

    /// Returns the saved high-FD copy of `target` if `target` was backed up in this frame.
    #[must_use]
    pub(crate) fn saved_fd_for(&self, target: Fd) -> Option<Fd> {
        self.entries
            .iter()
            .find(|e| e.target == target)
            .and_then(|e| e.saved)
    }

    pub(crate) fn extend_proc_subs(&mut self, items: impl IntoIterator<Item = (Fd, Pid)>) {
        self.proc_subs.extend(items);
    }

    pub(super) fn push_multio_child(&mut self, pid: Pid) {
        self.multio_children.push(pid);
    }

    /// Saves `target` to a high `FD_CLOEXEC` descriptor (`>= 10`) unless already saved in this frame.
    ///
    /// # Errors
    ///
    /// Returns [`VmError::Sys`] on unexpected `fcntl` errors other than `EBADF`.
    pub fn save_fd<W: OsWorld>(&mut self, world: &mut W, target: Fd) -> Result<(), VmError> {
        if self.entries.iter().any(|e| e.target == target) {
            return Ok(());
        }
        let min_fd = Fd::new(SAVED_FD_MIN as i32).expect("SAVED_FD_MIN is non-negative");
        let saved = match world.dup_high_cloexec(target, min_fd) {
            Ok(hi) => Some(hi),
            Err(err) if is_ebadf(err) => None,
            Err(err) => return Err(VmError::Sys(err)),
        };
        self.entries.push(SavedFdEntry { target, saved });
        Ok(())
    }

    pub(crate) fn save_user_fd<W: OsWorld>(
        &mut self,
        state: &mut osh_state::ShellState,
        world: &mut W,
        target: Fd,
    ) -> Result<(), VmError> {
        crate::vm::tempfile::relocate_live_temp_dirfd(state, world, target)?;
        self.save_fd(world, target)
    }

    /// Restores every saved descriptor in reverse order and waits for any multio helper children.
    ///
    /// # Errors
    ///
    /// Returns the first non-benign [`VmError`] encountered while restoring descriptors.
    pub fn restore<W: OsWorld>(
        self,
        state: &mut osh_state::ShellState,
        world: &mut W,
    ) -> Result<(), VmError> {
        let mut first_err: Option<VmError> = None;
        for entry in self.entries.into_iter().rev() {
            if let Err(err) =
                crate::vm::tempfile::relocate_live_temp_dirfd(state, world, entry.target)
            {
                if first_err.is_none() {
                    first_err = Some(err);
                }
                if let Some(hi) = entry.saved {
                    let _ = world.close_fd(hi);
                }
                continue;
            }
            match entry.saved {
                Some(hi) => {
                    if let Err(err) = world.dup2(hi, entry.target)
                        && first_err.is_none()
                    {
                        first_err = Some(VmError::Sys(err));
                    }
                    let _ = world.close_fd(hi);
                }
                None => {
                    let _ = world.close_fd(entry.target);
                }
            }
        }
        for (fd, _) in &self.proc_subs {
            let _ = world.close_fd(*fd);
        }
        for (_, pid) in self.proc_subs {
            loop {
                match world.wait_pid(pid, WaitOpts::default()) {
                    Ok(_) => break,
                    Err(err) if err.is_interrupted() => continue,
                    Err(_) => break,
                }
            }
        }
        for pid in self.multio_children {
            loop {
                match world.wait_pid(pid, WaitOpts::default()) {
                    Ok(_) => break,
                    Err(err) if err.is_interrupted() => continue,
                    Err(_) => break,
                }
            }
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// Commits redirected descriptors permanently (used by `exec` without a command),
    /// closing only the high backup copies and waiting for any helper children.
    pub fn commit_permanent<W: OsWorld>(self, world: &mut W) {
        for entry in self.entries {
            if let Some(hi) = entry.saved {
                let _ = world.close_fd(hi);
            }
        }
        for (fd, _) in &self.proc_subs {
            let _ = world.close_fd(*fd);
        }
        for (_, pid) in self.proc_subs {
            loop {
                match world.wait_pid(pid, WaitOpts::default()) {
                    Ok(_) => break,
                    Err(err) if err.is_interrupted() => continue,
                    Err(_) => break,
                }
            }
        }
        // Leave `self.multio_children` running until the permanent descriptor is closed.
    }
}

/// Applies an ordered slice of HIR redirections, returning a [`SavedFdFrame`] for restoration.
///
/// Honors Zsh `MULTIOS` when `state.policy.multios` is enabled and multiple input or output
/// redirections target the same descriptor.
///
/// # Errors
///
/// Restores any partially applied descriptors before returning [`VmError`].
pub fn apply_redirs<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    redirs: &[RedirId],
) -> Result<SavedFdFrame, VmError> {
    if redirs.is_empty() {
        ctx.vm.pipe_multio_in = false;
        ctx.vm.pipe_multio_out = false;
        return Ok(SavedFdFrame::new());
    }

    let mut frame = SavedFdFrame::new();
    let res = if ctx.state.policy.multios {
        apply_redirs_multios(ctx, unit, redirs, &mut frame)
    } else {
        apply_redirs_sequential(ctx, unit, redirs, &mut frame)
    };

    if let Err(err) = res {
        let _ = frame.restore(ctx.state, ctx.world);
        return Err(err);
    }
    Ok(frame)
}

fn apply_redirs_sequential<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    redirs: &[RedirId],
    frame: &mut SavedFdFrame,
) -> Result<(), VmError> {
    for &redir_id in redirs {
        let redir = unit
            .redir(redir_id)
            .ok_or_else(|| VmError::Runtime(format!("invalid redir handle {redir_id}")))?
            .0
            .clone();
        apply_single_redir(ctx, unit, &redir, frame)?;
    }
    Ok(())
}

pub(super) fn apply_single_redir<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    redir: &Redir,
    frame: &mut SavedFdFrame,
) -> Result<(), VmError> {
    if let RedirFd::VarAlloc(sym) = redir.fd {
        return apply_var_alloc_redir(ctx, unit, sym, &redir.kind);
    }

    let target_fd = match redir.fd {
        RedirFd::Default => match redir.kind {
            RedirKind::File {
                mode: OpenMode::ReadWrite,
                ..
            } => Fd::STDIN,
            _ => default_fd_for(&redir.kind),
        },
        RedirFd::Explicit(fd) => fd,
        RedirFd::VarAlloc(_) => unreachable!(),
    };

    match &redir.kind {
        RedirKind::File { .. } | RedirKind::HereDoc { .. } | RedirKind::HereString(_) => {
            let opened = open_redir_source_fd(ctx, unit, &redir.kind)?;
            frame.save_user_fd(ctx.state, ctx.world, target_fd)?;
            if opened != target_fd {
                let dup_res = ctx.world.dup2(opened, target_fd);
                let _ = ctx.world.close_fd(opened);
                dup_res?;
            }
            Ok(())
        }
        RedirKind::Close => {
            frame.save_user_fd(ctx.state, ctx.world, target_fd)?;
            match ctx.world.close_fd(target_fd) {
                Ok(()) => Ok(()),
                Err(err) if is_ebadf(err) => Ok(()),
                Err(err) => Err(VmError::Sys(err)),
            }
        }
        RedirKind::Dup { target, move_fd } => {
            let expanded = expand_word_scalar(ctx, unit, *target)?;
            let raw = expanded.as_bytes();
            if raw == b"-" {
                frame.save_user_fd(ctx.state, ctx.world, target_fd)?;
                match ctx.world.close_fd(target_fd) {
                    Ok(()) => Ok(()),
                    Err(err) if is_ebadf(err) => Ok(()),
                    Err(err) => Err(VmError::Sys(err)),
                }
            } else if raw == b"p" || raw == b"p-" {
                let close_coproc = *move_fd || raw == b"p-";
                let Some((coproc_in, coproc_out)) = ctx.state.coproc_fds else {
                    return Err(VmError::Runtime(
                        "coprocess: bad file descriptor".to_owned(),
                    ));
                };
                let src_fd = if target_fd == Fd::STDIN {
                    coproc_in
                } else {
                    coproc_out
                };
                let min_fd = Fd::new(SAVED_FD_MIN as i32).expect("SAVED_FD_MIN is non-negative");
                let dup_copy = ctx.world.dup_high_cloexec(src_fd, min_fd).map_err(|err| {
                    if is_ebadf(err) {
                        VmError::Runtime("coprocess: bad file descriptor".to_owned())
                    } else {
                        VmError::Sys(err)
                    }
                })?;
                frame.save_user_fd(ctx.state, ctx.world, target_fd)?;
                let dup_res = ctx.world.dup2(dup_copy, target_fd);
                let _ = ctx.world.close_fd(dup_copy);
                dup_res?;
                if close_coproc {
                    let _ = ctx.world.close_fd(src_fd);
                }
                Ok(())
            } else {
                let (num_bytes, trailing_close) = match raw.strip_suffix(b"-") {
                    Some(prefix) => (prefix, true),
                    None => (raw, false),
                };
                if let Some(src_fd) = parse_fd_bytes(num_bytes) {
                    crate::vm::tempfile::relocate_live_temp_dirfd(ctx.state, ctx.world, src_fd)?;
                    // Validate/copy `src_fd` BEFORE `frame.save_user_fd`, so saving `target_fd`
                    // onto a free FD >= 10 cannot accidentally re-open a closed `src_fd`.
                    let min_fd =
                        Fd::new(SAVED_FD_MIN as i32).expect("SAVED_FD_MIN is non-negative");
                    let dup_copy = ctx.world.dup_high_cloexec(src_fd, min_fd).map_err(|err| {
                        if is_ebadf(err) {
                            VmError::Runtime(format!("{}: bad file descriptor", src_fd.as_raw()))
                        } else {
                            VmError::Sys(err)
                        }
                    })?;
                    frame.save_user_fd(ctx.state, ctx.world, target_fd)?;
                    let dup_res = ctx.world.dup2(dup_copy, target_fd);
                    let _ = ctx.world.close_fd(dup_copy);
                    dup_res?;
                    if (*move_fd || trailing_close) && src_fd != target_fd {
                        let _ = ctx.world.close_fd(src_fd);
                    }
                    Ok(())
                } else {
                    let opened = open_file_for_mode(ctx, raw, OpenMode::Write)?;
                    frame.save_user_fd(ctx.state, ctx.world, Fd::STDOUT)?;
                    frame.save_user_fd(ctx.state, ctx.world, Fd::STDERR)?;
                    let r1 = ctx.world.dup2(opened, Fd::STDOUT);
                    let r2 = ctx.world.dup2(opened, Fd::STDERR);
                    if opened != Fd::STDOUT && opened != Fd::STDERR {
                        let _ = ctx.world.close_fd(opened);
                    }
                    r1?;
                    r2?;
                    Ok(())
                }
            }
        }
        RedirKind::BothOut {
            append,
            clobber,
            target,
        } => {
            let expanded = expand_word_scalar(ctx, unit, *target)?;
            let mode = match (*append, *clobber) {
                (true, true) => OpenMode::AppendClobber,
                (true, false) => OpenMode::Append,
                (false, true) => OpenMode::WriteClobber,
                (false, false) => OpenMode::Write,
            };
            let opened = open_file_for_mode(ctx, expanded.as_bytes(), mode)?;
            frame.save_fd(ctx.world, Fd::STDOUT)?;
            frame.save_fd(ctx.world, Fd::STDERR)?;
            let r1 = ctx.world.dup2(opened, Fd::STDOUT);
            let r2 = ctx.world.dup2(opened, Fd::STDERR);
            if opened != Fd::STDOUT && opened != Fd::STDERR {
                let _ = ctx.world.close_fd(opened);
            }
            r1?;
            r2?;
            Ok(())
        }
    }
}

fn apply_var_alloc_redir<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    sym: osh_core::Symbol,
    kind: &RedirKind,
) -> Result<(), VmError> {
    let var_name = String::from_utf8_lossy(ctx.state.interner.resolve(sym)).into_owned();
    let is_close = match kind {
        RedirKind::Close => true,
        RedirKind::Dup { target, .. } => expand_word_scalar(ctx, unit, *target)?.as_bytes() == b"-",
        _ => false,
    };
    if is_close {
        if let Some(slot) = ctx.state.scopes.get(sym, ctx.state.policy.scope_mode) {
            if slot.flags.contains(VarFlags::READONLY) {
                return Err(VmError::Runtime(format!(
                    "can't close file descriptor from readonly parameter {var_name}"
                )));
            }
            if let Some(ref val) = slot.value {
                let raw = val.to_int();
                if let Ok(fd) = Fd::new(raw as i32) {
                    crate::vm::tempfile::relocate_live_temp_dirfd(ctx.state, ctx.world, fd)?;
                    if let Err(err) = ctx.world.close_fd(fd) {
                        if is_ebadf(err) {
                            return Err(VmError::Runtime(format!(
                                "failed to close file descriptor {raw}: bad file descriptor"
                            )));
                        }
                        return Err(VmError::Sys(err));
                    }
                    return Ok(());
                }
            }
        }
        return Err(VmError::Runtime(format!(
            "cannot close file descriptor from parameter {var_name}"
        )));
    }
    if let Some(slot) = ctx.state.scopes.get(sym, ctx.state.policy.scope_mode)
        && slot.flags.contains(VarFlags::READONLY)
    {
        return Err(VmError::Runtime(format!(
            "can't allocate file descriptor to readonly parameter {var_name}"
        )));
    }
    if ctx.state.policy.noclobber
        && let Some(slot) = ctx.state.scopes.get(sym, ctx.state.policy.scope_mode)
        && let Some(ref val) = slot.value
    {
        let scalar = val.to_scalar_bytes(b' ');
        if let Some(existing_fd) = parse_fd_bytes(scalar.as_bytes()) {
            crate::vm::tempfile::relocate_live_temp_dirfd(ctx.state, ctx.world, existing_fd)?;
            if ctx.world.fstat_fd(existing_fd).is_ok() {
                return Err(VmError::Runtime(format!(
                    "can't clobber parameter {var_name} containing file descriptor {}",
                    existing_fd.as_raw()
                )));
            }
        }
    }
    let min_fd = Fd::new(SAVED_FD_MIN as i32).expect("SAVED_FD_MIN is non-negative");
    let hi_fd = match kind {
        RedirKind::Dup { target, move_fd } => {
            let expanded = expand_word_scalar(ctx, unit, *target)?;
            let raw = expanded.as_bytes();
            let (num_bytes, trailing_close) = match raw.strip_suffix(b"-") {
                Some(prefix) => (prefix, true),
                None => (raw, false),
            };
            let src_fd = parse_fd_bytes(num_bytes).ok_or_else(|| {
                VmError::Runtime(format!(
                    "bad file descriptor: {}",
                    String::from_utf8_lossy(raw)
                ))
            })?;
            crate::vm::tempfile::relocate_live_temp_dirfd(ctx.state, ctx.world, src_fd)?;
            let hi = ctx.world.dup_high_cloexec(src_fd, min_fd).map_err(|err| {
                if is_ebadf(err) {
                    VmError::Runtime(format!("{}: bad file descriptor", src_fd.as_raw()))
                } else {
                    VmError::Sys(err)
                }
            })?;
            if (*move_fd || trailing_close) && src_fd != hi {
                let _ = ctx.world.close_fd(src_fd);
            }
            hi
        }
        _ => {
            let opened = open_redir_source_fd(ctx, unit, kind)?;
            if opened.as_u32() >= SAVED_FD_MIN {
                opened
            } else {
                let hi = ctx.world.dup_high_cloexec(opened, min_fd)?;
                let _ = ctx.world.close_fd(opened);
                hi
            }
        }
    };
    let policy = ctx.state.policy.clone();
    ctx.state
        .scopes
        .set_var(
            sym,
            Value::Integer(i64::from(hi_fd.as_raw())),
            AssignScope::Default,
            &policy,
        )
        .map_err(|e| VmError::Runtime(e.format_with_interner(&ctx.state.interner)))?;
    Ok(())
}

pub(super) fn open_redir_source_fd<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    kind: &RedirKind,
) -> Result<Fd, VmError> {
    match kind {
        RedirKind::File { mode, target } => {
            let expanded = expand_word_scalar(ctx, unit, *target)?;
            open_file_for_mode(ctx, expanded.as_bytes(), *mode)
        }
        RedirKind::HereDoc {
            strip_tabs, body, ..
        } => {
            let raw = match body {
                HereDocBody::Literal(bytes) => bytes.clone(),
                HereDocBody::Expanded(word_id) => expand_word_scalar(ctx, unit, *word_id)?,
            };
            let payload = if *strip_tabs {
                strip_leading_tabs(raw.as_bytes())
            } else {
                raw.as_bytes().to_vec()
            };
            open_pipe_with_payload(ctx.state, ctx.world, &payload)
        }
        RedirKind::HereString(word_id) => {
            let expanded = expand_word_scalar(ctx, unit, *word_id)?;
            let mut payload = Vec::with_capacity(expanded.len() + 1);
            payload.extend_from_slice(expanded.as_bytes());
            payload.push(b'\n');
            open_pipe_with_payload(ctx.state, ctx.world, &payload)
        }
        _ => Err(VmError::Runtime(
            "redirection kind cannot open a standalone descriptor".to_owned(),
        )),
    }
}

pub(super) fn open_file_for_mode<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    raw_path: &[u8],
    mode: OpenMode,
) -> Result<Fd, VmError> {
    if mode != OpenMode::Read && ctx.state.hot_opt(osh_state::HotOptions::RESTRICTED) {
        return Err(VmError::Runtime(
            "writing redirection not allowed in restricted mode".to_owned(),
        ));
    }
    let path = NulFreeBytes::new(raw_path)
        .map_err(|_| VmError::Runtime("redirection path contains NUL byte".to_owned()))?;
    if ctx.state.policy.noclobber
        && mode == OpenMode::Write
        && let Ok(meta) = ctx.world.stat(&path)
        && meta.is_file
    {
        let allow_empty = meta.size == 0 && ctx.state.hot_opt(osh_state::HotOptions::CLOBBER_EMPTY);
        if !allow_empty {
            return Err(VmError::Runtime(format!(
                "file exists: {}",
                String::from_utf8_lossy(raw_path)
            )));
        }
    }
    let flags = match mode {
        OpenMode::Read => OpenFlags::READ_ONLY,
        OpenMode::Write | OpenMode::WriteClobber => OpenFlags::WRITE_TRUNC,
        OpenMode::Append if ctx.state.policy.noclobber => OpenFlags {
            read: false,
            write: true,
            create: false,
            trunc: false,
            append: true,
            excl: false,
            cloexec: true,
            nonblock: false,
        },
        OpenMode::Append | OpenMode::AppendClobber => OpenFlags::WRITE_APPEND,
        OpenMode::ReadWrite => OpenFlags {
            read: true,
            write: true,
            create: true,
            trunc: false,
            append: false,
            excl: false,
            cloexec: true,
            nonblock: false,
        },
    };
    ctx.world.open_fd(&path, flags, 0o666).map_err(|err| {
        let path_s = String::from_utf8_lossy(raw_path);
        match err.to_io_error().kind() {
            io::ErrorKind::NotFound => {
                VmError::Runtime(format!("no such file or directory: {path_s}"))
            }
            io::ErrorKind::PermissionDenied => {
                VmError::Runtime(format!("permission denied: {path_s}"))
            }
            io::ErrorKind::IsADirectory => VmError::Runtime(format!("is a directory: {path_s}")),
            io::ErrorKind::AlreadyExists => VmError::Runtime(format!("file exists: {path_s}")),
            _ => VmError::Sys(err),
        }
    })
}

fn open_pipe_with_payload<W: OsWorld>(
    state: &mut osh_state::ShellState,
    world: &mut W,
    payload: &[u8],
) -> Result<Fd, VmError> {
    let (rfd, wfd) = world.pipe_cloexec()?;
    if payload.len() <= INLINE_HEREDOC_MAX {
        if let Err(err) = write_all_fd(world, wfd, payload) {
            let _ = world.close_fd(wfd);
            let _ = world.close_fd(rfd);
            return Err(VmError::Sys(err));
        }
        let _ = world.close_fd(wfd);
        return Ok(rfd);
    }

    match world.fork_subshell() {
        Ok(ForkOutcome::Child) => {
            crate::vm::tempfile::discard_live_temp_dirfds(state, world);
            let _ = world.close_fd(rfd);
            let _ = write_all_fd(world, wfd, payload);
            let _ = world.close_fd(wfd);
            world.exit_subshell(ExitStatus::SUCCESS);
        }
        Ok(ForkOutcome::Parent { .. }) => {
            let _ = world.close_fd(wfd);
            Ok(rfd)
        }
        Err(err) if is_enosys(err) => {
            if let Err(werr) = write_all_fd(world, wfd, payload) {
                let _ = world.close_fd(wfd);
                let _ = world.close_fd(rfd);
                return Err(VmError::Sys(werr));
            }
            let _ = world.close_fd(wfd);
            Ok(rfd)
        }
        Err(err) => {
            let _ = world.close_fd(wfd);
            let _ = world.close_fd(rfd);
            Err(VmError::Sys(err))
        }
    }
}

pub(crate) fn write_all_fd<W: OsWorld>(
    world: &mut W,
    fd: Fd,
    mut buf: &[u8],
) -> Result<(), SysError> {
    while !buf.is_empty() {
        match world.write_fd(fd, buf) {
            Ok(0) => {
                return Err(SysError::from_io(
                    io::Error::from(io::ErrorKind::WriteZero),
                    "write",
                ));
            }
            Ok(n) => buf = &buf[n..],
            Err(err) if err.is_interrupted() => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn strip_leading_tabs(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut at_line_start = true;
    for &b in input {
        if at_line_start && b == b'\t' {
            continue;
        }
        out.push(b);
        at_line_start = b == b'\n';
    }
    out
}

fn parse_fd_bytes(raw: &[u8]) -> Option<Fd> {
    let text = std::str::from_utf8(raw).ok()?;
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let num: i32 = text.parse().ok()?;
    Fd::new(num).ok()
}

/// POSIX `EBADF` errno constant (9 across Linux, macOS, and BSD).
const ERRNO_EBADF: i32 = 9;

#[inline]
fn is_ebadf(err: SysError) -> bool {
    err.errno() == ERRNO_EBADF
}

#[inline]
pub(crate) fn is_enosys(err: SysError) -> bool {
    err.to_io_error().kind() == io::ErrorKind::Unsupported
}
