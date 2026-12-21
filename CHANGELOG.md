# Changelog

All notable changes to `osh` (OneShell) are documented in this file.

## [0.1.0] - 2026-12-21

### Added
- BusyBox-style multicall dispatch (`osh`, `zsh`, `bash`, `rbash`, `sh`, `dash`) with `osh --install-shims` and isolated `~/.local/libexec/osh` shim installation via `scripts/install-local.sh` and `scripts/install.sh`.
- Complete Zsh 5.9.2 standard module coverage:
  - `zsh/zprof` real monotonic function call profiler (`zprof`, `zprof -c`, call-graph edges, recursion handling, anonymous function labels, and Tier-2 JIT guard when active).
  - `zsh/watch` (`WATCH`/`watch` colon-tied special parameters and `log`).
  - `zsh/attr` (`zgetattr`, `zsetattr`, `zdelattr`, `zlistattr` via `OsWorld` xattr syscalls and in-memory mock).
  - `zsh/clone` (`clone` opening target TTY before fork/setsid/TIOCSCTTY).
  - `zsh/net/tcp` (`ztcp`) and `zsh/net/socket` (`zsocket`) over `OsWorld::NetOps`.
  - `zsh/zftp` (`zftp` passive RFC 959 FTP client with multi-session `ZFTP_*` sync).
  - `zsh/curses` (`zcurses` window buffer, ANSI rendering, key decoding, and all 6 readonly parameters).
  - `zsh/db/gdbm` (`ztie`, `zuntie`, `zgdbmpath`, `$zgdbm_tied`) backed by lossless `OSHDBM01` binary KV storage with cross-subshell disk synchronization and local scope auto-untie.
  - `zsh/sched` (`sched` builtin, `$zsh_scheduled_events`, prompt-time due execution) and `$usergroups` via `getgrgid_r`.
- Zsh builtins and precommand parity: `bye`, `where`, `pushln`, `getln`, `r`, `ttyctl`, `log`, `logout`, `suspend`, `noglob`, `-`, `whence -w -`, and `compcall`.
- Bash 5.3 parity (86/86 official tests, 0 differing lines):
  - `PROMPT_COMMAND` (string and array forms) and default prompt rendering.
  - `BASH_MONOSECONDS`, `BASH_LOADABLES_PATH`, `shopt -s gnu_errfmt`, and `shopt -u globasciiranges` via `CollateLocale`.
  - Interactive `checkjobs`, stopped-job exit warning, `huponexit` (login SIGHUP delivery), `checkwinsize`, `no_empty_cmd_completion`, `progcomp`, and `progcomp_alias`.
  - Dynamic-variable `unset` tracking and `${!prefix*}` / `compgen -v` parity.
- Interactive ZLE enhancements: `zle_highlight` custom wrapper codes, `zsh/nearcolor` CIE Lab mapping, `region_highlight` `memo=` normalization, `zle -T` termcap suppression, autosuggestion clearing on `accept-line`, and inline `magic-space`.
- Release tooling: `README.md`, `CHANGELOG.md`, `scripts/install.sh`, and `.github/workflows/release.yml`.

### Verified
- Upstream Zsh 5.9.2 differential `.ztst`: 1443/1443 (100.0%, 0 timeouts).
- Official upstream Zsh 5.9.2 `Test/ztst.zsh`: 59 pass, 1 skip (`P01privileged.ztst`), 5 tracked xpass/gap, 0 timeouts across 65 files (including `V11db_gdbm.ztst` 29/29 and `X04zlehighlight.ztst`).
- GNU Bash 5.3 test suite: 86/86 pass, 0 differing lines.
- Formal verification: 7/7 TLA+ models, 20/20 negative-control mutants, real Rust trace conformance (`everystate conform`), and Miri Tree Borrows checks (`osh-core`, `osh-hir`, `osh-zle`, `osh-jit`) with 0 UB.
- Structural gates: `#![forbid(unsafe_code)]` outside `osh-sys`/`osh-jit`, <= 750 LOC per `.rs` file, zero production `.unwrap()`, `clippy --workspace --all-targets -- -D warnings`, and `rustdoc -D warnings`.

### Fixed
- Quoted trailing `mir::` filter in `.github/workflows/ci.yml` Miri step to fix YAML parsing.
