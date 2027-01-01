# Changelog

All notable changes to OneShell (`osh`) are documented in this file.

## [Unreleased]

## [0.1.9] - 2027-01-01

### Added
- Added Shape A multi-dialect contracts (`ShellProfile`, `SpecialBuiltinMode`, `EchoMode`, and `EvalPolicy::policy_key() -> u64`) across CLI, JIT `CodeSettings`, and `SmallEvalKey` (`#44`, `#47`).
- Added shared 6-mode conformance matrix `conformance/dialect_matrix.py` verified against host `dash`, `bash`, and `zsh` (`#44`).

### Fixed
- Enabled `OptId::BashPosix` when `POSIXLY_CORRECT` is present in the environment at Bash startup (`#44`).

### Changed
- Drained all **344** raw `dialect ==/!= DialectId::*` checks in production code to `DialectCaps`/`EvalPolicy` and locked `OSH_MAX_RAW_DIALECT_CHECKS=0` (`#44`, `#45`, `#46`).

## [0.1.8] - 2026-12-31

### Added
- Added MCP `tasks` protocol support, `stdout_truncated`/`stderr_truncated` audit fields, and Zsh `sysopen` numeric fd (`#32`).
- Added shared conformance suite manifest with drift gate (`#30`).
- Added project-local verification skill and feature map (`#41`, `#42`).

### Fixed
- Enforced `ExecPolicy` write checks on `zsh/mapfile` and `zsh/db/gdbm`, unwrapped nested `command`/`builtin`/`exec` wrappers in `inspect`, and capped `printf` and Zsh `${(l:...)}`/`${(r:...)}` pad widths at 16 MiB (`#38`).
- Parsed Zsh `//#`, `//%`, `/#%`, and `//#%` replace anchors before expansion instead of stripping post-expansion (`#39`).
- Fixed GNU bash race in `SIGCHLD` trap test (`#33`).

### Changed
- Completed 4-phase architecture consolidation (`EvalHost` split, `EvalPolicy`, `VarStore` 5-subdomain layout, `osh-vm` internal DAG, `osh` composition root, and structural ratchets `#34`–`#37`).
- Refreshed benchmark SVG alt text (`#31`) and synced the formal-verification skill to `0aaadf3` (`#40`).

## [0.1.7] - 2026-12-30

### Fixed
- Reaped exited background and disowned children during foreground command waits (`OsWorld::wait_any` + `record_reaped_child` + pre-eval `reap_detached_procsubs`) to prevent zombie accumulation during long-running foreground commands (`#28`).

### Changed
- Centralized ZLE widget resolution in `osh-state` (`#26`).
- Migrated macOS CI checks from GitHub `macos-*` runners to an ARM64 Linux Darwin container (`#27`).

## [0.1.6] - 2026-12-29

### Added
- Downstream release sync helper (`scripts/sync-downstream-release.sh`) and end-to-end release runbook (`docs/release.md`) (`#23`).

### Fixed
- Reused unchanged multiline prompts across redraws and `zle -R` without climbing above the prompt header or re-emitting `OSC 133;A/B`, normalized `\r`/`\r\n` bracketed paste endings, routed Oh My Zsh `bracketed-paste-magic` to built-in `bracketed-paste` (and supported `zle .bracketed-paste [--] <var>`), decoded Kitty `CSI u` Backspace/Enter sequences while ignoring `:3` releases, and aligned tab-stop and Unicode emoji display widths (`#24`).

## [0.1.5] - 2026-12-29

### Added
- Guided `osh setup` wizard (shims, managed shell RC `PATH` block, MCP client config, `status`, `undo`, `snippet`) and styled `osh doctor` output with live `mcp:` diagnostics (`#19`, `#20`).
- Cross-built Darwin packages in CI ahead of native checks (`#17`).

### Fixed
- Reaped detached `exec` process substitutions across `exec_simple_cmd`, `reap_completed_bg_jobs`, and `zle -F`/`EINTR`, preserving exit statuses in `procsub_statuses` (cap bumped `64 -> 256`) for Bash `wait $!` (`#20`).
- Reaped zombie children inherited across `exec zsh` / `exec osh` on interactive startup (`#20`).
- Stripped backslash-newline (`\\\n`) line continuations in Zsh `${(z)...}` / `${(Z)...}` word splitting matching `/usr/bin/zsh`, fixing multiline syntax highlighting with `zsh-syntax-highlighting` (`#21`).
- Unified MCP write-policy enforcement, capped JSON-RPC responses, added optional `--audit-log` JSONL, and hardened the reactor (`#14`).
- Brought interactive Bash and POSIX `sh` prompt, `SIGINT`, and PTY behavior to Zsh parity (`#15`, `#16`, `#18`).
- Expanded aliases for Zsh `preexec` `$2`/`$3` arguments and aligned prompt `SIGINT` fallback behavior (`#18`).

## [0.1.4] - 2026-12-27

### Added
- Native non-blocking multi-shell MCP server (`osh mcp`) with four lazily forked resident shell slots (`bash`, `zsh`, `sh`, `dash`), `inspect`, `exec`, `snapshot`, `restore`, `state`, `snapshots`, `reset`, and `job`, plus `initialize.instructions`, `notifications/cancelled`, and `notifications/progress`.
- Per-stream background job disk quota flag `--max-job-output <bytes>` (default `16777216` / `16 MiB`, `0` = unlimited) backed by an in-group pipe supervisor that drains excess output without writing to disk, exposing `stdout_truncated` and `stderr_truncated` on `job(action="status"|"output")`.

### Changed
- Changed the default `osh mcp` `--truncate` mode from `head` to `middle` so large outputs keep both opening errors and closing summaries.
- Resident MCP shell workers now return cleanly through `main()` on stdin EOF (with a 500 ms `wait_pid(WNOHANG)` grace period before `SIGKILL` escalation) instead of calling `_exit`, ensuring `Drop` and coverage `atexit` handlers run.
- Documented `osh mcp` in `README.md`, `docs/agent.md`, and `skills/osh/SKILL.md`.

### Performance
- Eliminated a duplicate `readlink("/proc/self/exe")` and `stat` on cold startup in `invocation.rs` by forwarding resolved `current_exe` metadata into `resolve_shims_dir_inner`.

### Fixed
- Fixed incremental `export_diff` tracking in `osh-state` for exported namerefs (declaration, retargeting, `export -n`, `unset -n`, and `declare +n`).

## [0.1.3] - 2026-12-26

### Added
- Added `--blood` flag to `scripts/install.sh` to install the drop-in Blood edition from `oneshell-sh/osh-blood` (resolving pre-releases for Linux x86-64/ARM64 and macOS Apple Silicon).

### Changed
- Narrowed the `osh-builtins -> osh-vm` runtime seam by moving `store_text`, `element_text`, `eval_store_value`, `eval_element_value`, `expand_prompt`, `run_trap_text`, `report_arith_error`, and `read_zwc_manifest` behind object-safe `EvalHost` default methods, and added a structural gate in `scripts/check-structure.sh` enforcing the allowlist.
- Consolidated macOS release builds in `.github/workflows/release.yml` onto a single `macos-latest` runner producing both `aarch64-apple-darwin` and `x86_64-apple-darwin` tarballs to reduce runner queue contention.
- Recorded the upstream Zsh 5.9.3 `A05execution.ztst` (`wait %%` POSIX `127` vs upstream `# TBD` `0`) and 4 `xpass_only` policy decision in `docs/roadmap.md`.

### Fixed
- Improved interactive ZLE editing, `fd_watch` multiplexing, autosuggestions, Atuin inline protocol rendering, raw-mode handling, and PTY parity, and hardened SSH/Mosh `ESC` timeouts, `TERM` guards, and bracketed paste cleanup.
- Fixed Zsh `exec` redirection assignment persistence (`A04redirect.ztst` #71) so assignment-only `exec` persists only with `POSIX_BUILTINS` or when no redirections are attached.
- Fixed macOS `osh login-shell` smoke test (`-lic "exit 0"`) and resolved `/bin/true` vs `/usr/bin/true` in `exec_and_bg_parity`.
- `osh login-shell` now recognizes other `osh` installations (`*/osh`, symlinks resolving to `osh`, and dangling `*/libexec/osh/<dialect>` shims) instead of checking only the running binary's inode and active `shims_dir`.

## [0.1.2] - 2026-12-23

### Added
- Built-in `osh login-shell [status|set <zsh|bash> [--dry-run]|revert [--dry-run]]` command that smoke-tests the dialect shim before touching `/etc/shells` or `chsh`, records the previous shell in `$XDG_CONFIG_HOME/osh/previous-shell` (or `~/.config/osh/previous-shell`), and safely reverts without selecting an `osh` shim.
- Cross-agent `SKILL.md` (`skills/osh/SKILL.md`) for Claude Code, Codex, Antigravity, OpenCode, Cursor, Gemini CLI, and Copilot (bundled in release tarballs).
- Shell-aware quick-start hint (`Quick start: osh bash|dash|zsh`) printed at the bottom of bare `osh` help output and `osh login-shell status` pointer in `osh doctor`.
- `manylinux_2_28` Linux release builds (`glibc 2.28+` ABI gate via `readelf -V`) and prebuilt macOS Intel (`x86_64-apple-darwin`) release tarball with Mach-O architecture verification in `.github/workflows/release.yml`.

### Fixed
- Avoid macOS PTY test cleanup `PermissionError` (`os.killpg`) race in `audit_wave3_bash`, `audit_wave5_bash_comp`, `bash_prompt`, and `zsh_autosuggest_regressions`.
- Hardened `scripts/install.sh` with canonical path identity checks, account-shell-first uninstall guard, preflight checks shared with `--dry-run`, `--version` auto-`v` normalization, `glibc 2.28+` failure hint, and `x86_64-apple-darwin` target support.
- Two-argument `zcompile <out.zwc> <src>` now stamps the real source inode for streaming `.zwc` cache hits, native Zsh `.zwc` header validation converts `start` from wordcode offset to bytes against byte `len`/`strs`, and version- or schema-mismatched `OSHB` bundles fall back silently while corrupt files still report `invalid description`.

## [0.1.1] - 2026-12-22

### Added
- Zsh 5.9.3 compatibility baseline (`1454/1454` differential cases, `59 pass`, `1 skip`, `1` known gap, and `4` `xpass_only` files across 65 upstream files), including `zsh/example` `-len` condition and xtrace formatting.
- Interactive UX features: DEC 2026 synchronized frame updates, OSC 133 prompt markers (`OSH_TERM_INTEGRATION=0` to disable), Shift+Enter and Alt+Enter literal multiline input, and `osh doctor` / `osh cache [status|clear]` CLI commands.
- Bash `bind -x` shell command bindings and macros plus PTY TUI and ecosystem integration tests.
- `TZ` and `LC_TIME` support and portable GNU `strftime` flag emulation in `zsh/datetime`.
- `[package.metadata.binstall]` metadata in `crates/osh/Cargo.toml` for prebuilt `cargo-binstall` installs.
- Linux ARM64 (`aarch64-unknown-linux-gnu`) and macOS Apple Silicon (`aarch64-apple-darwin`) build targets and license files in `.github/workflows/release.yml` (with pinned checkout ref for `workflow_dispatch`).
- Root `LICENSE-MIT`, `LICENSE-APACHE`, `SECURITY.md`, and `deny.toml` policy files.
- Crates.io publishing metadata across all 11 workspace crates and Zsh interactive navigation parity tests (`audit_wave14_zsh_nav.rs`).

### Performance
- `mmap` large bytecode bundles and store them in the bytecode cache directory with `CACHEDIR.TAG`.
- Stream `.zwc` execution with inline lazy function handles, deferred source reads, deferred `body_blob` symbol decoding, and `zcompile -U` cache hits.
- Split OSHB wire and body checksums with deferred lazy body validation.
- Incremental `O(1)` alias snapshot synchronization in `osh-state` / `osh-parse`.
- Accelerated locale glob sorting, JIT function pruning, bounded pattern backtracking, and compiled pattern caching.

### Changed
- Switched Tier-2 JIT backend dependencies from a git revision to published crates.io packages `osh-forge-ir`, `osh-forge-codegen`, `osh-forge-x86_64`, and `osh-forge-aarch64` (`0.2.2`).
- Tightened parser recursion limits in `osh-parse` (`256` for command and arithmetic nesting, `156` for command substitution parsing) to avoid overflowing the 8 MiB main-thread stack in unoptimized debug builds.
- Upgraded `actions/checkout` to `v5`, enforced Rust 2024 module style, and derived CLI/patchlevel version strings from `CARGO_PKG_VERSION`.
- Updated `README.md`, `CHANGELOG.md`, `SECURITY.md`, `docs/architecture.md`, `docs/ir-spec.md`, and `docs/roadmap.md`.

### Fixed
- Auto-detect Homebrew `opt/osh/libexec/osh` and canonical Cellar `libexec/osh` in `osh shims-dir` and `osh doctor`.
- Hardened `scripts/install.sh` (synced with `oneshell.sh/install.sh`): login-shell uninstall refusal guard, preflight checks, `--uninstall` support, and macOS bash 3.2 `set -u` empty-array safety.
- Zsh interactive navigation parity: `AUTO_CD` with `$CDPATH` and `CDABLE_VARS`, `cd +N`/`-N` with `AUTO_PUSHD`/`PUSHD_MINUS`/`CD_SILENT`, `pushd`/`popd -q`, path-bearing `alias -s`, `hash -d`, `AUTO_NAME_DIRS`, and dirstack tilde expansion (`~N`, `~+N`, `~-N`, `~-0`).
- Foreground child `tcsetpgrp` handoff, non-monitor PGID signal guards, `dl` reload order, and `close_range` fallback.
- Streaming `.zwc` validation, mmap writes, schema hash, lazy `OnceLock` poisoning, subshell symbol leaks, `select` `EINTR` EOF handling, and `CodecError::NeedsInterner` error surfacing.
- `trap --` end-of-options handling, `zcompile -t` manifest compatibility for `zrecompile`, `bc-v1` warm cache hits in interactive Bash source files, unquoted array scalar/local expansion semantics, and `strcoll_l` fallback on invalid UTF-8.
- macOS and non-Linux portability: `getpwuid_r`/`getpwnam_r`, `tm_zone` mutability, `sockaddr_in::sin_len`, and portable `strftime %z`.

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
