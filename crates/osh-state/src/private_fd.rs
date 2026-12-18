//! Reservation-backed, generational registry of shell-private OS file descriptors (`>= 10`, `O_CLOEXEC`).
//!
//! Every shell-internal descriptor (`=(...)` directory anchors, `SavedFdFrame` backups,
//! `coproc` pipes, `zpty` PTY masters, and `zsystem flock` private locks) is registered in
//! [`PrivateFdTable`] with a monotonic generation. Active `SavedFdFrame` restoration targets
//! are reserved in `reservations` so private allocations and relocations never occupy an
//! outstanding restore target — guaranteeing allocation-free rollback under `EMFILE`.

use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};

use osh_core::Fd;
use rustc_hash::FxHashMap;

static NEXT_FD_GEN: AtomicU64 = AtomicU64::new(1);

/// Classification of a shell-private OS file descriptor (`>= 10`, `O_CLOEXEC`).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum PrivateFdKind {
    /// Directory anchor (`O_PATH | O_DIRECTORY | O_CLOEXEC`) for `=(...)` tempfile cleanup.
    TempDirAnchor,
    /// Saved backup descriptor (`F_DUPFD_CLOEXEC`) owned by an active `SavedFdFrame`.
    SavedBackup,
    /// Coprocess pipe endpoint owned by `ShellState::coproc_fds`.
    CoprocPipe,
    /// PTY master descriptor owned by `ShellState::zpty_table`.
    ZptyMaster,
    /// File-lock descriptor owned by `zsystem flock` when no `-f var` hands it to user space.
    FlockLock { exclusive: bool },
    /// Temporary staged target descriptor owned by `MULTIOS` before helper fork/install.
    MultioStage,
}

/// Destination for `XTRACE` output inside redirected builtins (`.`/`source`/`eval`).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum TraceSink {
    /// Trace to the current process `STDERR` (FD 2).
    #[default]
    CurrentStderr,
    /// Trace to a live saved backup of the pre-redirection `STDERR`.
    Saved(PrivateFdHandle),
    /// `STDERR` was originally closed before redirection; suppress fallback to redirected FD 2.
    Closed,
}

/// Shared, generation-tagged handle to a live shell-private descriptor whose OS FD number
/// may change dynamically when relocated away from user redirections.
///
/// Constructible only via [`PrivateFdTable::register`] so unregistered or duplicate handles
/// cannot exist.
#[derive(Clone, Debug)]
pub struct PrivateFdHandle {
    generation: u64,
    raw: Arc<AtomicI32>,
}

impl PartialEq for PrivateFdHandle {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.generation == other.generation && Arc::ptr_eq(&self.raw, &other.raw)
    }
}

impl Eq for PrivateFdHandle {}

impl PrivateFdHandle {
    fn alloc(fd: Fd) -> Self {
        let generation = NEXT_FD_GEN.fetch_add(1, Ordering::Relaxed);
        Self {
            generation,
            raw: Arc::new(AtomicI32::new(fd.as_raw())),
        }
    }

    /// Monotonic generation identifying this descriptor registration.
    #[inline]
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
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

    /// Returns `true` if `self` and `other` refer to the same underlying registration.
    #[inline]
    #[must_use]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        self == other
    }
}

/// Per-shell registry of every live shell-private file descriptor and active restore-target
/// reservations.
#[derive(Clone, Debug, Default)]
pub struct PrivateFdTable {
    entries: Vec<(PrivateFdKind, PrivateFdHandle)>,
    reservations: FxHashMap<Fd, u32>,
}

impl PrivateFdTable {
    /// Creates an empty private-FD table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a newly opened shell-private descriptor and returns its generational handle.
    pub fn register(&mut self, kind: PrivateFdKind, fd: Fd) -> PrivateFdHandle {
        debug_assert!(
            !self.contains_fd(fd),
            "duplicate PrivateFdTable registration for FD {}",
            fd.as_raw()
        );
        let handle = PrivateFdHandle::alloc(fd);
        self.entries.push((kind, handle.clone()));
        handle
    }

    /// Removes `handle` from the registry without closing its underlying OS descriptor.
    pub fn unregister(&mut self, handle: &PrivateFdHandle) {
        if let Some(pos) = self.entries.iter().rposition(|(_, h)| h.ptr_eq(handle)) {
            self.entries.swap_remove(pos);
        }
    }

    /// Returns `true` if any live shell-private descriptor currently occupies `fd`.
    ///
    /// User-FD builtins (`print -u`, `read -u`, `mapfile`, `sysread`, `zselect`, `[[ -t ]]`,
    /// `systell`, `zle -F`) treat private FDs as logically closed (`EBADF`) without relocating.
    #[inline]
    #[must_use]
    pub fn contains_fd(&self, fd: Fd) -> bool {
        let raw = fd.as_raw();
        self.entries
            .iter()
            .any(|(_, h)| h.current().is_some_and(|cur| cur.as_raw() == raw))
    }

    /// Returns the live private-FD kind and handle currently occupying `target`, if any.
    #[must_use]
    pub fn find_entry_by_fd(&self, target: Fd) -> Option<(PrivateFdKind, PrivateFdHandle)> {
        let raw = target.as_raw();
        self.entries
            .iter()
            .find(|(_, h)| h.current().is_some_and(|fd| fd.as_raw() == raw))
            .map(|(k, h)| (*k, h.clone()))
    }

    /// Returns the live private-FD handle currently occupying `target`, if any.
    #[must_use]
    pub fn find_by_fd(&self, target: Fd) -> Option<PrivateFdHandle> {
        self.find_entry_by_fd(target).map(|(_, h)| h)
    }

    /// Reserves `target` as an outstanding `SavedFdFrame` restoration slot so no private
    /// allocation or relocation can occupy `target` until released.
    pub fn reserve_target(&mut self, target: Fd) {
        *self.reservations.entry(target).or_insert(0) += 1;
    }

    /// Releases one reservation on `target` when its owning `SavedFdFrame` finishes.
    pub fn release_target(&mut self, target: Fd) {
        if let Some(count) = self.reservations.get_mut(&target) {
            if *count <= 1 {
                self.reservations.remove(&target);
            } else {
                *count -= 1;
            }
        }
    }

    /// Returns `true` if `fd` is currently reserved as an outstanding restoration target.
    #[inline]
    #[must_use]
    pub fn is_reserved(&self, fd: Fd) -> bool {
        self.reservations.get(&fd).is_some_and(|&c| c > 0)
    }

    /// Returns the number of live registered private descriptors.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no private descriptors are registered.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns the number of distinct reserved restore target slots.
    #[inline]
    #[must_use]
    pub fn reservation_count(&self) -> usize {
        self.reservations.len()
    }

    /// Removes and returns every registered handle whose kind satisfies `pred`.
    pub fn drain_matching(
        &mut self,
        mut pred: impl FnMut(PrivateFdKind) -> bool,
    ) -> Vec<PrivateFdHandle> {
        let mut drained = Vec::new();
        let mut i = 0;
        while i < self.entries.len() {
            if pred(self.entries[i].0) {
                drained.push(self.entries.swap_remove(i).1);
            } else {
                i += 1;
            }
        }
        drained
    }

    /// Removes and returns every registered handle matching `kind`.
    pub fn drain_kind(&mut self, kind: PrivateFdKind) -> Vec<PrivateFdHandle> {
        self.drain_matching(|k| k == kind)
    }

    /// Clears active restore-target reservations (called after physical `fork_subshell`).
    pub fn clear_reservations(&mut self) {
        self.reservations.clear();
    }
}
