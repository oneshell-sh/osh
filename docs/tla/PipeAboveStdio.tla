---- MODULE PipeAboveStdio ----
EXTENDS Integers, FiniteSets

\* Bounded model of `pipe_above_stdio` (`crates/osh-vm/src/vm/exec.rs:75-95`):
\* allocates a pipe via `pipe_cloexec`, lifts any descriptor `<= 2` above stdio via
\* `dup_high_cloexec(..., Fd(3))` + `close_fd`, and rolls back both descriptors on error.

CONSTANTS
    AllowStdioFd,
    LeakReadFdOnDupError

VARIABLES
    initOpen,
    openFds,
    phase,
    rFd,
    wFd

vars == <<initOpen, openFds, phase, rFd, wFd>>

Fds == 0..5

HasFree(S, minFd) ==
    \E f \in Fds : f >= minFd /\ f \notin S

LowestFree(S, minFd) ==
    CHOOSE f \in Fds :
        /\ f >= minFd
        /\ f \notin S
        /\ \A g \in Fds : (g >= minFd /\ g \notin S) => f <= g

Init ==
    /\ initOpen \in SUBSET Fds
    /\ openFds = initOpen
    /\ phase = "Init"
    /\ rFd = -1
    /\ wFd = -1

\* `world.pipe_cloexec()` succeeds, allocating the two lowest free descriptors.
PipeCloexecOk ==
    /\ phase = "Init"
    /\ HasFree(openFds, 0)
    /\ LET r == LowestFree(openFds, 0)
           afterR == openFds \union {r}
       IN
       /\ HasFree(afterR, 0)
       /\ LET w == LowestFree(afterR, 0) IN
          /\ openFds' = afterR \union {w}
          /\ rFd' = r
          /\ wFd' = w
          /\ phase' = "PipeCreated"
    /\ UNCHANGED initOpen

\* `world.pipe_cloexec()` fails (e.g. EMFILE).
PipeCloexecErr ==
    /\ phase = "Init"
    /\ phase' = "Error"
    /\ UNCHANGED <<initOpen, openFds, rFd, wFd>>

\* `lift(world, r)` takes the fast path (`r > 2`), or mutant skips lifting `r <= 2`.
LiftReadSkip ==
    /\ phase = "PipeCreated"
    /\ (rFd > 2 \/ AllowStdioFd)
    /\ phase' = "ReadLifted"
    /\ UNCHANGED <<initOpen, openFds, rFd, wFd>>

\* `lift(world, r)` duplicates `r <= 2` to `hi >= 3` and closes original `r`.
LiftReadDupOk ==
    /\ phase = "PipeCreated"
    /\ rFd <= 2
    /\ ~AllowStdioFd
    /\ HasFree(openFds, 3)
    /\ LET hi == LowestFree(openFds, 3) IN
       /\ openFds' = (openFds \union {hi}) \ {rFd}
       /\ rFd' = hi
       /\ phase' = "ReadLifted"
    /\ UNCHANGED <<initOpen, wFd>>

\* `lift(world, r)` fails (`dup_high_cloexec` error); `.inspect_err` closes `r` and `w`.
LiftReadDupErr ==
    /\ phase = "PipeCreated"
    /\ rFd <= 2
    /\ ~AllowStdioFd
    /\ openFds' = openFds \ {rFd, wFd}
    /\ rFd' = -1
    /\ wFd' = -1
    /\ phase' = "Error"
    /\ UNCHANGED initOpen

\* `lift(world, w)` takes the fast path (`w > 2`), or mutant skips lifting `w <= 2`.
LiftWriteSkip ==
    /\ phase = "ReadLifted"
    /\ (wFd > 2 \/ AllowStdioFd)
    /\ phase' = "Done"
    /\ UNCHANGED <<initOpen, openFds, rFd, wFd>>

\* `lift(world, w)` duplicates `w <= 2` to `hi >= 3` and closes original `w`.
LiftWriteDupOk ==
    /\ phase = "ReadLifted"
    /\ wFd <= 2
    /\ ~AllowStdioFd
    /\ HasFree(openFds, 3)
    /\ LET hi == LowestFree(openFds, 3) IN
       /\ openFds' = (openFds \union {hi}) \ {wFd}
       /\ wFd' = hi
       /\ phase' = "Done"
    /\ UNCHANGED <<initOpen, rFd>>

\* `lift(world, w)` fails (`dup_high_cloexec` error); `.inspect_err` closes `r2` and `w`.
LiftWriteDupErr ==
    /\ phase = "ReadLifted"
    /\ wFd <= 2
    /\ ~AllowStdioFd
    /\ IF LeakReadFdOnDupError THEN
           /\ openFds' = openFds \ {wFd}
           /\ wFd' = -1
           /\ UNCHANGED rFd
       ELSE
           /\ openFds' = openFds \ {rFd, wFd}
           /\ rFd' = -1
           /\ wFd' = -1
    /\ phase' = "Error"
    /\ UNCHANGED initOpen

Next ==
    \/ PipeCloexecOk
    \/ PipeCloexecErr
    \/ LiftReadSkip
    \/ LiftReadDupOk
    \/ LiftReadDupErr
    \/ LiftWriteSkip
    \/ LiftWriteDupOk
    \/ LiftWriteDupErr

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ initOpen \subseteq Fds
    /\ openFds \subseteq Fds
    /\ phase \in {"Init", "PipeCreated", "ReadLifted", "Done", "Error"}
    /\ rFd \in Fds \union {-1}
    /\ wFd \in Fds \union {-1}

ReturnedFdsAboveStdioAndDistinct ==
    (phase = "Done") =>
        /\ rFd > 2
        /\ wFd > 2
        /\ rFd /= wFd
        /\ rFd \in openFds
        /\ wFd \in openFds

NoFdLeakOnError ==
    (phase = "Error") => (openFds = initOpen)

OriginalFdsPreserved ==
    initOpen \subseteq openFds
====
