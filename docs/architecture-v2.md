# `osh` architecture v2 (Shape A — living contract)

Adopted in `/pstack:architect` on `2026-12-31` to resolve the 5 internal seam and state-coupling
fractures inside the existing 11-crate lower-triangular DAG without prematurely locking dirty
seams into new cross-crate public APIs. Mirrors [osh-blood `docs/architecture-v2.md`](https://github.com/oneshell-sh/osh-blood/blob/main/docs/architecture-v2.md).

## Baseline metrics (before Phase 1, `main @ 1ea9069`)

| Metric | Baseline | Notes |
| --- | ---: | --- |
| Production `.rs` files / LOC | `563` / `222,179` | Total with tests: `740` / `288,977` |
| Files near `750`-LOC cap (`>= 700` LOC) | `70` | `15` files crammed at `746–750` LOC |
| `#[path = ...]` directives | `26` across `15` files | Horizontal cap-pressure splits |
| `EvalHost<W>` trait methods | `19` | `9` were VM-internal default helpers; `3` had `too_many_arguments` |
| `CoreState` / `SessionState` `pub` fields | `64/64` and `26/26` | Raw state penetration across crates |
| `.core.options` / `.core.scopes` hits | `1,248` (`206` files) / `701` (`149` files) | Direct internal field access |
| Raw `dialect ==/!= DialectId::` hits | `351` across `103` files | `DialectCaps` existed (`156` hits) with no ratchet |
| Production `waitpid`/`wait_pid` outside `osh-sys` | `12` files across `4` crates | No allowlist or single non-blocking reap entry |
| Root `.rs` files (`osh-state` / `osh` / `osh-builtins`) | `48` / `31` / `30` | Flat god-roots |
| Library-mode runtime hooks | `main.rs` only | `ShellSession::from_state` skipped `register_bash_*` |

## Target single-owner facades (Shape A)

1. **`EvalHost<W>` + `BuiltinServices` (`osh-vm`)**
   - `EvalHost<W>` narrows to the `10` genuine host callbacks (`eval_bytes`, `source_file`,
     `exec_hir_unit`, `call_function`, `expand_text`, `param_elements`, `eval_autoload_bytes`,
     `compile_zwc_file`, `is_set`, `eval_arith`).
   - `BuiltinServices` (`crates/osh-vm/src/builtin_services.rs`) hosts the `9` stateless VM-internal
     helpers (`store_text`, `element_text`, `eval_store_value`, `eval_element_value`,
     `expand_prompt`, `run_trap_text`, `report_arith_error`, `read_zwc_manifest`,
     `spawn_external_fg`) as associated functions and joins Gate #5's seam allowlist.
2. **`EvalPolicy` (`osh-core` + `osh-state`)**
   - Single `Copy` runtime policy snapshot derived from `ShellOptions` + `DialectCaps`, exposed via
     `ShellOptions::eval_policy(&self)` and `ShellState::eval_policy(&self)`.
3. **`ChildReaper` (`osh-state/src/job_ops.rs`)**
   - Single non-blocking child-reaping entry point (`reap_all_nonblocking`) backed by Gate #8
     auditing every production `waitpid`/`wait_pid` file outside `osh-sys`.
4. **`VarStore` facade (Phase 2)**
   - Single write owner encapsulating `tied_vars`, `readonly`, `integer`, `allexport`, and special
     parameter hooks, gradually retiring raw `.core.scopes` writes.
5. **Internal sub-domain DAGs (Phases 2–4)**
   - `osh-vm` 5-domain one-way DAG (`arith`/`cond` -> `expand` -> `redir`/`jobs` -> `bytecode`/`osr` -> `vm`).
   - `osh-state` 5-subdomain layout (`core`, `scope`, `options`, `proc`, `modules`).
   - `osh` 5-subdomain layout (`cli`, `runtime`, `repl`, `host`, `agent`).

## 4-phase migration roadmap & static ratchets (`scripts/check-structure.sh`)

- **Phase 1 — Seam & policy boundaries:** `ensure_runtime_hooks_registered()` in `ShellSession`,
  `EvalHost` split (`19 -> 10`) + `BuiltinServices`, `EvalPolicy`, `reap_all_nonblocking`,
  Gate #8 (`waitpid` allowlist outside `osh-sys`), Gate #9 (raw `dialect ==/!= DialectId::` ratchet).
- **Phase 2 — `osh-state` encapsulation & de-flattening:** `VarStore` facade, `CoreState`/`SessionState`
  accessors, 5-subdomain reorganization, Gate #10 (no new `#[path = ...]` / overflow filenames).
- **Phase 3 — `osh-vm` internal 5-domain DAG:** eliminate `expand -> vm`/`osh_jit`, `arith -> vm`,
  `redir/frame -> waitpid`, and `bytecode -> vm` reverse edges; Gate #11 (`osh-vm` DAG + `vm/jobs` ratchet).
- **Phase 4 — `osh` composition root & doc alignment:** organize `osh/src/` into 5 subdomains and
  refresh `docs/architecture.md` metrics and Mermaid diagram.

## Deviation log

| Date | Unit | Deviation from sketch | Accepted by |
| --- | --- | --- | --- |
| 2026-12-31 | Phase 1 | `EvalHost<W>` narrowed `19 -> 10` methods; `9` stateless VM helpers moved to `BuiltinServices` (`crates/osh-vm/src/builtin_services.rs`, added to Gate #5 allowlist, `13` `osh-builtins` caller files migrated, 2 unused `_host` params prefixed). `ensure_runtime_hooks_registered()` (`std::sync::Once`) wired into `ShellSession::from_state` and `main.rs` with library-mode test. Added `EvalPolicy` (`osh-core` + `osh-state`) and `reap_all_nonblocking()` (`osh-state/src/job_ops.rs`). Gate #8 (`waitpid`/`wait_pid` outside `osh-sys`) locked at exact **`11`** prod files (`kill.rs` only matched comments/strings/tests). Gate #9 (raw `dialect ==/!= DialectId::`) locked at **`<= 335`** (sanitizer-stripped count). Verified: `check-structure.sh`, `cargo fmt --all --check`, `clippy -D warnings`, `doctests` (`14/14`), `rustdoc -D warnings`, `check-formal.sh --all` (`7/7` TLA+ models + `20/20` mutants + conform), and `conformance/run.py --edition rust --suite ci` (`170/170` + `6/6`). | Merged (`osh#34` → `a8258cb`) |
| 2026-12-31 | Phase 2 | De-flattened `crates/osh-state/src/` from `48` root prod files to **`2`** (`lib.rs`, `histfile.rs`) + **`5`** domain subdomains (`core/`, `scope/`, `options/`, `proc/`, `modules/`); retired `zsh_ext.rs` → `modules/zsh_tables.rs` (migrated all `14` files referencing `zsh_ext`, no legacy alias). Added `VarStore` / `VarStoreRef` facade (`crates/osh-state/src/scope/var_store.rs`) + `options()`/`options_mut()`/`eval_policy()`/`vars()`/`vars_mut()` accessors on `CoreState` and `ShellState`; migrated `read.rs` (`3` sites) and `osh-state` crate doctest. Updated Gate #8 path (`proc/job_ops.rs`) and added **Gate #10** (`#[path = ...]` ratchet **`<= 20`**, overflow-filename allowlist exact **`4`** files). | Merged (`osh#35` → `679c940`) |
| 2026-12-31 | Phase 3 | Moved `has_backref_or_match_flag` from `osh-jit` to `osh-pattern` (re-exported by `osh-jit` for API compatibility), eliminating the `expand -> osh_jit` edge. Removed all `8` production `#[path = ...]` directives in `osh-vm` (`bytecode/codec/*`, `expand/lazy_params/*`, sibling `vm/{funsub,jobs,pipeline_stage}`), tightening Gate #10 **`20 -> 12`** (`osh-vm` = `0`). Added **Gate #11** enforcing `osh-vm` zero `#[path = ...]`, `osh_jit` confinement (`osr.rs`/`osr/**`/`vm.rs`/`vm/trace.rs`), internal domain purity (`arith`/`cond`/`expand`/`bytecode`), and `ALLOWED_VM_PROC_FILES` (exact **`14`** files). | Merged (`osh#36` → `9a546ad`) |
| 2026-12-31 | Phase 4 + Interrogate fixes | De-flattened `crates/osh/src/` from `31` root prod files to **`2`** (`lib.rs`, `main.rs`) + **`5`** Rust-2024 subdomains (`cli/`, `runtime/`, `repl/`, `host/`, `agent/`), removing the last `2` `#[path = ...]` in `osh` (Gate #10 **`12 -> 10`**, Gate #11a extended to `osh`). Fixed all 4 `/pstack:interrogate` findings: ① `EvalPolicy::from_options` derives `null_glob` from `matches!(no_match, NoMatchPolicy::NullGlob)` (Bash `failglob + nullglob` regression test); ② `reap_all_nonblocking()` removes duplicate `reap_detached_procsubs`, guards `reap_inherited_zombies` when tracked jobs are live, and is wired into `interactive.rs` + `startup.rs`; ③ Gates #4 & #8–#11 use exact `is_test_rs(path)` (scanning `test_expr.rs` & `file_test.rs`, Gate #9 corrected `335 -> 344`); ④ Gate #11c catches grouped `use crate::{...}` and relative `super::` imports (verified via negative-control probe). Refreshed `docs/architecture.md` to live counts (`576` prod files / `222,787` LOC). **Architecture v2 (Phases 1–4) complete.** | Verified locally (PR pending CI) |
