---- MODULE JitCodeArenaLifecycle ----
EXTENDS Naturals

\* Bounded model of `CodeArena` + `SharedJitRuntime` W^X and active-frame safety
\* invariants for the zero-new-Mutex production JIT plan.
\*
\* Each chunk separates an immutable entry-stub page (written once in `InitStubRW`,
\* sealed permanently in `SealedRX`) from a tail code page (temporarily flipped to
\* `PatchingTailRW` only when no frame is executing inside the chunk). Chunks are
\* held by `Arc<CodeChunk>` on active stack frames so `BeginFlush` drops cache
\* references (`hasRef = FALSE`) and `UnmapChunk` runs only once `activeFrames = 0`.

CONSTANTS
    MaxChunks,
    ChunkSize,
    MaxBudget,
    MaxFrames,
    AllowWXOverlap,
    UnmapActiveFrame

VARIABLES
    state,
    stubPageWritable,
    stubSealed,
    tailPageWritable,
    executable,
    activeFrames,
    usedSlots,
    hasRef,
    mappedBytes

vars == <<
    state,
    stubPageWritable,
    stubSealed,
    tailPageWritable,
    executable,
    activeFrames,
    usedSlots,
    hasRef,
    mappedBytes
>>

Chunks == 1..MaxChunks
States == {"Unallocated", "InitStubRW", "SealedRX", "PatchingTailRW", "Flushing", "Unmapped"}

Init ==
    /\ state = [c \in Chunks |-> "Unallocated"]
    /\ stubPageWritable = [c \in Chunks |-> FALSE]
    /\ stubSealed = [c \in Chunks |-> FALSE]
    /\ tailPageWritable = [c \in Chunks |-> FALSE]
    /\ executable = [c \in Chunks |-> FALSE]
    /\ activeFrames = [c \in Chunks |-> 0]
    /\ usedSlots = [c \in Chunks |-> 0]
    /\ hasRef = [c \in Chunks |-> FALSE]
    /\ mappedBytes = 0

\* Allocate a fresh or previously unmapped chunk within the mapped-byte budget.
AllocChunk(c) ==
    /\ state[c] \in {"Unallocated", "Unmapped"}
    /\ mappedBytes + ChunkSize <= MaxBudget
    /\ state' = [state EXCEPT ![c] = "InitStubRW"]
    /\ stubPageWritable' = [stubPageWritable EXCEPT ![c] = TRUE]
    /\ stubSealed' = [stubSealed EXCEPT ![c] = FALSE]
    /\ tailPageWritable' = [tailPageWritable EXCEPT ![c] = FALSE]
    /\ executable' = [executable EXCEPT ![c] = FALSE]
    /\ usedSlots' = [usedSlots EXCEPT ![c] = 0]
    /\ hasRef' = [hasRef EXCEPT ![c] = TRUE]
    /\ mappedBytes' = mappedBytes + ChunkSize
    /\ UNCHANGED activeFrames

\* Seal the entry-stub page permanently (RW -> RX).
SealStubPage(c) ==
    /\ state[c] = "InitStubRW"
    /\ state' = [state EXCEPT ![c] = "SealedRX"]
    /\ stubPageWritable' = [stubPageWritable EXCEPT ![c] = FALSE]
    /\ stubSealed' = [stubSealed EXCEPT ![c] = TRUE]
    /\ executable' = [executable EXCEPT ![c] = TRUE]
    /\ UNCHANGED <<tailPageWritable, activeFrames, usedSlots, hasRef, mappedBytes>>

\* Single-threaded VM begins patching a free slot on the tail page.
\* Must drop execute permission unless the `AllowWXOverlap` mutant is enabled.
BeginPatchTail(c) ==
    /\ state[c] = "SealedRX"
    /\ usedSlots[c] < ChunkSize
    /\ activeFrames[c] = 0
    /\ state' = [state EXCEPT ![c] = "PatchingTailRW"]
    /\ tailPageWritable' = [tailPageWritable EXCEPT ![c] = TRUE]
    /\ IF AllowWXOverlap THEN
           UNCHANGED executable
       ELSE
           executable' = [executable EXCEPT ![c] = FALSE]
    /\ UNCHANGED <<stubPageWritable, stubSealed, activeFrames, usedSlots, hasRef, mappedBytes>>

\* Finish patching the tail page, publish the new slot, and restore RX.
FinishPatchTail(c) ==
    /\ state[c] = "PatchingTailRW"
    /\ state' = [state EXCEPT ![c] = "SealedRX"]
    /\ tailPageWritable' = [tailPageWritable EXCEPT ![c] = FALSE]
    /\ executable' = [executable EXCEPT ![c] = TRUE]
    /\ usedSlots' = [usedSlots EXCEPT ![c] = usedSlots[c] + 1]
    /\ UNCHANGED <<stubPageWritable, stubSealed, activeFrames, hasRef, mappedBytes>>

\* Enter a compiled frame holding an `Arc<CodeChunk>` reference.
EnterFrame(c) ==
    /\ state[c] = "SealedRX"
    /\ usedSlots[c] > 0
    /\ activeFrames[c] < MaxFrames
    /\ activeFrames' = [activeFrames EXCEPT ![c] = activeFrames[c] + 1]
    /\ UNCHANGED <<state, stubPageWritable, stubSealed, tailPageWritable, executable, usedSlots, hasRef, mappedBytes>>

\* Return/unwind from a compiled frame, releasing its `Arc<CodeChunk>` reference.
ExitFrame(c) ==
    /\ activeFrames[c] > 0
    /\ activeFrames' = [activeFrames EXCEPT ![c] = activeFrames[c] - 1]
    /\ UNCHANGED <<state, stubPageWritable, stubSealed, tailPageWritable, executable, usedSlots, hasRef, mappedBytes>>

\* Drop the live cache/slot reference to initiate deferred reclamation.
BeginFlush(c) ==
    /\ state[c] = "SealedRX"
    /\ state' = [state EXCEPT ![c] = "Flushing"]
    /\ hasRef' = [hasRef EXCEPT ![c] = FALSE]
    /\ UNCHANGED <<stubPageWritable, stubSealed, tailPageWritable, executable, activeFrames, usedSlots, mappedBytes>>

\* Unmap a flushing chunk once no frame executes inside it (unless `UnmapActiveFrame`).
UnmapChunk(c) ==
    /\ state[c] = "Flushing"
    /\ (activeFrames[c] = 0 \/ UnmapActiveFrame)
    /\ state' = [state EXCEPT ![c] = "Unmapped"]
    /\ executable' = [executable EXCEPT ![c] = FALSE]
    /\ tailPageWritable' = [tailPageWritable EXCEPT ![c] = FALSE]
    /\ stubPageWritable' = [stubPageWritable EXCEPT ![c] = FALSE]
    /\ stubSealed' = [stubSealed EXCEPT ![c] = FALSE]
    /\ usedSlots' = [usedSlots EXCEPT ![c] = 0]
    /\ mappedBytes' = mappedBytes - ChunkSize
    /\ UNCHANGED <<activeFrames, hasRef>>

Next ==
    \E c \in Chunks :
        \/ AllocChunk(c)
        \/ SealStubPage(c)
        \/ BeginPatchTail(c)
        \/ FinishPatchTail(c)
        \/ EnterFrame(c)
        \/ ExitFrame(c)
        \/ BeginFlush(c)
        \/ UnmapChunk(c)

Spec == Init /\ [][Next]_vars

TypeOK ==
    /\ state \in [Chunks -> States]
    /\ stubPageWritable \in [Chunks -> BOOLEAN]
    /\ stubSealed \in [Chunks -> BOOLEAN]
    /\ tailPageWritable \in [Chunks -> BOOLEAN]
    /\ executable \in [Chunks -> BOOLEAN]
    /\ activeFrames \in [Chunks -> 0..MaxFrames]
    /\ usedSlots \in [Chunks -> 0..ChunkSize]
    /\ hasRef \in [Chunks -> BOOLEAN]
    /\ mappedBytes \in 0..MaxBudget

StrictWX ==
    \A c \in Chunks :
        ~(tailPageWritable[c] /\ executable[c])
        /\ ~(stubPageWritable[c] /\ executable[c])

StubPageImmutableAfterInit ==
    \A c \in Chunks : stubSealed[c] => ~stubPageWritable[c]

NoUnmapWhileActive ==
    \A c \in Chunks : state[c] = "Unmapped" => activeFrames[c] = 0

BudgetRespected ==
    mappedBytes <= MaxBudget
====
