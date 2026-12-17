---- MODULE HistFileSync ----
EXTENDS Naturals

\* Bounded model of `HistFileTracker` in `crates/osh/src/histfile.rs`.
\* Models two concurrent interactive sessions sharing `$HISTFILE`, three-state
\* `DiskHistState` (`Missing`, `Readable`, `Unreadable`), `APPEND_HISTORY` vs
\* `NO_APPEND_HISTORY`, `SHARE_HISTORY`, `startup_read_failed`, incremental
\* `imported_file_size` vs `last_persisted_id`, and failed sync/write paths.

CONSTANTS
    Sessions,
    MaxEntries,
    AllowOverwriteUnreadable,
    AllowAdvanceCursorOnFailedSync,
    AllowOverwriteAfterStartupFailure

VARIABLES
    diskState,
    diskEntries,
    committedLocal,
    anyNoAppendRewrite,
    diskUnreadableClobbered,
    diskAfterStartupFailClobbered,
    skippedUnreadForeign,
    phase,
    appendMode,
    shareHistory,
    startupReadFailed,
    localLastId,
    lastPersistedId,
    prevLastPersistedId,
    importedFileSize,
    localCmdCount,
    unsavedLocal,
    unsyncedLocalCmds

vars == <<
    diskState,
    diskEntries,
    committedLocal,
    anyNoAppendRewrite,
    diskUnreadableClobbered,
    diskAfterStartupFailClobbered,
    skippedUnreadForeign,
    phase,
    appendMode,
    shareHistory,
    startupReadFailed,
    localLastId,
    lastPersistedId,
    prevLastPersistedId,
    importedFileSize,
    localCmdCount,
    unsavedLocal,
    unsyncedLocalCmds
>>

MaxDisk == 1 + 2 * MaxEntries

Min(a, b) == IF a <= b THEN a ELSE b

Init ==
    /\ diskState \in {"Missing", "Readable", "Unreadable"}
    /\ diskEntries = IF diskState = "Missing" THEN 0 ELSE 1
    /\ committedLocal = 0
    /\ anyNoAppendRewrite = FALSE
    /\ diskUnreadableClobbered = FALSE
    /\ diskAfterStartupFailClobbered = FALSE
    /\ skippedUnreadForeign = FALSE
    /\ phase = [s \in Sessions |-> "NotStarted"]
    /\ appendMode \in [Sessions -> BOOLEAN]
    /\ shareHistory \in [Sessions -> BOOLEAN]
    /\ \A s \in Sessions : shareHistory[s] => appendMode[s]
    /\ startupReadFailed = [s \in Sessions |-> FALSE]
    /\ localLastId = [s \in Sessions |-> 0]
    /\ lastPersistedId = [s \in Sessions |-> 0]
    /\ prevLastPersistedId = [s \in Sessions |-> 0]
    /\ importedFileSize = [s \in Sessions |-> 0]
    /\ localCmdCount = [s \in Sessions |-> 0]
    /\ unsavedLocal = [s \in Sessions |-> 0]
    /\ unsyncedLocalCmds = [s \in Sessions |-> 0]

\* `HistFileTracker::on_startup` (`crates/osh/src/histfile.rs:46-73`).
Startup(s) ==
    /\ phase[s] = "NotStarted"
    /\ phase' = [phase EXCEPT ![s] = "Active"]
    /\ IF diskState = "Readable" THEN
           /\ startupReadFailed' = [startupReadFailed EXCEPT ![s] = FALSE]
           /\ localLastId' = [localLastId EXCEPT ![s] = diskEntries]
           /\ lastPersistedId' = [lastPersistedId EXCEPT ![s] = diskEntries]
           /\ prevLastPersistedId' = [prevLastPersistedId EXCEPT ![s] = lastPersistedId[s]]
           /\ importedFileSize' = [importedFileSize EXCEPT ![s] = diskEntries]
       ELSE IF diskState = "Missing" THEN
           /\ startupReadFailed' = [startupReadFailed EXCEPT ![s] = FALSE]
           /\ UNCHANGED <<localLastId, lastPersistedId, prevLastPersistedId, importedFileSize>>
       ELSE
           /\ startupReadFailed' = [startupReadFailed EXCEPT ![s] = TRUE]
           /\ UNCHANGED <<localLastId, lastPersistedId, prevLastPersistedId, importedFileSize>>
    /\ UNCHANGED <<
        diskState, diskEntries, committedLocal, anyNoAppendRewrite,
        diskUnreadableClobbered, diskAfterStartupFailClobbered, skippedUnreadForeign,
        appendMode, shareHistory, localCmdCount, unsavedLocal, unsyncedLocalCmds
       >>

\* External filesystem permission/mount transition: unreadable -> readable.
DiskBecomesReadable ==
    /\ diskState = "Unreadable"
    /\ diskState' = "Readable"
    /\ UNCHANGED <<
        diskEntries, committedLocal, anyNoAppendRewrite,
        diskUnreadableClobbered, diskAfterStartupFailClobbered, skippedUnreadForeign,
        phase, appendMode, shareHistory, startupReadFailed,
        localLastId, lastPersistedId, prevLastPersistedId, importedFileSize,
        localCmdCount, unsavedLocal, unsyncedLocalCmds
       >>

\* External filesystem transition: readable -> unreadable (e.g. chmod 000 / ELOOP).
DiskBecomesUnreadable ==
    /\ diskState = "Readable"
    /\ diskState' = "Unreadable"
    /\ UNCHANGED <<
        diskEntries, committedLocal, anyNoAppendRewrite,
        diskUnreadableClobbered, diskAfterStartupFailClobbered, skippedUnreadForeign,
        phase, appendMode, shareHistory, startupReadFailed,
        localLastId, lastPersistedId, prevLastPersistedId, importedFileSize,
        localCmdCount, unsavedLocal, unsyncedLocalCmds
       >>

\* Interactive user executes a local command, pushing one entry into `state.history`.
LocalCommand(s) ==
    /\ phase[s] = "Active"
    /\ localCmdCount[s] < MaxEntries
    /\ localLastId[s] < MaxDisk
    /\ localCmdCount' = [localCmdCount EXCEPT ![s] = @ + 1]
    /\ localLastId' = [localLastId EXCEPT ![s] = @ + 1]
    /\ unsavedLocal' = [unsavedLocal EXCEPT ![s] = @ + 1]
    /\ UNCHANGED <<
        diskState, diskEntries, committedLocal, anyNoAppendRewrite,
        diskUnreadableClobbered, diskAfterStartupFailClobbered, skippedUnreadForeign,
        phase, appendMode, shareHistory, startupReadFailed,
        lastPersistedId, prevLastPersistedId, importedFileSize, unsyncedLocalCmds
       >>

\* `HistFileTracker::on_pre_prompt` (`crates/osh/src/histfile.rs:76-92`) under `SHARE_HISTORY`.
\* `push_incoming_entries` (`histfile.rs:291-313`) skips `unsynced_local_cmds` so own entries
\* appended after a failed sync are not echoed back into memory.
PrePromptSync(s) ==
    /\ phase[s] = "Active"
    /\ shareHistory[s]
    /\ diskState = "Readable"
    /\ importedFileSize[s] < diskEntries
    /\ LET rawDelta == diskEntries - importedFileSize[s]
           skipped == Min(rawDelta, unsyncedLocalCmds[s])
           delta == rawDelta - skipped
           newLocal == Min(MaxDisk, localLastId[s] + delta)
       IN
       /\ importedFileSize' = [importedFileSize EXCEPT ![s] = diskEntries]
       /\ localLastId' = [localLastId EXCEPT ![s] = newLocal]
       /\ prevLastPersistedId' = [prevLastPersistedId EXCEPT ![s] = lastPersistedId[s]]
       /\ lastPersistedId' = [lastPersistedId EXCEPT ![s] =
              IF unsavedLocal[s] = 0 THEN newLocal ELSE lastPersistedId[s]]
       /\ unsyncedLocalCmds' = [unsyncedLocalCmds EXCEPT ![s] = 0]
    /\ UNCHANGED <<
        diskState, diskEntries, committedLocal, anyNoAppendRewrite,
        diskUnreadableClobbered, diskAfterStartupFailClobbered, skippedUnreadForeign,
        phase, appendMode, shareHistory, startupReadFailed,
        localCmdCount, unsavedLocal
       >>

\* `HistFileTracker::on_post_command` (`crates/osh/src/histfile.rs:95-146`) when sync succeeds
\* (or disk matches `imported_file_size`) and `write_file(WRITE_APPEND)` succeeds.
PostCommandAppendSyncOk(s) ==
    /\ phase[s] = "Active"
    /\ shareHistory[s]
    /\ unsavedLocal[s] > 0
    /\ diskState \in {"Missing", "Readable"}
    /\ diskEntries + unsavedLocal[s] <= MaxDisk
    /\ LET rawForeign == IF diskState = "Readable" /\ diskEntries > importedFileSize[s]
                         THEN diskEntries - importedFileSize[s]
                         ELSE 0
           foreignDelta == rawForeign - Min(rawForeign, unsyncedLocalCmds[s])
           newLocal == Min(MaxDisk, localLastId[s] + foreignDelta)
           newDisk == diskEntries + unsavedLocal[s]
       IN
       /\ diskState' = "Readable"
       /\ diskEntries' = newDisk
       /\ committedLocal' = committedLocal + unsavedLocal[s]
       /\ localLastId' = [localLastId EXCEPT ![s] = newLocal]
       /\ prevLastPersistedId' = [prevLastPersistedId EXCEPT ![s] = lastPersistedId[s]]
       /\ lastPersistedId' = [lastPersistedId EXCEPT ![s] = newLocal]
       /\ importedFileSize' = [importedFileSize EXCEPT ![s] = newDisk]
       /\ unsavedLocal' = [unsavedLocal EXCEPT ![s] = 0]
       /\ unsyncedLocalCmds' = [unsyncedLocalCmds EXCEPT ![s] = 0]
    /\ UNCHANGED <<
        anyNoAppendRewrite, diskUnreadableClobbered, diskAfterStartupFailClobbered,
        skippedUnreadForeign, phase, appendMode, shareHistory, startupReadFailed,
        localCmdCount
       >>

\* `HistFileTracker::on_post_command` (`crates/osh/src/histfile.rs:122-145`) when pre-append
\* `sync_locked` fails while unread foreign entries exist on disk, but the local append succeeds.
\* Safe behavior preserves `imported_file_size` and queues `unsynced_local_cmds` so unread
\* foreign entries are imported later without echoing own commands.
PostCommandAppendFailedSync(s) ==
    /\ phase[s] = "Active"
    /\ shareHistory[s]
    /\ unsavedLocal[s] > 0
    /\ diskState = "Readable"
    /\ diskEntries > importedFileSize[s]
    /\ diskEntries + unsavedLocal[s] <= MaxDisk
    /\ LET newDisk == diskEntries + unsavedLocal[s]
       IN
       /\ diskEntries' = newDisk
       /\ committedLocal' = committedLocal + unsavedLocal[s]
       /\ prevLastPersistedId' = [prevLastPersistedId EXCEPT ![s] = lastPersistedId[s]]
       /\ lastPersistedId' = [lastPersistedId EXCEPT ![s] = localLastId[s]]
       /\ unsavedLocal' = [unsavedLocal EXCEPT ![s] = 0]
       /\ IF AllowAdvanceCursorOnFailedSync THEN
              /\ importedFileSize' = [importedFileSize EXCEPT ![s] = newDisk]
              /\ skippedUnreadForeign' = TRUE
              /\ UNCHANGED unsyncedLocalCmds
          ELSE
              /\ unsyncedLocalCmds' = [unsyncedLocalCmds EXCEPT ![s] = Min(MaxEntries, @ + unsavedLocal[s])]
              /\ UNCHANGED <<importedFileSize, skippedUnreadForeign>>
    /\ UNCHANGED <<
        diskState, anyNoAppendRewrite, diskUnreadableClobbered,
        diskAfterStartupFailClobbered, phase, appendMode, shareHistory,
        startupReadFailed, localLastId, localCmdCount
       >>

\* `HistFileTracker::on_post_command` (`crates/osh/src/histfile.rs:132-134`) when `write_file`
\* returns an error: `last_persisted_id` and `unsavedLocal` stay unchanged for retry on exit.
PostCommandWriteFailed(s) ==
    /\ phase[s] = "Active"
    /\ shareHistory[s]
    /\ unsavedLocal[s] > 0
    /\ prevLastPersistedId' = [prevLastPersistedId EXCEPT ![s] = lastPersistedId[s]]
    /\ UNCHANGED <<
        diskState, diskEntries, committedLocal, anyNoAppendRewrite,
        diskUnreadableClobbered, diskAfterStartupFailClobbered, skippedUnreadForeign,
        phase, appendMode, shareHistory, startupReadFailed,
        localLastId, lastPersistedId, importedFileSize, localCmdCount, unsavedLocal,
        unsyncedLocalCmds
       >>

\* `HistFileTracker::on_exit` (`crates/osh/src/histfile.rs:149-232`).
ExitSession(s) ==
    /\ phase[s] = "Active"
    /\ phase' = [phase EXCEPT ![s] = "Exited"]
    /\ prevLastPersistedId' = [prevLastPersistedId EXCEPT ![s] = lastPersistedId[s]]
    /\ IF diskState = "Unreadable" THEN
           IF AllowOverwriteUnreadable THEN
               /\ diskUnreadableClobbered' = TRUE
               /\ UNCHANGED <<
                   diskState, diskEntries, committedLocal, anyNoAppendRewrite,
                   diskAfterStartupFailClobbered, skippedUnreadForeign,
                   appendMode, shareHistory, startupReadFailed,
                   localLastId, lastPersistedId, importedFileSize,
                   localCmdCount, unsavedLocal, unsyncedLocalCmds
                  >>
           ELSE
               /\ UNCHANGED <<
                   diskState, diskEntries, committedLocal, anyNoAppendRewrite,
                   diskUnreadableClobbered, diskAfterStartupFailClobbered,
                   skippedUnreadForeign, appendMode, shareHistory, startupReadFailed,
                   localLastId, lastPersistedId, importedFileSize,
                   localCmdCount, unsavedLocal, unsyncedLocalCmds
                  >>
       ELSE IF ~appendMode[s] /\ startupReadFailed[s] /\ diskState = "Readable" THEN
           IF AllowOverwriteAfterStartupFailure THEN
               /\ diskAfterStartupFailClobbered' = TRUE
               /\ UNCHANGED <<
                   diskState, diskEntries, committedLocal, anyNoAppendRewrite,
                   diskUnreadableClobbered, skippedUnreadForeign,
                   appendMode, shareHistory, startupReadFailed,
                   localLastId, lastPersistedId, importedFileSize,
                   localCmdCount, unsavedLocal, unsyncedLocalCmds
                  >>
           ELSE
               /\ UNCHANGED <<
                   diskState, diskEntries, committedLocal, anyNoAppendRewrite,
                   diskUnreadableClobbered, diskAfterStartupFailClobbered,
                   skippedUnreadForeign, appendMode, shareHistory, startupReadFailed,
                   localLastId, lastPersistedId, importedFileSize,
                   localCmdCount, unsavedLocal, unsyncedLocalCmds
                  >>
       ELSE IF appendMode[s] THEN
           IF unsavedLocal[s] > 0 /\ diskEntries + unsavedLocal[s] <= MaxDisk THEN
               LET newDisk == diskEntries + unsavedLocal[s] IN
               /\ diskState' = "Readable"
               /\ diskEntries' = newDisk
               /\ committedLocal' = committedLocal + unsavedLocal[s]
               /\ lastPersistedId' = [lastPersistedId EXCEPT ![s] = localLastId[s]]
               /\ importedFileSize' = [importedFileSize EXCEPT ![s] = newDisk]
               /\ unsavedLocal' = [unsavedLocal EXCEPT ![s] = 0]
               /\ unsyncedLocalCmds' = [unsyncedLocalCmds EXCEPT ![s] = 0]
               /\ UNCHANGED <<
                   anyNoAppendRewrite, diskUnreadableClobbered,
                   diskAfterStartupFailClobbered, skippedUnreadForeign,
                   appendMode, shareHistory, startupReadFailed,
                   localLastId, localCmdCount
                  >>
           ELSE
               /\ UNCHANGED <<
                   diskState, diskEntries, committedLocal, anyNoAppendRewrite,
                   diskUnreadableClobbered, diskAfterStartupFailClobbered,
                   skippedUnreadForeign, appendMode, shareHistory, startupReadFailed,
                   localLastId, lastPersistedId, importedFileSize,
                   localCmdCount, unsavedLocal, unsyncedLocalCmds
                  >>
       ELSE
           \* `NO_APPEND_HISTORY` atomic rewrite when file was readable at startup or missing.
           IF localLastId[s] > 0 \/ diskState = "Readable" THEN
               /\ diskState' = "Readable"
               /\ diskEntries' = localLastId[s]
               /\ anyNoAppendRewrite' = TRUE
               /\ lastPersistedId' = [lastPersistedId EXCEPT ![s] = localLastId[s]]
               /\ importedFileSize' = [importedFileSize EXCEPT ![s] = localLastId[s]]
               /\ unsavedLocal' = [unsavedLocal EXCEPT ![s] = 0]
               /\ unsyncedLocalCmds' = [unsyncedLocalCmds EXCEPT ![s] = 0]
               /\ UNCHANGED <<
                   committedLocal, diskUnreadableClobbered,
                   diskAfterStartupFailClobbered, skippedUnreadForeign,
                   appendMode, shareHistory, startupReadFailed,
                   localLastId, localCmdCount
                  >>
           ELSE
               /\ UNCHANGED <<
                   diskState, diskEntries, committedLocal, anyNoAppendRewrite,
                   diskUnreadableClobbered, diskAfterStartupFailClobbered,
                   skippedUnreadForeign, appendMode, shareHistory, startupReadFailed,
                   localLastId, lastPersistedId, importedFileSize,
                   localCmdCount, unsavedLocal, unsyncedLocalCmds
                  >>

Next ==
    \/ \E s \in Sessions : Startup(s)
    \/ DiskBecomesReadable
    \/ DiskBecomesUnreadable
    \/ \E s \in Sessions : LocalCommand(s)
    \/ \E s \in Sessions : PrePromptSync(s)
    \/ \E s \in Sessions : PostCommandAppendSyncOk(s)
    \/ \E s \in Sessions : PostCommandAppendFailedSync(s)
    \/ \E s \in Sessions : PostCommandWriteFailed(s)
    \/ \E s \in Sessions : ExitSession(s)

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ diskState \in {"Missing", "Readable", "Unreadable"}
    /\ diskEntries \in 0..MaxDisk
    /\ committedLocal \in 0..(2 * MaxEntries)
    /\ anyNoAppendRewrite \in BOOLEAN
    /\ diskUnreadableClobbered \in BOOLEAN
    /\ diskAfterStartupFailClobbered \in BOOLEAN
    /\ skippedUnreadForeign \in BOOLEAN
    /\ phase \in [Sessions -> {"NotStarted", "Active", "Exited"}]
    /\ appendMode \in [Sessions -> BOOLEAN]
    /\ shareHistory \in [Sessions -> BOOLEAN]
    /\ startupReadFailed \in [Sessions -> BOOLEAN]
    /\ localLastId \in [Sessions -> 0..MaxDisk]
    /\ lastPersistedId \in [Sessions -> 0..MaxDisk]
    /\ prevLastPersistedId \in [Sessions -> 0..MaxDisk]
    /\ importedFileSize \in [Sessions -> 0..MaxDisk]
    /\ localCmdCount \in [Sessions -> 0..MaxEntries]
    /\ unsavedLocal \in [Sessions -> 0..MaxEntries]
    /\ unsyncedLocalCmds \in [Sessions -> 0..MaxEntries]

NeverOverwriteUnreadable ==
    ~diskUnreadableClobbered

NeverLoseCommittedLocal ==
    /\ (~anyNoAppendRewrite /\ diskState = "Readable") => (diskEntries >= committedLocal)
    /\ ~skippedUnreadForeign

MonotonicPersistedCursor ==
    \A s \in Sessions :
        /\ lastPersistedId[s] >= prevLastPersistedId[s]
        /\ lastPersistedId[s] <= localLastId[s]

NeverOverwriteAfterStartupFailure ==
    ~diskAfterStartupFailClobbered
====
