//! Centralized VM file-descriptor operations over [`osh_state::PrivateFdTable`] and [`OsWorld`].
//!
//! Enforces reservation-backed collision-free allocation, private-FD visibility isolation,
//! relocation away from explicit user targets, and unified child-process sanitization across
//! all `fork_subshell()` sites.

use osh_core::{Fd, Pid};
use osh_hir::{HirUnit, RedirFd, RedirId};
use osh_state::{PrivateFdHandle, PrivateFdKind, ShellState, TraceSink};
use osh_sys::OsWorld;
use smallvec::SmallVec;

use crate::error::VmError;

/// Ownership-tracked process-substitution reference `(active_proc_sub_id, child_pid)`.
///
/// The authoritative live exposed FD lives in `ShellState::private_fds` (and travels with
/// `SavedFdFrame`'s `OriginalBinding` across temporary redirections), so ownership is 100%
/// deterministic without `fstat` guesswork.
pub(crate) type ProcSubEntry = (u64, Pid);

/// Takes deterministic ownership of process substitution `id` from `state.private_fds` and
/// closes its exposed descriptor if it was not permanently replaced by a user redirection.
pub(crate) fn close_proc_sub_by_id<W: OsWorld>(state: &mut ShellState, world: &mut W, id: u64) {
    if let Some(entry) = state.core.private_fds.take_proc_sub(id) {
        let _ = world.close_fd(entry.fd);
    }
}

/// Preflight guard rejecting any redirection targeting a non-relocatable private descriptor
/// (such as a POSIX `FlockLock`) **before** opening or truncating any source file.
pub(crate) fn ensure_target_relocatable(state: &ShellState, target: Fd) -> Result<(), VmError> {
    if let Some((kind, _)) = state.core.private_fds.find_entry_by_fd(target)
        && !kind.is_relocatable()
    {
        return Err(VmError::Sys(osh_sys::SysError::new(
            16,
            "relocate_private_fd",
        )));
    }
    Ok(())
}

/// Collects every static explicit target descriptor referenced by `redirs` so command expansion
/// reserves them before any `<(...)` / `>(...)` or `MULTIOS` allocation runs.
pub(crate) fn collect_static_redir_targets(
    unit: &HirUnit,
    redirs: &[RedirId],
) -> SmallVec<[Fd; 4]> {
    let mut targets = SmallVec::new();
    for &rid in redirs {
        if let Some((r, _)) = unit.redir(rid)
            && let RedirFd::Explicit(fd) = r.fd
            && !targets.contains(&fd)
        {
            targets.push(fd);
        }
    }
    targets
}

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
                    state.core.private_fds.is_reserved(cand) || avoid.is_some_and(|a| a == cand);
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

/// Moves a newly opened `O_CLOEXEC` descriptor `raw` into an unreserved high slot (`>= 10`,
/// emergency fallback `>= 3`, never `0..=2` and never a reserved target).
///
/// Always called **before** `fork_subshell()` for parent-owned helper descriptors so post-fork
/// registration is purely in-memory and infallible. On failure, closes `raw` if `raw` would
/// violate stdio (`< 3`) or reservation invariants; otherwise keeps `raw`.
pub fn lift_to_protected_slot<W: OsWorld>(
    state: &ShellState,
    world: &mut W,
    raw: Fd,
) -> Result<Fd, VmError> {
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
    let final_fd = lift_to_protected_slot(state, world, raw)?;
    Ok(state.core.private_fds.register(kind, final_fd))
}

/// Relocates any relocatable shell-private descriptor occupying `target` to an unreserved
/// protected `O_CLOEXEC` descriptor before a user redirection claims `target`.
///
/// Non-relocatable kernel resources (such as POSIX `fcntl(F_SETLK)` `FlockLock` descriptors,
/// where `close(target)` would drop the process lock) fail closed with `EBUSY` instead of
/// silently sacrificing mutual exclusion.
pub fn relocate_private_fd<W: OsWorld>(
    state: &mut ShellState,
    world: &mut W,
    target: Fd,
) -> Result<(), VmError> {
    let Some((kind, handle)) = state.core.private_fds.find_entry_by_fd(target) else {
        return Ok(());
    };
    if !kind.is_relocatable() {
        return Err(VmError::Sys(osh_sys::SysError::new(
            16,
            "relocate_private_fd",
        )));
    }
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

/// Convenience helper closing inherited `TempDirAnchor` and parent-private FDs in helper forks
/// (used by `zpty` and large-heredoc feeder children).
pub fn discard_live_temp_dirfds<W: OsWorld>(state: &mut ShellState, world: &mut W) {
    prepare_forked_child_fds(state, world, ForkChildPolicy::HELPER);
}

/// Opens a `FD_CLOEXEC` pipe guaranteed strictly `> 2`, emitting [`crate::vm::trace::PipeTraceEvent`]s
/// when `obs` is `Some`.
pub(crate) fn pipe_above_stdio_observed<W: OsWorld>(
    world: &mut W,
    obs: Option<&crate::vm::trace::PipeObserver>,
) -> Result<(Fd, Fd), VmError> {
    use crate::vm::trace::{PipeTraceEvent, emit_pipe};

    let (r, w) = world.pipe_cloexec().inspect_err(|_| {
        emit_pipe(obs, PipeTraceEvent::PipeCloexecErr);
    })?;
    emit_pipe(
        obs,
        PipeTraceEvent::PipeCloexecOk {
            r: r.as_raw(),
            w: w.as_raw(),
        },
    );
    let min_fd = Fd::new(3).expect("fd 3 is valid");
    let r2 = if r.as_raw() > 2 {
        emit_pipe(
            obs,
            PipeTraceEvent::LiftReadSkip {
                r: r.as_raw(),
                w: w.as_raw(),
            },
        );
        r
    } else {
        match world.dup_high_cloexec(r, min_fd).map_err(VmError::Sys) {
            Ok(hi) => {
                let _ = world.close_fd(r);
                emit_pipe(
                    obs,
                    PipeTraceEvent::LiftReadDupOk {
                        old_r: r.as_raw(),
                        new_r: hi.as_raw(),
                        w: w.as_raw(),
                    },
                );
                hi
            }
            Err(err) => {
                let cr = world.close_fd(r).is_ok();
                let cw = world.close_fd(w).is_ok();
                emit_pipe(
                    obs,
                    PipeTraceEvent::LiftReadDupErr {
                        r: r.as_raw(),
                        w: w.as_raw(),
                        closed_r: cr,
                        closed_w: cw,
                    },
                );
                return Err(err);
            }
        }
    };
    let w2 = if w.as_raw() > 2 {
        emit_pipe(
            obs,
            PipeTraceEvent::LiftWriteSkip {
                r: r2.as_raw(),
                w: w.as_raw(),
            },
        );
        w
    } else {
        match world.dup_high_cloexec(w, min_fd).map_err(VmError::Sys) {
            Ok(hi) => {
                let _ = world.close_fd(w);
                emit_pipe(
                    obs,
                    PipeTraceEvent::LiftWriteDupOk {
                        r: r2.as_raw(),
                        old_w: w.as_raw(),
                        new_w: hi.as_raw(),
                    },
                );
                hi
            }
            Err(err) => {
                let cr = world.close_fd(r2).is_ok();
                let cw = world.close_fd(w).is_ok();
                emit_pipe(
                    obs,
                    PipeTraceEvent::LiftWriteDupErr {
                        r: r2.as_raw(),
                        w: w.as_raw(),
                        closed_r: cr,
                        closed_w: cw,
                    },
                );
                return Err(err);
            }
        }
    };
    Ok((r2, w2))
}

impl crate::vm::ShellVm {
    /// Pushes a command-scoped process-substitution/tempfile cleanup frame without pre-reserved
    /// redirection targets.
    pub(crate) fn push_proc_sub_scope(&mut self) {
        self.proc_sub_scopes.push(Vec::new());
        self.temp_file_scopes.push(Vec::new());
        self.redir_target_scopes.push(SmallVec::new());
    }

    /// Pushes a command-scoped process-substitution/tempfile cleanup frame while reserving every
    /// static explicit redirection target in `redirs` so `<(...)`/`>(...)` never collides with
    /// explicit targets like `exec 10< <(...)` or `cmd <(...) 10>out`.
    pub(crate) fn push_proc_sub_scope_for_redirs(
        &mut self,
        state: &mut ShellState,
        unit: &HirUnit,
        redirs: &[RedirId],
    ) {
        let targets = if redirs.is_empty() {
            SmallVec::new()
        } else {
            let t = collect_static_redir_targets(unit, redirs);
            for &fd in &t {
                state.core.private_fds.reserve_pending_target(fd);
            }
            t
        };
        self.proc_sub_scopes.push(Vec::new());
        self.temp_file_scopes.push(Vec::new());
        self.redir_target_scopes.push(targets);
    }

    pub(crate) fn record_proc_sub(&mut self, entry: ProcSubEntry) {
        match self.proc_sub_scopes.last_mut() {
            Some(top) => top.push(entry),
            None => self.proc_sub_scopes.push(vec![entry]),
        }
    }

    pub(crate) fn record_temp_file(&mut self, entry: crate::vm::tempfile::OwnedTempFile) {
        match self.temp_file_scopes.last_mut() {
            Some(top) => top.push(entry),
            None => self.temp_file_scopes.push(vec![entry]),
        }
    }

    pub(crate) fn pop_proc_sub_scope(
        &mut self,
        state: &mut ShellState,
    ) -> (Vec<ProcSubEntry>, Vec<crate::vm::tempfile::OwnedTempFile>) {
        if let Some(targets) = self.redir_target_scopes.pop() {
            for fd in targets {
                state.core.private_fds.release_pending_target(fd);
            }
        }
        (
            self.proc_sub_scopes.pop().unwrap_or_default(),
            self.temp_file_scopes.pop().unwrap_or_default(),
        )
    }

    pub(crate) fn cleanup_proc_subs<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        (items, temps): (Vec<ProcSubEntry>, Vec<crate::vm::tempfile::OwnedTempFile>),
    ) {
        for &(id, _) in &items {
            close_proc_sub_by_id(state, world, id);
        }
        for (_, pid) in items {
            let status = crate::vm::pipeline::wait_for_exit_status(world, pid);
            if state.core.options.dialect == osh_core::DialectId::Bash {
                state.session.jobs.record_procsub_status(pid, status);
            }
        }
        self.cleanup_temp_files(state, world, temps);
    }

    /// Closes exposed `/dev/fd/N` descriptors for permanent `exec` process substitutions and
    /// detaches their child PIDs without blocking, reaping any already-exited detached children.
    pub(crate) fn detach_permanent_proc_subs<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        psubs: Vec<ProcSubEntry>,
    ) {
        for (id, pid) in psubs {
            close_proc_sub_by_id(state, world, id);
            self.detached_proc_subs.push(pid);
        }
        if !self.detached_proc_subs.is_empty() {
            self.detached_proc_subs.retain(|&pid| {
                matches!(
                    world.wait_pid(
                        pid,
                        osh_sys::WaitOpts {
                            nohang: true,
                            untraced: false
                        }
                    ),
                    Ok(osh_sys::WaitStatus::Running)
                )
            });
        }
    }

    /// Sanitizes inherited VM and shell-state private descriptors immediately after `fork_subshell`.
    pub(crate) fn prepare_forked_child<W: OsWorld>(
        &mut self,
        state: &mut ShellState,
        world: &mut W,
        policy: ForkChildPolicy,
    ) {
        self.temp_file_scopes.clear();
        self.redir_target_scopes.clear();
        if !policy.keep_proc_subs {
            self.proc_sub_scopes.clear();
        }
        prepare_forked_child_fds(state, world, policy);
    }
}
