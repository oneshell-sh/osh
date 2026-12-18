---- MODULE FdTableLifecycle ----
EXTENDS Integers, FiniteSets

\* Bounded model of Wave 28 transactional FD ownership (`PrivateFdTable` in
\* `crates/osh-state/src/private_fd.rs`, `fd_ops.rs` in `crates/osh-vm/src/vm/fd_ops.rs`,
\* and `SavedFdFrame` in `crates/osh-vm/src/redir/frame.rs`).
\*
\* Verifies:
\* 1. Private FDs (`TempDirAnchor`, `SavedBackup`) are distinct, >= MinPrivate, and FD_CLOEXEC.
\* 2. Active `SavedFdFrame` target reservations are disjoint from all live private FDs.
\* 3. `SavedFdFrame::restore` NEVER requires allocating a fresh FD (EMFILE-safe rollback).
\* 4. `SavedFdFrame::restore` restores the target's exact original `FD_CLOEXEC` flag.
\* 5. User FD probes (`check_user_fd`) never observe live private FDs as user-visible.

CONSTANTS
    AllowPrivateInReserved,
    DropOrigCloexecOnRestore,
    SkipPrivateVisibilityGuard,
    IgnoreGetCloexecErr

VARIABLES
    openFds,
    cloexecFds,
    anchorFd,
    backupFd,
    reservedFds,
    frameTarget,
    frameOrigOpen,
    frameOrigCloexec,
    restoreNeededAlloc,
    cloexecMismatch,
    userSawPrivate

vars == <<
    openFds, cloexecFds, anchorFd, backupFd, reservedFds,
    frameTarget, frameOrigOpen, frameOrigCloexec,
    restoreNeededAlloc, cloexecMismatch, userSawPrivate
>>

Fds == 0..5
MinPrivate == 3
Targets == {1, 3, 4}

EligiblePrivate(S, R) ==
    { f \in Fds : f >= MinPrivate /\ f \notin S /\ (AllowPrivateInReserved \/ f \notin R) }

LowestEligible(S, R) ==
    CHOOSE f \in EligiblePrivate(S, R) :
        \A g \in EligiblePrivate(S, R) : f <= g

Init ==
    /\ openFds \in {{0, 1, 2}, {0, 1, 2, 3}}
    /\ cloexecFds \in SUBSET openFds
    /\ anchorFd = -1
    /\ backupFd = -1
    /\ reservedFds = {}
    /\ frameTarget = -1
    /\ frameOrigOpen = FALSE
    /\ frameOrigCloexec = FALSE
    /\ restoreNeededAlloc = FALSE
    /\ cloexecMismatch = FALSE
    /\ userSawPrivate = FALSE

\* Allocate a shell-private FD (e.g. `TempDirAnchor`, `ZptyMaster`, `FlockLock`) via
\* `dup_high_unreserved` / `promote_private_fd`.
AllocPrivateAnchor ==
    /\ anchorFd = -1
    /\ EligiblePrivate(openFds, reservedFds) /= {}
    /\ LET hi == LowestEligible(openFds, reservedFds) IN
       /\ openFds' = openFds \union {hi}
       /\ cloexecFds' = cloexecFds \union {hi}
       /\ anchorFd' = hi
    /\ UNCHANGED <<
        backupFd, reservedFds, frameTarget, frameOrigOpen, frameOrigCloexec,
        restoreNeededAlloc, cloexecMismatch, userSawPrivate
       >>

\* Release a live private anchor when its owning scope exits.
ClosePrivateAnchor ==
    /\ anchorFd /= -1
    /\ openFds' = openFds \ {anchorFd}
    /\ cloexecFds' = cloexecFds \ {anchorFd}
    /\ anchorFd' = -1
    /\ UNCHANGED <<
        backupFd, reservedFds, frameTarget, frameOrigOpen, frameOrigCloexec,
        restoreNeededAlloc, cloexecMismatch, userSawPrivate
       >>

\* Enter a `SavedFdFrame` targeting an originally user-OPEN descriptor `t`.
\* Reserves `t`, duplicates `t` into a private `SavedBackup` slot, and records `orig_cloexec`.
EnterFrameOpen(t) ==
    /\ frameTarget = -1
    /\ t \in Targets
    /\ t \in openFds
    /\ t /= anchorFd
    /\ t /= backupFd
    /\ LET nextRes == reservedFds \union {t} IN
       /\ EligiblePrivate(openFds, nextRes) /= {}
       /\ LET b == LowestEligible(openFds, nextRes) IN
          /\ openFds' = openFds \union {b}
          /\ cloexecFds' = (cloexecFds \ {t}) \union {b}
          /\ backupFd' = b
          /\ reservedFds' = nextRes
          /\ frameTarget' = t
          /\ frameOrigOpen' = TRUE
          /\ frameOrigCloexec' = (t \in cloexecFds)
    /\ UNCHANGED <<anchorFd, restoreNeededAlloc, cloexecMismatch, userSawPrivate>>

\* `get_cloexec(t)` fails during `SavedFdFrame::save_fd` after allocating backup `b`.
\* Real code closes `b`, releases `t`'s reservation, and returns `Err` (no state mutated).
\* Mutant `IgnoreGetCloexecErr` defaults `orig_cloexec` to `FALSE`, corrupting `O_CLOEXEC` FDs.
EnterFrameOpenGetCloexecErr(t) ==
    /\ frameTarget = -1
    /\ t \in Targets
    /\ t \in openFds
    /\ t /= anchorFd
    /\ t /= backupFd
    /\ LET nextRes == reservedFds \union {t} IN
       /\ EligiblePrivate(openFds, nextRes) /= {}
       /\ IF IgnoreGetCloexecErr THEN
              LET b == LowestEligible(openFds, nextRes) IN
              /\ openFds' = openFds \union {b}
              /\ cloexecFds' = (cloexecFds \ {t}) \union {b}
              /\ backupFd' = b
              /\ reservedFds' = nextRes
              /\ frameTarget' = t
              /\ frameOrigOpen' = TRUE
              /\ frameOrigCloexec' = FALSE
              /\ cloexecMismatch' = (t \in cloexecFds)
              /\ UNCHANGED <<anchorFd, restoreNeededAlloc, userSawPrivate>>
          ELSE
              UNCHANGED vars

\* Enter a `SavedFdFrame` targeting a slot `t` that is user-CLOSED (either truly closed
\* or occupied by `anchorFd`, which is first relocated away to an unreserved private slot).
EnterFrameClosed(t) ==
    /\ frameTarget = -1
    /\ t \in Targets
    /\ t /= backupFd
    /\ (t \notin openFds \/ t = anchorFd)
    /\ LET nextRes == reservedFds \union {t} IN
       IF t = anchorFd THEN
           /\ EligiblePrivate(openFds, nextRes) /= {}
           /\ LET hi == LowestEligible(openFds, nextRes) IN
              /\ openFds' = (openFds \ {t}) \union {hi}
              /\ cloexecFds' = (cloexecFds \ {t}) \union {hi}
              /\ anchorFd' = hi
              /\ reservedFds' = nextRes
              /\ frameTarget' = t
              /\ frameOrigOpen' = FALSE
              /\ frameOrigCloexec' = FALSE
       ELSE
           /\ UNCHANGED <<openFds, cloexecFds, anchorFd>>
           /\ reservedFds' = nextRes
           /\ frameTarget' = t
           /\ frameOrigOpen' = FALSE
           /\ frameOrigCloexec' = FALSE
    /\ UNCHANGED <<backupFd, restoreNeededAlloc, cloexecMismatch, userSawPrivate>>

\* While a frame targeting a user-closed slot is active, install an opened user FD on `frameTarget`.
UserInstallTargetInFrame ==
    /\ frameTarget /= -1
    /\ frameTarget \notin openFds
    /\ frameTarget /= anchorFd
    /\ frameTarget /= backupFd
    /\ openFds' = openFds \union {frameTarget}
    /\ cloexecFds' = cloexecFds \ {frameTarget}
    /\ UNCHANGED <<
        anchorFd, backupFd, reservedFds, frameTarget, frameOrigOpen, frameOrigCloexec,
        restoreNeededAlloc, cloexecMismatch, userSawPrivate
       >>

\* Restore the active `SavedFdFrame` via `dup2` + `set_cloexec` + `close` (zero new FD allocations).
RestoreFrame ==
    /\ frameTarget /= -1
    /\ IF frameTarget = anchorFd THEN
           /\ restoreNeededAlloc' = TRUE
           /\ UNCHANGED <<
                openFds, cloexecFds, anchorFd, backupFd, reservedFds,
                frameTarget, frameOrigOpen, frameOrigCloexec,
                cloexecMismatch, userSawPrivate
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
              /\ UNCHANGED <<anchorFd, restoreNeededAlloc, userSawPrivate>>
       ELSE
           /\ openFds' = openFds \ {frameTarget}
           /\ cloexecFds' = cloexecFds \ {frameTarget}
           /\ reservedFds' = reservedFds \ {frameTarget}
           /\ frameTarget' = -1
           /\ frameOrigOpen' = FALSE
           /\ frameOrigCloexec' = FALSE
           /\ UNCHANGED <<anchorFd, backupFd, restoreNeededAlloc, cloexecMismatch, userSawPrivate>>

\* User probes an arbitrary FD (`check_user_fd`, `exec {fd}>&-`, `[[ -t fd ]]`, `print -u fd`).
UserProbeFd(f) ==
    /\ f \in Fds
    /\ IF SkipPrivateVisibilityGuard /\ (f = anchorFd \/ f = backupFd) THEN
           userSawPrivate' = TRUE
       ELSE
           UNCHANGED userSawPrivate
    /\ UNCHANGED <<
        openFds, cloexecFds, anchorFd, backupFd, reservedFds,
        frameTarget, frameOrigOpen, frameOrigCloexec,
        restoreNeededAlloc, cloexecMismatch
       >>

Next ==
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
    /\ frameTarget \in Fds \union {-1}
    /\ frameOrigOpen \in BOOLEAN
    /\ frameOrigCloexec \in BOOLEAN
    /\ restoreNeededAlloc \in BOOLEAN
    /\ cloexecMismatch \in BOOLEAN
    /\ userSawPrivate \in BOOLEAN

PrivateHandlesValidAndDisjoint ==
    /\ (anchorFd /= -1) => (anchorFd \in openFds /\ anchorFd \in cloexecFds /\ anchorFd >= MinPrivate)
    /\ (backupFd /= -1) => (backupFd \in openFds /\ backupFd \in cloexecFds /\ backupFd >= MinPrivate)
    /\ (anchorFd /= -1 /\ backupFd /= -1) => anchorFd /= backupFd

ReservedTargetsDisjointFromPrivate ==
    /\ anchorFd \notin reservedFds
    /\ backupFd \notin reservedFds

RollbackRequiresNoAllocation ==
    ~restoreNeededAlloc

OriginalCloexecRestored ==
    ~cloexecMismatch

PrivateInvisibleToUser ==
    ~userSawPrivate
====
