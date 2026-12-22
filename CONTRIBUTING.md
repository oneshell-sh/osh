# Contributing to OneShell (`osh`)

Thank you for contributing to OneShell. Building from source requires Rust 1.88 or later (edition 2024).

Before opening a pull request, keep changes scoped to the appropriate crate boundary, avoid adding `unsafe` outside `osh-sys` and `osh-jit`, avoid production `.unwrap()` calls, and run the verification suite below. See [docs/architecture.md](docs/architecture.md) for the crate DAG and design invariants.

## Workspace layout

| Crate | Responsibility |
| --- | --- |
| `osh-core` | Branded IDs, `SmallBytes`, `NulFreeBytes`, interner, `ShellOptions`, and `BashQuoter` |
| `osh-sys` | Isolated OS syscall boundary (`UnixWorld` and `MockWorld`) |
| `osh-hir` | Arena-based typed HIR and lazy `rkyv` binary archive |
| `osh-pattern` | Glob, extglob, bracket, locale collation, ERE, and PCRE matching |
| `osh-parse` | Multi-dialect lexer and parser for Zsh, Bash, and POSIX |
| `osh-state` | Runtime state, scopes, jobs, history sync, modules, `zprof`, `zcurses`, `zgdbm`, and `zftp` |
| `osh-jit` | Compact SSA MIR, six optimization passes, and Tier-2 Forge JIT backend |
| `osh-vm` | Bytecode compiler, stackless frame VM, expansion, assignments, and OSR bridge |
| `osh-builtins` | Builtins and standard Zsh and Bash loadable module implementations |
| `osh-zle` | Interactive line editor, syntax highlighting, keymaps, FD watch, and completion UI |
| `osh` | Multicall CLI entry point, session wiring, and disk bytecode cache |

## Verification

Run the local verification suite from the repository root:

```sh
bash scripts/check-structure.sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked
cargo test --workspace --locked
bash scripts/check-formal.sh --all
cargo build --release --locked --bin osh
bash scripts/check-ztst.sh --osh target/release/osh
python3 scripts/run-bash-tests.py --shell target/release/osh
cargo audit
cargo deny --offline check licenses bans sources advisories
```

On Linux, `check-ztst.sh` requires `zsh` and `run-bash-tests.py` requires `bwrap` (`bubblewrap`).
