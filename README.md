# OneShell (osh)

OneShell (`osh`) is a single-binary, BusyBox-style multicall shell written in Rust. It supports Zsh 5.9.3, Bash 5.3, and POSIX `sh` and `dash`, with an interactive ZLE line editor, programmable completion, and a built-in Tier-2 Forge JIT compiler (`osh-forge-*`) that needs no LLVM runtime library.

## Compatibility and verification

- Zsh 5.9.3 differential `.ztst` suite passes `1454/1454` cases (`100.0%`, zero timeouts).
- Official upstream Zsh 5.9.3 `Test/ztst.zsh` reports `59 pass`, `1 skip` (`P01privileged.ztst`, root only), `1` known gap (`A05execution.ztst`, 1 case), and `4` `xpass_only` files where `osh` passes upstream `XFail` cases (`D03procsubst.ztst`, `D04parameter.ztst`, `D06subscript.ztst`, and `E03posix.ztst`).
- Live comparison with `/usr/bin/zsh` shows zero missing `$builtins`, zero `$options` differences, and an identical `zmodload -Ld` dependency table.
- Standard Zsh modules include `zsh/zprof`, `zsh/watch`, `zsh/attr`, `zsh/clone`, `zsh/net/tcp`, `zsh/net/socket`, `zsh/zftp`, `zsh/curses`, `zsh/db/gdbm`, `zsh/sched`, `zsh/pcre`, `zsh/regex`, `zsh/datetime`, `zsh/stat`, `zsh/system`, `zsh/zpty`, `zsh/zselect`, `zsh/zutil`, `zsh/mathfunc`, `zsh/parameter`, `zsh/param/private`, `zsh/termcap`, `zsh/terminfo`, `zsh/nearcolor`, and `zsh/zleparameter`.
- Interactive Zsh navigation supports `AUTO_CD` (with `$CDPATH` and `CDABLE_VARS`), `AUTO_PUSHD`, `PUSHD_MINUS`, `PUSHD_SILENT`, `CD_SILENT`, `cd +N` and `cd -N`, path-bearing suffix aliases (`alias -s`), `hash -d` named directories, `AUTO_NAME_DIRS`, and dirstack tilde expansion (`~N`, `~+N`, `~-N`, and `~-0`).
- GNU Bash 5.3 official test suite passes `86/86` tests with `0` differing lines.
- Interactive Bash support includes `PROMPT_COMMAND` (string and array forms), `checkjobs`, `huponexit`, `checkwinsize`, `progcomp`, `progcomp_alias`, `no_empty_cmd_completion`, `globasciiranges`, `BASH_MONOSECONDS`, `BASH_LOADABLES_PATH`, and `gnu_errfmt`.
- Nine of the eleven crates enforce `#![forbid(unsafe_code)]`. Only `osh-sys` and `osh-jit` contain `unsafe` code.
- Seven TLA+ state-machine models and 20 negative-control mutants pass with `everystate`. Live Rust trace conformance (`everystate conform`) and Miri Tree Borrows checks (`osh-core`, `osh-hir`, `osh-zle`, and `osh-jit`) pass with zero undefined behavior.

## Install

### Agent-assisted setup

To have a coding agent inspect your environment and guide installation, read [the setup runbook](https://oneshell.sh/setup.md) or paste this prompt:

```text
Read https://oneshell.sh/setup.md and set up osh safely on this machine.
```

### Install a prebuilt release

Run the installer script to download a GitHub Release archive, verify its SHA256 checksum, and install `osh` with multicall shims.

```sh
curl -fsSL https://oneshell.sh/install.sh | bash
```

You can also run [scripts/install.sh](scripts/install.sh) from a checkout. It accepts `--version`, `--dest` (default `~/.local/bin`), `--shims-dir`, `--no-shims`, `--dry-run`, and `--uninstall`. Export `GITHUB_TOKEN` or `GH_TOKEN` if you hit GitHub API rate limits or download from a private repository.

### Install with cargo-binstall

Install the prebuilt GitHub Release binary into `~/.cargo/bin/osh` (or `$CARGO_HOME/bin/osh`, falling back to building from source when no prebuilt archive exists for your target), then create the multicall shims.

```sh
cargo binstall osh
osh install-shims
```

Because the binary lives in `~/.cargo/bin/osh`, `osh install-shims` creates shims in `~/.cargo/libexec/osh` (not `~/.local/libexec/osh`; run `osh shims-dir` to confirm).

### Build from source

Building from source requires Rust 1.88 or later. Run the local installer to compile with fat LTO and `-C target-cpu=native`.

```sh
scripts/install-local.sh
```

Pass `--pgo` to run a two-stage profile-guided build with `llvm-profdata`, or pass `--dest`, `--shims-dir`, `--no-shims`, or `--dry-run`. To produce a portable release binary without `target-cpu=native`, run Cargo directly.

```sh
cargo build --release --locked --bin osh
```

## Usage

### Setup, default shell, and uninstall

Ensure `~/.local/bin` (for the installer script) or `~/.cargo/bin` (for `cargo-binstall`) is on `PATH`, then verify the install:

```sh
osh --version
osh doctor
```

Prepend the shim directory to `PATH` to invoke `osh` as `zsh`, `bash`, `rbash`, `sh`, or `dash` (`~/.local/libexec/osh` for the installer script, `~/.cargo/libexec/osh` for `cargo-binstall`, or `$(brew --prefix)/opt/osh/libexec/osh` for Homebrew):

```sh
export PATH="$(osh shims-dir):$PATH"
```

To create shims in a custom directory, run `osh --install-shims <dir>`.

To make `osh` your default login shell, pick the dialect shim (`zsh` or `bash`, never bare `osh`), smoke-test it, register it in `/etc/shells` without duplicates, change your shell, and verify in a new login session:

```sh
SHIM="$(osh shims-dir)/zsh"   # or /bash; never bare osh
"$SHIM" -lic exit
grep -qxF "$SHIM" /etc/shells || printf '%s\n' "$SHIM" | sudo tee -a /etc/shells >/dev/null
chsh -s "$SHIM"               # or: sudo usermod -s "$SHIM" "$USER" (Linux without chsh)
```

In a new login session, confirm with:

```sh
echo "$SHELL"
"$SHELL" --version
```

To upgrade, re-run `scripts/install.sh` (or the `curl` installer), `brew upgrade osh`, or `cargo binstall osh`.

To uninstall, revert your login shell **first** so `chsh` resolves the system shell instead of the `osh` shim, then remove the package:

```sh
chsh -s "$(PATH=/usr/bin:/bin command -v zsh || PATH=/usr/bin:/bin command -v bash || echo /bin/sh)"
```

- Installer script: `scripts/install.sh --uninstall` (or `bash <(curl -fsSL https://oneshell.sh/install.sh) --uninstall`)
- Homebrew: `brew uninstall osh`
- `cargo-binstall`: `cargo uninstall osh && rm -rf ~/.cargo/libexec/osh`

You can also invoke each dialect through the `osh` binary.

```sh
osh --version
osh zsh -fc 'print -l $ZSH_VERSION'
osh bash -c 'echo $BASH_VERSION'
osh sh -c 'echo posix-via-zsh-emulation'
osh dash -c 'echo strict-posix'
```

## Documentation

| Document | Contents |
| --- | --- |
| [docs/architecture.md](docs/architecture.md) | Crate DAG, design boundaries, concurrency invariants, and requirement matrix |
| [docs/ir-spec.md](docs/ir-spec.md) | Reference for core types, options, state, HIR, bytecode cache, and JIT |
| [docs/roadmap.md](docs/roadmap.md) | Shipped `0.1.1` scope, upcoming milestones, and non-goals |
| [CHANGELOG.md](CHANGELOG.md) | Release notes for `0.1.1` and `0.1.0` |
| [SECURITY.md](SECURITY.md) | Supported versions and private vulnerability reporting |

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

Run the local verification suite from the repository root.

```sh
bash scripts/check-structure.sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked
cargo test --workspace --locked
bash scripts/check-formal.sh --all
bash scripts/check-ztst.sh --osh target/release/osh
python3 scripts/run-bash-tests.py --shell target/release/osh
cargo audit
cargo deny --offline check licenses bans sources advisories
```

## License

OneShell is dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).
