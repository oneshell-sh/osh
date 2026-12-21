# OneShell (`osh`)

A single-binary, BusyBox-style multicall shell written in Rust supporting **Zsh 5.9.2**, **Bash 5.3**, and **POSIX `sh`/`dash`**, featuring an interactive ZLE line editor, programmable completion, and an optional Tier-2 Forge JIT compiler.

## Compatibility Highlights

- **Zsh 5.9.2**
  - Upstream `.ztst` differential suite: **1443/1443 (100.0%, 0 timeouts)**
  - Official upstream `Test/ztst.zsh` harness: **59 pass, 1 skip** (`P01privileged.ztst`, root-only) across 65 files, including full `V11db_gdbm.ztst` (29/29)
  - Live parity with `/usr/bin/zsh`: zero missing `$builtins`, zero `$options` differences, exact `zmodload -Ld` dependency table
  - Full standard module coverage including `zsh/zprof`, `zsh/watch`, `zsh/attr`, `zsh/clone`, `zsh/net/tcp`, `zsh/net/socket`, `zsh/zftp`, `zsh/curses`, `zsh/db/gdbm`, `zsh/sched`, `zsh/pcre`, `zsh/regex`, `zsh/datetime`, `zsh/stat`, `zsh/system`, `zsh/zpty`, `zsh/zselect`, `zsh/zutil`, `zsh/mathfunc`, `zsh/parameter`, `zsh/param/private`, `zsh/termcap`, `zsh/terminfo`, `zsh/nearcolor`, and `zsh/zleparameter`
- **GNU Bash 5.3**
  - Official Bash 5.3 test suite: **86/86 pass, 0 differing lines**
  - Interactive support for `PROMPT_COMMAND` (string and array), `checkjobs`, `huponexit`, `checkwinsize`, `progcomp`, `progcomp_alias`, `no_empty_cmd_completion`, `globasciiranges`, `BASH_MONOSECONDS`, `BASH_LOADABLES_PATH`, and `gnu_errfmt`
- **Safety & Formal Verification**
  - `#![forbid(unsafe_code)]` across all crates except `osh-sys` and `osh-jit`
  - 7/7 TLA+ state-machine specs verified via `everystate`, 20/20 negative-control mutants, real Rust trace conformance (`everystate conform`), and Miri Tree Borrows checks

## Quick Start

### Install from a GitHub Release

```sh
scripts/install.sh --version v0.1.0
```

Supports `--dest <dir>` (default `~/.local/bin`), `--shims-dir <dir>`, `--no-shims`, and `--dry-run`. For private repositories, export `GITHUB_TOKEN` or `GH_TOKEN`, or ensure `gh` is authenticated.

### Build and Install from Source

```sh
scripts/install-local.sh
```

Uses native `~/.cargo/bin/cargo` with full LTO and `-C target-cpu=native` (supports `--pgo`, `--dest`, `--shims-dir`, `--no-shims`, `--dry-run`).

### Activate Multicall Shims

```sh
export PATH="$HOME/.local/libexec/osh:$PATH"
```

You can also invoke dialects explicitly:

```sh
osh --version
osh zsh -fc 'print -l $ZSH_VERSION'
osh bash -c 'echo $BASH_VERSION'
osh sh -c 'echo posix-via-zsh-emulation'
osh dash -c 'echo strict-posix'
```

## Workspace Layout

| Crate | Purpose |
| --- | --- |
| `osh-core` | Branded IDs, `SmallBytes`, `NulFreeBytes`, interner, dialect options |
| `osh-sys` | Isolated OS syscall boundary (`UnixWorld` and safe `MockWorld`) |
| `osh-hir` | Arena-based typed HIR and binary archive codec |
| `osh-pattern` | Glob, extglob, bracket, locale collation, and regex/PCRE matching |
| `osh-parse` | Multi-dialect lexer and parser (Zsh / Bash / POSIX) |
| `osh-state` | Per-session runtime state, scopes, jobs, modules, `zprof`, `zcurses`, `zgdbm`, `zftp` |
| `osh-jit` | MIR, optimizations, and Tier-2 Forge JIT backend |
| `osh-vm` | Bytecode compiler, stackless frame VM, expansion, assignments, OSR bridge |
| `osh-builtins` | Builtins and standard Zsh/Bash loadable module implementations |
| `osh-zle` | Interactive line editor, highlighting, keymaps, FD watch, and completion UI |
| `osh` | Multicall CLI entry point and interactive host wiring |

## Verification Commands

```sh
bash scripts/check-structure.sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
bash scripts/check-formal.sh --all
bash scripts/check-ztst.sh --osh target/release/osh
python3 scripts/run-bash-tests.py --shell target/release/osh
```

## License

Dual-licensed under MIT or Apache-2.0.
