---- MODULE FgJobControl ----
EXTENDS Naturals

\* Bounded model of interactive foreground job control (`FgJobControl` in
\* `crates/osh-vm/src/vm/pipeline.rs`) and RAII terminal raw-mode restoration
\* (`RawModeGuard` in `crates/osh-zle/src/editor.rs`).

CONSTANTS
    SkipTtyReclaimOnStop,
    SkipStopRegistration,
    DropRawModeWithoutRestore

VARIABLES
    shellPhase,
    ttyOwner,
    jobState,
    jobRegistered,
    ttyMode,
    rawSaved,
    rawGuardActive

vars == <<
    shellPhase,
    ttyOwner,
    jobState,
    jobRegistered,
    ttyMode,
    rawSaved,
    rawGuardActive
>>

Init ==
    /\ shellPhase = "Idle"
    /\ ttyOwner = "Shell"
    /\ jobState = "None"
    /\ jobRegistered = FALSE
    /\ ttyMode = "Cooked"
    /\ rawSaved = FALSE
    /\ rawGuardActive = FALSE

\* `RawModeGuard::enter` (`crates/osh-zle/src/editor.rs:52-59`).
EnterZleRawMode ==
    /\ shellPhase = "Idle"
    /\ ttyOwner = "Shell"
    /\ ttyMode = "Cooked"
    /\ ~rawGuardActive
    /\ shellPhase' = "Editing"
    /\ ttyMode' = "Raw"
    /\ rawSaved' = TRUE
    /\ rawGuardActive' = TRUE
    /\ UNCHANGED <<ttyOwner, jobState, jobRegistered>>

\* `RawModeGuard::restore_now` transient error (`crates/osh-zle/src/editor.rs:61-67`):
\* retains `saved = Some(...)` so `Drop` retries restoration.
RawRestoreNowFail ==
    /\ shellPhase = "Editing"
    /\ rawGuardActive
    /\ rawSaved
    /\ UNCHANGED vars

\* `RawModeGuard::restore_now` succeeds (`crates/osh-zle/src/editor.rs:61-67`).
RawRestoreNowOk ==
    /\ shellPhase = "Editing"
    /\ rawGuardActive
    /\ rawSaved
    /\ ttyMode' = "Cooked"
    /\ rawSaved' = FALSE
    /\ UNCHANGED <<shellPhase, ttyOwner, jobState, jobRegistered, rawGuardActive>>

\* `Drop for RawModeGuard` (`crates/osh-zle/src/editor.rs:80-84`).
DropRawModeGuard ==
    /\ shellPhase = "Editing"
    /\ rawGuardActive
    /\ rawGuardActive' = FALSE
    /\ shellPhase' = "Idle"
    /\ IF DropRawModeWithoutRestore THEN
           UNCHANGED <<ttyMode, rawSaved>>
       ELSE IF rawSaved THEN
           /\ ttyMode' = "Cooked"
           /\ rawSaved' = FALSE
       ELSE
           UNCHANGED <<ttyMode, rawSaved>>
    /\ UNCHANGED <<ttyOwner, jobState, jobRegistered>>

\* `FgJobControl::enter` + child spawn (`crates/osh-vm/src/vm/pipeline.rs:28-41`).
EnterFgJob ==
    /\ shellPhase = "Idle"
    /\ ttyOwner = "Shell"
    /\ ttyMode = "Cooked"
    /\ ~rawGuardActive
    /\ shellPhase' = "Spawning"
    /\ jobState' = "Running"
    /\ jobRegistered' = FALSE
    /\ UNCHANGED <<ttyOwner, ttyMode, rawSaved, rawGuardActive>>

\* `FgJobControl::attach_child` (`crates/osh-vm/src/vm/pipeline.rs:47-54`):
\* sets child pgrp and hands controlling TTY via `tcsetpgrp`.
AttachChildGiveTty ==
    /\ shellPhase = "Spawning"
    /\ jobState = "Running"
    /\ ttyOwner' = "Job"
    /\ shellPhase' = "Waiting"
    /\ UNCHANGED <<jobState, jobRegistered, ttyMode, rawSaved, rawGuardActive>>

\* `FgJobControl::wait_children` exit/signal outcome + `reclaim_tty` (`pipeline.rs:80-125`).
WaitChildExit ==
    /\ shellPhase = "Waiting"
    /\ jobState = "Running"
    /\ jobState' = "Exited"
    /\ ttyOwner' = "Shell"
    /\ shellPhase' = "Idle"
    /\ UNCHANGED <<jobRegistered, ttyMode, rawSaved, rawGuardActive>>

\* `FgJobControl::wait_children` non-EINTR wait error + `reclaim_tty` (`pipeline.rs:80-125`).
WaitChildError ==
    /\ shellPhase = "Waiting"
    /\ jobState = "Running"
    /\ jobState' = "WaitError"
    /\ ttyOwner' = "Shell"
    /\ shellPhase' = "Idle"
    /\ UNCHANGED <<jobRegistered, ttyMode, rawSaved, rawGuardActive>>

\* `FgJobControl::wait_children` `WaitStatus::Stopped(sig)` (`pipeline.rs:97-123`):
\* reclaims TTY via `tcsetpgrp` and inserts `JobState::Stopped(sig)` into `state.jobs`.
WaitChildStopped ==
    /\ shellPhase = "Waiting"
    /\ jobState = "Running"
    /\ jobState' = "Stopped"
    /\ ttyOwner' = IF SkipTtyReclaimOnStop THEN "Job" ELSE "Shell"
    /\ jobRegistered' = IF SkipStopRegistration THEN FALSE ELSE TRUE
    /\ shellPhase' = "Idle"
    /\ UNCHANGED <<ttyMode, rawSaved, rawGuardActive>>

\* Stopped job later resumed/reaped from `state.jobs`.
ClearStoppedJob ==
    /\ shellPhase = "Idle"
    /\ jobState = "Stopped"
    /\ jobRegistered
    /\ jobState' = "None"
    /\ jobRegistered' = FALSE
    /\ UNCHANGED <<shellPhase, ttyOwner, ttyMode, rawSaved, rawGuardActive>>

Next ==
    \/ EnterZleRawMode
    \/ RawRestoreNowFail
    \/ RawRestoreNowOk
    \/ DropRawModeGuard
    \/ EnterFgJob
    \/ AttachChildGiveTty
    \/ WaitChildExit
    \/ WaitChildError
    \/ WaitChildStopped
    \/ ClearStoppedJob

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ shellPhase \in {"Idle", "Editing", "Spawning", "Waiting"}
    /\ ttyOwner \in {"Shell", "Job"}
    /\ jobState \in {"None", "Running", "Stopped", "Exited", "WaitError"}
    /\ jobRegistered \in BOOLEAN
    /\ ttyMode \in {"Cooked", "Raw"}
    /\ rawSaved \in BOOLEAN
    /\ rawGuardActive \in BOOLEAN

ShellReclaimsTtyOnIdle ==
    (shellPhase = "Idle") => (ttyOwner = "Shell")

StoppedJobAlwaysRegistered ==
    (shellPhase = "Idle" /\ jobState = "Stopped") => jobRegistered

RawModeRestoredOnExit ==
    (~rawGuardActive) => (ttyMode = "Cooked" /\ ~rawSaved)
====
