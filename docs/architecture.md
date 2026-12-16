# Unified Shell (`osh`) architecture: Zsh-first, multi-layer IR, Forge JIT

`osh` is a greenfield Rust shell engineered from first principles to deliver complete Zsh functionality for daily local use while beating C `zsh` by multiples across pure-shell execution, parameter expansion, plugin hooks, and startup latency. Its four-layer compiler pipeline uses `0xtlt/forge` (`forge-ir`, `forge-opt`, `forge-codegen`, `forge-x86_64` / `forge-aarch64`) as the Tier-2 native JIT backend behind a clean `JitBackend` trait, while keeping the semantic HIR and `SemanticsPolicy` dialect-neutral so POSIX `sh` (`emulate -L sh`), Bash, and Fish frontends plug in without touching the optimizer, VM, or JIT.

For exact Rust types across all four IR layers, read [ir-spec.md](ir-spec.md). For the Zsh-first phased buildout and performance gates, read [roadmap.md](roadmap.md).

## Empirical grounding

### 1. Audit of `MenkeTechnologies/zshrs` (`v0.13.88`, commit `bb2311bb6`)

- **Monolithic build and stack bloat.** 1,041 `.rs` files (1,107,991 LOC total; 754,130 LOC in root `src/`), 7.28 GB rustc LTO RSS, 38.8 MB binary, and `-Wl,-stack_size,0x10000000` (256 MB macOS stack hack). Top files exceed 21k to 35k LOC (`subst.rs`, `builtin.rs`, `fusevm_bridge.rs`, `params.rs`, `compile_zsh.rs`).
- **Stringly-typed words and PUA tokens.** `ZshSimple::words` stores raw `Vec<String>` containing Unicode Private Use Area markers (`U+E184..U+E1A2`) ported from C Zsh metafied bytes, forcing secondary re-parsing in `compile_zsh.rs` and runtime fallback to `BUILTIN_EXPAND_TEXT`.
- **Generic stack VM bottleneck.** `compile_zsh.rs` emits `Op::CallBuiltin` at 329 sites across 342 builtin IDs (201 custom) with 20+ `thread_local!` carrier cells. Dynamic stack arity prevents Cranelift register-native lowering, blocking JIT on basic loops.
- **Global mutable state and unsafe sprawl.** 2,184 `unsafe` occurrences, 1,674 `static` items, 162 `thread_local!` blocks, crate-wide `#![allow(clippy::all)]`, manual 30-table `SubshellSnapshot`, and a `FORK_SERIAL` mutex plus `SignalGuardedAlloc` caused by multi-threaded `multios` and daemon threads.

### 2. Local A/B baseline (`zsh 5.9.2` vs `zshrs 0.13.88`) and Forge JIT prototype measurements

All numbers below were measured on the target 16-core Linux x86-64 host (`rust-forge` v0.2.1, Rust 1.100.1). The throwaway Forge in-process JIT prototype lives at `scratch/forge-jit-proto/` and links `forge-ir`, `forge-opt`, `forge-codegen`, and `forge-x86_64` directly (`0xtlt/forge` v0.2.2, zero LLVM, zero `rustc` dependency).

| Workload | `/usr/bin/zsh 5.9.2` | `zshrs 0.13.88` | Forge JIT prototype (measured) | `osh` release target |
| :--- | ---: | ---: | ---: | :--- |
| Empty startup (`-fc ':'` / `--noop`) | 0.740 to 0.900 ms | 2.94 ms (38.8 MB) | **0.633 ms** (8.9 MB stripped) | <= 0.80 ms (lazy init, zero JIT/ZLE pages touched) |
| External spawn (50x `/bin/true`) | 26.97 ms (`clone`) | 22.74 ms (`clone3`) | not measured in proto | <= 21.0 ms (`posix_spawn` / `vfork` + `PATH` cache) |
| 10,000x arith loop (`(( i += 1 ))`) | 3.50 ms (`3,500 us`) | 14.51 ms (no JIT) | **compile 170 us (`O0+fast`) / 214 us (`O2`), exec 2.25 us** (with volatile signal poll) | <= 0.40 ms cold / <= 0.05 ms warm (>8x faster than C `zsh`) |
| 5,000x param trim (`${s#foo}/${x%_baz}`) | 5.59 ms (`5,590 us`) | 48.16 ms | **compile 177 us (`O2`), exec 5.71 us** (JIT calling `extern "C"` Rust trim helper) | <= 1.00 ms cold / <= 0.25 ms warm (>5x faster than C `zsh`) |
| 200x highlight lookup (`_zsh_highlight_main__type`) | 9.47 ms | 24.64 ms | not measured in proto | <= 3.00 ms (>3x faster than C `zsh`) |
| Local `~/.zshrc` (`-ic 'exit'`) | 108.9 ms cold / 298.8 ms no-TTY | 822.2 ms cold / 251.3 ms warm | not measured in proto | <= 75 ms cold / <= 60 ms warm |

**Prototype verification boundaries.** The Forge prototype proved three load-bearing facts: (1) linking `forge-ir` + `forge-opt` + `forge-codegen` + `forge-x86_64` produces an 8.9 MB stripped binary whose `--noop` startup (0.633 ms) beats `/usr/bin/zsh -fc ':'` (0.740 ms) via OS demand paging; (2) Forge compiles a real loop with volatile safepoint checks to 63 bytes of x86-64 machine code in ~170 to 214 microseconds; and (3) a 70-line `mmap` RW-to-RX `JitSlab` resolves `X86GotPcRel32` and `X86CallPc32` relocations to host `extern "C"` Rust runtime functions cleanly. The prototype did not yet measure full Zsh parsing, dynamic scope lookups, deoptimization frame reconstruction, or AArch64 (`forge-aarch64`).

## Four-layer IR and multi-tier execution pipeline

Shell code has two opposite latency regimes. One-shot commands and startup scripts need sub-millisecond parse and execution with minimal memory pages touched. Hot loops, prompt hooks, completion functions, and syntax-highlighting widgets run hundreds to tens of thousands of times and benefit massively from SSA optimization and native code generation. `osh` separates these concerns into four explicit IR and execution layers.

```mermaid
flowchart TD
    Src["Source Bytes (Zsh primary; POSIX/Bash/Fish via DialectFrontend)"] --> Driver["Command-Unit Driver"]
    State["ShellState (scopes, policy, aliases, functions, traps, jobs, ZLE)"] -. "project SyntaxView" .-> Driver
    Driver --> L0["Layer 0: DialectFrontend (osh-parse-zsh; future bash/fish)"]
    L0 <--> HD["Parser-local HereDocQueue"]
    L0 --> L1["Layer 1: Shell HIR (osh-hir: arena-backed typed semantic IR)"]
    L1 --> L2["Layer 2: Shell MIR (osh-mir: SSA CFG + 6 shell opt passes)"]
    L2 --> BC["Layer 3A: Tier-1 Register Bytecode VM (osh-vm)"]
    L2 -- "hot loop OSR (>=64) or hot fn (>=16)" --> JIT["Layer 3B: Tier-2 Forge JIT (osh-jit-forge)"]
    JIT --> FIR["forge-ir -> forge-opt -> forge-x86_64 / forge-aarch64"]
    FIR --> Slab["JitSlab (mmap RW->RX + GOT/call veneers)"]
    Slab -- "DeoptReason (signal / epoch / type change)" --> BC
    Slab -- "extern C leaf helpers" --> RT["Runtime leaf ops (trim, assoc, param flags, call)"]
    BC <--> State
    RT <--> State
    BC --> Sys["osh-sys::OsWorld (UnixWorld | MockWorld)"]
    Sys --> OS["OS Kernel (posix_spawn, single-threaded fork, pipes, self-pipe signals)"]
```

### Why four layers are necessary and sufficient

1. **Layer 1 (`osh-hir`, Arena Semantic Tree):** Preserves exact shell structure (`WordExpr`, `ParamExpand`, Zsh flags and modifiers, `Redir`, `TryAlways`, `Multios`, source `Span`s) with zero PUA markers. It serves diagnostics, `typeset -f` / `functions` introspection, `xtrace`, and dialect neutrality (`emulate -L sh` plus future Bash/Fish frontends).
2. **Layer 2 (`osh-mir`, Typed SSA Shell Optimizer IR):** Lowers HIR into basic blocks with block parameters, directly matching `forge-ir`'s SSA form. Six shell-specific passes run here before either execution tier:
   - **Static local slot promotion:** Promotes statically named `local`/`typeset` variables and loop counters to dense `LocalSlot(u16)` indices, eliminating `HashMap` allocation on function entry and exit.
   - **Literal and pattern specialization:** Folds constant `${s#foo}`, `${x%_baz}`, `${s//a/b}`, and literal `case` arms into `CompiledPattern::Literal` / jump-table / length-bucketed dispatch.
   - **Scalar/integer specialization and epoch LICM:** Hoists `scope_epoch` and type checks (`Integer`/`Scalar`) to loop preheaders so loop counters live in unboxed `i64`/`f64` SSA values.
   - **Pure command-substitution elision:** Uses `EffectSummary::pure_inprocess` to turn side-effect-free `$(...)` into zero-fork in-process CoW capture.
   - **Zsh fast-path word elision:** When `SH_WORD_SPLIT` and `GLOB_SUBST` are off (Zsh defaults), lowers non-globbing words directly to `SmallBytes` / `ArcSlice` operations, bypassing the general `Segment`/`WordFragment` pipeline.
   - **Builtin and command devirtualization:** Binds constant builtins (`:`, `true`, `false`, `print`, `typeset`, `local`, `return`, `emulate`, `[[`) to typed `BuiltinId` instructions at compile time.
3. **Layer 3A (`osh-vm`, Tier-1 Register Bytecode VM):** Single linear pass from Shell MIR into compact register bytecode with a contiguous reusable register window, heap `CallFrame`s, and a static PC-range `UnwindTable`. Handles 100% of Zsh semantics (cold commands, dynamic `eval`, deopt fallback) with zero JIT pages touched during cold startup.
4. **Layer 3B (`osh-jit-forge`, Tier-2 Native JIT via `0xtlt/forge`):** Triggered lazily on hot loop backedges (OSR threshold 64) or hot functions (call threshold 16). Lowers hot Shell MIR regions into `forge_ir::Module`, runs `forge_opt::optimize_module` (`O0+fast` for fast OSR or `O2` for hot functions), compiles via `forge-x86_64` or `forge-aarch64` into `CompiledFunction`, and loads into an in-process `JitSlab`. Complex shell operations call thin `extern "C"` leaf helpers via patched slab veneers. Any signal arrival, `scope_epoch` invalidation, integer overflow to float, or unexpected variable type returns an explicit `DeoptReason` that materializes live SSA values back into Tier-1 `osh-vm` registers at the exact `Safepoint`.

### Zsh runtime completeness and daily-use boundary

- **Zero-copy `SmallBytes` (`24 bytes`):** Stores strings up to 22 bytes inline with zero heap allocation and spills longer strings to `ArcSlice { arc: Arc<[u8]>, start: u32, len: u32 }`. Prefix/suffix trimming (`${s#foo}`, `${x%_baz}`) and Zsh array/string slicing (`${s[2,5]}`) on heap strings adjust `start` and `len` with zero allocation and zero `memcpy`. Supports embedded NUL bytes (`NulPolicy::Allow`).
- **Lazy initialization for sub-ms startup:** Builtin lookup tables live in static `.rodata` (`phf` or sorted binary-search slices). Special Zsh parameters (`$commands`, `$functions`, `$builtins`, `$aliases`, `$options`, `$widgets`, `$parameters`, `$EPOCHREALTIME`) materialize lazily on first read. `osh-zle` and `osh-comp` initialize only when `interactive == true`.
- **Single-threaded core, fork safety, and `multios`:** Zero background threads exist in the shell process. External simple commands take the `posix_spawn` / `vfork` fast path with pre-validated `NulFreeBytes` and a `PATH` lookup cache. Subshells, pipelines, and Zsh `multios` (`tee`/`cat` relays) use deadlock-free single-threaded `fork()`. The sole `static` item in the workspace is the async-signal-safe `AtomicU64` bitmask and self-pipe FD in `osh-sys`.
- **Interactive ZLE and standard modules:** `osh-zle` exposes Zsh's real widget contract (`zle -N`, `bindkey`, `BUFFER`, `LBUFFER`, `RBUFFER`, `CURSOR`, `region_highlight`, `zle-line-init`, `zle-line-pre-redraw`, `zle-keymap-select`) and `osh-comp` exposes `compdef`, `compadd`, `compset`, `zstyle`, `$compstate`, `$words`, and `$CURRENT` so real local `~/.zshrc` plugins (`p10k`, `starship`, `atuin`, `zsh-syntax-highlighting`, `zsh-autosuggestions`, `fzf-tab`) run natively. Core `zmodload` modules (`zsh/parameter`, `zsh/zle`, `zsh/datetime`, `zsh/stat`, `zsh/system`, `zsh/regex`, `zsh/mathfunc`, `zsh/terminfo`, `zsh/zutil`, `zsh/computil`) ship as lazy built-in Rust modules.

## Workspace layout and acyclic dependency DAG

Every crate except `osh-sys` and `osh-jit-forge` enforces `#![forbid(unsafe_code)]`. `osh-sys` encapsulates POSIX syscalls and the self-pipe signal handler. `osh-jit-forge` encapsulates the `mmap` RW-to-RX `JitSlab` loader and `extern "C"` function entry trampolines. Source files target under 500 LOC and cap at 750 LOC excluding imports and pure data definitions.

```text
osh/
├── Cargo.toml                 # Workspace manifest, shared lints, pinned 0xtlt/forge git SHA
└── crates/
    ├── osh-core/              # SmallBytes (inline + ArcSlice), Symbol, Interner, NulFreeBytes, Fd, Span, DialectId, SemanticsPolicy
    ├── osh-sys/               # Unsafe boundary #1: OsWorld, UnixWorld, MockWorld, SignalBridge
    ├── osh-hir/               # Layer 1: Arena-backed HirUnit, WordExpr, ParamExpand, Redir, verifier
    ├── osh-pattern/           # CompiledPattern fast paths, Zsh EXTENDED_GLOB + qualifiers, POSIX/Bash glob, regex
    ├── osh-mir/               # Layer 2: SSA Shell MIR, EffectSummary, 6 shell optimization passes, MIR verifier
    ├── osh-state/             # Value, ScopeStack (dense slots + scope_epoch), FuncTable, AliasTable, TrapTable, ShellState
    ├── osh-jit-forge/         # Unsafe boundary #2: JitBackend trait impl over forge-ir + forge-opt + forge-x86_64/aarch64 + JitSlab
    ├── osh-vm/                # Layer 3A: Register bytecode compiler + VM, UnwindTable, OSR/call counters, JitBackend hook, expander
    ├── osh-frontend/          # DialectFrontend trait, SourceCursor, SyntaxView, AliasExpander, HereDocQueue
    ├── osh-parse-zsh/         # Layer 0 (primary): Zsh + POSIX/ksh emulation lexer, parser, HIR lowerer
    ├── osh-builtins/          # Zsh builtins + lazy standard zmodload modules + POSIX/emulate builtins over EvalHost
    ├── osh-zle/               # Interactive ZLE line editor, widgets, keymaps, region_highlight (lazy on -i)
    ├── osh-comp/              # Zsh completion engine (compdef, compadd, compset, zstyle) (lazy on -i)
    └── osh/                   # Thin CLI binary and embeddable Shell composition root
```

Future dialects (`osh-parse-bash`, `osh-parse-fish`) add only parallel Layer 0 crates depending on `osh-frontend` and `osh-hir`, requiring zero edits to `osh-mir`, `osh-vm`, or `osh-jit-forge`.

```mermaid
flowchart BT
    core["osh-core"]
    sys["osh-sys (unsafe #1)"] --> core
    hir["osh-hir"] --> core
    pat["osh-pattern"] --> core
    pat --> hir
    pat --> sys
    mir["osh-mir"] --> core
    mir --> hir
    mir --> pat
    state["osh-state"] --> core
    state --> hir
    fe["osh-frontend"] --> core
    fe --> hir

    pzsh["osh-parse-zsh"] --> fe

    jit["osh-jit-forge (unsafe #2)"] --> core
    jit --> mir
    jit --> state

    vm["osh-vm"] --> core
    vm --> hir
    vm --> mir
    vm --> pat
    vm --> state
    vm --> sys

    bi["osh-builtins"] --> core
    bi --> hir
    bi --> state
    bi --> vm
    bi --> sys

    zle["osh-zle"] --> core
    zle --> state
    zle --> vm
    zle --> sys

    comp["osh-comp"] --> core
    comp --> state
    comp --> pat
    comp --> zle

    bin["osh (CLI + composition root)"] --> vm
    bin --> jit
    bin --> bi
    bin --> pzsh
    bin --> zle
    bin --> comp
    bin --> sys
```

### Cycle-breaking seams

1. **VM calling JIT (`osh-vm` to `osh-jit-forge`):** `osh-vm` defines `JitBackend` and calls it via `&mut dyn JitBackend`. `osh-jit-forge` implements `JitBackend`, and `osh` injects it at startup (allowing `--no-jit` or unit tests without JIT).
2. **Builtins calling frontends and VM (`eval`, `source`, `autoload`):** `osh-vm` defines `EvalHost` and `BuiltinDispatcher`. `osh-builtins` depends on those traits rather than `osh-parse-zsh`.
3. **Runtime state affecting lexing (aliases, `setopt`):** Frontends receive a read-only `SyntaxView<'_>` between top-level commands instead of importing `osh-state`.

## Functional Requirements to Design Parameters (FR to DP) matrix

| ID | Functional Requirement | Design Parameter |
| :--- | :--- | :--- |
| FR1 | Binary-safe, zero-copy strings, interned symbols, and PUA-free semantic IR | DP1: `osh-core` (`SmallBytes`/`ArcSlice`, `Symbol`) + `osh-hir` arena |
| FR2 | Fast `posix_spawn`, deadlock-free single-threaded `fork`/`multios`, safe signals, fast tests | DP2: `osh-sys` (`OsWorld`, `UnixWorld`, `MockWorld`, self-pipe `SignalBridge`) |
| FR3 | Precompiled literal trim fast paths and full Zsh extended glob + qualifiers | DP3: `osh-pattern` (`CompiledPattern` + `FsOps` globbing) |
| FR4 | Shell-specific SSA optimization (local slot promotion, epoch LICM, pure subshell elision) | DP4: `osh-mir` (SSA CFG + `EffectSummary` + 6 shell passes) |
| FR5 | Instantiable Zsh/multi-dialect state with dense O(1) variable slots and `scope_epoch` | DP5: `osh-state` (`Value`, `ScopeStack`, `FuncTable`, lazy special params) |
| FR6 | Tier-2 native machine code generation with sub-ms compile and zero LLVM bloat | DP6: `osh-jit-forge` (`forge-ir` + `forge-opt` + `forge-x86_64`/`aarch64` + `JitSlab`) |
| FR7 | Full Zsh syntax + parse-time aliases/options + future multi-shell extensibility | DP7: `osh-frontend` (`SyntaxView`, `HereDocQueue`) + `osh-parse-zsh` |
| FR8 | Stack-safe Tier-1 execution, OSR/deopt handoff, builtins, `zmodload`, and lazy ZLE/compsys | DP8: `osh-vm` + `osh-builtins` + `osh-zle` + `osh-comp` + `osh` composition root |

| FR \ DP | DP1 | DP2 | DP3 | DP4 | DP5 | DP6 | DP7 | DP8 |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **FR1** | **X** | | | | | | | |
| **FR2** | X | **X** | | | | | | |
| **FR3** | X | X | **X** | | | | | |
| **FR4** | X | | X | **X** | | | | |
| **FR5** | X | | | | **X** | | | |
| **FR6** | X | | | X | X | **X** | | |
| **FR7** | X | | | | | | **X** | |
| **FR8** | X | X | X | X | X | X | X | **X** |

Every non-zero entry lies on or below the main diagonal. The matrix is strictly lower-triangular (decoupled).

## Rejected alternatives

- **Cranelift or LLVM as the Tier-2 backend:** LLVM links >50 MB of C++ libraries and takes tens of milliseconds per JIT compile, violating our sub-ms cold startup and low-latency OSR goals. Cranelift works, but `0xtlt/forge` is pure Rust, compiles cleanly in 14 seconds under `rust-forge`, adds only ~8.9 MB total stripped binary size with 0.633 ms `--noop` startup, includes aggressive scalar/loop passes (`forge-opt`), and compiles hot shell loops in ~170 to 214 microseconds. Wrapping Forge behind `JitBackend` isolates us from `0xtlt/forge` v0.2.x API churn while keeping Cranelift as a trivial drop-in fallback if needed.
- **Skipping `osh-mir` and lowering HIR directly to `forge-ir`:** `forge-ir` is a low-level machine-scalar SSA IR with no knowledge of `scope_epoch`, Zsh `SH_WORD_SPLIT`, local slot promotion, `CompiledPattern`, or pure `$(...)` elision. Without `osh-mir`, Tier-1 `osh-vm` and Tier-2 `osh-jit-forge` would duplicate shell optimizations and leak Zsh semantics into codegen.
- **Bytecode-only VM without Tier-2 native JIT:** A register bytecode VM can match or slightly beat C `zsh` on tight loops, but cannot achieve 10x+ speedups on hot numeric loops, string-processing loops, or 200x syntax-highlighting hook loops where hardware register allocation and native branch/compare codegen dominate.
- **Multi-threaded shell core or C Zsh porting:** Porting C Zsh line-by-line (as `zshrs` did) locks in global mutable state, PUA byte metafication, and `FORK_SERIAL` races. Designing cleanly in Rust from first principles avoids all of them.
