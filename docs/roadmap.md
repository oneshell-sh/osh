# `osh` Zsh-first, performance-first buildout roadmap

Each phase ends in an independently verifiable functional, structural, and performance gate. Do not advance to the next phase while any gate in the current phase fails. All release timing gates run interleaved A/B against `/usr/bin/zsh 5.9.2` on the local 16-core Linux host (1 warmup + 7 runs, exit 0 and byte-identical stdout verified).

Standing structural gates enforced on every phase:

- `rust-forge fmt --check` and `rust-forge clippy --workspace --all-targets -- -D warnings` pass with zero warnings.
- `rg '\bunsafe\b' crates/ --glob '!crates/osh-sys/**' --glob '!crates/osh-jit-forge/**'` returns zero matches.
- Every `.rs` source file stays under 750 LOC excluding imports and pure data type definitions (target under 500 LOC).

## Phase 0: Workspace scaffold, 4-layer IR skeletons, and Forge JIT vertical spike

- **Crates:** `osh-core`, `osh-sys`, `osh-hir`, `osh-mir`, `osh-jit-forge`.
- **Deliverables:** Workspace manifest pinning a verified `0xtlt/forge` commit SHA; `SmallBytes` (24-byte inline + `ArcSlice`), `Symbol`, `Interner`, `NulFreeBytes`, `SemanticsPolicy`; `osh-hir` and `osh-mir` arenas + verifiers; `UnixWorld` (`posix_spawn`/`vfork`, `fork_subshell`, `dup_high_cloexec`, `SignalBridge` exposing `pending_signals_ptr`) + `MockWorld`; real `osh-jit-forge` crate with `JitSlab` (W^X `mmap` + x86-64/AArch64 relocs + deopt return) and `JitBackend` trait.
- **Acceptance predicates:**
  1. `rust-forge test --workspace` passes unit tests for `SmallBytes::strip_prefix_bytes` zero-alloc behavior, HIR/MIR verifiers, `UnixWorld` FD restore, `MockWorld` parity, and `osh-jit-forge` lowering a `MirFunction` loop with volatile signal deopt and `extern "C"` helper call.
  2. Miri passes over `osh-core`, `osh-hir`, and `osh-mir`.
  3. Structural gate script catches a planted `unsafe` outside `osh-sys`/`osh-jit-forge` and a planted 800-line file.

## Phase 1: Zsh minimal vertical slice + startup & spawn speed gates

- **Crates:** `osh-pattern` (core), `osh-state`, `osh-frontend`, `osh-parse-zsh` (core subset), `osh-vm` (Tier-1 register VM + `UnwindTable` + `JitBackend` hook), `osh-builtins` (core), `osh` CLI.
- **Deliverables:** `osh -fc '...'` executing Zsh simple commands, `'...'`/`"..."`/`$'...'`/`\` quoting, `$var`/`${var}`/`$?`/`$$`/`$1`, pipelines `|`/`|&`, `;`/`&&`/`||`, redirections `<`/`>`/`>>`/`2>&1`/`<<<`, heredocs `<<`, subshells `( ... )`, `if`/`while`/`until`/`for`/`repeat`, functions, `(( ... ))` arithmetic, and core builtins (`:`, `true`, `false`, `print`, `echo`, `cd`, `export`, `unset`, `local`, `typeset`, `return`, `exit`, `shift`, `set`, `setopt`, `unsetopt`, `emulate`).
- **Acceptance predicates:**
  1. Differential suite passes >= 120 core Zsh cases matching `/usr/bin/zsh 5.9.2` byte-for-byte on stdout, stderr, and exit code.
  2. **Startup gate:** `osh -fc ':'` (release) p50 <= **0.80 ms** (beating C `zsh` 0.90 ms and `zshrs` 2.94 ms) with zero JIT/ZLE pages touched.
  3. **Spawn gate:** `50x /bin/true` (release) p50 <= **21.0 ms** (beating C `zsh` 26.97 ms and `zshrs` 22.74 ms).
  4. **Stack safety gate:** 2,000-deep recursive Zsh function runs cleanly on the default 8 MB thread stack.

## Phase 2: Shell MIR optimizer + Tier-2 Forge JIT OSR (beating C `zsh` by 5x to 15x on hot paths)

- **Crates:** `osh-mir` (all 6 shell passes), `osh-pattern` (`CompiledPattern` literal/prefix/suffix/glob), `osh-vm` (OSR loop counters + hot-function counters + deopt frame reconstruction), `osh-jit-forge` (full `MirInst` lowering for int/float/trim/assoc/switch + `FastOsr` & `Optimizing` tiers).
- **Deliverables:** Static local slot promotion, `scope_epoch` guard hoisting, `CompiledPattern::Literal` fast trim/replace, pure `$(...)` zero-fork elision (`EffectSummary::pure_inprocess`), literal `case` jump-table lowering, and live OSR/function JIT promotion to Forge with full deoptimization back to Tier-1 `osh-vm` on `SIGINT`, `scope_epoch` change, or type change.
- **Acceptance predicates:**
  1. **Arithmetic gate:** 10,000x `i=0; while (( i < 10000 )); do (( i += 1 )); done` runs in <= **0.40 ms** cold (including OSR compile) and <= **0.05 ms** warm (vs C `zsh` 3.50 ms, >8x faster).
  2. **Parameter trim gate:** 5,000x `${s#foo}` / `${x%_baz}` loop runs in <= **1.00 ms** cold and <= **0.25 ms** warm (vs C `zsh` 5.59 ms, >5x faster).
  3. **Deopt correctness gate:** Differential + fuzz tests prove byte-exact parity with `--no-jit` when `SIGINT` fires mid-loop, a trap mutates a loop variable's type from integer to string, or `eval` introduces a shadowing local.
  4. Zero leaked FDs in `/proc/self/fd` after signal interruption and unwind.

## Phase 3: Complete Zsh scripting engine (Zsh 5.9 parity)

- **Crates:** `osh-parse-zsh` (complete grammar), `osh-pattern` (`EXTENDED_GLOB` + glob qualifiers), `osh-state` (`tied_peer`, `LOCAL_OPTIONS`, `LOCAL_TRAPS`, lazy special params, `autoload` + `$fpath`), `osh-builtins` (full Zsh builtins + lazy standard `zmodload` modules).
- **Deliverables:** Full Zsh parameter expansion flags (`(f)`, `(z)`, `(s::)`, `(j::)`, `(k)`, `(v)`, `(u)`, `(o)`, `(O)`, `(U)`, `(L)`, `(q)`, `(qq)`, `(Q)`, `(P)`, `(t)`, `(e)`, `(w)`, `(i)`, `(I)`, `(r)`, `(R)`, `(M)`, `(N)`, `(S)`, `(B)`, `(E)`), history modifiers (`:h/:t/:r/:e/:a/:A/:P/:l/:u/:q/:s///`), `${=var}`, `${~var}`, `${^var}`, `${+var}`, nested `${${...}}`; 1-based arrays + `KSH_ARRAYS` + associative arrays (`typeset -A`) + tied vars (`typeset -T PATH path :`) + unique arrays (`typeset -U`); `[[ ... ]]` with `=~` and `MATCH`/`match`; `{ ... } always { ... }`; anonymous functions `() { ... }`; global and suffix aliases; `MULTIOS` via forked single-threaded `tee`/`cat` children; `=(...)`, `<(...)`, `>(...)`; `emulate -L sh|ksh|zsh`; `autoload -Uz`; Zsh hook arrays (`precmd`, `preexec`, `chpwd`, `periodic`, `zshexit`); lazy built-in `zmodload` modules (`zsh/parameter`, `zsh/datetime`, `zsh/stat`, `zsh/system`, `zsh/regex`, `zsh/mathfunc`, `zsh/terminfo`, `zsh/zutil`, `zsh/computil`).
- **Acceptance predicates:**
  1. Differential suite passes >= 400 Zsh conformance tests (adapted from upstream `zsh` `Test/*.ztst` categories A through E, V, W) against `/usr/bin/zsh 5.9.2`.
  2. **Highlight-lookup gate:** 200x `_zsh_highlight_main__type` benchmark (real `zsh-syntax-highlighting` script!) runs in <= **3.00 ms** p50 (vs C `zsh` 9.47 ms and `zshrs` 24.64 ms, >3x faster).
  3. `/proc/self/status` confirms `Threads: 1` during `MULTIOS` execution.

## Phase 4: Local daily interactive Zsh (`osh-zle`, `osh-comp`, job control, content-addressed cache)

- **Crates:** `osh-zle`, `osh-comp`, cache module in `osh-vm`.
- **Deliverables:** Terminal job control (`tcsetpgrp`, `SIGTSTP`/`SIGCONT`, `fg`, `bg`, `jobs`, `disown`); prompt expansion (`%F`, `%K`, `%~`, `%n`, `%m`, `%(?...)`, `PROMPT_SUBST`, `RPROMPT`); ZLE line editor and widget ABI (`zle -N`, `bindkey`, `BUFFER`, `LBUFFER`, `RBUFFER`, `CURSOR`, `region_highlight`, `zle-line-init`, `zle-line-pre-redraw`, `zle-keymap-select`); completion engine (`compinit`, `compdef`, `compadd`, `compset`, `zstyle`, `$compstate`, `$words`, `$CURRENT`); content-addressed on-disk MIR/bytecode cache keyed by `(blake3(source), DialectId, SyntaxOptions, alias_fingerprint, IR_VERSION)` (zero binary `mtime` invalidation).
- **Acceptance predicates:**
  1. Local `~/.zshrc` runs cleanly in a real PTY with `starship` / `p10k`, `atuin`, `zsh-syntax-highlighting`, `zsh-autosuggestions`, and `fzf-tab` without errors.
  2. **Real `~/.zshrc` startup gate:** `osh -ic 'exit'` runs in <= **75 ms** cold and <= **60 ms** warm (beating C `zsh` 108.9 ms cold / 298.8 ms no-TTY warm) with RSS <= C `zsh`.
  3. PTY interactive latency check measures keystroke -> highlight -> Enter -> prompt render frame latency against C `zsh` (verifying the previously unmeasured interactive path).
  4. Non-interactive `osh -fc ':'` remains <= **0.80 ms** (confirming zero regression from lazy `osh-zle`/`osh-comp`).

## Phase 5: Multi-shell frontends (`osh-parse-bash`, `osh-parse-fish`) and cross-dialect interop

- **Crates:** `osh-parse-bash`, `osh-parse-fish` (plugging into unchanged `osh-hir` -> `osh-mir` -> `osh-vm` + `osh-jit-forge`).
- **Deliverables:** Native Bash frontend (`shopt`, sparse arrays, `declare -n` namerefs, `local` tombstones, `mapfile`, `PIPESTATUS`) and native Fish frontend (lexical block scoping, empty-annihilating Cartesian list concatenation, `$x[1..3 -1]`, `UniversalStore`, `--on-variable`/`--on-event`, `string`/`math` builtins); cross-dialect `source --dialect=<d>` and direct cross-dialect function calls sharing the Forge JIT pipeline.
- **Acceptance predicates:**
  1. Differential suites pass >= 150 Bash cases against host `bash` and >= 150 Fish cases against host `fish`.
  2. Cross-dialect tests confirm Zsh calling a Fish function and Bash sourcing a Zsh helper run natively in one `ShellState` with zero subprocess transpilation and full Phase 1 to Phase 4 Zsh gates remaining green.
