//! Shared file-descriptor protection and fork sanitization helpers over [`crate::PrivateFdTable`].

use osh_core::Fd;
use osh_sys::{OsWorld, SysError};

use crate::private_fd::{PrivateFdHandle, PrivateFdKind, TraceSink};
use crate::shell_state::ShellState;

/// Minimum preferred descriptor slot for shell-private descriptors (`>= 10`).
pub const PRIVATE_FD_MIN: i32 = 10;

/// Emergency minimum descriptor slot above stdio (`>= 3`) under tight `RLIMIT_NOFILE`.
const ABOVE_STDIO_MIN: i32 = 3;

/// Child-process FD sanitization policy applied immediately after physical `fork_subshell()`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct ForkChildPolicy {
    /// Keep parent coprocess pipes open (subshells/pipelines may access `>&p`/`<&p`).
    pub keep_coproc: bool,
    /// Keep parent `<(...)`/`>(...)` process-substitution FDs open (needed by command children).
    pub keep_proc_subs: bool,
    /// Keep parent `zpty` master FDs open (subshells/pipelines may run `zpty -r/-w`; external
    /// commands never inherit them because `ZptyMaster` is `FD_CLOEXEC`).
    pub keep_zpty: bool,
}

impl ForkChildPolicy {
    /// Standard shell subshell or pipeline stage (keeps coprocess, zpty, & command proc_subs).
    pub const SUBSHELL: Self = Self {
        keep_coproc: true,
        keep_proc_subs: true,
        keep_zpty: true,
    };

    /// Process substitution (`<(...)` / `>(...)`): closes parent coprocess/zpty pipes while
    /// keeping enclosing `<(...)` descriptors open so nested substitutions like
    /// `f() { cat <(cat "$@"); }` (`D03 #16`) can read their arguments.
    pub const PROC_SUBST: Self = Self {
        keep_coproc: false,
        keep_proc_subs: true,
        keep_zpty: false,
    };

    /// Background helper (heredoc feeder, `zpty`, `coproc` child): closes
    /// parent coprocess, zpty, and enclosing process-substitution FDs so long-lived helpers cannot
    /// hold `>(...)` writers open and deadlock function return.
    pub const HELPER: Self = Self {
        keep_coproc: false,
        keep_proc_subs: false,
        keep_zpty: false,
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
    !state.core.private_fds.contains_fd(fd)
}

/// Duplicates `src` onto the lowest unused `O_CLOEXEC` descriptor `>= min_fd` that is NOT
/// currently reserved in `state.core.private_fds` (and optionally skips `avoid`).
///
/// Any temporary duplicates that land on reserved slots are held open while stepping upward
/// and unconditionally closed before returning, ensuring zero leaked scratch descriptors.
///
/// # Errors
///
/// Returns [`SysError`] if `dup_high_cloexec` fails or descriptor numbers are exhausted.
pub fn dup_high_unreserved<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    src: Fd,
    min_fd: Fd,
    avoid: Option<Fd>,
) -> Result<Fd, SysError> {
    let mut rejected: Vec<Fd> = Vec::new();
    let mut next_min = min_fd;
    let res = loop {
        match world.dup_high_cloexec(src, next_min) {
            Ok(cand) => {
                let forbidden =
                    state.core.private_fds.is_reserved(cand) || avoid.is_some_and(|a| a == cand);
                if !forbidden {
                    break Ok(cand);
                }
                rejected.push(cand);
                let Some(bumped) = cand.as_raw().checked_add(1).and_then(|n| Fd::new(n).ok())
                else {
                    break Err(SysError::new(24, "dup_high_unreserved"));
                };
                next_min = bumped;
            }
            Err(err) => break Err(err),
        }
    };
    for tmp in rejected {
        let _ = world.close_fd(tmp);
    }
    res
}

/// Allocates a protected `O_CLOEXEC` duplicate of `src` in an unreserved slot, trying
/// `preferred` first, then `10`, then emergency above-stdio `3` (never `0..=2` and never `avoid`).
///
/// # Errors
///
/// Returns [`SysError`] if no protected descriptor slot can be allocated.
pub fn dup_protected_slot<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    src: Fd,
    preferred: Fd,
    avoid: Option<Fd>,
) -> Result<Fd, SysError> {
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

/// Moves a newly opened `O_CLOEXEC` descriptor `raw` into an unreserved high slot (`>= 10`,
/// emergency fallback `>= 3`, never `0..=2` and never a reserved target).
///
/// Always called **before** `fork_subshell()` for parent-owned helper descriptors so post-fork
/// registration is purely in-memory and infallible. On failure, closes `raw` if `raw` would
/// violate stdio (`< 3`) or reservation invariants; otherwise keeps `raw`.
///
/// # Errors
///
/// Returns [`SysError`] if `raw` must move off stdio or a reserved slot and duplication fails.
pub fn lift_to_protected_slot<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    raw: Fd,
) -> Result<Fd, SysError> {
    let must_move = raw.as_raw() < ABOVE_STDIO_MIN || state.core.private_fds.is_reserved(raw);
    let want_move = must_move || raw.as_raw() < PRIVATE_FD_MIN;
    if !want_move {
        return Ok(raw);
    }
    let min_hi = Fd::new(PRIVATE_FD_MIN).expect("PRIVATE_FD_MIN is valid");
    match dup_protected_slot(state, world, raw, min_hi, None) {
        Ok(promoted) => {
            let _ = world.close_fd(raw);
            Ok(promoted)
        }
        Err(err) => {
            if must_move {
                let _ = world.close_fd(raw);
                return Err(err);
            }
            Ok(raw)
        }
    }
}

/// Unregisters `handle` from `state.core.private_fds` and closes its underlying OS descriptor (if live).
pub fn close_private_handle<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    handle: &PrivateFdHandle,
) {
    state.core.private_fds.unregister(handle);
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
    for handle in state.core.private_fds.drain_matching(|k| {
        matches!(
            k,
            PrivateFdKind::TempDirAnchor
                | PrivateFdKind::SavedBackup
                | PrivateFdKind::FlockLock
                | PrivateFdKind::MultioStage
        )
    }) {
        if let Some(fd) = handle.take() {
            let _ = world.close_fd(fd);
        }
    }
    state.core.xtrace_fd = TraceSink::CurrentStderr;
    if !policy.keep_zpty {
        for handle in state.core.private_fds.drain_kind(PrivateFdKind::ZptyMaster) {
            if let Some(fd) = handle.take() {
                let _ = world.close_fd(fd);
            }
        }
        state.session.zpty_table.clear();
    }
    if !policy.keep_coproc {
        for handle in state.core.private_fds.drain_kind(PrivateFdKind::CoprocPipe) {
            if let Some(fd) = handle.take() {
                let _ = world.close_fd(fd);
            }
        }
        state.session.coproc_fds = None;
    }
    if !policy.keep_proc_subs {
        for entry in state.core.private_fds.drain_proc_subs() {
            let _ = world.close_fd(entry.fd);
        }
    }
    state.core.private_fds.clear_reservations();
}
