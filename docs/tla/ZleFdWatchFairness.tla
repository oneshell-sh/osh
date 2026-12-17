---- MODULE ZleFdWatchFairness ----
EXTENDS Naturals

\* Bounded model of `zle -F` fd multiplexing, burst throttling, consecutive-error
\* eviction, `Fd::STDIN` preemption over `fd_injected_unread`, and `ZLE_SIGNAL_MASK`
\* signal preservation (`crates/osh-zle/src/fd_watch.rs` and `editor.rs`).

CONSTANTS
    MaxErrors,
    MaxBurst,
    EvictHealthyHandler,
    SkipErrorEviction,
    FdStarveStdin

VARIABLES
    handlerRegistered,
    handlerHealthy,
    fdConsecErrors,
    fdBurstCycles,
    fdInjectedUnread,
    unreadQueued,
    stdinReady,
    pendingZleSig,
    pendingUserSig,
    userSigLost,
    healthyEvicted,
    stdinStarved,
    lastStep

vars == <<
    handlerRegistered,
    handlerHealthy,
    fdConsecErrors,
    fdBurstCycles,
    fdInjectedUnread,
    unreadQueued,
    stdinReady,
    pendingZleSig,
    pendingUserSig,
    userSigLost,
    healthyEvicted,
    stdinStarved,
    lastStep
>>

Init ==
    /\ handlerRegistered = TRUE
    /\ handlerHealthy \in BOOLEAN
    /\ fdConsecErrors = 0
    /\ fdBurstCycles = 0
    /\ fdInjectedUnread = FALSE
    /\ unreadQueued = FALSE
    /\ stdinReady \in BOOLEAN
    /\ pendingZleSig = FALSE
    /\ pendingUserSig = FALSE
    /\ userSigLost = FALSE
    /\ healthyEvicted = FALSE
    /\ stdinStarved = FALSE
    /\ lastStep = "Init"

\* Healthy `zle -F` handler runs while fd stays immediately readable (`fd_watch.rs:168-171`).
PollFdHealthyStillReadable(injectUnread) ==
    /\ handlerRegistered
    /\ handlerHealthy
    /\ fdBurstCycles < MaxBurst
    /\ ~(stdinReady /\ fdInjectedUnread /\ unreadQueued)
    /\ injectUnread \in BOOLEAN
    /\ LET nextBurst == fdBurstCycles + 1 IN
       /\ fdConsecErrors' = 0
       /\ fdBurstCycles' = nextBurst
       /\ IF injectUnread THEN
              /\ fdInjectedUnread' = TRUE
              /\ unreadQueued' = TRUE
          ELSE
              /\ UNCHANGED <<fdInjectedUnread, unreadQueued>>
       /\ IF EvictHealthyHandler /\ nextBurst >= MaxBurst THEN
              /\ handlerRegistered' = FALSE
              /\ healthyEvicted' = TRUE
          ELSE
              /\ UNCHANGED <<handlerRegistered, healthyEvicted>>
       /\ lastStep' = "FdHandled"
    /\ UNCHANGED <<
        handlerHealthy, stdinReady, pendingZleSig, pendingUserSig,
        userSigLost, stdinStarved
       >>

\* Healthy `zle -F` handler drains the watched fd (`!still_readable`, `fd_watch.rs:165-167`).
PollFdHealthyDrained ==
    /\ handlerRegistered
    /\ handlerHealthy
    /\ fdBurstCycles < MaxBurst
    /\ fdConsecErrors' = 0
    /\ fdBurstCycles' = 0
    /\ lastStep' = "FdHandled"
    /\ UNCHANGED <<
        handlerRegistered, handlerHealthy, fdInjectedUnread, unreadQueued,
        stdinReady, pendingZleSig, pendingUserSig, userSigLost,
        healthyEvicted, stdinStarved
       >>

\* Failing `zle -F` handler returns non-zero while fd stays readable (`fd_watch.rs:172-180`):
\* auto-unregisters once `fd_consec_errors` reaches `MaxErrors` (`MAX_CONSECUTIVE_FD_ERRORS = 4`).
PollFdFailing ==
    /\ handlerRegistered
    /\ ~handlerHealthy
    /\ LET nextErr == fdConsecErrors + 1 IN
       IF ~SkipErrorEviction /\ nextErr >= MaxErrors THEN
           /\ handlerRegistered' = FALSE
           /\ fdConsecErrors' = 0
           /\ fdBurstCycles' = 0
       ELSE IF SkipErrorEviction THEN
           /\ fdConsecErrors' = IF fdConsecErrors < MaxErrors + 1 THEN nextErr ELSE fdConsecErrors
           /\ UNCHANGED <<handlerRegistered, fdBurstCycles>>
       ELSE
           /\ fdConsecErrors' = nextErr
           /\ UNCHANGED <<handlerRegistered, fdBurstCycles>>
    /\ lastStep' = "FdHandled"
    /\ UNCHANGED <<
        handlerHealthy, fdInjectedUnread, unreadQueued, stdinReady,
        pendingZleSig, pendingUserSig, userSigLost, healthyEvicted, stdinStarved
       >>

\* Throttled noisy fd reached `MaxBurst`; backoff poll on `STDIN` times out (`fd_watch.rs:94-101`).
ThrottledBackoffTimeout ==
    /\ handlerRegistered
    /\ fdBurstCycles >= MaxBurst
    /\ ~stdinReady
    /\ fdBurstCycles' = MaxBurst - 1
    /\ lastStep' = "FdThrottledBackoff"
    /\ UNCHANGED <<
        handlerRegistered, handlerHealthy, fdConsecErrors, fdInjectedUnread,
        unreadQueued, stdinReady, pendingZleSig, pendingUserSig,
        userSigLost, healthyEvicted, stdinStarved
       >>

\* Real user keystroke arrives on `Fd::STDIN`.
StdinArrives ==
    /\ ~stdinReady
    /\ stdinReady' = TRUE
    /\ UNCHANGED <<
        handlerRegistered, handlerHealthy, fdConsecErrors, fdBurstCycles,
        fdInjectedUnread, unreadQueued, pendingZleSig, pendingUserSig,
        userSigLost, healthyEvicted, stdinStarved, lastStep
       >>

\* `editor.rs:202-208` + `fd_watch.rs:204-207`: ready `Fd::STDIN` preempts `fd_injected_unread`
\* and clears `fd_burst_cycles`.
ReadStdinPreempts ==
    /\ stdinReady
    /\ stdinReady' = FALSE
    /\ fdBurstCycles' = 0
    /\ lastStep' = "ReadStdin"
    /\ UNCHANGED <<
        handlerRegistered, handlerHealthy, fdConsecErrors, fdInjectedUnread,
        unreadQueued, pendingZleSig, pendingUserSig, userSigLost,
        healthyEvicted, stdinStarved
       >>

\* Drain `zle -U` keys injected by a `zle -F` handler (`editor.rs:202-208`).
\* Only allowed while `~stdinReady`, unless mutant `FdStarveStdin` bypasses `defer_fd_unread`.
ConsumeFdInjectedUnread ==
    /\ unreadQueued
    /\ fdInjectedUnread
    /\ (~stdinReady \/ FdStarveStdin)
    /\ unreadQueued' = FALSE
    /\ fdInjectedUnread' = FALSE
    /\ stdinStarved' = (stdinStarved \/ stdinReady)
    /\ lastStep' = "ConsumeUnread"
    /\ UNCHANGED <<
        handlerRegistered, handlerHealthy, fdConsecErrors, fdBurstCycles,
        stdinReady, pendingZleSig, pendingUserSig, userSigLost, healthyEvicted
       >>

\* Pending signals arrive: ZLE-managed (`SIGINT`/`SIGWINCH`) and/or user-trapped (`SIGUSR1`).
InjectSignals(zleSig, userSig) ==
    /\ zleSig \in BOOLEAN
    /\ userSig \in BOOLEAN
    /\ (zleSig \/ userSig)
    /\ (~pendingZleSig \/ ~pendingUserSig)
    /\ pendingZleSig' = (pendingZleSig \/ zleSig)
    /\ pendingUserSig' = (pendingUserSig \/ userSig)
    /\ UNCHANGED <<
        handlerRegistered, handlerHealthy, fdConsecErrors, fdBurstCycles,
        fdInjectedUnread, unreadQueued, stdinReady, userSigLost,
        healthyEvicted, stdinStarved, lastStep
       >>

\* `take_pending_signals_masked(ZLE_SIGNAL_MASK)` (`editor.rs:189-191`, `fd_watch.rs:80-82`):
\* consumes only `SIGINT`/`SIGWINCH` and preserves non-ZLE user-trapped signals.
PollMaskedSignals ==
    /\ (pendingZleSig \/ pendingUserSig)
    /\ pendingZleSig' = FALSE
    /\ pendingUserSig' = pendingUserSig
    /\ lastStep' = "SignalPoll"
    /\ UNCHANGED <<
        handlerRegistered, handlerHealthy, fdConsecErrors, fdBurstCycles,
        fdInjectedUnread, unreadQueued, stdinReady, userSigLost,
        healthyEvicted, stdinStarved
       >>

Next ==
    \/ \E inj \in BOOLEAN : PollFdHealthyStillReadable(inj)
    \/ PollFdHealthyDrained
    \/ PollFdFailing
    \/ ThrottledBackoffTimeout
    \/ StdinArrives
    \/ ReadStdinPreempts
    \/ ConsumeFdInjectedUnread
    \/ \E z \in BOOLEAN, u \in BOOLEAN : InjectSignals(z, u)
    \/ PollMaskedSignals

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ handlerRegistered \in BOOLEAN
    /\ handlerHealthy \in BOOLEAN
    /\ fdConsecErrors \in 0..(MaxErrors + 1)
    /\ fdBurstCycles \in 0..MaxBurst
    /\ fdInjectedUnread \in BOOLEAN
    /\ unreadQueued \in BOOLEAN
    /\ stdinReady \in BOOLEAN
    /\ pendingZleSig \in BOOLEAN
    /\ pendingUserSig \in BOOLEAN
    /\ userSigLost \in BOOLEAN
    /\ healthyEvicted \in BOOLEAN
    /\ stdinStarved \in BOOLEAN
    /\ lastStep \in {"Init", "FdHandled", "FdThrottledBackoff", "ReadStdin", "ConsumeUnread", "SignalPoll"}

HealthyHandlerNeverEvicted ==
    ~healthyEvicted

FailingHandlerBoundedEviction ==
    (handlerRegistered /\ ~handlerHealthy) => (fdConsecErrors < MaxErrors)

StdinPreemptsFdBurst ==
    /\ ~stdinStarved
    /\ fdBurstCycles <= MaxBurst

UserTrappedSignalsPreserved ==
    ~userSigLost
====
