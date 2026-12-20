# Unified Shell (`osh`) architecture

`osh` is a single-threaded Rust shell targeting Zsh 5.9+ as its primary dialect, with Bash 5.3 and POSIX `sh` sharing the same HIR, runtime state, VM, and Forge JIT pipeline. Fish is not supported and has no parser or stub variants.

For exact core data shapes and IR contracts, read [ir-spec.md](ir-spec.md). For historical buildout phases, read [roadmap.md](roadmap.md).

## Workspace layout and acyclic dependency DAG

The workspace contains 11 crates (505 non-test `.rs` files, 194,285 non-test LOC as of PR-10). Every crate except `osh-sys` and `osh-jit` enforces `#![forbid(unsafe_code)]`, and `scripts/check-structure.sh` enforces zero `unsafe` outside those two crates, a 750-line file cap, and zero `.unwrap()` calls in non-test production code.

```text
osh/
├── Cargo.toml             # Workspace manifest, shared lints, pinned 0xtlt/forge rev
└── crates/
    ├── osh-core/          # SmallBytes (24B), Symbol, Interner, NulFreeBytes, Fd, DialectId, ShellOptions (40B), BashQuoter
    ├── osh-sys/           # Unsafe boundary #1: 6-trait OsWorld, SysErrorKind, UnixWorld, MockWorld, SignalBridge, pure-Rust TZif/POSIX TZ, per-session LoadedBuiltins
    ├── osh-hir/           # Arena-backed HirUnit, WordExpr, ParamExpand, Redir, verifier, rkyv lazy archive
    ├── osh-pattern/       # Unified glob compiler + matcher (including (#b)/(#m) captures), FsOps pathname glob, ERE (regex) + PCRE (fancy-regex) facade and RegexCache
    ├── osh-parse/         # Unified Bourne-family parser (shared lexer/grammar/cond/alias/diag + zsh/ and bash/ frontends)
    ├── osh-state/         # CoreState, SessionState (HistFileTracker, lazy Option<Box<ZleState/CompletionState>>), RngState, ScopeStack, shared runtime primitives (cwd, fd_ops, file_test, job_ops, launch_error, diag)
    ├── osh-jit/           # Unsafe boundary #2: HIR->compact SSA OSR analyzer, 6 opt passes, Forge lowering, page-sealed CodeArena, raw-pointer OsrBridge
    ├── osh-vm/            # Tier-1 bytecode compiler + VM, VmScratch, expander, arith/cond/redir, EvalHost & BuiltinDispatcher seams, OSR entry/deopt glue
    ├── osh-builtins/      # Zsh/POSIX/Bash builtins + lazy zmodload modules over EvalHost and osh-state
    ├── osh-zle/           # Interactive ZLE line editor, widgets, keymaps, vi mode, RAII-guarded engine loan (lazy on -i)
    └── osh/               # Thin CLI (main.rs 41L + cli.rs 579L), startup.rs, ShellSession, bc-v1/zwc disk cache, ZleHost
```

```mermaid
flowchart BT
    core["osh-core"]
    sys["osh-sys (unsafe #1)"] --> core
    hir["osh-hir"] --> core
    pat["osh-pattern"] --> core
    pat --> hir
    pat --> sys
    parse["osh-parse"] --> core
    parse --> hir
    state["osh-state"] --> core
    state --> hir
    state --> pat
    state --> sys
    jit["osh-jit (unsafe #2)"] --> core
    jit --> hir
    jit --> pat
    jit --> state
    vm["osh-vm"] --> core
    vm --> sys
    vm --> hir
    vm --> pat
    vm --> state
    vm --> jit
    bi["osh-builtins"] --> core
    bi --> sys
    bi --> hir
    bi --> pat
    bi --> state
    bi --> vm
    zle["osh-zle"] --> core
    zle --> sys
    zle --> state
    bin["osh (session + thin CLI)"] --> core
    bin --> sys
    bin --> hir
    bin --> jit
    bin --> state
    bin --> parse
    bin --> vm
    bin --> bi
    bin --> zle
```

### Boundary choices

- **Dual-tier execution over HIR.** Cold code never builds SSA. Tier 1 (`osh-vm/src/bytecode.rs`) compiles `HirUnit` directly into statement-sized bytecode and interprets words, arithmetic, and conditions over heap `CallFrame`s. Hot loops (backedge count >= 32) and hot functions (call count >= 16) enter `osh-jit`, which analyzes `HirUnit` into a private compact SSA IR, runs 6 shell optimization passes (constant fold, DCE, epoch guard hoisting, dominator fact propagation, GVN, pure LICM), lowers directly to `forge-ir` (`forge-opt` is not linked), and emits native machine code via `forge-x86_64` or `forge-aarch64`.
- **Single pattern and regex owner.** `osh-pattern` owns `regex` and `fancy-regex` exclusively. Neither `osh-vm` nor `osh-builtins` links a regex crate directly. `osh-pattern` supports Zsh `(#b)`/`(#m)` captures natively, `REMATCH_PCRE` runs on `fancy-regex`, and `osh-jit` delegates non-literal globs to `osh-pattern`.
- **Capability-split OS boundary.** `OsWorld` is a blanket supertrait over 6 focused traits (`FdIo`, `ProcessOps`, `SignalOps`, `FsOps`, `TtyOps`, `HostInfo`). `SysError::kind()` exposes `SysErrorKind`, keeping raw OS errno constants inside `osh-sys`.
- **Lifecycle-split shell state.** `ShellState` separates `CoreState` (subshell-CoW variables, options, aliases, functions, traps, `path_table`, `RngState`), `SessionState` (jobs, directory stack, history, `HistFileTracker`, lazy `Option<Box<ZleState>>` and `Option<Box<CompletionState>>`, `RegexCache`, `PcreSpec`), and `VmScratch` (per-VM transient scratch on `ShellVm`).
- **On-disk `rkyv` bytecode cache (`OSHB` v8).** `osh/src/bc_cache.rs` caches file-backed scripts >= 2,048 bytes and 2-hit admitted `eval` batches using `rkyv` 0.8 lazy archives. `osh-vm/build.rs` hashes `osh-core` archived types, `osh-hir`, and `osh-vm/src/bytecode*` into `BYTECODE_SCHEMA_HASH`; `osh/build.rs` hashes `osh-parse/src` and locked `rkyv` version into `OSH_PARSER_SCHEMA_HASH`, isolating parser edits from VM rebuilds.

### `rkyv` cache decision (measured A/B on `~/.zshrc`)

Measured on `target/forge/release/osh` (`12,006,408` bytes, 2 warmups + 15 runs p50):

| Arm | p50 | Notes |
| :--- | ---: | :--- |
| Warm `rkyv` cache (`bc-v1`, 34 files, 2.06 MB) | **89.447 ms** | 11.317 ms faster than no cache |
| No disk cache (`OSH_NO_CACHE=1`) | 100.764 ms | Pure `osh-parse` + Tier-1 compile |
| Cold `rkyv` cache (fresh `XDG_CACHE_HOME`/run) | 110.529 ms | Pays parse + atomic cache write |
| `/usr/bin/zsh -ic exit` | 103.943 ms | Host reference (max 694.297 ms) |

`rkyv` is kept because the warm cache saves >11 ms on real `~/.zshrc` startup and backs `zcompile` `.zwc` bundles required by upstream `A09zwc.ztst`.

### Process-global statics inventory

Zero `thread_local!` items exist in the workspace. The remaining non-test statics are:

- `osh-sys/src/signal.rs`: `PENDING_MASK` (`AtomicU64`) and `WAKE_WRITE_FD` (`AtomicI32`) for the async-signal-safe self-pipe.
- `osh-sys/src/unix/dl.rs`: `STRMATCH_CB` (`AtomicPtr<()>`) and `KEEP_STRMATCH` (C ABI callback required by dynamically loaded Bash `.so` plugins).
- `osh-sys/src/unix/environ.rs`: `extern "C" { static environ }`.
- Monotonic ID counters: `NEXT_FD_GEN`, `NEXT_PROC_SUB_ID` (`osh-state`), `NEXT_CHUNK_ID`, `TEMP_FILE_SEQ` (`osh-vm`).
- Read-only `OnceLock` tables/caches and empty sentinels: `BASH_HIST_EXPANDER`, `TERM_CACHE` (`osh-builtins`), `PROFILES`, `BUILTINS`, `DEFAULTS` (`osh-state`), `EXE` (`osh-vm`), `NO_FLAGS` (`osh-hir`), `EMPTY` (`osh-parse`).

## Memory and concurrency invariants

- **Single-threaded shell core.** No background threads run in the shell process. External commands use `posix_spawn` or `clone(CLONE_VM | CLONE_VFORK)` with a guard-paged spawn stack; pipelines and `multios` fork single-threaded child processes.
- **Page-sealed JIT `CodeArena`.** On Linux, page 0 (shared GOT and helper veneers) is permanently `PROT_READ | PROT_EXEC`, and untouched tail pages start `PROT_NONE`. Each function publish aligns `entry_off` to the OS page boundary, transitions only fresh untouched pages `PROT_NONE -> RW -> RX`, and never remaps a page holding published code back to writable.
- **Raw-pointer `OsrBridge` slots.** `OsrBridge` stores `owned_slots_ptr: *mut SmallBytes` and `owned_slots_len: usize` derived once before crossing into native code so inline `FastSlice` pointers into sibling slots stay sound under both Tree Borrows and Stacked Borrows.
- **Formal verification.** Seven TLA+ specifications (`HistFileSync`, `FgJobControl`, `OsrDeoptBridge`, `ZleFdWatchFairness`, `PipeAboveStdio`, `FdTableLifecycle`, `JitCodeArenaLifecycle`) with 20 negative-control mutants run via `everystate`. All 7 verify live Rust execution traces via zero-cost optional observers or live state projection (`scripts/check-formal.sh --full`).

## Functional requirements to design parameters matrix

| ID | Requirement | Primary crate(s) |
| :--- | :--- | :--- |
| FR1 | Binary-safe zero-copy strings, IDs, unified options | `osh-core` |
| FR2 | Capability-split POSIX syscalls, signals, TZif, mock world | `osh-sys` |
| FR3 | Arena semantic HIR and lazy `rkyv` body archives | `osh-hir` |
| FR4 | Globs with `(#b)`/`(#m)` captures, ERE, PCRE, `RegexCache` | `osh-pattern` |
| FR5 | Zsh, Bash, and POSIX parsing with parse diagnostics | `osh-parse` |
| FR6 | Lifecycle-split state, scopes, `HistFileTracker`, shared runtime ops | `osh-state` |
| FR7 | OSR analysis, compact SSA opt, Forge JIT, page-sealed arena | `osh-jit` |
| FR8 | Tier-1 bytecode VM, word expansion, builtins, `zmodload` | `osh-vm`, `osh-builtins` |
| FR9 | Lazy interactive line editor and RAII widget callbacks | `osh-zle` |
| FR10 | Session composition, `bc-v1`/`.zwc` cache, thin CLI | `osh` |

| FR \ DP | core | sys | hir | pattern | parse | state | jit | vm/builtins | zle | osh |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **FR1** | **X** | | | | | | | | | |
| **FR2** | X | **X** | | | | | | | | |
| **FR3** | X | | **X** | | | | | | | |
| **FR4** | X | X | X | **X** | | | | | | |
| **FR5** | X | | X | | **X** | | | | | |
| **FR6** | X | X | X | X | | **X** | | | | |
| **FR7** | X | | X | X | | X | **X** | | | |
| **FR8** | X | X | X | X | | X | X | **X** | | |
| **FR9** | X | X | | | | X | | | **X** | |
| **FR10** | X | X | X | X | X | X | X | X | X | **X** |

The crate dependency matrix is strictly lower triangular. Two known runtime seams remain inside `osh-vm`/`osh-builtins` (documented for future narrowing): `EvalHost` keeps 10 methods because `BuiltinHandler` receives `&mut dyn EvalHost<W>` rather than a VM handle, and `osh-builtins` retains 7 non-seam `osh_vm::` imports (`StoreAttr`, `store_text`, `element_text`, `expand_prompt_with_host`, `report_arith_error`, `run_trap_text`, `verify_bytecode_bundle_header`).
