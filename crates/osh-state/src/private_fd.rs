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
static NEXT_PROC_SUB_ID: AtomicU64 = AtomicU64::new(1);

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
    ///
    /// Non-relocatable: closing the original FD drops POSIX `fcntl(F_SETLK)` record locks.
    FlockLock,
    /// Temporary staged target descriptor owned by `MULTIOS` before helper fork/install.
    MultioStage,
}

impl PrivateFdKind {
    /// Returns `true` when this private descriptor can be safely relocated via `dup` + `close`
    /// without breaking kernel-level semantics.
    #[inline]
    #[must_use]
    pub const fn is_relocatable(self) -> bool {
        !matches!(self, Self::FlockLock)
    }
}

/// Live exposed `/dev/fd/N` process-substitution descriptor tracked deterministically across
/// ownership transfers (`ShellVm::proc_sub_scopes`, `SavedFdFrame`, and helper forks).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ActiveProcSub {
    pub id: u64,
    pub fd: Fd,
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

/// Per-shell registry of every live shell-private file descriptor, active restore-target
/// reservations (strong disjoint invariant), pending pre-expansion command target avoidances,
/// and live exposed `/dev/fd/N` process-substitution descriptors.
#[derive(Clone, Debug, Default)]
pub struct PrivateFdTable {
    entries: Vec<(PrivateFdKind, PrivateFdHandle)>,
    restore_reservations: FxHashMap<Fd, u32>,
    pending_targets: FxHashMap<Fd, u32>,
    active_proc_subs: Vec<ActiveProcSub>,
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
        debug_assert!(
            !self.is_restore_reserved(fd),
            "attempted to register private FD {} into an active restore reservation",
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

    /// Reserves `target` as an active `SavedFdFrame` restoration slot (strong invariant:
    /// `target` must already be free of any live private FD before reserving).
    pub fn reserve_target(&mut self, target: Fd) {
        debug_assert!(
            !self.contains_fd(target),
            "restore reservation target FD {} is still occupied by a live private FD",
            target.as_raw()
        );
        *self.restore_reservations.entry(target).or_insert(0) += 1;
    }

    /// Releases one active `SavedFdFrame` restoration reservation on `target`.
    pub fn release_target(&mut self, target: Fd) {
        if let Some(count) = self.restore_reservations.get_mut(&target) {
            if *count <= 1 {
                self.restore_reservations.remove(&target);
            } else {
                *count -= 1;
            }
        }
    }

    /// Marks `target` as a pending pre-expansion command redirection target so new allocations
    /// (`<(...)`, `MULTIOS`, private FDs) avoid `target` while allowing an already-live outer
    /// private FD to remain there until `SavedFdFrame::save_fd` atomically relocates it.
    pub fn reserve_pending_target(&mut self, target: Fd) {
        *self.pending_targets.entry(target).or_insert(0) += 1;
    }

    /// Releases one pending pre-expansion command target mark on `target`.
    pub fn release_pending_target(&mut self, target: Fd) {
        if let Some(count) = self.pending_targets.get_mut(&target) {
            if *count <= 1 {
                self.pending_targets.remove(&target);
            } else {
                *count -= 1;
            }
        }
    }

    /// Returns `true` if `fd` is an active `SavedFdFrame` restore-target reservation.
    #[inline]
    #[must_use]
    pub fn is_restore_reserved(&self, fd: Fd) -> bool {
        self.restore_reservations.get(&fd).is_some_and(|&c| c > 0)
    }

    /// Returns `true` if `fd` is marked as a pending pre-expansion command target.
    #[inline]
    #[must_use]
    pub fn is_pending_target(&self, fd: Fd) -> bool {
        self.pending_targets.get(&fd).is_some_and(|&c| c > 0)
    }

    /// Returns `true` if new private/helper allocations must avoid `fd` (either an active
    /// restore-target reservation or a pending pre-expansion command target).
    #[inline]
    #[must_use]
    pub fn is_reserved(&self, fd: Fd) -> bool {
        self.is_restore_reserved(fd) || self.is_pending_target(fd)
    }

    /// Registers a live exposed `/dev/fd/N` process-substitution descriptor and returns its
    /// monotonic ownership ID.
    #[must_use]
    pub fn register_proc_sub(&mut self, fd: Fd) -> u64 {
        let id = NEXT_PROC_SUB_ID.fetch_add(1, Ordering::Relaxed);
        self.active_proc_subs.push(ActiveProcSub { id, fd });
        id
    }

    /// Removes and returns the live process-substitution entry for `id`, or `None` if ownership
    /// was already released, parked inside an enclosing `SavedFdFrame`, or permanently replaced.
    pub fn take_proc_sub(&mut self, id: u64) -> Option<ActiveProcSub> {
        let pos = self.active_proc_subs.iter().position(|e| e.id == id)?;
        Some(self.active_proc_subs.swap_remove(pos))
    }

    /// Detaches and returns the live process-substitution currently occupying `fd`, if any.
    ///
    /// Used when `SavedFdFrame::save_fd` temporarily backs up `fd` (parking ownership in
    /// `OriginalBinding::Open`) or when direct close builtins (`exec {v}>&-`, `zsystem flock -u`)
    /// close `fd`.
    pub fn take_proc_sub_by_fd(&mut self, fd: Fd) -> Option<ActiveProcSub> {
        let pos = self.active_proc_subs.iter().position(|e| e.fd == fd)?;
        Some(self.active_proc_subs.swap_remove(pos))
    }

    /// Restores a previously parked process-substitution binding when its enclosing temporary
    /// `SavedFdFrame` restores `entry.fd`.
    pub fn restore_proc_sub(&mut self, entry: ActiveProcSub) {
        self.active_proc_subs.push(entry);
    }

    /// Drains every live process-substitution descriptor (used by helper forks such as `coproc`,
    /// `zpty`, and heredoc feeders).
    pub fn drain_proc_subs(&mut self) -> Vec<ActiveProcSub> {
        std::mem::take(&mut self.active_proc_subs)
    }

    /// Returns the sorted list of currently active restore-target reservation FDs.
    #[must_use]
    pub fn restore_reserved_fds(&self) -> Vec<Fd> {
        let mut fds: Vec<Fd> = self
            .restore_reservations
            .iter()
            .filter_map(|(&fd, &c)| (c > 0).then_some(fd))
            .collect();
        fds.sort_unstable();
        fds
    }

    /// Returns the sorted list of currently active pending pre-expansion target FDs.
    #[must_use]
    pub fn pending_target_fds(&self) -> Vec<Fd> {
        let mut fds: Vec<Fd> = self
            .pending_targets
            .iter()
            .filter_map(|(&fd, &c)| (c > 0).then_some(fd))
            .collect();
        fds.sort_unstable();
        fds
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

    /// Returns the number of distinct active restore-target reservations.
    #[inline]
    #[must_use]
    pub fn reservation_count(&self) -> usize {
        self.restore_reservations.len()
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

    /// Clears active restore-target and pending-target reservations (called after physical fork).
    pub fn clear_reservations(&mut self) {
        self.restore_reservations.clear();
        self.pending_targets.clear();
    }
}
