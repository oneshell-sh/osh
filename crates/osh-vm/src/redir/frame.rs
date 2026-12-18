//! Saved file-descriptor frame (`SavedFdFrame`) backed by [`osh_state::PrivateFdTable`].
//!
//! Every saved backup descriptor is registered as [`PrivateFdKind::SavedBackup`] while live,
//! ensuring nested user redirections and `SavedFdFrame::restore` / `commit_permanent`
//! relocate colliding internal descriptors instead of observing, overwriting, or closing them.

use osh_core::{Fd, Pid};
use osh_state::{PrivateFdHandle, PrivateFdKind, ShellState};
use osh_sys::{OsWorld, WaitOpts};
use smallvec::SmallVec;

use crate::error::VmError;
use crate::redir::{SAVED_FD_MIN, is_ebadf};

#[derive(Clone, Debug)]
struct SavedFdEntry {
    target: Fd,
    /// `Some(handle)` restores `dup2(hi, target)` + `close(hi)`; `None` closes `target`.
    /// Registered in `ShellState::private_fds` as [`PrivateFdKind::SavedBackup`] while live.
    saved: Option<PrivateFdHandle>,
}

/// RAII-style record of file descriptors saved before applying redirections.
///
/// Always restored via [`Self::restore`] (or committed via [`Self::commit_permanent`]) so
/// saved descriptors never leak across commands or child `exec` calls.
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

    /// Returns the shared handle to the saved high-FD copy of `target` if backed up in this frame.
    #[must_use]
    pub(crate) fn saved_fd_for(&self, target: Fd) -> Option<PrivateFdHandle> {
        self.entries
            .iter()
            .find(|e| e.target == target)
            .and_then(|e| e.saved.clone())
    }

    pub(super) fn record_was_closed(&mut self, target: Fd) {
        if !self.entries.iter().any(|e| e.target == target) {
            self.entries.push(SavedFdEntry {
                target,
                saved: None,
            });
        }
    }

    pub(crate) fn extend_proc_subs(&mut self, items: impl IntoIterator<Item = (Fd, Pid)>) {
        self.proc_subs.extend(items);
    }

    pub(super) fn push_multio_child(&mut self, pid: Pid) {
        self.multio_children.push(pid);
    }

    /// Saves `target` to a high `FD_CLOEXEC` descriptor (`>= 10`) unless already saved in this frame,
    /// registering the backup in `state.private_fds` so nested redirections relocate it safely.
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
        let min_fd = Fd::new(SAVED_FD_MIN as i32).expect("SAVED_FD_MIN is non-negative");
        let saved = match world.dup_high_cloexec(target, min_fd) {
            Ok(hi) => Some(state.private_fds.register(PrivateFdKind::SavedBackup, hi)),
            Err(err) if is_ebadf(err) => None,
            Err(err) => return Err(VmError::Sys(err)),
        };
        self.entries.push(SavedFdEntry { target, saved });
        Ok(())
    }

    pub(crate) fn save_user_fd<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        target: Fd,
    ) -> Result<(), VmError> {
        crate::vm::tempfile::relocate_private_fd(state, world, target)?;
        self.save_fd(state, world, target)
    }

    /// Restores every saved descriptor in reverse order and waits for any multio helper children.
    ///
    /// # Errors
    ///
    /// Returns the first non-benign [`VmError`] encountered while restoring descriptors.
    pub fn restore<W: OsWorld>(self, state: &mut ShellState, world: &mut W) -> Result<(), VmError> {
        let mut first_err: Option<VmError> = None;
        for entry in self.entries.into_iter().rev() {
            match entry.saved {
                Some(handle) => {
                    state.private_fds.unregister(&handle);
                    let Some(hi) = handle.take() else {
                        continue;
                    };
                    if hi == entry.target {
                        if let Err(err) = world.set_cloexec(hi, false)
                            && first_err.is_none()
                        {
                            first_err = Some(VmError::Sys(err));
                        }
                        continue;
                    }
                    if let Err(err) =
                        crate::vm::tempfile::relocate_private_fd(state, world, entry.target)
                    {
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                        let _ = world.close_fd(hi);
                        continue;
                    }
                    if let Err(err) = world.dup2(hi, entry.target)
                        && first_err.is_none()
                    {
                        first_err = Some(VmError::Sys(err));
                    }
                    let _ = world.close_fd(hi);
                }
                None => {
                    if let Err(err) =
                        crate::vm::tempfile::relocate_private_fd(state, world, entry.target)
                    {
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                        continue;
                    }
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
    /// unregistering and closing only the live high backup copies and waiting for helper children.
    pub fn commit_permanent<W: OsWorld>(self, state: &mut ShellState, world: &mut W) {
        for entry in self.entries {
            if let Some(handle) = entry.saved {
                state.private_fds.unregister(&handle);
                if let Some(hi) = handle.take() {
                    let _ = world.close_fd(hi);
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
        // Leave `self.multio_children` running until the permanent descriptor is closed.
    }
}

/// Installs an already-opened `O_CLOEXEC` descriptor onto `target_fd`, preserving `frame`
/// restoration state and clearing `FD_CLOEXEC` when `opened == target_fd`.
pub(super) fn install_opened_fd<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    frame: &mut SavedFdFrame,
    opened: Fd,
    target_fd: Fd,
) -> Result<(), VmError> {
    if opened == target_fd {
        frame.record_was_closed(target_fd);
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
