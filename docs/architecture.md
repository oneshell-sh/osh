# OneShell (osh) architecture

OneShell (`osh`) is a single-threaded Rust shell that targets Zsh 5.9.3 as its primary dialect. Bash 5.3 and POSIX `sh` and `dash` share the same HIR, runtime state, VM, and Forge JIT pipeline. Fish is not supported and has no parser or stub variants.

Read [architecture-v2.md](architecture-v2.md) for the Shape A living contract and Phase 1–4 deviation log. Read [ir-spec.md](ir-spec.md) for exact data shapes and IR contracts. Read [roadmap.md](roadmap.md) for shipped scope and next milestones.

## Workspace layout and dependency DAG

The workspace contains 11 crates, 576 non-test `.rs` files, and 222,787 non-test lines (753 total `.rs` files and 289,585 total lines) as of Architecture v2 Phase 4. Regenerate those counts with the command below.

```sh
python3 -c 'import pathlib; f=[p for p in pathlib.Path("crates").rglob("*.rs") if "tests" not in p.parts and not p.name.startswith("tests") and not p.name.endswith("_tests.rs")]; a=list(pathlib.Path("crates").rglob("*.rs")); print(len(f), sum(len(p.read_text().splitlines()) for p in f), len(a), sum(len(p.read_text().splitlines()) for p in a))'
```

Every crate except `osh-sys` and `osh-jit` enforces `#![forbid(unsafe_code)]`. The script [scripts/check-structure.sh](../scripts/check-structure.sh) enforces 11 structural gates: zero `unsafe` tokens outside `osh-sys` and `osh-jit`, `#![forbid(unsafe_code)]` on the other 9 crates, a 750-line cap per `.rs` file, zero `.unwrap()` calls in non-test production code, the `osh-builtins -> osh-vm` seam allowlist (`EvalHost`, `BuiltinDispatcher`, `BuiltinHandler`, `BuiltinLookup`, `BuiltinServices`, `ControlFlow`, `NoopEvalHost`, `VmError`), domain-only `.rs` file and symbol naming, shared `conformance/` manifest SHA-256 parity, audited `waitpid`/`wait_pid` allowlist outside `osh-sys` (11 files), raw `dialect ==/!= DialectId::` ratchet (`<= 344`), `#[path = ...]` ratchet (`<= 10`) & overflow-filename allowlist (4 files), and `osh-vm` internal DAG purity / `osh_jit` confinement / `osh-vm`+`osh` zero `#[path = ...]` / `ALLOWED_VM_PROC_FILES` (14 files).

```text
osh/
├── Cargo.toml             # Workspace manifest, shared lints, published osh-forge-* 0.2.2 deps
├── conformance/           # Byte-identical shared harnesses synced with osh-blood (MANIFEST.sha256)
└── crates/
    ├── osh-core/          # SmallBytes (24B), Symbol, Interner, NulFreeBytes, Fd, DialectId, OptionBits (40B), ShellOptions, EvalPolicy, BashQuoter
    ├── osh-sys/           # Unsafe boundary #1: 7-trait OsWorld, SysErrorKind, UnixWorld, MockWorld, SignalBridge, TZif/POSIX TZ, xattr, NetOps, LoadedBuiltins
    ├── osh-hir/           # Arena-backed HirUnit, WordExpr, ParamExpand, Redir, verifier, rkyv lazy archive
    ├── osh-pattern/       # Glob compiler and matcher (including (#b)/(#m) captures & has_backref_or_match_flag), FsOps pathname glob, ERE and PCRE facade, RegexCache
    ├── osh-parse/         # Unified Bourne-family parser (shared lexer, grammar, cond, alias, diag plus zsh/ and bash/ frontends)
    ├── osh-state/         # 5 Rust-2024 subdomains (core/, scope/ incl. VarStore, options/, proc/ incl. reap_all_nonblocking, modules/) + histfile/
    ├── osh-jit/           # Unsafe boundary #2: HIR to compact SSA OSR analyzer, 6 opt passes, Forge lowering, page-sealed CodeArena, OsrBridge
    ├── osh-vm/            # Tier-1 bytecode compiler and VM, VmScratch, expander, arith, cond, redir, EvalHost (10 methods), BuiltinServices, OSR glue (0 #[path])
    ├── osh-builtins/      # Zsh, POSIX, and Bash builtins plus standard zmodload modules over EvalHost, BuiltinServices, and osh-state
    ├── osh-zle/           # Interactive ZLE line editor, widgets, keymaps, vi mode, FD watch, and RAII-guarded engine loan
    └── osh/               # Thin CLI + 5 Rust-2024 subdomains (cli/, runtime/, repl/, host/, agent/) and ensure_runtime_hooks_registered() (0 #[path])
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

- **Dual-tier execution over HIR.** Cold code never builds SSA. Tier 1 (`crates/osh-vm/src/bytecode.rs`) compiles `HirUnit` directly into statement-sized bytecode and interprets words, arithmetic, and conditions over heap `CallFrame` values. Hot loops (backedge count of 32 or more) and hot functions (call count of 16 or more) enter `osh-jit`, which lowers `HirUnit` into a compact SSA IR, runs 6 optimization passes (constant fold, DCE, epoch guard hoisting, dominator fact propagation, GVN, and pure LICM), emits `osh-forge-ir` directly without `forge-opt`, and compiles native code through `osh-forge-x86_64` or `osh-forge-aarch64` (published `0.2.2` crates from `oneshell-sh/forge`).
- **Single pattern and regex owner.** `osh-pattern` owns `regex` and `fancy-regex` exclusively. Neither `osh-vm` nor `osh-builtins` links a regex crate directly. `osh-pattern` handles Zsh `(#b)` and `(#m)` captures natively, runs `REMATCH_PCRE` on `fancy-regex`, and compiles non-literal globs for `osh-jit`.
- **Capability-split OS boundary.** `OsWorld` is a blanket supertrait over 7 focused traits (`FdIo`, `ProcessOps`, `SignalOps`, `FsOps`, `TtyOps`, `HostInfo`, and `NetOps`). `SysError::kind()` exposes `SysErrorKind`, keeping raw OS errno constants inside `osh-sys`.
- **Lifecycle-split shell state.** `ShellState` separates `CoreState` (subshell copy-on-write variables, options, aliases, functions, traps, `path_table`, and `RngState`) from `SessionState` (jobs, directory stack, history, `HistFileTracker`, `zprof`, `ztcp_sessions`, `zftp`, `zcurses`, `zgdbm`, lazy `Option<Box<ZleState>>`, lazy `Option<Box<CompletionState>>`, `RegexCache`, and `PcreSpec`). Transient VM scratch lives in `VmScratch` on `ShellVm`.
- **On-disk `rkyv` bytecode cache (`OSHB` v10).** `crates/osh/src/bc_cache.rs` caches file-backed scripts of 2,048 bytes or more and 2-hit admitted `eval` batches as `rkyv` 0.8 lazy archives with per-group local symbol tables inside `body_blob` (`LazyHirBody`). `crates/osh-vm/build.rs` computes `OSH_BYTECODE_SCHEMA_HASH` over archived `osh-core` types, `osh-hir/src`, `../osh-parse/src` when present in the workspace, `src/bytecode`, and target ABI. `crates/osh/build.rs` computes `OSH_PARSER_SCHEMA_HASH` over `../osh-parse/src`, `CARGO_PKG_VERSION`, and locked `rkyv` and `osh-parse` versions from `Cargo.lock`.

### Historical `rkyv` cache measurement

An earlier release build (`12,006,408` bytes, 2 warmups and 15 runs p50 on `~/.zshrc`) motivated keeping `rkyv`:

| Arm | p50 | Notes |
| --- | ---: | --- |
| Warm `rkyv` cache (`bc-v1`, 34 files, 2.06 MB) | **89.447 ms** | 11.317 ms faster than no cache |
| No disk cache (`OSH_NO_CACHE=1`) | 100.764 ms | Pure `osh-parse` and Tier-1 compile |
| Cold `rkyv` cache (fresh `XDG_CACHE_HOME` per run) | 110.529 ms | Pays parse and atomic cache write |
| `/usr/bin/zsh -ic exit` | 103.943 ms | Host reference (max 694.297 ms) |

`rkyv` stays in the workspace because the warm cache cuts over 11 ms from real `~/.zshrc` startup and backs `zcompile` `.zwc` bundles required by `A09zwc.ztst`.

### Process-global statics and thread-locals

Two `thread_local!` items exist in the workspace, both guarding recursive command-substitution parse depth against debug stack overflow:

- `CMDSUBST_PARSE_DEPTH` in `crates/osh-parse/src/zsh/parser.rs`.
- `CMDSUBST_PARSE_DEPTH` in `crates/osh-parse/src/bash/parser.rs`.

The non-test process-global statics are:

- `crates/osh-sys/src/signal.rs`: `PENDING_MASK` (`AtomicU64`) and `WAKE_WRITE_FD` (`AtomicI32`) for the async-signal-safe self-pipe.
- `crates/osh-sys/src/unix/dl.rs`: `STRMATCH_CB` (`AtomicPtr<()>`) and `KEEP_STRMATCH` for dynamically loaded Bash `.so` plugins.
- `crates/osh-sys/src/unix/environ.rs`: `extern "C" { static environ }`.
- Monotonic ID counters: `NEXT_FD_GEN` and `NEXT_PROC_SUB_ID` (`osh-state`), plus `NEXT_CHUNK_ID` (`osh-vm`).
- Lazy read-only caches: `BASH_HIST_EXPANDER` (`osh-builtins`) and `TERM_CACHE` (`osh-state`).

## Memory and concurrency invariants

- **Single-threaded shell core.** The shell process spawns no background threads. External commands use `posix_spawn` or `clone(CLONE_VM | CLONE_VFORK)` with a guard-paged spawn stack. Pipelines and `multios` fork single-threaded child processes.
- **Page-sealed JIT `CodeArena`.** On Linux, page 0 (shared GOT and helper veneers) is permanently `PROT_READ | PROT_EXEC`, and untouched tail pages start `PROT_NONE`. Each publish aligns `entry_off` to the OS page boundary, moves only fresh pages from `PROT_NONE` to `RW` to `RX`, and never remaps a published page back to writable.
- **Raw-pointer `OsrBridge` slots.** `OsrBridge` stores `owned_slots_ptr: *mut SmallBytes` and `owned_slots_len: usize` derived once before entering native code, so inline `FastSlice` pointers stay sound under Tree Borrows and Stacked Borrows.
- **Formal verification.** Seven TLA+ models (`HistFileSync`, `FgJobControl`, `OsrDeoptBridge`, `ZleFdWatchFairness`, `PipeAboveStdio`, `FdTableLifecycle`, and `JitCodeArenaLifecycle`) and 20 negative-control mutants run through `everystate`. All 7 models also verify live Rust execution traces via `everystate conform`. Run `scripts/check-formal.sh --all` for TLA+, mutants, and conformance, or `--full` to include Miri.

## Functional requirements to design parameters matrix

| ID | Requirement | Primary crate |
| --- | --- | --- |
| FR1 | Binary-safe zero-copy strings, IDs, unified options | `osh-core` |
| FR2 | Capability-split POSIX syscalls, signals, TZif, xattr, net, mock world | `osh-sys` |
| FR3 | Arena semantic HIR and lazy `rkyv` body archives | `osh-hir` |
| FR4 | Globs with `(#b)` and `(#m)` captures, ERE, PCRE, `RegexCache` | `osh-pattern` |
| FR5 | Zsh, Bash, and POSIX parsing with diagnostics | `osh-parse` |
| FR6 | Lifecycle-split state, scopes, `HistFileTracker`, module state | `osh-state` |
| FR7 | OSR analysis, compact SSA optimization, Forge JIT, page-sealed arena | `osh-jit` |
| FR8 | Tier-1 bytecode VM, word expansion, builtins, `zmodload` | `osh-vm`, `osh-builtins` |
| FR9 | Lazy interactive line editor and RAII widget callbacks | `osh-zle` |
| FR10 | Session composition, `bytecode` and `.zwc` cache, thin CLI | `osh` |

| FR \ DP | core | sys | hir | pattern | parse | state | jit | vm and builtins | zle | osh |
| --- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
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

The crate dependency matrix is strictly lower triangular. `EvalHost<W>` now exposes `10` host callback methods (down from `19`); the `9` stateless VM-internal default helpers live on `osh_vm::BuiltinServices`.
