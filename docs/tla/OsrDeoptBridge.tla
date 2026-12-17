---- MODULE OsrDeoptBridge ----
EXTENDS Naturals

\* Bounded model of the Tier-2 Forge OSR bridge (`crates/osh-vm/src/osr.rs` and
\* `crates/osh-vm/src/osr/state_bridge.rs`): pre-check, entry scope-epoch guard,
\* loop header safepoint, loop body unconditional vs conditional-write (`dirty_slot`)
\* tracking, writeback on clean exit / deopt, and Tier-1 reference equivalence.

CONSTANTS
    MaxIter,
    WritebackUnwrittenConditional,
    WritebackOnEntryDeopt

VARIABLES
    phase,
    iter,
    shellUncondSet,
    shellUncondVal,
    slotUncondVal,
    shellCondSet,
    shellCondVal,
    slotCondVal,
    dirtyFlag,
    bodyExecuted,
    entryDeoptWrote,
    condEverWritten,
    tier1Iter,
    tier1CondVal

vars == <<
    phase,
    iter,
    shellUncondSet,
    shellUncondVal,
    slotUncondVal,
    shellCondSet,
    shellCondVal,
    slotCondVal,
    dirtyFlag,
    bodyExecuted,
    entryDeoptWrote,
    condEverWritten,
    tier1Iter,
    tier1CondVal
>>

Init ==
    /\ phase = "Idle"
    /\ iter = 0
    /\ shellUncondSet = FALSE
    /\ shellUncondVal = 0
    /\ slotUncondVal = 0
    /\ shellCondSet = FALSE
    /\ shellCondVal = 0
    /\ slotCondVal = 0
    /\ dirtyFlag = FALSE
    /\ bodyExecuted = FALSE
    /\ entryDeoptWrote = FALSE
    /\ condEverWritten = FALSE
    /\ tier1Iter = 0
    /\ tier1CondVal = 0

\* `try_osr_backedge` begins `state_allows_osr` + `populate_and_validate_osr_inputs`
\* (`crates/osh-vm/src/osr.rs:201-225`, `state_bridge.rs:21-256`).
StartPreCheck ==
    /\ phase = "Idle"
    /\ phase' = "PreCheck"
    /\ slotUncondVal' = shellUncondVal
    /\ slotCondVal' = 0
    /\ dirtyFlag' = FALSE
    /\ bodyExecuted' = FALSE
    /\ UNCHANGED <<
        iter, shellUncondSet, shellUncondVal, shellCondSet, shellCondVal,
        entryDeoptWrote, condEverWritten, tier1Iter, tier1CondVal
       >>

\* Guard rejects OSR (`OsrBackedgeOutcome::NotRun`); `ShellState` is untouched.
PreCheckReject ==
    /\ phase = "PreCheck"
    /\ phase' = "Idle"
    /\ UNCHANGED <<
        iter, shellUncondSet, shellUncondVal, slotUncondVal,
        shellCondSet, shellCondVal, slotCondVal, dirtyFlag,
        bodyExecuted, entryDeoptWrote, condEverWritten, tier1Iter, tier1CondVal
       >>

\* Entry validation passed; enter `invoke_osr_ext` (`osr.rs:294`).
PreCheckPass ==
    /\ phase = "PreCheck"
    /\ phase' = "EntryEpoch"
    /\ UNCHANGED <<
        iter, shellUncondSet, shellUncondVal, slotUncondVal,
        shellCondSet, shellCondVal, slotCondVal, dirtyFlag,
        bodyExecuted, entryDeoptWrote, condEverWritten, tier1Iter, tier1CondVal
       >>

\* `guard_epoch` in entry block (`osr/lower.rs:179-180`) triggers `DeoptScopeEpochChanged`
\* before any loop header or body executes.
EntryEpochFail ==
    /\ phase = "EntryEpoch"
    /\ phase' = "Deopt"
    /\ IF WritebackOnEntryDeopt THEN
           /\ shellUncondSet' = TRUE
           /\ shellUncondVal' = slotUncondVal
           /\ entryDeoptWrote' = TRUE
       ELSE
           /\ UNCHANGED <<shellUncondSet, shellUncondVal, entryDeoptWrote>>
    /\ UNCHANGED <<
        iter, slotUncondVal, shellCondSet, shellCondVal, slotCondVal,
        dirtyFlag, bodyExecuted, condEverWritten, tier1Iter, tier1CondVal
       >>

\* `guard_epoch` passes; jump to outer `header` (`osr/lower.rs:209`).
EntryEpochPass ==
    /\ phase = "EntryEpoch"
    /\ phase' = "LoopHeader"
    /\ UNCHANGED <<
        iter, shellUncondSet, shellUncondVal, slotUncondVal,
        shellCondSet, shellCondVal, slotCondVal, dirtyFlag,
        bodyExecuted, entryDeoptWrote, condEverWritten, tier1Iter, tier1CondVal
       >>

\* `safepoint` at `header` (`osr/lower.rs:215,225`) triggers `DeoptSignalPending`.
HeaderSafepointDeopt ==
    /\ phase = "LoopHeader"
    /\ phase' = "Deopt"
    /\ IF ~bodyExecuted THEN
           IF WritebackOnEntryDeopt THEN
               /\ shellUncondSet' = TRUE
               /\ shellUncondVal' = slotUncondVal
               /\ entryDeoptWrote' = TRUE
               /\ UNCHANGED <<shellCondSet, shellCondVal>>
           ELSE
               /\ UNCHANGED <<shellUncondSet, shellUncondVal, shellCondSet, shellCondVal, entryDeoptWrote>>
       ELSE
           /\ shellUncondSet' = TRUE
           /\ shellUncondVal' = slotUncondVal
           /\ IF dirtyFlag \/ WritebackUnwrittenConditional THEN
                  /\ shellCondSet' = TRUE
                  /\ shellCondVal' = slotCondVal
              ELSE
                  /\ UNCHANGED <<shellCondSet, shellCondVal>>
           /\ UNCHANGED entryDeoptWrote
    /\ UNCHANGED <<
        iter, slotUncondVal, slotCondVal, dirtyFlag, bodyExecuted,
        condEverWritten, tier1Iter, tier1CondVal
       >>

\* Loop header condition holds (`iter < MaxIter`); enter `body_bb`.
HeaderConditionTrue ==
    /\ phase = "LoopHeader"
    /\ iter < MaxIter
    /\ phase' = "LoopBody"
    /\ UNCHANGED <<
        iter, shellUncondSet, shellUncondVal, slotUncondVal,
        shellCondSet, shellCondVal, slotCondVal, dirtyFlag,
        bodyExecuted, entryDeoptWrote, condEverWritten, tier1Iter, tier1CondVal
       >>

\* Loop header condition is false (`iter = MaxIter`); jump to `exit_bb` (`JitExitCode::Completed`)
\* and run `writeback_osr_outputs` (`state_bridge.rs:302-356`).
HeaderConditionFalse ==
    /\ phase = "LoopHeader"
    /\ iter = MaxIter
    /\ phase' = "CleanExit"
    /\ IF bodyExecuted THEN
           /\ shellUncondSet' = TRUE
           /\ shellUncondVal' = slotUncondVal
       ELSE IF WritebackOnEntryDeopt THEN
           /\ shellUncondSet' = TRUE
           /\ shellUncondVal' = slotUncondVal
       ELSE
           /\ UNCHANGED <<shellUncondSet, shellUncondVal>>
    /\ IF dirtyFlag \/ WritebackUnwrittenConditional THEN
           /\ shellCondSet' = TRUE
           /\ shellCondVal' = slotCondVal
       ELSE
           /\ UNCHANGED <<shellCondSet, shellCondVal>>
    /\ UNCHANGED <<
        iter, slotUncondVal, slotCondVal, dirtyFlag, bodyExecuted,
        entryDeoptWrote, condEverWritten, tier1Iter, tier1CondVal
       >>

\* Loop body executes one iteration: unconditional var increments; conditional branch
\* optionally writes conditional var and marks `dirty_slot = 1`.
BodyStep(takeCond) ==
    /\ phase = "LoopBody"
    /\ takeCond \in BOOLEAN
    /\ iter < MaxIter
    /\ LET nextI == iter + 1 IN
       /\ iter' = nextI
       /\ slotUncondVal' = nextI
       /\ bodyExecuted' = TRUE
       /\ tier1Iter' = tier1Iter + 1
       /\ IF takeCond THEN
              /\ slotCondVal' = nextI
              /\ dirtyFlag' = TRUE
              /\ condEverWritten' = TRUE
              /\ tier1CondVal' = nextI
          ELSE
              /\ UNCHANGED <<slotCondVal, dirtyFlag, condEverWritten, tier1CondVal>>
       /\ phase' = "LoopHeader"
    /\ UNCHANGED <<
        shellUncondSet, shellUncondVal, shellCondSet, shellCondVal, entryDeoptWrote
       >>

\* Mid-body fallible arithmetic fault (`DeoptRuntimeError` / `DeoptIntOverflow`):
\* transactional commit preserves last committed header slots without partial body writes.
BodyFaultDeopt ==
    /\ phase = "LoopBody"
    /\ phase' = "Deopt"
    /\ IF bodyExecuted THEN
           /\ shellUncondSet' = TRUE
           /\ shellUncondVal' = slotUncondVal
           /\ IF dirtyFlag \/ WritebackUnwrittenConditional THEN
                  /\ shellCondSet' = TRUE
                  /\ shellCondVal' = slotCondVal
              ELSE
                  /\ UNCHANGED <<shellCondSet, shellCondVal>>
           /\ UNCHANGED entryDeoptWrote
       ELSE IF WritebackOnEntryDeopt THEN
           /\ shellUncondSet' = TRUE
           /\ shellUncondVal' = slotUncondVal
           /\ entryDeoptWrote' = TRUE
           /\ UNCHANGED <<shellCondSet, shellCondVal>>
       ELSE
           /\ UNCHANGED <<shellUncondSet, shellUncondVal, shellCondSet, shellCondVal, entryDeoptWrote>>
    /\ UNCHANGED <<
        iter, slotUncondVal, slotCondVal, dirtyFlag, bodyExecuted,
        condEverWritten, tier1Iter, tier1CondVal
       >>

Next ==
    \/ StartPreCheck
    \/ PreCheckReject
    \/ PreCheckPass
    \/ EntryEpochFail
    \/ EntryEpochPass
    \/ HeaderSafepointDeopt
    \/ HeaderConditionTrue
    \/ HeaderConditionFalse
    \/ \E takeCond \in BOOLEAN : BodyStep(takeCond)
    \/ BodyFaultDeopt

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ phase \in {"Idle", "PreCheck", "EntryEpoch", "LoopHeader", "LoopBody", "CleanExit", "Deopt"}
    /\ iter \in 0..MaxIter
    /\ shellUncondSet \in BOOLEAN
    /\ shellUncondVal \in 0..MaxIter
    /\ slotUncondVal \in 0..MaxIter
    /\ shellCondSet \in BOOLEAN
    /\ shellCondVal \in 0..MaxIter
    /\ slotCondVal \in 0..MaxIter
    /\ dirtyFlag \in BOOLEAN
    /\ bodyExecuted \in BOOLEAN
    /\ entryDeoptWrote \in BOOLEAN
    /\ condEverWritten \in BOOLEAN
    /\ tier1Iter \in 0..MaxIter
    /\ tier1CondVal \in 0..MaxIter

NoUnwrittenConditionalRevived ==
    (~condEverWritten) => (~shellCondSet)

NoPartialWriteOnEntryDeopt ==
    (~bodyExecuted) => (~entryDeoptWrote /\ ~shellUncondSet)

CleanExitMatchesTier1 ==
    (phase = "CleanExit") =>
        /\ shellUncondVal = tier1Iter
        /\ shellCondSet = condEverWritten
        /\ (condEverWritten => shellCondVal = tier1CondVal)
====
