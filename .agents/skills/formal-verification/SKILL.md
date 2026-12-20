---
name: formal-verification
description: Run and maintain bounded TLA+ formal verification (`everystate 0.4.6`) and real Rust trace conformance across `osh`'s seven critical state machines (`HistFileSync`, `FgJobControl`, `OsrDeoptBridge`, `ZleFdWatchFairness`, `PipeAboveStdio`, `FdTableLifecycle`, `JitCodeArenaLifecycle`). Use before or after modifying `crates/osh/src/histfile.rs`, `crates/osh-vm/src/vm/jobs.rs`, `crates/osh-vm/src/vm/pipeline.rs`, `crates/osh-zle/src/editor.rs`, `crates/osh-vm/src/osr.rs`, `crates/osh-vm/src/osr/func_jit.rs`, `crates/osh-vm/src/osr/state_bridge.rs`, `crates/osh-zle/src/fd_watch.rs`, `crates/osh-state/src/private_fd.rs`, `crates/osh-vm/src/vm/fd_ops.rs`, `crates/osh-vm/src/redir/frame.rs`, or `crates/osh-jit-forge/src/arena.rs`, or when asked to recheck invariants.
---

# `osh` Formal Verification

`osh` formally verifies the seven runtime state machines where ordering, error-rollback, partial-write, or W^X/use-after-unmap bugs silently destroy user history, wedge interactive terminals, corrupt shell variables across JIT deopt, starve keyboard input, clobber stdio descriptors, leak/corrupt private file descriptors under `EMFILE`, or violate JIT code-arena safety. All checks use bounded TLA+ model checking plus live observer-driven real Rust trace conformance via `everystate 0.4.6` (never `kani` or `cbmc`).

## Sync record

- `sync_commit`: `1afce50` (verified clean against all 7 TLA+ specs, 20 negative-control mutants, and 8 live observer-driven Rust conformance suites under `crates/osh/tests/tla_conformance/` after replacing all static JSONL arrays with real observer hooks matching `ArenaObserver`).
- Whenever any covered file changes after `sync_commit`, re-run `scripts/check-formal.sh --all`, inspect any violation or conformance diff against the code, and advance `sync_commit` only after confirming the model and trace harness still describe the code at the new commit.

## Coverage map

| Area | Covered files & symbols | Tool | Property & harm prevented | Bounds & exclusions |
|---|---|---|---|---|
| `$HISTFILE` cross-session sync | `crates/osh/src/histfile.rs` (`HistFileTracker`, `DiskHistState`, `on_startup`, `on_pre_prompt`, `on_post_command`, `on_exit`, `sync_locked`, `unsaved_entries`, `finish_sync`) | `everystate 0.4.6` (`docs/tla/HistFileSync.tla`, 3 negative-control mutants) + `everystate conform` (`crates/osh/tests/tla_conformance/histfile_sync.rs::real_histfile_sync_trace_conforms_to_tla_spec`) | Prevents overwriting an unreadable `$HISTFILE`, overwriting an existing `$HISTFILE` on `NO_APPEND_HISTORY` exit after a startup read failure, advancing `imported_file_size` past unread foreign entries after a failed pre-append sync, losing committed local history under append/share modes, and regressing `last_persisted_id`. | Bounds to 2 sessions (`Sessions = {1, 2}`), `MaxEntries = 2` local commands per session (`MaxDisk = 5`). Excludes `HIST_SAVE_NO_DUPS` / `$SAVEHIST` truncation arithmetic, byte-level `EXTENDED_HISTORY` parsing, and OS `flock` kernel semantics (covered by `crates/osh/tests/histfile_sync.rs`). |
| Interactive TTY job control & raw mode | `crates/osh-vm/src/vm/jobs.rs` (`FgJobControl::{enter, attach_child, reclaim_tty, wait_children}`), `crates/osh-zle/src/editor.rs` (`RawModeGuard::{enter, restore_now, Drop}`) | `everystate 0.4.6` (`docs/tla/FgJobControl.tla`, 3 negative-control mutants) + `everystate conform` (`crates/osh/tests/tla_conformance/fg_job_control.rs::real_fg_job_control_trace_conforms_to_tla_spec`) | Prevents leaving a stopped or failed foreground job owning the controlling TTY (`tcsetpgrp`), dropping a `WUNTRACED`-stopped job without registering it in `state.jobs`, and exiting `ZleEditor::read_line` with the terminal stuck in raw mode after a transient `tcsetattr` restore failure. | Models a single controlling TTY, one active foreground job, and `RawModeGuard` retry-on-drop. Excludes multi-process pipeline race windows between `fork` and `setpgid`, and real PTY kernel signals (covered by `crates/osh/tests/pty_jobctl_tui.rs`). |
| Tier-2 Forge OSR deopt & writeback bridge | `crates/osh-vm/src/osr.rs` (`try_osr_backedge`, `exec_loop_backedge`), `crates/osh-vm/src/osr/state_bridge.rs` (`state_allows_layout`, `NativeFrame::load`, `NativeFrame::store`), `crates/osh-vm/src/osr/layout.rs` (`ControlSlots::body_ran`) | `everystate 0.4.6` (`docs/tla/OsrDeoptBridge.tla`, 2 negative-control mutants) + `everystate conform` (`crates/osh/tests/tla_conformance/osr_deopt.rs::real_osr_deopt_bridge_trace_conforms_to_tla_spec`, `real_osr_entry_deopt_zero_iter_conforms_to_tla_invariant`) | Prevents reviving an unwritten conditional variable (`dirty_slot == 0`), mutating `ShellState` during a 0-iteration entry deopt (`DeoptScopeEpochChanged` / `DeoptSignalPending` before body execution), and diverging from Tier-1 reference values on clean loop exit. | Bounds to `MaxIter = 3` OSR iterations with one unconditional and one conditional variable. Excludes native x86-64 codegen, associative-array mutation, indexed-array writes and their rollback, and glob/trim pattern semantics (covered by `crates/osh/tests/osr_e2e.rs`, `osr_array_write_parity.rs`, and `bug_properties_runtime.rs`). |
| ZLE `zle -F` multiplexing & signal mask | `crates/osh-zle/src/fd_watch.rs` (`poll_and_dispatch_fds`, `MAX_CONSECUTIVE_FD_ERRORS = 4`, `MAX_BURST_FD_CYCLES = 16`), `crates/osh-zle/src/editor.rs` (`defer_fd_unread`, `fd_injected_unread`), `crates/osh-zle/src/input.rs` (`ZLE_SIGNAL_MASK`) | `everystate 0.4.6` (`docs/tla/ZleFdWatchFairness.tla`, 3 negative-control mutants) + `everystate conform` (`crates/osh/tests/tla_conformance/zle_fd_watch.rs::real_zle_fd_watch_trace_conforms_to_tla_spec`) | Prevents falsely evicting healthy watched fd handlers, infinite busy-spins from failing handlers past 4 consecutive non-zero exits, noisy `zle -U` fd callbacks from starving ready `Fd::STDIN` input, and ZLE signal polling from swallowing non-ZLE user-trapped signals like `SIGUSR1`. | Bounds burst cap to `MaxBurst = 4` (scaling `MAX_BURST_FD_CYCLES = 16`) with one watched fd and `MaxErrors = 4`. Excludes multi-fd ordering ties, `poll(2)` wall-clock 25 ms backoff timing, and UTF-8 / CSI decoding. |
| Pipe allocation above stdio | `crates/osh-vm/src/vm/fd_ops.rs` (`pipe_above_stdio`) | `everystate 0.4.6` (`docs/tla/PipeAboveStdio.tla`, 2 negative-control mutants) + `everystate conform` (`crates/osh/tests/tla_conformance/pipe_above_stdio.rs::real_pipe_above_stdio_trace_conforms_to_tla_spec`) | Prevents returning a capture pipe descriptor on `Fd(0..=2)` when stdio descriptors are closed, leaking already-lifted descriptors when the second `dup_high_cloexec` fails, and closing any caller-owned open descriptor. | Exhaustively checks all `2^6 = 64` initial FD subsets over `0..=5`. Excludes `FD_CLOEXEC` kernel inheritance across `execve` and OS descriptor limits above 5 (covered by `crates/osh/tests/cmd_subst_safety.rs`). |
| Transactional FD ownership & reservation rollback | `crates/osh-state/src/private_fd.rs` (`PrivateFdTable`, `PrivateFdHandle`, `ActiveProcSub`), `crates/osh-vm/src/vm/fd_ops.rs` (`check_user_fd`, `dup_high_unreserved`, `dup_protected_slot`, `lift_to_protected_slot`, `promote_private_fd`, `relocate_private_fd`), `crates/osh-vm/src/redir/frame.rs` (`SavedFdFrame`) | `everystate 0.4.6` (`docs/tla/FdTableLifecycle.tla`, 5 negative-control mutants) + `everystate conform` (`crates/osh/tests/tla_conformance/fd_lifecycle.rs::real_fd_table_lifecycle_trace_conforms_to_tla_spec`) | Prevents placing private FDs into active `SavedFdFrame` restore targets or pending pre-expansion command targets, requiring fresh FD allocations during `SavedFdFrame::restore` under `EMFILE`, dropping original `FD_CLOEXEC` flags on restore or `get_cloexec` failure, and exposing live private FDs to user FD probes. | Bounds to `Fds = 0..5` (`MinPrivate = 3`, matching tight `RLIMIT_NOFILE = 6` emergency fallback), 1 active `SavedFdFrame`, 1 private anchor handle, and two-phase `pendingTargets` / `reservedFds`. Excludes multi-level nested frame refcounts, `MULTIOS` helper forks, and `fork_subshell` child sanitization (covered by `wave28_unified_fd_architecture.rs`, `wave29_root_cause_invariants.rs`, and `wave30_codex_closure.rs`). |
| JIT code-arena W^X & active-frame reclamation | `crates/osh-jit-forge/src/arena.rs` (`CodeArena`), `crates/osh-jit-forge/src/arena/trace.rs` (`ArenaObserver`, `ArenaTraceEvent`) | `everystate 0.4.6` (`docs/tla/JitCodeArenaLifecycle.tla`, 2 negative-control mutants) + `everystate conform` (`crates/osh/tests/tla_conformance/jit_arena.rs::real_jit_code_arena_lifecycle_trace_conforms_to_tla_spec`) | Prevents simultaneous writable+executable code pages (`StrictWX`), patching an immutable entry stub page after sealing, and unmapping a code chunk while an execution frame is still active inside it (`NoUnmapWhileActive`). | Bounds to `MaxChunks = 2`, `ChunkSize = 2`, `MaxBudget = 4`. Excludes multi-threaded concurrent compilation and OS-level `mprotect` / `munmap` kernel paging. |

## Commands

- Full suite (7 TLA+ specs + 20 negative-control mutants + 8 real Rust trace conformance tests):
  ```bash
  ./scripts/check-formal.sh --all
  ```
- TLA+ model checking + negative-control mutant gate only:
  ```bash
  ./scripts/check-formal.sh --tla
  ```
- Real Rust trace conformance (`everystate conform`) only:
  ```bash
  ./scripts/check-formal.sh --conform
  ```

## Reading TLA+ results

Always interpret every `everystate` result with the pstack `/statechart` skill so invariant violations are presented as their shortest step-by-step counterexample in `osh`'s own words and passing models can be visualized as state charts.

## Resolved formal findings

- **Finding B7 — OSR 0-iteration entry-deopt writeback (CLOSED)**:
  - `everystate conform` originally caught `crates/osh-vm/src/osr.rs:305` violating `OsrDeoptBridge::NoPartialWriteOnEntryDeopt` when `DeoptSignalPending` fired at `LoopHeader` before any OSR body iteration ran (`Tier-1=0|042|scalar` vs `Forge-OSR=1|42|integer`).
  - Fixed structurally via `OsrSlotLayout::body_ran_slot` (set only on committed chunk exit, `break`, or non-strip-mined latch — zero inner-loop instructions) guarding `NativeFrame::store`. Now verified active in `real_osr_entry_deopt_zero_iter_conforms_to_tla_invariant`.

## Distinguishing real bugs from model drift

1. **Mutant gate (`--tla`)**: Every config in `docs/tla/mutants/*.cfg` (20 total) flips one safety guard (`AllowOverwriteUnreadable`, `AllowAdvanceCursorOnFailedSync`, `AllowOverwriteAfterStartupFailure`, `SkipTtyReclaimOnStop`, `SkipStopRegistration`, `DropRawModeWithoutRestore`, `WritebackUnwrittenConditional`, `WritebackOnEntryDeopt`, `EvictHealthyHandler`, `SkipErrorEviction`, `FdStarveStdin`, `AllowStdioFd`, `LeakReadFdOnDupError`, `AllowPrivateInReserved`, `AllowPrivateInPending`, `DropOrigCloexecOnRestore`, `SkipPrivateVisibilityGuard`, `IgnoreGetCloexecErr`, `AllowWXOverlap`, `UnmapActiveFrame`) and MUST exit `12`. If any mutant exits `0`, the invariant or spec drifted and must be repaired before trusting a pass.
2. **Trace conformance (`--conform`)**: When `everystate conform` rejects a trace recorded from real `osh` code, compare the printed variable diff against the real code path. If the code broke the promise (like Finding B7), fix the code (or keep the finding open); never weaken the invariant to force a pass. If an intentional protocol redesign changed a valid transition, update the `.tla` model and trace harness together, verify every mutant still exits `12`, and advance `sync_commit`.

## Maintenance

Use `/maintain-formal-verification-skill` after merges or refactors that touched covered files without re-running `scripts/check-formal.sh --all`.
