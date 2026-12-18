//! Centralized VM file-descriptor operations over [`osh_state::PrivateFdTable`] and [`OsWorld`].
//!
//! Enforces reservation-backed collision-free allocation, private-FD visibility isolation,
//! relocation away from explicit user targets, and unified child-process sanitization across
//! all `fork_subshell()` sites.

use osh_core::Fd;
use osh_state::{PrivateFdHandle, PrivateFdKind, ShellState, TraceSink};
use osh_sys::OsWorld;
use smallvec::SmallVec;

use crate::error::VmError;

/// Minimum preferred descriptor slot for shell-private descriptors (`>= 10`).
pub(crate) const PRIVATE_FD_MIN: i32 = 10;

/// Emergency minimum descriptor slot above stdio (`>= 3`) under tight `RLIMIT_NOFILE`.
const ABOVE_STDIO_MIN: i32 = 3;

/// Child-process FD sanitization policy applied immediately after physical `fork_subshell()`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct ForkChildPolicy {
    /// Keep parent coprocess pipes open (subshells/pipelines may access `>&p`/`<&p`).
    pub keep_coproc: bool,
    /// Keep parent `<(...)`/`>(...)` process-substitution FDs open (needed by command children).
    pub keep_proc_subs: bool,
}

impl ForkChildPolicy {
    /// Standard shell subshell or pipeline stage (keeps coprocess & command proc_subs).
    pub const SUBSHELL: Self = Self {
        keep_coproc: true,
        keep_proc_subs: true,
    };

    /// Background helper (heredoc feeder, `proc_subst`, `zpty`, `coproc` child): closes
    /// parent coprocess and sibling process-substitution FDs too.
    pub const HELPER: Self = Self {
        keep_coproc: false,
        keep_proc_subs: false,
    };
}

/// Returns `true` when `fd` is user-visible (not occupied by a live shell-private descriptor).
///
/// Builtins (`print -u`, `read -u`, `mapfile -u`, `sysread`, `syswrite`, `zselect`, `zle -F`)
/// and evaluators (`[[ -t fd ]]`, `systell(fd)`) use this check so private FDs behave as
/// logically closed (`EBADF`) without triggering allocation or relocation.
#[inline]
#[must_use]
pub fn check_user_fd(state: &ShellState, fd: Fd) -> bool {
    !state.private_fds.contains_fd(fd)
}

/// Duplicates `src` onto the lowest unused `O_CLOEXEC` descriptor `>= min_fd` that is NOT
/// currently reserved in `state.private_fds` (and optionally skips `avoid`).
///
/// Any temporary duplicates that land on reserved slots are held open while stepping upward
/// and unconditionally closed before returning, ensuring zero leaked scratch descriptors.
pub fn dup_high_unreserved<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    src: Fd,
    min_fd: Fd,
    avoid: Option<Fd>,
) -> Result<Fd, VmError> {
    let mut rejected: SmallVec<[Fd; 4]> = SmallVec::new();
    let mut next_min = min_fd;
    let res = loop {
        match world.dup_high_cloexec(src, next_min) {
            Ok(cand) => {
                let forbidden =
                    state.private_fds.is_reserved(cand) || avoid.is_some_and(|a| a == cand);
                if !forbidden {
                    break Ok(cand);
                }
                rejected.push(cand);
                let Some(bumped) = cand.as_raw().checked_add(1).and_then(|n| Fd::new(n).ok())
                else {
                    break Err(VmError::Sys(osh_sys::SysError::new(
                        24,
                        "dup_high_unreserved",
                    )));
                };
                next_min = bumped;
            }
            Err(err) => break Err(VmError::Sys(err)),
        }
    };
    for tmp in rejected {
        let _ = world.close_fd(tmp);
    }
    res
}

/// Allocates a protected `O_CLOEXEC` duplicate of `src` in an unreserved slot, trying
/// `preferred` first, then `10`, then emergency above-stdio `3` (never `0..=2` and never `avoid`).
pub fn dup_protected_slot<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    src: Fd,
    preferred: Fd,
    avoid: Option<Fd>,
) -> Result<Fd, VmError> {
    let min_hi = Fd::new(PRIVATE_FD_MIN).expect("PRIVATE_FD_MIN is valid");
    let min_lo = Fd::new(ABOVE_STDIO_MIN).expect("ABOVE_STDIO_MIN is valid");
    dup_high_unreserved(state, world, src, preferred, avoid)
        .or_else(|_| {
            if preferred != min_hi {
                dup_high_unreserved(state, world, src, min_hi, avoid)
            } else {
                dup_high_unreserved(state, world, src, min_lo, avoid)
            }
        })
        .or_else(|_| dup_high_unreserved(state, world, src, min_lo, avoid))
}

/// Promotes a newly opened `O_CLOEXEC` descriptor `raw` into an unreserved high slot (`>= 10`,
/// fallback `>= 3`) and registers it in `state.private_fds` as `kind`.
///
/// On promotion failure, closes `raw` when `raw` would violate stdio (`< 3`) or reservation
/// invariants; otherwise registers `raw` directly.
pub fn promote_private_fd<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    raw: Fd,
    kind: PrivateFdKind,
) -> Result<PrivateFdHandle, VmError> {
    let must_move = raw.as_raw() < ABOVE_STDIO_MIN || state.private_fds.is_reserved(raw);
    let want_move = must_move || raw.as_raw() < PRIVATE_FD_MIN;
    let final_fd = if !want_move {
        raw
    } else {
        let min_hi = Fd::new(PRIVATE_FD_MIN).expect("PRIVATE_FD_MIN is valid");
        match dup_protected_slot(state, world, raw, min_hi, None) {
            Ok(promoted) => {
                let _ = world.close_fd(raw);
                promoted
            }
            Err(err) => {
                if must_move {
                    let _ = world.close_fd(raw);
                    return Err(err);
                }
                raw
            }
        }
    };
    Ok(state.private_fds.register(kind, final_fd))
}

/// Relocates any live shell-private descriptor occupying `target` to an unreserved protected
/// `O_CLOEXEC` descriptor before a user redirection claims `target`.
///
/// If relocation fails (e.g. `EMFILE`), the original private descriptor remains intact at `target`.
pub fn relocate_private_fd<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    target: Fd,
) -> Result<(), VmError> {
    let Some(handle) = state.private_fds.find_by_fd(target) else {
        return Ok(());
    };
    let preferred = Fd::new(target.as_raw().saturating_add(1).max(PRIVATE_FD_MIN))
        .unwrap_or_else(|_| Fd::new(PRIVATE_FD_MIN).expect("PRIVATE_FD_MIN is valid"));
    let new_fd = dup_protected_slot(state, world, target, preferred, Some(target))?;
    handle.store(new_fd);
    let _ = world.close_fd(target);
    Ok(())
}

/// Unregisters `handle` from `state.private_fds` and closes its underlying OS descriptor (if live).
pub fn close_private_handle<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    handle: &PrivateFdHandle,
) {
    state.private_fds.unregister(handle);
    if let Some(fd) = handle.take() {
        let _ = world.close_fd(fd);
    }
}

/// Closes every inherited parent-private descriptor in a physically forked child (`fork_subshell`)
/// without unlinking parent-owned tempfiles, and clears parent restore reservations.
pub fn prepare_forked_child_fds<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    policy: ForkChildPolicy,
) {
    for kind in [
        PrivateFdKind::TempDirAnchor,
        PrivateFdKind::SavedBackup,
        PrivateFdKind::ZptyMaster,
        PrivateFdKind::FlockLock,
    ] {
        for handle in state.private_fds.drain_kind(kind) {
            if let Some(fd) = handle.take() {
                let _ = world.close_fd(fd);
            }
        }
    }
    state.xtrace_fd = TraceSink::CurrentStderr;
    state.zpty_table.clear();
    state.private_fds.flock_locks.clear();
    if !policy.keep_coproc {
        for handle in state.private_fds.drain_kind(PrivateFdKind::CoprocPipe) {
            if let Some(fd) = handle.take() {
                let _ = world.close_fd(fd);
            }
        }
        state.coproc_fds = None;
    }
    state.private_fds.clear_reservations();
}

/// Convenience helper closing inherited `TempDirAnchor` and parent-private FDs in helper forks
/// (used by `zpty` and large-heredoc feeder children).
pub fn discard_live_temp_dirfds<W: OsWorld>(state: &mut ShellState, world: &mut W) {
    prepare_forked_child_fds(state, world, ForkChildPolicy::HELPER);
}

/// Opens a `FD_CLOEXEC` pipe whose descriptors are guaranteed strictly `> 2`.
pub(crate) fn pipe_above_stdio<W: OsWorld>(world: &mut W) -> Result<(Fd, Fd), VmError> {
    let (r, w) = world.pipe_cloexec()?;
    let min_fd = Fd::new(3).expect("fd 3 is valid");
    let lift = |world: &mut W, fd: Fd| -> Result<Fd, VmError> {
        if fd.as_raw() > 2 {
            return Ok(fd);
        }
        let hi = world.dup_high_cloexec(fd, min_fd).map_err(VmError::Sys)?;
        let _ = world.close_fd(fd);
        Ok(hi)
    };
    let r2 = lift(world, r).inspect_err(|_| {
        let _ = (world.close_fd(r), world.close_fd(w));
    })?;
    let w2 = lift(world, w).inspect_err(|_| {
        let _ = (world.close_fd(r2), world.close_fd(w));
    })?;
    Ok((r2, w2))
}

impl crate::vm::ShellVm {
    /// Sanitizes inherited VM and shell-state private descriptors immediately after `fork_subshell`.
    pub(crate) fn prepare_forked_child<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        policy: ForkChildPolicy,
    ) {
        self.temp_file_scopes.clear();
        if !policy.keep_proc_subs {
            for (fd, _) in self.proc_sub_scopes.drain(..).flatten() {
                let _ = world.close_fd(fd);
            }
        }
        prepare_forked_child_fds(state, world, policy);
    }
}
