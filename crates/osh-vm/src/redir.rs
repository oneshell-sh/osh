//! I/O redirection applicator with CLOEXEC FD restoration, heredocs, and Zsh `MULTIOS`.

mod bash;
mod frame;
mod multios;

use osh_sys::{ForkOutcome, OpenFlags, OsWorld, SysError, write_all_fd};
use std::io;

use osh_core::{DialectId, ExitStatus, Fd, NulFreeBytes};
use osh_hir::{AssignScope, HereDocBody, HirUnit, OpenMode, Redir, RedirFd, RedirId, RedirKind};
use osh_state::{Message, Value, VarFlags};

pub(crate) use self::bash::try_exec_bash_read_subst;
use self::bash::{
    assign_bash_var_alloc_fd, bad_fd_error, bash_redir_label, expand_redir_word,
    map_var_alloc_dup_error, on_fd_closed, read_var_alloc_subscript, report_var_alloc_assign_err,
};
pub use self::frame::SavedFdFrame;
use self::frame::install_opened_fd;
use crate::error::VmError;
use crate::expand::expand_word_scalar;
use crate::redir::multios::{apply_redirs_multios, default_fd_for};
use crate::traits::BuiltinDispatcher;
use crate::vm::ExecCtx;
use crate::vm::fd_ops::{
    ForkChildPolicy, check_user_fd, close_private_handle, dup_high_unreserved, dup_protected_slot,
    ensure_target_relocatable, prepare_forked_child_fds,
};

/// Minimum descriptor used for shell-internal saved FDs (`fcntl(F_DUPFD_CLOEXEC, 10)`).
pub(super) const SAVED_FD_MIN: u32 = 10;

/// Maximum heredoc/herestring payload written directly into a pipe without forking a feeder.
const INLINE_HEREDOC_MAX: usize = 32 * 1024;

/// Applies an ordered slice of HIR redirections, returning a [`SavedFdFrame`] for restoration.
///
/// Honors Zsh `MULTIOS` when `state.options.multios()` is enabled and multiple input or output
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
    match apply_redirs_unrestored(ctx, unit, redirs) {
        Ok(frame) => Ok(frame),
        Err(boxed) => {
            let (err, frame) = *boxed;
            let _ = frame.restore(ctx.state, ctx.world);
            Err(err)
        }
    }
}

/// Applies redirections and on failure returns `Box<(err, partial_frame)>` BEFORE restoring
/// saved FDs, allowing callers to emit diagnostics while prior redirections (e.g. `2>&1`) hold.
pub(crate) fn apply_redirs_unrestored<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    redirs: &[RedirId],
) -> Result<SavedFdFrame, Box<(VmError, SavedFdFrame)>> {
    if redirs.is_empty() {
        ctx.vm.pipe_multio_in = false;
        ctx.vm.pipe_multio_out = false;
        return Ok(SavedFdFrame::new());
    }

    let mut frame = SavedFdFrame::new();
    let res = if ctx.state.core.options.multios() {
        apply_redirs_multios(ctx, unit, redirs, &mut frame)
    } else {
        apply_redirs_sequential(ctx, unit, redirs, &mut frame)
    };

    if let Err(err) = res {
        return Err(Box::new((err, frame)));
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
        apply_single_redir(ctx, unit, Some(redir_id), &redir, frame)?;
    }
    Ok(())
}

pub(super) fn apply_single_redir<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    redir_id: Option<RedirId>,
    redir: &Redir,
    frame: &mut SavedFdFrame,
) -> Result<(), VmError> {
    if let RedirFd::VarAlloc(sym) = redir.fd {
        return apply_var_alloc_redir(ctx, unit, redir_id, sym, &redir.kind, frame);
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

    ensure_target_relocatable(ctx.state, target_fd)?;

    match &redir.kind {
        RedirKind::File { .. } | RedirKind::HereDoc { .. } | RedirKind::HereString(_) => {
            let opened = open_redir_source_fd(ctx, unit, &redir.kind)?;
            install_opened_fd(ctx.state, ctx.world, frame, opened, target_fd)
        }
        RedirKind::Close => {
            frame.save_user_fd(ctx.state, ctx.world, target_fd)?;
            match ctx.world.close_fd(target_fd) {
                Ok(()) => {
                    on_fd_closed(ctx.state, target_fd);
                    Ok(())
                }
                Err(err) if is_ebadf(err) => Ok(()),
                Err(err) => Err(VmError::Sys(err)),
            }
        }
        RedirKind::Dup { target, move_fd } => {
            let expanded = expand_redir_word(ctx, unit, *target, false, *move_fd)?;
            let raw = expanded.as_bytes();
            let is_bash = ctx.state.core.options.dialect == DialectId::Bash;
            if raw == b"-" {
                frame.save_user_fd(ctx.state, ctx.world, target_fd)?;
                match ctx.world.close_fd(target_fd) {
                    Ok(()) => {
                        on_fd_closed(ctx.state, target_fd);
                        Ok(())
                    }
                    Err(err) if is_ebadf(err) => Ok(()),
                    Err(err) => Err(VmError::Sys(err)),
                }
            } else if !is_bash && (raw == b"p" || raw == b"p-") {
                let close_coproc = *move_fd || raw == b"p-";
                let handle = match ctx.state.session.coproc_fds.as_ref() {
                    Some((read_h, write_h)) => {
                        if target_fd == Fd::STDIN {
                            read_h.clone()
                        } else {
                            write_h.clone()
                        }
                    }
                    None => None,
                };
                let Some(handle) = handle else {
                    return Err(VmError::Runtime(
                        "coprocess: bad file descriptor".to_owned(),
                    ));
                };
                let Some(src_fd) = handle.current() else {
                    return Err(VmError::Runtime(
                        "coprocess: bad file descriptor".to_owned(),
                    ));
                };
                let min_fd = Fd::new(SAVED_FD_MIN as i32).expect("SAVED_FD_MIN is non-negative");
                let dup_copy =
                    dup_protected_slot(ctx.state, ctx.world, src_fd, min_fd, Some(target_fd))
                        .map_err(|err| match err {
                            VmError::Sys(se) if is_ebadf(se) => {
                                VmError::Runtime("coprocess: bad file descriptor".to_owned())
                            }
                            other => other,
                        })?;
                install_opened_fd(ctx.state, ctx.world, frame, dup_copy, target_fd)?;
                if close_coproc {
                    close_private_handle(ctx.state, ctx.world, &handle);
                    if let Some((read_h, write_h)) = ctx.state.session.coproc_fds.as_mut() {
                        if target_fd == Fd::STDIN {
                            *read_h = None;
                        } else {
                            *write_h = None;
                        }
                        if read_h.is_none() && write_h.is_none() {
                            ctx.state.session.coproc_fds = None;
                        }
                    }
                }
                Ok(())
            } else {
                let (num_bytes, trailing_close) = match raw.strip_suffix(b"-") {
                    Some(prefix) => (prefix, true),
                    None => (raw, false),
                };
                if let Some(src_fd) = parse_fd_bytes(num_bytes) {
                    if !check_user_fd(ctx.state, src_fd) {
                        let label = bash_redir_label(ctx.state, unit, *target, raw);
                        return Err(bad_fd_error(ctx.state, label));
                    }
                    let min_fd =
                        Fd::new(SAVED_FD_MIN as i32).expect("SAVED_FD_MIN is non-negative");
                    let dup_copy =
                        dup_protected_slot(ctx.state, ctx.world, src_fd, min_fd, Some(target_fd))
                            .map_err(|err| match err {
                            VmError::Sys(se) if is_ebadf(se) => {
                                let label = bash_redir_label(ctx.state, unit, *target, raw);
                                bad_fd_error(ctx.state, label)
                            }
                            other => other,
                        })?;
                    let is_move = (*move_fd || trailing_close) && src_fd != target_fd;
                    if is_move && let Err(err) = frame.save_user_fd(ctx.state, ctx.world, src_fd) {
                        let _ = ctx.world.close_fd(dup_copy);
                        return Err(err);
                    }
                    install_opened_fd(ctx.state, ctx.world, frame, dup_copy, target_fd)?;
                    if is_move {
                        let _ = ctx.world.close_fd(src_fd);
                        on_fd_closed(ctx.state, src_fd);
                    }
                    Ok(())
                } else if is_bash && (target_fd != Fd::STDOUT || *move_fd || trailing_close) {
                    Err(VmError::Runtime(format!(
                        "{}: ambiguous redirect",
                        String::from_utf8_lossy(raw)
                    )))
                } else {
                    ensure_target_relocatable(ctx.state, Fd::STDERR)?;
                    let opened = open_file_for_mode(ctx, raw, OpenMode::Write)?;
                    install_both_out(ctx.state, ctx.world, frame, opened)
                }
            }
        }
        RedirKind::BothOut {
            append,
            clobber,
            target,
        } => {
            ensure_target_relocatable(ctx.state, Fd::STDERR)?;
            let expanded = expand_redir_word(ctx, unit, *target, true, false)?;
            let mode = match (*append, *clobber) {
                (true, true) => OpenMode::AppendClobber,
                (true, false) => OpenMode::Append,
                (false, true) => OpenMode::WriteClobber,
                (false, false) => OpenMode::Write,
            };
            let opened = open_file_for_mode(ctx, expanded.as_bytes(), mode)?;
            install_both_out(ctx.state, ctx.world, frame, opened)
        }
    }
}

fn install_both_out<W: OsWorld>(
    state: &mut osh_state::ShellState,
    world: &mut W,
    frame: &mut SavedFdFrame,
    opened: Fd,
) -> Result<(), VmError> {
    if opened == Fd::STDOUT {
        frame.record_was_closed(state, Fd::STDOUT);
        world.set_cloexec(Fd::STDOUT, false)?;
        frame.save_user_fd(state, world, Fd::STDERR)?;
        world.dup2(Fd::STDOUT, Fd::STDERR)?;
        return Ok(());
    }
    if opened == Fd::STDERR {
        frame.record_was_closed(state, Fd::STDERR);
        world.set_cloexec(Fd::STDERR, false)?;
        frame.save_user_fd(state, world, Fd::STDOUT)?;
        world.dup2(Fd::STDERR, Fd::STDOUT)?;
        return Ok(());
    }
    if let Err(err) = frame
        .save_user_fd(state, world, Fd::STDOUT)
        .and_then(|()| frame.save_user_fd(state, world, Fd::STDERR))
    {
        let _ = world.close_fd(opened);
        return Err(err);
    }
    let r1 = world.dup2(opened, Fd::STDOUT);
    let r2 = world.dup2(opened, Fd::STDERR);
    let _ = world.close_fd(opened);
    r1?;
    r2?;
    Ok(())
}

fn apply_var_alloc_redir<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    redir_id: Option<RedirId>,
    sym: osh_core::Symbol,
    kind: &RedirKind,
    frame: &mut SavedFdFrame,
) -> Result<(), VmError> {
    let is_bash = ctx.state.core.options.dialect == DialectId::Bash;
    let var_name = String::from_utf8_lossy(ctx.state.core.interner.resolve(sym)).into_owned();
    let dup_expanded = match kind {
        RedirKind::Dup { target, move_fd } => {
            Some(expand_redir_word(ctx, unit, *target, false, *move_fd)?)
        }
        _ => None,
    };
    let is_close = matches!(kind, RedirKind::Close)
        || dup_expanded.as_ref().is_some_and(|s| s.as_bytes() == b"-");
    let (param_readonly, param_value) =
        if is_bash && let Some(res) = read_var_alloc_subscript(ctx, sym)? {
            res
        } else {
            fd_param_value(ctx.state, sym)
        };
    if is_close {
        if !is_bash && param_readonly {
            return Err(VmError::Runtime(format!(
                "can't close file descriptor from readonly parameter {var_name}"
            )));
        }
        if let Some(fd) = param_value
            .as_ref()
            .and_then(|v| parse_fd_bytes(v.as_bytes()))
        {
            if !check_user_fd(ctx.state, fd) {
                if is_bash {
                    return Ok(());
                }
                return Err(VmError::Runtime(format!(
                    "failed to close file descriptor {}: bad file descriptor",
                    fd.as_raw()
                )));
            }
            if let Err(err) = ctx.world.close_fd(fd) {
                if is_ebadf(err) {
                    if is_bash {
                        on_fd_closed(ctx.state, fd);
                        return Ok(());
                    }
                    return Err(VmError::Runtime(format!(
                        "failed to close file descriptor {}: bad file descriptor",
                        fd.as_raw()
                    )));
                }
                return Err(VmError::Sys(err));
            }
            on_fd_closed(ctx.state, fd);
            let _ = ctx.state.core.private_fds.take_proc_sub_by_fd(fd);
            return Ok(());
        }
        if is_bash {
            return Err(VmError::Runtime(format!("{var_name}: ambiguous redirect")));
        }
        return Err(VmError::Runtime(format!(
            "cannot close file descriptor from parameter {var_name}"
        )));
    }
    if !is_bash && param_readonly {
        return Err(VmError::Runtime(format!(
            "can't allocate file descriptor to readonly parameter {var_name}"
        )));
    }
    if !is_bash
        && !ctx.state.core.options.get(osh_core::OptId::Clobber)
        && let Some(existing_fd) = param_value
            .as_ref()
            .and_then(|v| parse_fd_bytes(v.as_bytes()))
        && check_user_fd(ctx.state, existing_fd)
        && ctx.world.fstat_fd(existing_fd).is_ok()
    {
        return Err(VmError::Runtime(format!(
            "can't clobber parameter {var_name} containing file descriptor {}",
            existing_fd.as_raw()
        )));
    }
    let min_fd = Fd::new(SAVED_FD_MIN as i32).expect("SAVED_FD_MIN is non-negative");
    let mut close_move_src: Option<Fd> = None;
    let hi_fd = match kind {
        RedirKind::Dup { target, move_fd } => {
            let raw = dup_expanded
                .as_ref()
                .map_or(b"".as_slice(), osh_core::SmallBytes::as_bytes);
            let (num_bytes, trailing_close) = match raw.strip_suffix(b"-") {
                Some(prefix) => (prefix, true),
                None => (raw, false),
            };
            let src_fd = parse_fd_bytes(num_bytes).ok_or_else(|| {
                if is_bash {
                    VmError::Runtime(format!(
                        "{}: ambiguous redirect",
                        String::from_utf8_lossy(raw)
                    ))
                } else {
                    VmError::Runtime(format!(
                        "bad file descriptor: {}",
                        String::from_utf8_lossy(raw)
                    ))
                }
            })?;
            if !check_user_fd(ctx.state, src_fd) {
                let label = bash_redir_label(ctx.state, unit, *target, raw);
                return Err(bad_fd_error(ctx.state, label));
            }
            let hi =
                dup_high_unreserved(ctx.state, ctx.world, src_fd, min_fd, None).map_err(|err| {
                    match err {
                        VmError::Sys(se) if is_ebadf(se) => {
                            let label = bash_redir_label(ctx.state, unit, *target, raw);
                            bad_fd_error(ctx.state, label)
                        }
                        other => map_var_alloc_dup_error(ctx, unit, kind, other),
                    }
                })?;
            if (*move_fd || trailing_close) && src_fd != hi {
                close_move_src = Some(src_fd);
            }
            hi
        }
        _ => {
            let opened = open_redir_source_fd(ctx, unit, kind)?;
            if opened.as_u32() >= SAVED_FD_MIN && !ctx.state.core.private_fds.is_reserved(opened) {
                opened
            } else {
                match dup_high_unreserved(ctx.state, ctx.world, opened, min_fd, None) {
                    Ok(hi) => {
                        let _ = ctx.world.close_fd(opened);
                        hi
                    }
                    Err(err) => {
                        let _ = ctx.world.close_fd(opened);
                        return Err(map_var_alloc_dup_error(ctx, unit, kind, err));
                    }
                }
            }
        }
    };
    if let Err(err) = ctx.world.set_cloexec(hi_fd, false) {
        let _ = ctx.world.close_fd(hi_fd);
        return Err(VmError::Sys(err));
    }
    let policy = ctx.state.core.options;
    let assigned = if is_positional_name(ctx.state, sym) {
        let text = osh_core::SmallBytes::from(hi_fd.as_raw().to_string());
        crate::vm::assign::special::assign_for_var(ctx.state, ctx.world, ctx.host, sym, text)
    } else if is_bash
        && let Some(res) = assign_bash_var_alloc_fd(ctx, unit, redir_id, sym, hi_fd, &var_name)
    {
        res
    } else {
        ctx.state
            .core
            .scopes
            .set_var(
                sym,
                Value::Integer(i64::from(hi_fd.as_raw())),
                AssignScope::Default,
                &policy,
            )
            .map_err(|e| report_var_alloc_assign_err(ctx.state, ctx.world, &var_name, &e))
    };
    if let Err(e) = assigned {
        let _ = ctx.world.close_fd(hi_fd);
        return Err(e);
    }
    if let Some(src_fd) = close_move_src {
        let _ = ctx.world.close_fd(src_fd);
        on_fd_closed(ctx.state, src_fd);
    }
    if is_bash && ctx.state.get_bash_shopt("varredir_close").unwrap_or(false) {
        frame.push_var_alloc_fd(hi_fd);
    }
    Ok(())
}

/// Returns `true` for Zsh positional `{param}` names (`{1}`, `{12}`), which address `$1`.
fn is_positional_name(state: &osh_state::ShellState, sym: osh_core::Symbol) -> bool {
    state
        .core
        .interner
        .try_resolve(sym)
        .is_some_and(|n| !n.is_empty() && n.iter().all(u8::is_ascii_digit))
}

/// Returns `(readonly, scalar text)` of a `{param}` redirection target; positional names read
/// `$0` / `$N` (Zsh `{1}<&-` closes the descriptor number stored in `$1`).
fn fd_param_value(
    state: &osh_state::ShellState,
    sym: osh_core::Symbol,
) -> (bool, Option<osh_core::SmallBytes>) {
    if is_positional_name(state, sym) {
        let idx = state
            .core
            .interner
            .try_resolve(sym)
            .and_then(|n| std::str::from_utf8(n).ok()?.parse::<usize>().ok());
        let value = match idx {
            Some(0) => Some(state.core.arg0.clone()),
            Some(n) => state.core.scopes.positional_params().get(n - 1).cloned(),
            None => None,
        };
        return (false, value);
    }
    match state.core.scopes.get(sym) {
        Some(slot) => (
            slot.flags.contains(VarFlags::READONLY),
            slot.value.as_ref().map(|v| v.to_scalar_bytes(b' ')),
        ),
        None => (false, None),
    }
}

pub(super) fn open_redir_source_fd<W: OsWorld, B: BuiltinDispatcher<W>>(
    ctx: &mut ExecCtx<'_, W, B>,
    unit: &HirUnit,
    kind: &RedirKind,
) -> Result<Fd, VmError> {
    match kind {
        RedirKind::File { mode, target } => {
            let expanded = expand_redir_word(ctx, unit, *target, true, false)?;
            open_file_for_mode(ctx, expanded.as_bytes(), *mode)
        }
        RedirKind::HereDoc {
            strip_tabs, body, ..
        } => {
            let payload = match body {
                HereDocBody::Literal(bytes) => {
                    if *strip_tabs {
                        strip_leading_tabs(bytes.as_bytes())
                    } else {
                        bytes.as_bytes().to_vec()
                    }
                }
                // Leading tabs on `<<-` heredoc lines are already stripped at read time;
                // stripping after expansion would corrupt tabs produced by substitutions.
                HereDocBody::Expanded(word_id) => {
                    expand_word_scalar(ctx, unit, *word_id)?.as_bytes().to_vec()
                }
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
    if let Some(pol) = ctx.state.core.exec_policy.clone() {
        let denial = pol.check_network(raw_path).err().or_else(|| {
            (mode != OpenMode::Read).then(|| {
                let cwd = ctx
                    .world
                    .getcwd()
                    .map(|b| String::from_utf8_lossy(b.as_bytes()).into_owned())
                    .unwrap_or_default();
                pol.check_write_redir_resolved(&cwd, &String::from_utf8_lossy(raw_path))
            })?
        });
        if let Some(reason) = denial {
            ctx.state.core.last_policy_denied = Some(reason.clone());
            return Err(VmError::Runtime(format!("policy denied: {reason}")));
        }
    }
    if mode != OpenMode::Read && ctx.state.core.options.get(osh_core::OptId::Restricted) {
        if ctx.state.core.options.dialect == DialectId::Bash {
            return Err(VmError::Runtime(format!(
                "{}: restricted: cannot redirect output",
                String::from_utf8_lossy(raw_path)
            )));
        }
        return Err(VmError::Runtime(
            "writing redirection not allowed in restricted mode".to_owned(),
        ));
    }
    let path = NulFreeBytes::new(raw_path)
        .map_err(|_| VmError::Runtime("redirection path contains NUL byte".to_owned()))?;
    if !ctx.state.core.options.get(osh_core::OptId::Clobber)
        && mode == OpenMode::Write
        && let Ok(meta) = ctx.world.stat(&path)
        && meta.is_file
    {
        let allow_empty =
            meta.size == 0 && ctx.state.core.options.get(osh_core::OptId::ClobberEmpty);
        if !allow_empty {
            return Err(VmError::Runtime(ctx.state.message(Message::FileExists {
                path: &String::from_utf8_lossy(raw_path),
            })));
        }
    }
    let flags = match mode {
        OpenMode::Read => OpenFlags::READ_ONLY,
        OpenMode::Write | OpenMode::WriteClobber => OpenFlags::WRITE_TRUNC,
        OpenMode::Append if !ctx.state.core.options.get(osh_core::OptId::Clobber) => OpenFlags {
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
        VmError::Runtime(ctx.state.message(Message::System {
            subject: &String::from_utf8_lossy(raw_path),
            reason: &err.reason(),
        }))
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
            prepare_forked_child_fds(state, world, ForkChildPolicy::HELPER);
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

#[inline]
pub(super) fn is_ebadf(err: SysError) -> bool {
    err.is_bad_fd()
}

#[inline]
pub(crate) fn is_enosys(err: SysError) -> bool {
    err.to_io_error().kind() == io::ErrorKind::Unsupported
}
