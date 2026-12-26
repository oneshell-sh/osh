# OneShell (osh) IR, options, state, and JIT specification

This reference documents the live data shapes across the 11 crates in `osh`. Read [architecture.md](architecture.md) for the dependency DAG, historical `rkyv` measurement, and formal verification overview.

## 1. Core primitives and unified options (`osh-core`)

- **`SmallBytes` (`crates/osh-core/src/bytes.rs`).** Compile-time asserted at 24 bytes. Private 4-variant representation: inline up to 22 bytes, shared `Arc<[u8]>`, bit-packed 28-bit `Slice`, and cold `HugeSlice` for offsets or lengths above 256 MiB. Trims and slices on heap buffers adjust offsets without copying and preserve embedded NUL bytes.
- **`DialectId` (`crates/osh-core/src/policy.rs`).** Three variants: `Zsh` (default), `Posix`, and `Bash`.
- **`ShellOptions` (`crates/osh-core/src/options.rs`, `shell_options.rs`).** One `Copy` struct holding:
  - `bits: OptionBits` (`[u64; 5]`, `OPTION_WORDS = 5`, 40 bytes). Words `0..=2` hold 185 canonical Zsh 5.9.3 options, word `3` holds 52 Bash `shopt` bits, and word `4` holds Bash standalone `set -o` flags plus shared runtime and syntax bits (`LastPipe`, `ProcessSubst`, `SparseArrays`, and `StripNulInScalar`).
  - `explicit: OptionBits` tracking options set explicitly by commands rather than dialect defaults.
  - `dialect: DialectId` and `emulation: EmulationMode`.
  - Typed semantic accessors and enums (`NounsetErrorKind`, `CondGlobMode`, `RematchMode`, `SubshellExitTrapPolicy`, `array_base()`, `glob_nomatch()`, `alias_mode()`, `rematch_uses_pcre()`, and `strips_num_attr_on_array_assign()`).
- **`SyntaxOptions` (`crates/osh-core/src/policy.rs`).** Compact `Copy` parse-time projection derived from `ShellOptions::syntax_view(interactive)` so `osh-parse` never depends on runtime flags.
- **`BashQuoter` (`crates/osh-core/src/bash_quote.rs`).** Lives in `osh-core` so `osh-state`, `osh-vm`, and `osh-builtins` format Bash-quoted values without depending on `osh-parse`.

## 2. System boundary (`osh-sys`)

- **`OsWorld` (`crates/osh-sys/src/types/world.rs`).** Blanket supertrait over 7 capability traits: `FdIo`, `ProcessOps`, `SignalOps`, `FsOps`, `TtyOps`, `HostInfo`, and `NetOps`. Implemented by `UnixWorld`, `MockWorld`, and test `TraceWorld` doubles.
- **`SysErrorKind` (`crates/osh-sys/src/types/error.rs`).** Typed error classification (`Interrupted`, `WouldBlock`, `NotFound`, `PermissionDenied`, `ExecFormat`, `NoChild`, `BadFd`, `BrokenPipe`, `Io`, `Invalid`, `Unsupported`, `TooManyOpenFiles`, and `Other(i32)`) with predicates (`is_bad_fd`, `is_broken_pipe`, `is_io_error`, `is_invalid`, and `is_unsupported`). Downstream crates do not compare raw OS errno numbers.
- **`OpenFlags::to_libc_flags`.** Crate-private inside `osh-sys`.
- **`format_strftime_with_tz` (`crates/osh-sys/src/locale.rs`, `tz.rs`).** Pure-Rust TZif v1, v2, and v3 and POSIX `TZ` parser. Never mutates process-global `environ` or calls `tzset()`.
- **`LoadedBuiltins` (`crates/osh-sys/src/unix/dl.rs`).** Non-`Clone` per-session dynamic builtin registry owned by `UnixWorld`, calling `dlclose` on drop.

## 3. Shell HIR (`osh-hir`)

Arena-backed semantic tree (`HirUnit`) with branded `u32` indices (`StmtId`, `WordId`, `RedirId`, `ArithId`, and `CondId`) and zero private-use markers. `ConcatMode::Cartesian` is a unit variant.

- `LazyHirArchive` (`crates/osh-hir/src/lazy.rs`) keeps uncalled function bodies in a 16-byte-aligned `rkyv` `body_blob`. It validates headers in place with `rkyv::access` and deserializes on first call via `OnceLock`.

## 4. Pattern and regex engine (`osh-pattern`)

Single owner of shell globbing, pathname expansion, POSIX ERE (`regex`), and PCRE (`fancy-regex`).

- **Glob captures (`crates/osh-pattern/src/matcher/capture.rs`).** Supports `GlobNode::Capture` for Zsh `(#b)` and `(#m)` backreferences natively via `Pattern::captures_whole` and `Pattern::captures_at`.
- **Regex facade (`crates/osh-pattern/src/regex.rs`).** Exposes `CompiledRegex` (`Linear` via `regex::bytes::Regex` and `Fancy` via `fancy_regex::Regex`), `PcreSpec`, and bounded per-session `RegexCache` (64 entries). Zsh `REMATCH_PCRE` runs through `Fancy`, and `[[ =~ ]]` populates only the active match variables (`BASH_REMATCH` or `MATCH`, `match`, `mbegin`, `mend`, `MBEGIN`, and `MEND`).

## 5. Unified parser (`osh-parse`)

Shared lexing, scanning, grammar traits, word parsing, `cond`, `diag` (`DiagContext`), and `alias` (`AliasSnapshot`) live at the crate root. Dialect-specific rules live under `src/zsh/` and `src/bash/`, including separate arithmetic parsers (`src/zsh/arith/` and `src/bash/arith/`) sharing `src/arith.rs` operator and precedence tables. Two `thread_local!` counters (`CMDSUBST_PARSE_DEPTH` in `src/zsh/parser.rs` and `src/bash/parser.rs`) bound recursive command-substitution parsing.

## 6. Lifecycle-split state (`osh-state`)

`ShellState` splits runtime data by lifecycle:

- **`CoreState` (`crates/osh-state/src/core_state.rs`).** Subshell copy-on-write hot state holding `interner`, `scopes`, `options: ShellOptions`, `aliases`, `functions`, `traps`, `private_fds`, `path_table: FxHashMap<Symbol, PathEntry>`, `rng: RngState`, `fpath`, status and source identity, disabled-item sets, sticky emulation, and cross-`eval` flags required across pooled VMs.
- **`SessionState` (`crates/osh-state/src/session_state.rs`).** Process and interactive state holding `jobs`, `dir_stack`, `buffer_stack`, `history`, `histfile: HistFileTracker`, `modules`, `autoloads`, `zstyles`, `hooks`, `named_dirs`, `math_funcs`, `zpty_table`, `coproc_fds`, `zle: Option<Box<ZleState>>`, `completion: Option<Box<CompletionState>>`, `bash_arith_keys`, `pcre_spec: Option<PcreSpec>`, `regex_cache: RegexCache`, `tty_frozen`, `bash_unset_dynamic`, `sched_events`, `zprof: Option<Box<ZprofState>>`, `ztcp_sessions`, `zftp: Option<Box<ZftpState>>`, `zcurses: Option<Box<ZcursesState>>`, and `zgdbm: ZgdbmState`.
- **`ScopeCell` (`crates/osh-state/src/scope.rs`).** Variants are `Slot(VarSlot)`, `Nameref { name: Symbol, target: Option<Symbol>, subscript, flags }`, `UnsetShadow { name: Symbol }`, and `Tombstone`. Every live cell carries its `name`, making `ScopeFrame::index` a rebuildable cache.
- **Shared runtime helpers.** `cwd.rs` (`logical_cwd`), `fd_ops.rs` (`check_user_fd`, `lift_to_protected_slot`, and `prepare_forked_child_fds`), `file_test.rs`, `job_ops.rs`, `launch_error.rs`, `diag.rs`, and `var_attrs.rs` (`adopt_text_base`) live in `osh-state` so `osh-builtins` does not import them from `osh-vm`.

## 7. Tier-2 Forge JIT (`osh-jit`)

Consolidates MIR, optimization passes, the HIR-to-MIR OSR analyzer, and the Forge backend into one crate (`unsafe` boundary #2). It links the published crates.io packages `osh-forge-ir`, `osh-forge-codegen`, `osh-forge-x86_64`, and `osh-forge-aarch64` (`0.2.2`).

- **Compact SSA IR (`crates/osh-jit/src/mir/`).** Covers unboxed `Int64`, `Float64`, `Bool`, `Status`, and `Bytes` operations, promoted local slots, array and associative helpers, `TrimFast`, `IntToBytes`, `BytesConcat`, `SwitchBytes`, `GuardEpoch`, and `Safepoint`. Six passes run before Forge lowering: constant folding, DCE, epoch guard hoisting, dominator fact propagation, GVN, and pure LICM.
- **Concrete backend (`crates/osh-jit/src/backend.rs`, `arena.rs`).** `ForgeJitBackend` compiles into `CodeArena` (64 KiB `CodeChunk` slabs, page 0 permanently sealed RX, untouched tail pages `PROT_NONE`, per-publish page-aligned `PROT_NONE` to `RW` to `RX`). `JitFaultHook` supports budget and W^X fault injection in tests.
- **`OsrBridge` (`crates/osh-jit/src/osr_rt.rs`).** Stores `owned_slots_ptr: *mut SmallBytes` and `owned_slots_len: usize` so inline `FastSlice` pointers stay valid under Tree Borrows and Stacked Borrows.
- **Non-literal globs (`crates/osh-jit/src/osr_ops.rs`).** Delegates to `osh_pattern::compile_pattern_bytes`.

## 8. Tier-1 VM (`osh-vm`) and bytecode cache (`OSHB` v10)

- **Direct HIR bytecode.** `compile_hir` emits statement-sized `Op` bytecode in one pass and executes over reusable heap `CallFrame` values with a static PC-range `UnwindTable`. `VmScratch` holds per-VM transient fields with zero `thread_local!` items in `osh-vm`.
- **Compiled JIT cache.** `crates/osh-vm/src/osr/runtime.rs` and `func_cache.rs` key compiled entries by `FunctionEntry::id` behind `FuncTable::epoch()` invalidation with no `arc-swap` dependency.
- **`OSHB` v10 wire format (`crates/osh-vm/src/bytecode/codec*.rs`).** Fixed 80-byte header carrying `BYTECODE_CACHE_VERSION = 10` (per-group local symbol tables inside `body_blob` via `LazyHirBody` so uncalled lazy-function symbols are never hashed, bytechecked, or interned at startup), `BYTECODE_SCHEMA_HASH` (read from `OSH_BYTECODE_SCHEMA_HASH`, computed in `crates/osh-vm/build.rs` over archived `osh-core` types, `osh-hir/src`, `../osh-parse/src` when present, `src/bytecode`, and target ABI), payload checksum, and 48-byte `FileStamp`. `crates/osh/build.rs` computes `OSH_PARSER_SCHEMA_HASH` over `../osh-parse/src`, `CARGO_PKG_VERSION`, and locked `rkyv` and `osh-parse` versions from `Cargo.lock`.
- **Host seams (`crates/osh-vm/src/traits.rs`).** `BuiltinDispatcher` resolves static `.rodata` builtin handlers in `osh-builtins`. `EvalHost` exposes 10 methods: `eval_bytes`, `source_file`, `exec_hir_unit`, `call_function`, `expand_text`, `param_elements`, `eval_autoload_bytes`, `compile_zwc_file`, `is_set`, and `eval_arith`.
