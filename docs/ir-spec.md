# Unified Shell (`osh`) IR, options, state, and JIT specification

This reference documents the live data shapes across `osh`'s 11 crates. For the dependency DAG, measured `rkyv` A/B results, and formal verification overview, read [architecture.md](architecture.md).

## 1. Core primitives and unified options (`osh-core`)

- **`SmallBytes` (`crates/osh-core/src/bytes.rs`).** Compile-time asserted 24 bytes. Private 4-variant representation: inline up to 22 bytes, shared `Arc<[u8]>`, bit-packed 28-bit `Slice`, and cold `HugeSlice` for offsets/lengths above 256 MiB. Trims and slices on heap buffers adjust offsets without copying. Preserves embedded NUL bytes.
- **`DialectId` (`crates/osh-core/src/policy.rs`).** Three variants: `Zsh` (default), `Posix`, `Bash`. `Fish` was removed.
- **`ShellOptions` (`crates/osh-core/src/options.rs`, `shell_options.rs`).** Replaces `SemanticsPolicy`, `HotOptions`, `OptionSnapshot`, `extra_options`, `bash_shopt:` string keys, and mirrored `scopes.allexport` with one `Copy` struct holding:
  - `bits: OptionBits` (`[u64; 5]`, 40 bytes): words `0..=2` hold 185 canonical Zsh 5.9.2 options, word `3` holds 52 Bash `shopt` bits, and word `4` holds Bash standalone `set -o` flags plus shared runtime/syntax bits (`LastPipe`, `ProcessSubst`, `SparseArrays`, `StripNulInScalar`).
  - `explicit: OptionBits` tracking options set explicitly by commands vs dialect defaults.
  - `dialect: DialectId` and `emulation: EmulationMode`.
  - Typed semantic accessors and enums (`NounsetErrorKind`, `CondGlobMode`, `RematchMode`, `SubshellExitTrapPolicy`, `array_base()`, `glob_nomatch()`, `alias_mode()`, `rematch_uses_pcre()`, `strips_num_attr_on_array_assign()`, etc.).
- **`SyntaxOptions` (`crates/osh-core/src/policy.rs`).** Compact `Copy` parse-time projection derived via `ShellOptions::syntax_view(interactive)` so `osh-parse` never depends on runtime flags.
- **`BashQuoter` (`crates/osh-core/src/bash_quote.rs`).** Kept in `osh-core` because `osh-state`, `osh-vm`, and `osh-builtins` format Bash-quoted values without depending on `osh-parse`.

## 2. System boundary (`osh-sys`)

- **`OsWorld` (`crates/osh-sys/src/types/world.rs`).** Blanket supertrait over 6 capability traits: `FdIo`, `ProcessOps`, `SignalOps`, `FsOps`, `TtyOps`, `HostInfo`. Implemented by `UnixWorld`, `MockWorld`, and test `TraceWorld` doubles.
- **`SysErrorKind` (`crates/osh-sys/src/types/error.rs`).** Typed error classification (`Interrupted`, `WouldBlock`, `NotFound`, `PermissionDenied`, `ExecFormat`, `NoChild`, `BadFd`, `BrokenPipe`, `Io`, `Invalid`, `Unsupported`, `TooManyOpenFiles`, `Other(i32)`) with predicates (`is_bad_fd`, `is_broken_pipe`, `is_io_error`, `is_invalid`, `is_unsupported`). Downstream crates do not compare raw OS errno numbers.
- **`OpenFlags::to_libc_flags`.** Crate-private inside `osh-sys`.
- **`format_strftime_with_tz` (`crates/osh-sys/src/locale.rs`, `tz.rs`).** Pure-Rust TZif v1/v2/v3 and POSIX `TZ` parser. Never mutates process-global `environ` or calls `tzset()`.
- **`LoadedBuiltins` (`crates/osh-sys/src/unix/dl.rs`).** Non-`Clone` per-session dynamic builtin registry owned by `UnixWorld`, calling `dlclose` on drop.

## 3. Layer 1: Shell HIR (`osh-hir`)

Arena-backed semantic tree (`HirUnit`) with branded `u32` indices (`StmtId`, `WordId`, `RedirId`, `ArithId`, `CondId`) and zero PUA markers. `Subscript::Fish` and `FishIndex` were removed. `ConcatMode::Cartesian` is a unit variant.

- `LazyHirArchive` (`crates/osh-hir/src/lazy.rs`) keeps uncalled function bodies in a 16-byte-aligned `rkyv` `body_blob`, validating headers in place with `rkyv::access` and deserializing on first call via `OnceLock`.

## 4. Pattern and regex engine (`osh-pattern`)

Single owner of shell globbing, pathname expansion, POSIX ERE (`regex`), and PCRE (`fancy-regex`).

- **Glob captures (`crates/osh-pattern/src/matcher/capture.rs`).** Supports `GlobNode::Capture` for Zsh `(#b)`/`(#m)` backreferences natively via `Pattern::captures_whole` and `Pattern::captures_at`, replacing the former `glob_to_capture_regex_opts` translator.
- **Regex facade (`crates/osh-pattern/src/regex.rs`).** Exposes `CompiledRegex` (`Linear` via `regex::bytes::Regex`, `Fancy` via `fancy_regex::Regex`), `PcreSpec`, and bounded per-session `RegexCache` (64 entries). Zsh `REMATCH_PCRE` runs through `Fancy`, and `[[ =~ ]]` populates only the active match variables (`BASH_REMATCH` vs `MATCH`/`match`/`mbegin`/`mend`/`MBEGIN`/`MEND`).

## 5. Unified parser (`osh-parse`)

Merges the former `osh-frontend`, `osh-parse-zsh`, and `osh-parse-bash` crates. Shared lexing, scanning, grammar traits, word parsing, `cond`, `diag` (`DiagContext`), and `alias` (`AliasSnapshot`) live at the crate root; dialect-specific rules live under `src/zsh/` and `src/bash/`, including separate arithmetic parsers (`src/zsh/arith/`, `src/bash/arith/`) sharing `src/arith.rs` operator and precedence tables.

## 6. Lifecycle-split state (`osh-state`)

`ShellState` splits runtime data by lifecycle:

- **`CoreState` (`crates/osh-state/src/core_state.rs`).** Subshell-CoW hot state: `interner`, `scopes`, `options: ShellOptions`, `aliases`, `functions` (no `jit_slot` or `arc-swap`), `traps`, `private_fds`, unified `path_table: FxHashMap<Symbol, PathEntry>`, `rng: RngState` (consolidating Bash `RANDOM`, Zsh `RANDOM`, and `rand48_seed`), `fpath`, status/line/source identity, disabled-item sets, sticky emulation, and cross-`eval` flags required across pooled VMs.
- **`SessionState` (`crates/osh-state/src/session_state.rs`).** Process/interactive state: `jobs`, `dir_stack`, `buffer_stack`, `history`, `histfile: HistFileTracker` (`crates/osh-state/src/histfile/`), `modules`, `autoloads`, `zstyles`, `hooks`, `named_dirs`, `math_funcs`, `zpty_table`, `coproc_fds`, `pcre_spec: Option<PcreSpec>`, `regex_cache: RegexCache`, `bash_arith_keys`, and lazy `zle: Option<Box<ZleState>>` / `completion: Option<Box<CompletionState>>` (zero heap allocation when `interactive == false`).
- **`ScopeCell` (`crates/osh-state/src/scope.rs`).** `Slot(VarSlot)`, `Nameref { name: Symbol, target: Option<Symbol>, subscript, flags }` (no sentinel symbol), `UnsetShadow { name: Symbol }`, `Tombstone`. Every live cell carries its `name`, making `ScopeFrame::index` a pure rebuildable cache.
- **Shared runtime primitives.** `cwd.rs` (`logical_cwd`), `fd_ops.rs` (`check_user_fd`, `lift_to_protected_slot`, `prepare_forked_child_fds`), `file_test.rs`, `job_ops.rs`, `launch_error.rs`, `diag.rs`, and `var_attrs.rs` (`adopt_text_base`) live in `osh-state` so `osh-builtins` does not import them from `osh-vm`.

## 7. Tier-2 Forge JIT (`osh-jit`)

Consolidates the former `osh-mir`, `osh-jit-forge`, and pure HIR-to-MIR OSR analyzer into one crate (`unsafe` boundary #2). `forge-opt`, `JitBackend`, `CompiledJitEntry`, `JitExecCtx::world_ptr`, 11 unemitted `MirInst` variants, 3 unused `MirTy` variants, and 29 unused `BuiltinId` variants were removed.

- **Compact SSA IR (`crates/osh-jit/src/mir/`).** Covers only live JIT ops: unboxed `Int64`/`Float64`/`Bool`/`Status`/`Bytes` operations, promoted local slots, array/assoc helpers, `TrimFast`, `IntToBytes`, `BytesConcat`, `SwitchBytes`, `GuardEpoch`, and `Safepoint`. Six opt passes run before Forge lowering: constant folding, DCE, epoch guard hoisting, dominator fact propagation, GVN, and pure LICM.
- **Concrete backend (`crates/osh-jit/src/backend.rs`, `arena.rs`).** `ForgeJitBackend` compiles via `forge-ir` and `forge-x86_64` / `forge-aarch64` directly into `CodeArena` (64 KiB `CodeChunk` slabs, page 0 permanently sealed RX, untouched tail pages `PROT_NONE`, per-publish page-aligned `PROT_NONE -> RW -> RX`). `JitFaultHook` supports budget/W^X fault injection in tests.
- **`OsrBridge` (`crates/osh-jit/src/osr_rt.rs`).** Stores `owned_slots_ptr: *mut SmallBytes` and `owned_slots_len: usize` so inline `FastSlice` pointers stay valid under Tree Borrows and Stacked Borrows (verified with Miri `pure_memory_*` tests).
- **Non-literal globs (`crates/osh-jit/src/osr_ops.rs`).** Delegates to `osh_pattern::compile_pattern_bytes` instead of maintaining a separate glob matcher.

## 8. Tier-1 VM (`osh-vm`) and bytecode cache (`OSHB` v8)

- **Direct HIR bytecode.** `compile_hir` emits statement-sized `Op` bytecode in one pass and executes over reusable heap `CallFrame`s with a static PC-range `UnwindTable`. `VmScratch` holds per-VM transient fields (`argv_scratch`, `last_err_aborted`, `arith_str_depth`) with zero `thread_local!` state.
- **Compiled JIT cache.** `osh-vm/src/osr/runtime.rs` and `func_cache.rs` key compiled entries by `FunctionEntry::id` behind `FuncTable::epoch()` invalidation with zero `arc-swap` dependency.
- **`OSHB` v8 wire format (`crates/osh-vm/src/bytecode/codec*.rs`).** Fixed 80-byte header carrying `BYTECODE_CACHE_VERSION = 8`, `BYTECODE_SCHEMA_HASH` (computed in `osh-vm/build.rs` over `osh-core` archived types, `osh-hir/src`, `osh-vm/src/bytecode*`, and target ABI), payload checksum, and 48-byte `FileStamp`. `crates/osh/src/bc_cache.rs` mixes `OSH_PARSER_SCHEMA_HASH` (from `osh/build.rs` over `osh-parse/src` and locked `rkyv` version) into the disk cache key.
- **Host seams (`crates/osh-vm/src/traits.rs`).** `BuiltinDispatcher` resolves static `.rodata` builtin handlers in `osh-builtins`. `EvalHost` currently exposes 10 methods (the 3 history persistence methods were removed after moving `HistFileTracker` into `osh-state`, and `DialectHost` was deleted).
