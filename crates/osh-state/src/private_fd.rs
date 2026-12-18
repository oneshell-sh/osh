//! Registry of shell-private OS file descriptors (`>= 10`, `O_CLOEXEC`).
//!
//! Shell-private descriptors include `=(...)` directory anchors and `SavedFdFrame`
//! backup copies. Registering every private descriptor in [`PrivateFdTable`] ensures
//! user redirections, `SavedFdFrame::restore`, and `SavedFdFrame::commit_permanent`
//! relocate colliding internal descriptors instead of observing, overwriting, or
//! closing them.

use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};

use osh_core::Fd;

/// Classification of a shell-private OS file descriptor (`>= 10`, `O_CLOEXEC`).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum PrivateFdKind {
    /// Directory anchor (`O_PATH | O_DIRECTORY | O_CLOEXEC`) for `=(...)` tempfile cleanup.
    /// Relocated on collision and closed without unlinking on `fork_subshell`.
    TempDirAnchor,
    /// Saved backup descriptor (`F_DUPFD_CLOEXEC`) owned by an active `SavedFdFrame`.
    /// Relocated on collision and unregistered/closed on `restore` or `commit_permanent`.
    SavedBackup,
}

/// Shared handle to a live shell-private descriptor whose OS FD number may change
/// dynamically when relocated away from user redirections.
#[derive(Clone, Debug)]
pub struct PrivateFdHandle {
    raw: Arc<AtomicI32>,
}

impl PrivateFdHandle {
    /// Wraps a live OS descriptor in a shared atomic handle.
    #[must_use]
    pub fn new(fd: Fd) -> Self {
        Self {
            raw: Arc::new(AtomicI32::new(fd.as_raw())),
        }
    }

    /// Returns the current live descriptor number, or `None` once closed/taken.
    #[inline]
    #[must_use]
    pub fn current(&self) -> Option<Fd> {
        Fd::new(self.raw.load(Ordering::Relaxed)).ok()
    }

    /// Updates the live descriptor number after relocating the underlying OS FD.
    #[inline]
    pub fn store(&self, fd: Fd) {
        self.raw.store(fd.as_raw(), Ordering::Relaxed);
    }

    /// Atomically marks this handle closed (`-1`) and returns its previous live FD, if any.
    #[inline]
    #[must_use]
    pub fn take(&self) -> Option<Fd> {
        Fd::new(self.raw.swap(-1, Ordering::Relaxed)).ok()
    }

    /// Returns `true` if `self` and `other` refer to the same underlying allocation.
    #[inline]
    #[must_use]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.raw, &other.raw)
    }
}

/// Per-shell registry of every live shell-private file descriptor.
#[derive(Clone, Debug, Default)]
pub struct PrivateFdTable {
    entries: Vec<(PrivateFdKind, PrivateFdHandle)>,
}

impl PrivateFdTable {
    /// Creates an empty private-FD table.
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// Registers a newly opened shell-private descriptor and returns its shared handle.
    pub fn register(&mut self, kind: PrivateFdKind, fd: Fd) -> PrivateFdHandle {
        let handle = PrivateFdHandle::new(fd);
        self.entries.push((kind, handle.clone()));
        handle
    }

    /// Removes `handle` from the registry without closing its underlying OS descriptor.
    pub fn unregister(&mut self, handle: &PrivateFdHandle) {
        if let Some(pos) = self.entries.iter().rposition(|(_, h)| h.ptr_eq(handle)) {
            self.entries.swap_remove(pos);
        }
    }

    /// Returns the live private-FD handle currently occupying `target`, if any.
    #[must_use]
    pub fn find_by_fd(&self, target: Fd) -> Option<PrivateFdHandle> {
        let raw = target.as_raw();
        self.entries
            .iter()
            .find(|(_, h)| h.current().is_some_and(|fd| fd.as_raw() == raw))
            .map(|(_, h)| h.clone())
    }

    /// Removes and returns every registered handle matching `kind`.
    pub fn drain_kind(&mut self, kind: PrivateFdKind) -> Vec<PrivateFdHandle> {
        let mut drained = Vec::new();
        let mut i = 0;
        while i < self.entries.len() {
            if self.entries[i].0 == kind {
                drained.push(self.entries.swap_remove(i).1);
            } else {
                i += 1;
            }
        }
        drained
    }
}
