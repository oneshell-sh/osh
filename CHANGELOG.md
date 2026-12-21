# Changelog

All notable changes to OneShell (`osh`) are documented in this file.

## [Unreleased]

### Added
- Root `LICENSE-MIT`, `LICENSE-APACHE`, `SECURITY.md`, and `deny.toml` policy files.
- Crates.io publishing metadata (`repository`, `keywords`, `categories`, descriptions, `readme`, and internal crate versions) across all 11 workspace crates.
- Linux ARM64 (`aarch64-unknown-linux-gnu`) build target and license files in `.github/workflows/release.yml`.
- Zsh interactive navigation parity tests in `crates/osh/tests/audit_wave14_zsh_nav.rs`.

### Changed
- Switched Tier-2 JIT backend dependencies from a git revision to published crates.io packages `osh-forge-ir`, `osh-forge-codegen`, `osh-forge-x86_64`, and `osh-forge-aarch64` (`0.2.2`).
- Upgraded the Zsh compatibility target and `.ztst` CI baseline from `5.9.2` to `5.9.3` (`1454/1454` differential cases, `59 pass`, `1 skip`, `1` known gap, and `4` `xpass_only` files across 65 upstream files).
- Added `zsh/example` two-operand `-len` prefix condition and xtrace formatting required by Zsh `5.9.3` `C02cond.ztst`.
- Tightened parser recursion limits in `osh-parse` (`256` for command and arithmetic nesting, `156` for command substitution parsing) to avoid overflowing the 8 MiB main-thread stack in unoptimized LLVM debug builds.
- Polished `README.md`, `CHANGELOG.md`, `SECURITY.md`, `docs/architecture.md`, `docs/ir-spec.md`, and `docs/roadmap.md` to match the codebase.

### Fixed
- Zsh `AUTO_CD` now supports `$CDPATH` and `CDABLE_VARS` targets in interactive shells while keeping `$PATH` commands higher priority.
- Zsh `cd` now supports `+N` and `-N` directory stack offsets with `AUTO_PUSHD` and `PUSHD_MINUS`, checks the current directory before `$CDPATH`, honors `CD_SILENT`, and prints `~var` for `CDABLE_VARS` only when interactive.
- Zsh `pushd` and `popd` now support `-q`, `popd +N` and `popd -N`, interactive stack output, and `PUSHD_SILENT`.
- Zsh suffix aliases (`alias -s`) now match filenames inside relative and absolute paths while ignoring leading-dot filenames.
- Zsh tilde expansion now supports `~N`, `~+N`, `~-N`, `~-0`, `hash -d` named directories, and `AUTO_NAME_DIRS`.

## [0.1.0] - 2026-12-21

### Added
- BusyBox-style multicall dispatch (`osh`, `zsh`, `bash`, `rbash`, `sh`, and `dash`) with `osh --install-shims` and isolated shim installation via `scripts/install-local.sh` and `scripts/install.sh`.
- Standard Zsh 5.9.2 module coverage:
  - `zsh/zprof` monotonic function call profiler (`zprof`, `zprof -c`, call-graph edges, recursion handling, anonymous function labels, and Tier-2 JIT guard when active).
  - `zsh/watch` (`WATCH` and `watch` colon-tied special parameters and `log`).
  - `zsh/attr` (`zgetattr`, `zsetattr`, `zdelattr`, and `zlistattr` via `OsWorld` xattr syscalls and in-memory mock).
  - `zsh/clone` (`clone` opening target TTY before fork, `setsid`, and `TIOCSCTTY`).
  - `zsh/net/tcp` (`ztcp`) and `zsh/net/socket` (`zsocket`) over `OsWorld::NetOps`.
  - `zsh/zftp` passive RFC 959 FTP client with multi-session `ZFTP_*` sync.
  - `zsh/curses` window buffer, ANSI rendering, key decoding, and all 6 readonly parameters.
  - `zsh/db/gdbm` (`ztie`, `zuntie`, `zgdbmpath`, and `$zgdbm_tied`) backed by lossless `OSHDBM01` binary storage with cross-subshell disk sync and local scope auto-untie.
  - `zsh/sched` (`sched` builtin, `$zsh_scheduled_events`, and prompt-time execution) plus `$usergroups` via `getgrgid_r`.
- Zsh builtins and precommand parity: `bye`, `where`, `pushln`, `getln`, `r`, `ttyctl`, `log`, `logout`, `suspend`, `noglob`, `-`, `whence -w -`, and `compcall`.
- Bash 5.3 parity (`86/86` official tests, `0` differing lines):
  - `PROMPT_COMMAND` (string and array forms) and default prompt rendering.
  - `BASH_MONOSECONDS`, `BASH_LOADABLES_PATH`, `shopt -s gnu_errfmt`, and `shopt -u globasciiranges` via `CollateLocale`.
  - Interactive `checkjobs`, stopped-job exit warning, `huponexit`, `checkwinsize`, `no_empty_cmd_completion`, `progcomp`, and `progcomp_alias`.
  - Dynamic-variable `unset` tracking and `${!prefix*}` and `compgen -v` parity.
- Interactive ZLE updates: `zle_highlight` custom wrapper codes, `zsh/nearcolor` CIE Lab mapping, `region_highlight` `memo=` normalization, `zle -T` termcap suppression, autosuggestion clearing on `accept-line`, and inline `magic-space`.
- Release files: `README.md`, `CHANGELOG.md`, `scripts/install.sh`, and `.github/workflows/release.yml`.

### Verified
- Upstream Zsh 5.9.2 differential `.ztst`: `1443/1443` (`100.0%`, `0` timeouts).
- Official upstream Zsh 5.9.2 `Test/ztst.zsh`: `59 pass`, `1 skip` (`P01privileged.ztst`), `1` known gap (`A05execution.ztst`), `4` `xpass_only` files, `0` timeouts across 65 files (including `V11db_gdbm.ztst` `29/29` and `X04zlehighlight.ztst`).
- GNU Bash 5.3 test suite: `86/86` pass, `0` differing lines.
- Formal verification: 7 TLA+ models, 20 negative-control mutants, live Rust trace conformance (`everystate conform`), and Miri Tree Borrows checks (`osh-core`, `osh-hir`, `osh-zle`, and `osh-jit`) with `0` undefined behavior.
- Structural gates: `#![forbid(unsafe_code)]` outside `osh-sys` and `osh-jit`, 750-line cap per `.rs` file, zero production `.unwrap()`, `clippy --workspace --all-targets -- -D warnings`, and `rustdoc -D warnings`.

### Fixed
- Quoted the trailing `mir::` filter in `.github/workflows/ci.yml` so YAML parses cleanly.
