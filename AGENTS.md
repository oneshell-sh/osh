# Repository Agent Rules (`osh`)

Enable the tracked pre-commit hook on fresh clones:

```sh
git config core.hooksPath .githooks
```

| Rule | Enforced by |
| --- | --- |
| `unsafe` only in `osh-sys` and `osh-jit`; all other crates declare `#![forbid(unsafe_code)]` | `scripts/check-structure.sh` (#1, #2) + `.githooks/pre-commit` + CI |
| `<= 750` lines per `.rs` file | `scripts/check-structure.sh` (#3) + `.githooks/pre-commit` + CI |
| Zero `.unwrap()` calls in non-test production code (`crates/*/src/**/*.rs`, `build.rs`) | `scripts/check-structure.sh` (#4) + `.githooks/pre-commit` + CI |
| `osh-builtins` imports only allowlisted seam symbols from `osh-vm` | `scripts/check-structure.sh` (#5) + `.githooks/pre-commit` + CI |
| Domain-only `.rs` filenames and symbols (`fn`/`mod`/`struct`/`enum`) — no `waveN`, `wNN`, `codex`, `claude`, `gemini`, `challenger`, `audit_wave`, `findingN`, `p1_1`, `highN`/`mediumN`/`lowN` | `scripts/check-structure.sh` (#6) + `.githooks/pre-commit` + CI |
| Workspace and per-crate line/function/region coverage stays above committed floors | `scripts/check-coverage.sh` + `scripts/coverage-baseline.json` + CI `coverage` job |
