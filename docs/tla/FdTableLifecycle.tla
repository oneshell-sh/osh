---- MODULE FdTableLifecycle ----
EXTENDS Integers, FiniteSets

\* Bounded model of Wave 28-30 transactional FD ownership (`PrivateFdTable` in
\* `crates/osh-state/src/private_fd.rs`, `fd_ops.rs` in `crates/osh-vm/src/vm/fd_ops.rs`,
\* and `SavedFdFrame` in `crates/osh-vm/src/redir/frame.rs`).
\*
\* Distinguishes the two reservation phases present in runtime:
\* - `pendingTargets` (`PrivateFdTable::pending_targets`): pre-expansion explicit redirection
\*   targets; may coexist with an already-live outer private anchor until `save_fd` relocates it,
\*   but NEW private/helper allocations must avoid `pendingTargets`.
\* - `reservedFds` (`PrivateFdTable::restore_reservations`): active `SavedFdFrame` restore
\*   targets; strictly disjoint from every live private FD, guaranteeing zero-allocation rollback.
\*
\* Verifies:
\* 1. Private FDs (`TempDirAnchor`, `SavedBackup`) are distinct, >= MinPrivate, and FD_CLOEXEC.
\* 2. Active `SavedFdFrame` restore targets (`reservedFds`) are strictly disjoint from live privates.
\* 3. New private allocations/relocations never land in `pendingTargets`.
\* 4. `SavedFdFrame::restore` NEVER requires allocating a fresh FD (EMFILE-safe rollback).
\* 5. `SavedFdFrame::restore` restores exact `FD_CLOEXEC`, and `get_cloexec` errors abort cleanly.
\* 6. User FD probes (`check_user_fd`) never observe live private FDs as user-visible.

CONSTANTS
    AllowPrivateInReserved,
    AllowPrivateInPending,
    DropOrigCloexecOnRestore,
    SkipPrivateVisibilityGuard,
    IgnoreGetCloexecErr

VARIABLES
    openFds,
    cloexecFds,
    anchorFd,
    backupFd,
    reservedFds,
    pendingTargets,
    frameTarget,
    frameOrigOpen,
    frameOrigCloexec,
    restoreNeededAlloc,
    allocInPending,
    cloexecMismatch,
    userSawPrivate

vars == <<
    openFds, cloexecFds, anchorFd, backupFd, reservedFds, pendingTargets,
    frameTarget, frameOrigOpen, frameOrigCloexec,
    restoreNeededAlloc, allocInPending, cloexecMismatch, userSawPrivate
>>

Fds == 0..5
MinPrivate == 3
Targets == {1, 3, 4}

EligiblePrivate(S, R, P) ==
    { f \in Fds :
        /\ f >= MinPrivate
        /\ f \notin S
        /\ (AllowPrivateInReserved \/ f \notin R)
        /\ (AllowPrivateInPending \/ f \notin P)
    }

LowestEligible(S, R, P) ==
    CHOOSE f \in EligiblePrivate(S, R, P) :
        \A g \in EligiblePrivate(S, R, P) : f <= g

Init ==
    /\ openFds \in {{0, 1, 2}, {0, 1, 2, 3}}
    /\ cloexecFds \in SUBSET openFds
    /\ anchorFd = -1
    /\ backupFd = -1
    /\ reservedFds = {}
    /\ pendingTargets = {}
    /\ frameTarget = -1
    /\ frameOrigOpen = FALSE
    /\ frameOrigCloexec = FALSE
    /\ restoreNeededAlloc = FALSE
    /\ allocInPending = FALSE
    /\ cloexecMismatch = FALSE
    /\ userSawPrivate = FALSE

\* Pre-expansion command target avoidance (`push_proc_sub_scope_for_redirs`):
\* permitted even when `t` is currently occupied by an outer live `anchorFd`.
EnterPendingTarget(t) ==
    /\ t \in Targets
    /\ t \notin pendingTargets
    /\ pendingTargets' = pendingTargets \union {t}
    /\ UNCHANGED <<
        openFds, cloexecFds, anchorFd, backupFd, reservedFds,
        frameTarget, frameOrigOpen, frameOrigCloexec,
        restoreNeededAlloc, allocInPending, cloexecMismatch, userSawPrivate
       >>

\* Release pre-expansion command target avoidance (`pop_proc_sub_scope`).
LeavePendingTarget(t) ==
    /\ t \in pendingTargets
    /\ pendingTargets' = pendingTargets \ {t}
    /\ UNCHANGED <<
        openFds, cloexecFds, anchorFd, backupFd, reservedFds,
        frameTarget, frameOrigOpen, frameOrigCloexec,
        restoreNeededAlloc, allocInPending, cloexecMismatch, userSawPrivate
       >>

\* Allocate a shell-private FD via `lift_to_protected_slot` / `promote_private_fd`.
AllocPrivateAnchor ==
    /\ anchorFd = -1
    /\ EligiblePrivate(openFds, reservedFds, pendingTargets) /= {}
    /\ LET hi == LowestEligible(openFds, reservedFds, pendingTargets) IN
       /\ openFds' = openFds \union {hi}
       /\ cloexecFds' = cloexecFds \union {hi}
       /\ anchorFd' = hi
       /\ allocInPending' = (allocInPending \/ (hi \in pendingTargets))
    /\ UNCHANGED <<
        backupFd, reservedFds, pendingTargets, frameTarget, frameOrigOpen, frameOrigCloexec,
        restoreNeededAlloc, cloexecMismatch, userSawPrivate
       >>

\* Release a live private anchor when its owning scope exits.
ClosePrivateAnchor ==
    /\ anchorFd /= -1
    /\ openFds' = openFds \ {anchorFd}
    /\ cloexecFds' = cloexecFds \ {anchorFd}
    /\ anchorFd' = -1
    /\ UNCHANGED <<
        backupFd, reservedFds, pendingTargets, frameTarget, frameOrigOpen, frameOrigCloexec,
        restoreNeededAlloc, allocInPending, cloexecMismatch, userSawPrivate
       >>

\* Enter a `SavedFdFrame` targeting an originally user-OPEN descriptor `t`.
\* Reserves `t` in `reservedFds`, duplicates `t` into a private `SavedBackup`, records `orig_cloexec`.
EnterFrameOpen(t) ==
    /\ frameTarget = -1
    /\ t \in Targets
    /\ t \in openFds
    /\ t /= anchorFd
    /\ t /= backupFd
    /\ LET nextRes == reservedFds \union {t} IN
       /\ EligiblePrivate(openFds, nextRes, pendingTargets) /= {}
       /\ LET b == LowestEligible(openFds, nextRes, pendingTargets) IN
          /\ openFds' = openFds \union {b}
          /\ cloexecFds' = (cloexecFds \ {t}) \union {b}
          /\ backupFd' = b
          /\ reservedFds' = nextRes
          /\ frameTarget' = t
          /\ frameOrigOpen' = TRUE
          /\ frameOrigCloexec' = (t \in cloexecFds)
          /\ allocInPending' = (allocInPending \/ (b \in pendingTargets))
    /\ UNCHANGED <<anchorFd, pendingTargets, restoreNeededAlloc, cloexecMismatch, userSawPrivate>>

\* `get_cloexec(t)` fails during `SavedFdFrame::save_fd` after allocating backup `b`.
\* Real code closes `b`, releases `t`'s reservation, and returns `Err` (no state mutated).
EnterFrameOpenGetCloexecErr(t) ==
    /\ frameTarget = -1
    /\ t \in Targets
    /\ t \in openFds
    /\ t /= anchorFd
    /\ t /= backupFd
    /\ LET nextRes == reservedFds \union {t} IN
       /\ EligiblePrivate(openFds, nextRes, pendingTargets) /= {}
       /\ IF IgnoreGetCloexecErr THEN
              LET b == LowestEligible(openFds, nextRes, pendingTargets) IN
              /\ openFds' = openFds \union {b}
              /\ cloexecFds' = (cloexecFds \ {t}) \union {b}
              /\ backupFd' = b
              /\ reservedFds' = nextRes
              /\ frameTarget' = t
              /\ frameOrigOpen' = TRUE
              /\ frameOrigCloexec' = FALSE
              /\ cloexecMismatch' = (t \in cloexecFds)
              /\ allocInPending' = (allocInPending \/ (b \in pendingTargets))
              /\ UNCHANGED <<anchorFd, pendingTargets, restoreNeededAlloc, userSawPrivate>>
          ELSE
              UNCHANGED vars

\* Enter a `SavedFdFrame` targeting a user-CLOSED slot `t` (either truly closed or occupied by
\* `anchorFd`, which may also be in `pendingTargets` and is relocated atomically before reserving `t`).
EnterFrameClosed(t) ==
    /\ frameTarget = -1
    /\ t \in Targets
    /\ t /= backupFd
    /\ (t \notin openFds \/ t = anchorFd)
    /\ LET nextRes == reservedFds \union {t} IN
       IF t = anchorFd THEN
           /\ EligiblePrivate(openFds, nextRes, pendingTargets) /= {}
           /\ LET hi == LowestEligible(openFds, nextRes, pendingTargets) IN
              /\ openFds' = (openFds \ {t}) \union {hi}
              /\ cloexecFds' = (cloexecFds \ {t}) \union {hi}
              /\ anchorFd' = hi
              /\ reservedFds' = nextRes
              /\ frameTarget' = t
              /\ frameOrigOpen' = FALSE
              /\ frameOrigCloexec' = FALSE
              /\ allocInPending' = (allocInPending \/ (hi \in pendingTargets))
       ELSE
           /\ UNCHANGED <<openFds, cloexecFds, anchorFd, allocInPending>>
           /\ reservedFds' = nextRes
           /\ frameTarget' = t
           /\ frameOrigOpen' = FALSE
           /\ frameOrigCloexec' = FALSE
    /\ UNCHANGED <<backupFd, pendingTargets, restoreNeededAlloc, cloexecMismatch, userSawPrivate>>

\* While a frame targeting a user-closed slot is active, install an opened user FD on `frameTarget`.
UserInstallTargetInFrame ==
    /\ frameTarget /= -1
    /\ frameTarget \notin openFds
    /\ frameTarget /= anchorFd
    /\ frameTarget /= backupFd
    /\ openFds' = openFds \union {frameTarget}
    /\ cloexecFds' = cloexecFds \ {frameTarget}
    /\ UNCHANGED <<
        anchorFd, backupFd, reservedFds, pendingTargets, frameTarget, frameOrigOpen,
        frameOrigCloexec, restoreNeededAlloc, allocInPending, cloexecMismatch, userSawPrivate
       >>

\* Restore the active `SavedFdFrame` via `dup2` + `set_cloexec` + `close` (zero new FD allocations).
RestoreFrame ==
    /\ frameTarget /= -1
    /\ IF frameTarget = anchorFd THEN
           /\ restoreNeededAlloc' = TRUE
           /\ UNCHANGED <<
                openFds, cloexecFds, anchorFd, backupFd, reservedFds, pendingTargets,
                frameTarget, frameOrigOpen, frameOrigCloexec,
                allocInPending, cloexecMismatch, userSawPrivate
              >>
       ELSE IF frameOrigOpen THEN
           /\ LET nextClo ==
                  IF DropOrigCloexecOnRestore \/ ~frameOrigCloexec
                  THEN (cloexecFds \ {backupFd, frameTarget})
                  ELSE (cloexecFds \ {backupFd}) \union {frameTarget}
              IN
              /\ openFds' = (openFds \ {backupFd}) \union {frameTarget}
              /\ cloexecFds' = nextClo
              /\ cloexecMismatch' = (frameOrigCloexec /= (frameTarget \in nextClo))
              /\ backupFd' = -1
              /\ reservedFds' = reservedFds \ {frameTarget}
              /\ frameTarget' = -1
              /\ frameOrigOpen' = FALSE
              /\ frameOrigCloexec' = FALSE
              /\ UNCHANGED <<anchorFd, pendingTargets, restoreNeededAlloc, allocInPending, userSawPrivate>>
       ELSE
           /\ openFds' = openFds \ {frameTarget}
           /\ cloexecFds' = cloexecFds \ {frameTarget}
           /\ reservedFds' = reservedFds \ {frameTarget}
           /\ frameTarget' = -1
           /\ frameOrigOpen' = FALSE
           /\ frameOrigCloexec' = FALSE
           /\ UNCHANGED <<anchorFd, pendingTargets, backupFd, restoreNeededAlloc, allocInPending, cloexecMismatch, userSawPrivate>>

\* User probes an arbitrary FD (`check_user_fd`, `exec {fd}>&-`, `[[ -t fd ]]`, `print -u fd`).
UserProbeFd(f) ==
    /\ f \in Fds
    /\ IF SkipPrivateVisibilityGuard /\ (f = anchorFd \/ f = backupFd) THEN
           userSawPrivate' = TRUE
       ELSE
           UNCHANGED userSawPrivate
    /\ UNCHANGED <<
        openFds, cloexecFds, anchorFd, backupFd, reservedFds, pendingTargets,
        frameTarget, frameOrigOpen, frameOrigCloexec,
        restoreNeededAlloc, allocInPending, cloexecMismatch
       >>

Next ==
    \/ \E t \in Targets : EnterPendingTarget(t)
    \/ \E t \in Targets : LeavePendingTarget(t)
    \/ AllocPrivateAnchor
    \/ ClosePrivateAnchor
    \/ \E t \in Targets : EnterFrameOpen(t)
    \/ \E t \in Targets : EnterFrameOpenGetCloexecErr(t)
    \/ \E t \in Targets : EnterFrameClosed(t)
    \/ UserInstallTargetInFrame
    \/ RestoreFrame
    \/ \E f \in Fds : UserProbeFd(f)

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ openFds \subseteq Fds
    /\ cloexecFds \subseteq openFds
    /\ anchorFd \in Fds \union {-1}
    /\ backupFd \in Fds \union {-1}
    /\ reservedFds \subseteq Fds
    /\ pendingTargets \subseteq Fds
    /\ frameTarget \in Fds \union {-1}
    /\ frameOrigOpen \in BOOLEAN
    /\ frameOrigCloexec \in BOOLEAN
    /\ restoreNeededAlloc \in BOOLEAN
    /\ allocInPending \in BOOLEAN
    /\ cloexecMismatch \in BOOLEAN
    /\ userSawPrivate \in BOOLEAN

PrivateHandlesValidAndDisjoint ==
    /\ (anchorFd /= -1) => (anchorFd \in openFds /\ anchorFd \in cloexecFds /\ anchorFd >= MinPrivate)
    /\ (backupFd /= -1) => (backupFd \in openFds /\ backupFd \in cloexecFds /\ backupFd >= MinPrivate)
    /\ (anchorFd /= -1 /\ backupFd /= -1) => anchorFd /= backupFd

ReservedTargetsDisjointFromPrivate ==
    /\ anchorFd \notin reservedFds
    /\ backupFd \notin reservedFds

NewAllocAvoidsPendingTargets ==
    ~allocInPending

RollbackRequiresNoAllocation ==
    ~restoreNeededAlloc

OriginalCloexecRestored ==
    ~cloexecMismatch

PrivateInvisibleToUser ==
    ~userSawPrivate
====
