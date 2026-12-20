//! Reservation-backed saved file-descriptor frame (`SavedFdFrame`) with allocation-free rollback.
//!
//! Every target descriptor recorded in a `SavedFdFrame` is reserved in `state.private_fds`
//! for the lifetime of the frame, preventing any private descriptor from ever occupying an
//! outstanding restore target. Restoring therefore performs **zero fresh FD allocations**,
//! eliminating `EMFILE` rollback failures and restoring exact original `FD_CLOEXEC` flags.

use osh_core::{Fd, Pid};
use osh_state::{ActiveProcSub, PrivateFdHandle, PrivateFdKind, ShellState, TraceSink};
use osh_sys::{OsWorld, WaitOpts};
use smallvec::SmallVec;

use crate::error::VmError;
use crate::redir::{SAVED_FD_MIN, is_ebadf};
use crate::vm::fd_ops::{
    ProcSubEntry, close_proc_sub_by_id, dup_protected_slot, relocate_private_fd,
};

#[derive(Clone, Debug)]
enum OriginalBinding {
    Closed,
    Open {
        handle: PrivateFdHandle,
        orig_cloexec: bool,
        saved_proc_sub: Option<ActiveProcSub>,
    },
}

#[derive(Clone, Debug)]
struct SavedFdEntry {
    target: Fd,
    original: OriginalBinding,
}

/// Transactional record of file descriptors saved before applying redirections.
///
/// Always finalized via [`Self::restore`] or [`Self::commit_permanent`]. In debug builds,
/// dropping a non-empty frame panics immediately to catch unguarded early-return `?` leaks.
#[derive(Default, Debug)]
pub struct SavedFdFrame {
    entries: SmallVec<[SavedFdEntry; 4]>,
    proc_subs: SmallVec<[ProcSubEntry; 2]>,
    multio_children: SmallVec<[Pid; 2]>,
    var_alloc_fds: SmallVec<[Fd; 2]>,
}

#[cfg(debug_assertions)]
impl Drop for SavedFdFrame {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            debug_assert!(
                self.entries.is_empty() && self.var_alloc_fds.is_empty(),
                "SavedFdFrame dropped with {} unfinalized entries: {:?}",
                self.entries.len(),
                self.entries
            );
        }
    }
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
        self.entries.is_empty()
            && self.proc_subs.is_empty()
            && self.multio_children.is_empty()
            && self.var_alloc_fds.is_empty()
    }

    /// Returns the [`TraceSink`] corresponding to the original binding of `target` (typically
    /// `Fd::STDERR`), distinguishing originally-closed stderr from ordinary stderr.
    #[must_use]
    pub(crate) fn trace_sink_for(&self, target: Fd) -> Option<TraceSink> {
        self.entries
            .iter()
            .find(|e| e.target == target)
            .map(|e| match &e.original {
                OriginalBinding::Closed => TraceSink::Closed,
                OriginalBinding::Open { handle, .. } => TraceSink::Saved(handle.clone()),
            })
    }

    pub(super) fn record_was_closed(&mut self, state: &mut ShellState, target: Fd) {
        if !self.entries.iter().any(|e| e.target == target) {
            state.core.private_fds.reserve_target(target);
            self.entries.push(SavedFdEntry {
                target,
                original: OriginalBinding::Closed,
            });
        }
    }

    pub(crate) fn extend_proc_subs(&mut self, items: impl IntoIterator<Item = ProcSubEntry>) {
        self.proc_subs.extend(items);
    }

    pub(super) fn push_multio_child(&mut self, pid: Pid) {
        self.multio_children.push(pid);
    }

    pub(super) fn push_var_alloc_fd(&mut self, fd: Fd) {
        self.var_alloc_fds.push(fd);
    }

    /// Relocates any private descriptor occupying `target`, reserves `target` in
    /// `state.private_fds`, snapshots its original open/closed state and `FD_CLOEXEC` flag,
    /// and backs up any open user descriptor to an unreserved protected slot.
    ///
    /// # Errors
    ///
    /// Returns [`VmError::Sys`] on unexpected `fcntl` errors other than `EBADF`.
    pub fn save_fd<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        target: Fd,
    ) -> Result<(), VmError> {
        if self.entries.iter().any(|e| e.target == target) {
            return Ok(());
        }
        relocate_private_fd(state, world, target)?;
        state.core.private_fds.reserve_target(target);
        let min_fd = Fd::new(SAVED_FD_MIN as i32).expect("SAVED_FD_MIN is non-negative");
        let original = match dup_protected_slot(state, world, target, min_fd, Some(target)) {
            Ok(hi) => {
                let orig_cloexec = match world.get_cloexec(target) {
                    Ok(flag) => flag,
                    Err(err) => {
                        let _ = world.close_fd(hi);
                        state.core.private_fds.release_target(target);
                        return Err(VmError::Sys(err));
                    }
                };
                let handle = state
                    .core
                    .private_fds
                    .register(PrivateFdKind::SavedBackup, hi);
                let saved_proc_sub = state.core.private_fds.take_proc_sub_by_fd(target);
                OriginalBinding::Open {
                    handle,
                    orig_cloexec,
                    saved_proc_sub,
                }
            }
            Err(VmError::Sys(err)) if is_ebadf(err) => OriginalBinding::Closed,
            Err(err) => {
                state.core.private_fds.release_target(target);
                return Err(err);
            }
        };
        self.entries.push(SavedFdEntry { target, original });
        Ok(())
    }

    pub(crate) fn save_user_fd<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        target: Fd,
    ) -> Result<(), VmError> {
        self.save_fd(state, world, target)
    }

    /// Restores every saved descriptor in reverse order with **zero fresh FD allocations**,
    /// restores exact original `FD_CLOEXEC` flags, releases target reservations, and waits
    /// for any process-substitution / multio helper children.
    ///
    /// # Errors
    ///
    /// Returns the first non-benign [`VmError`] encountered while restoring descriptors.
    pub fn restore<W: OsWorld>(
        mut self,
        state: &mut ShellState,
        world: &mut W,
    ) -> Result<(), VmError> {
        let mut first_err: Option<VmError> = None;
        let entries: SmallVec<[SavedFdEntry; 4]> = self.entries.drain(..).collect();
        for entry in entries.into_iter().rev() {
            match entry.original {
                OriginalBinding::Open {
                    handle,
                    orig_cloexec,
                    saved_proc_sub,
                } => {
                    state.core.private_fds.unregister(&handle);
                    if let Some(hi) = handle.take() {
                        if hi == entry.target {
                            if let Err(err) = world.set_cloexec(hi, orig_cloexec)
                                && first_err.is_none()
                            {
                                first_err = Some(VmError::Sys(err));
                            }
                        } else {
                            if let Err(err) = world.dup2(hi, entry.target) {
                                if first_err.is_none() {
                                    first_err = Some(VmError::Sys(err));
                                }
                            } else if orig_cloexec
                                && let Err(err) = world.set_cloexec(entry.target, true)
                                && first_err.is_none()
                            {
                                first_err = Some(VmError::Sys(err));
                            }
                            let _ = world.close_fd(hi);
                        }
                    }
                    if let Some(ps) = saved_proc_sub {
                        state.core.private_fds.restore_proc_sub(ps);
                    }
                }
                OriginalBinding::Closed => {
                    // Because `entry.target` was reserved for the entire frame, no private FD
                    // can occupy it here; closing directly requires zero allocation.
                    debug_assert!(
                        !state.core.private_fds.contains_fd(entry.target),
                        "reserved restore target FD {} unexpectedly held by private FD",
                        entry.target.as_raw()
                    );
                    let _ = world.close_fd(entry.target);
                }
            }
            state.core.private_fds.release_target(entry.target);
        }
        let proc_subs: SmallVec<[ProcSubEntry; 2]> = self.proc_subs.drain(..).collect();
        for &(id, _) in &proc_subs {
            close_proc_sub_by_id(state, world, id);
        }
        for (_, pid) in proc_subs {
            loop {
                match world.wait_pid(pid, WaitOpts::default()) {
                    Ok(_) => break,
                    Err(err) if err.is_interrupted() => continue,
                    Err(_) => break,
                }
            }
        }
        let multio_children: SmallVec<[Pid; 2]> = self.multio_children.drain(..).collect();
        for pid in multio_children {
            loop {
                match world.wait_pid(pid, WaitOpts::default()) {
                    Ok(_) => break,
                    Err(err) if err.is_interrupted() => continue,
                    Err(_) => break,
                }
            }
        }
        for fd in self.var_alloc_fds.drain(..) {
            let _ = world.close_fd(fd);
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// Commits redirected descriptors permanently (used by `exec` without a command),
    /// unregistering and closing only the live high backup copies, releasing target
    /// reservations, and waiting for any process-substitution children.
    pub fn commit_permanent<W: OsWorld>(mut self, state: &mut ShellState, world: &mut W) {
        let entries: SmallVec<[SavedFdEntry; 4]> = self.entries.drain(..).collect();
        for entry in entries {
            if let OriginalBinding::Open { handle, .. } = entry.original {
                state.core.private_fds.unregister(&handle);
                if let Some(hi) = handle.take() {
                    let _ = world.close_fd(hi);
                }
            }
            // Any `saved_proc_sub` parked inside `entry.original` was permanently displaced by this
            // `exec` commit and is intentionally dropped here without touching outer frames' backups.
            state.core.private_fds.release_target(entry.target);
        }
        let proc_subs: SmallVec<[ProcSubEntry; 2]> = self.proc_subs.drain(..).collect();
        for &(id, _) in &proc_subs {
            close_proc_sub_by_id(state, world, id);
        }
        for (_, pid) in proc_subs {
            loop {
                match world.wait_pid(pid, WaitOpts::default()) {
                    Ok(_) => break,
                    Err(err) if err.is_interrupted() => continue,
                    Err(_) => break,
                }
            }
        }
        self.multio_children.clear();
        self.var_alloc_fds.clear();
    }
}

/// Installs an already-opened `O_CLOEXEC` descriptor onto `target_fd`, preserving `frame`
/// restoration state, clearing `FD_CLOEXEC` on `target_fd`, and closing `opened` on any error.
pub(super) fn install_opened_fd<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    frame: &mut SavedFdFrame,
    opened: Fd,
    target_fd: Fd,
) -> Result<(), VmError> {
    if opened == target_fd {
        frame.record_was_closed(state, target_fd);
        world.set_cloexec(opened, false)?;
        return Ok(());
    }
    if let Err(err) = frame.save_user_fd(state, world, target_fd) {
        let _ = world.close_fd(opened);
        return Err(err);
    }
    let dup_res = world.dup2(opened, target_fd);
    let _ = world.close_fd(opened);
    dup_res?;
    Ok(())
}
