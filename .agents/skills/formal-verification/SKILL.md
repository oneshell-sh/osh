---
name: formal-verification
description: Run and maintain bounded TLA+ formal verification (`everystate 0.4.6`) and real Rust trace conformance across `osh`'s six critical state machines (`HistFileSync`, `FgJobControl`, `OsrDeoptBridge`, `ZleFdWatchFairness`, `PipeAboveStdio`, `FdTableLifecycle`). Use before or after modifying `crates/osh/src/histfile.rs`, `crates/osh-vm/src/vm/jobs.rs`, `crates/osh-vm/src/vm/pipeline.rs`, `crates/osh-zle/src/editor.rs`, `crates/osh-vm/src/osr.rs`, `crates/osh-vm/src/osr/func_jit.rs`, `crates/osh-vm/src/osr/state_bridge.rs`, `crates/osh-zle/src/fd_watch.rs`, `crates/osh-state/src/private_fd.rs`, `crates/osh-vm/src/vm/fd_ops.rs`, or `crates/osh-vm/src/redir/frame.rs`, or when asked to recheck invariants.
---

# `osh` Formal Verification

`osh` formally verifies the six runtime state machines where ordering, error-rollback, or partial-write bugs silently destroy user history, wedge interactive terminals, corrupt shell variables across JIT deopt, starve keyboard input, clobber stdio descriptors, or leak/corrupt private file descriptors under `EMFILE`. All checks use bounded TLA+ model checking plus real Rust trace conformance via `everystate 0.4.6` (never `kani` or `cbmc`).

## Sync record

- `sync_commit`: `12bbe472a7ba1d14db52e784aa33fc25d218bac3` (verified clean against all 6 TLA+ specs, 18 negative-control mutants, and 7 real Rust conformance suites after the editor was lent to `ShellState` for user widgets in `editor.rs` / `fd_watch.rs`, and after OSR / whole-function entry guards gained `str_entry` canonical-text checks and unquoted-argument checks in `state_bridge.rs` / `func_jit.rs`, and after OSR gained in-place array writes with rollback in `array_access.rs` / `osr_rt/arrays.rs` and `writeback_condition_effects` on a clean exit before the body runs, and after arithmetic containing expansions began compiling under the same canonical-text guard in `expanded_text.rs`, and after `[` and `test` began compiling with unquoted-operand checks in `simple_cmd.rs`, and after `state_bridge.rs` / `func_jit.rs` began reading stored integers through `stored_int` and `array_access.rs` began evaluating values and subscripts in Bash's order, and after every stored value began going through `store_attr.rs`).
- Whenever any covered file changes after `sync_commit`, re-run `scripts/check-formal.sh --all`, inspect any violation or conformance diff against the code, and advance `sync_commit` only after confirming the model and trace harness still describe the code at the new commit.

## Coverage map

| Area | Covered files & symbols | Tool | Property & harm prevented | Bounds & exclusions |
|---|---|---|---|---|
| `$HISTFILE` cross-session sync | `crates/osh/src/histfile.rs` (`HistFileTracker`, `DiskHistState`, `on_startup`, `on_pre_prompt`, `on_post_command`, `on_exit`, `sync_locked`, `unsaved_entries`, `finish_sync`) | `everystate 0.4.6` (`docs/tla/HistFileSync.tla`, 3 negative-control mutants) + `everystate conform` (`crates/osh/tests/tla_conformance.rs::real_histfile_sync_trace_conforms_to_tla_spec`) | Prevents overwriting an unreadable `$HISTFILE`, overwriting an existing `$HISTFILE` on `NO_APPEND_HISTORY` exit after a startup read failure, advancing `imported_file_size` past unread foreign entries after a failed pre-append sync, losing committed local history under append/share modes, and regressing `last_persisted_id`. | Bounds to 2 sessions (`Sessions = {1, 2}`), `MaxEntries = 2` local commands per session (`MaxDisk = 5`). Excludes `HIST_SAVE_NO_DUPS` / `$SAVEHIST` truncation arithmetic, byte-level `EXTENDED_HISTORY` parsing, and OS `flock` kernel semantics (covered by `crates/osh/tests/histfile_sync.rs`). |
| Interactive TTY job control & raw mode | `crates/osh-vm/src/vm/jobs.rs` (`FgJobControl::{enter, attach_child, reclaim_tty, wait_children}`), `crates/osh-zle/src/editor.rs` (`RawModeGuard::{enter, restore_now, Drop}`) | `everystate 0.4.6` (`docs/tla/FgJobControl.tla`, 3 negative-control mutants) + `everystate conform` (`crates/osh/tests/tla_conformance.rs::real_fg_job_control_trace_conforms_to_tla_spec`) | Prevents leaving a stopped or failed foreground job owning the controlling TTY (`tcsetpgrp`), dropping a `WUNTRACED`-stopped job without registering it in `state.jobs`, and exiting `ZleEditor::read_line` with the terminal stuck in raw mode after a transient `tcsetattr` restore failure. | Models a single controlling TTY, one active foreground job, and `RawModeGuard` retry-on-drop. Excludes multi-process pipeline race windows between `fork` and `setpgid`, and real PTY kernel signals (covered by `crates/osh/tests/pty_jobctl_tui.rs`). |
| Tier-2 Forge OSR deopt & writeback bridge | `crates/osh-vm/src/osr.rs` (`try_osr_backedge`, `exec_loop_backedge`), `crates/osh-vm/src/osr/state_bridge.rs` (`state_allows_osr`, `populate_and_validate_osr_inputs`, `writeback_osr_outputs`), `crates/osh-vm/src/osr/lower.rs` (`body_ran_slot`) | `everystate 0.4.6` (`docs/tla/OsrDeoptBridge.tla`, 2 negative-control mutants) + `everystate conform` (`crates/osh/tests/tla_conformance.rs::real_osr_deopt_bridge_trace_conforms_to_tla_spec`, `real_osr_entry_deopt_zero_iter_conforms_to_tla_invariant`) | Prevents reviving an unwritten conditional variable (`dirty_slot == 0`), mutating `ShellState` during a 0-iteration entry deopt (`DeoptScopeEpochChanged` / `DeoptSignalPending` before body execution), and diverging from Tier-1 reference values on clean loop exit. | Bounds to `MaxIter = 3` OSR iterations with one unconditional and one conditional variable. Excludes native x86-64 codegen, associative-array mutation, indexed-array writes and their rollback, and glob/trim pattern semantics (covered by `crates/osh/tests/osr_e2e.rs`, `osr_array_write_parity.rs`, and `bug_properties_runtime.rs`). |
| ZLE `zle -F` multiplexing & signal mask | `crates/osh-zle/src/fd_watch.rs` (`poll_and_dispatch_fds`, `MAX_CONSECUTIVE_FD_ERRORS = 4`, `MAX_BURST_FD_CYCLES = 16`), `crates/osh-zle/src/editor.rs` (`defer_fd_unread`, `fd_injected_unread`), `crates/osh-zle/src/input.rs` (`ZLE_SIGNAL_MASK`) | `everystate 0.4.6` (`docs/tla/ZleFdWatchFairness.tla`, 3 negative-control mutants) + `everystate conform` (`crates/osh/tests/tla_conformance.rs::real_zle_fd_watch_trace_conforms_to_tla_spec`) | Prevents falsely evicting healthy watched fd handlers, infinite busy-spins from failing handlers past 4 consecutive non-zero exits, noisy `zle -U` fd callbacks from starving ready `Fd::STDIN` input, and ZLE signal polling from swallowing non-ZLE user-trapped signals like `SIGUSR1`. | Bounds burst cap to `MaxBurst = 4` (scaling `MAX_BURST_FD_CYCLES = 16`) with one watched fd and `MaxErrors = 4`. Excludes multi-fd ordering ties, `poll(2)` wall-clock 25 ms backoff timing, and UTF-8 / CSI decoding. |
| Pipe allocation above stdio | `crates/osh-vm/src/vm/fd_ops.rs` (`pipe_above_stdio`) | `everystate 0.4.6` (`docs/tla/PipeAboveStdio.tla`, 2 negative-control mutants) + `everystate conform` (`crates/osh/tests/tla_conformance.rs::real_pipe_above_stdio_trace_conforms_to_tla_spec`) | Prevents returning a capture pipe descriptor on `Fd(0..=2)` when stdio descriptors are closed, leaking already-lifted descriptors when the second `dup_high_cloexec` fails, and closing any caller-owned open descriptor. | Exhaustively checks all `2^6 = 64` initial FD subsets over `0..=5`. Excludes `FD_CLOEXEC` kernel inheritance across `execve` and OS descriptor limits above 5 (covered by `crates/osh/tests/cmd_subst_safety.rs`). |
| Transactional FD ownership & reservation rollback | `crates/osh-state/src/private_fd.rs` (`PrivateFdTable`, `PrivateFdHandle`, `ActiveProcSub`), `crates/osh-vm/src/vm/fd_ops.rs` (`check_user_fd`, `dup_high_unreserved`, `dup_protected_slot`, `lift_to_protected_slot`, `promote_private_fd`, `relocate_private_fd`), `crates/osh-vm/src/redir/frame.rs` (`SavedFdFrame`) | `everystate 0.4.6` (`docs/tla/FdTableLifecycle.tla`, 5 negative-control mutants) + `everystate conform` (`crates/osh/tests/tla_conformance/fd_lifecycle.rs::real_fd_table_lifecycle_trace_conforms_to_tla_spec`) | Prevents placing private FDs into active `SavedFdFrame` restore targets or pending pre-expansion command targets, requiring fresh FD allocations during `SavedFdFrame::restore` under `EMFILE`, dropping original `FD_CLOEXEC` flags on restore or `get_cloexec` failure, and exposing live private FDs to user FD probes. | Bounds to `Fds = 0..5` (`MinPrivate = 3`, matching tight `RLIMIT_NOFILE = 6` emergency fallback), 1 active `SavedFdFrame`, 1 private anchor handle, and two-phase `pendingTargets` / `reservedFds`. Excludes multi-level nested frame refcounts, `MULTIOS` helper forks, and `fork_subshell` child sanitization (covered by `wave28_unified_fd_architecture.rs`, `wave29_root_cause_invariants.rs`, and `wave30_codex_closure.rs`). |

## Commands

- Full suite (6 TLA+ specs + 18 negative-control mutants + 7 real Rust trace conformance tests):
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
  - Fixed structurally via `OsrSlotLayout::body_ran_slot` (set only on committed chunk exit, `break`, or non-strip-mined latch — zero inner-loop instructions) guarding `writeback_osr_outputs`. Now verified active in `real_osr_entry_deopt_zero_iter_conforms_to_tla_invariant`.

## Distinguishing real bugs from model drift

1. **Mutant gate (`--tla`)**: Every config in `docs/tla/mutants/*.cfg` (18 total) flips one safety guard (`AllowOverwriteUnreadable`, `AllowAdvanceCursorOnFailedSync`, `AllowOverwriteAfterStartupFailure`, `SkipTtyReclaimOnStop`, `SkipStopRegistration`, `DropRawModeWithoutRestore`, `WritebackUnwrittenConditional`, `WritebackOnEntryDeopt`, `EvictHealthyHandler`, `SkipErrorEviction`, `FdStarveStdin`, `AllowStdioFd`, `LeakReadFdOnDupError`, `AllowPrivateInReserved`, `AllowPrivateInPending`, `DropOrigCloexecOnRestore`, `SkipPrivateVisibilityGuard`, `IgnoreGetCloexecErr`) and MUST exit `12`. If any mutant exits `0`, the invariant or spec drifted and must be repaired before trusting a pass.
2. **Trace conformance (`--conform`)**: When `everystate conform` rejects a trace recorded from real `osh` code, compare the printed variable diff against the real code path. If the code broke the promise (like Finding B7), fix the code (or keep the finding open); never weaken the invariant to force a pass. If an intentional protocol redesign changed a valid transition, update the `.tla` model and trace harness together, verify every mutant still exits `12`, and advance `sync_commit`.

## Maintenance

Use `/maintain-formal-verification-skill` after merges or refactors that touched covered files without re-running `scripts/check-formal.sh --all`.
