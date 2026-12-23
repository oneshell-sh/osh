# OneShell (osh) roadmap

This document tracks what shipped in `0.1.2`, what comes next, and what is out of scope.

## Shipped in 0.1.2

- Built-in safe login-shell commands (`osh login-shell status|set <zsh|bash>|revert`) with shim smoke-testing, `/etc/shells` deduplication, previous-shell recording, and `--dry-run`.
- Cross-agent `SKILL.md` (`skills/osh/SKILL.md`) bundled in release tarballs for Claude Code, Codex, Antigravity, OpenCode, Cursor, Gemini CLI, and Copilot.
- Shell-aware quick-start hint on bare `osh` help output and `osh login-shell status` pointer in `osh doctor`.
- Cross-platform GitHub Release binaries for `x86_64-unknown-linux-gnu` (`glibc 2.28+`), `aarch64-unknown-linux-gnu` (`glibc 2.28+`), `aarch64-apple-darwin`, and `x86_64-apple-darwin`, plus macOS PTY teardown race fixes.

## Shipped in 0.1.1

- Single-binary multicall dispatch for `osh`, `zsh`, `bash`, `rbash`, `sh`, and `dash` with isolated shim installation, Homebrew `opt/osh` / Cellar auto-detection, and hardened `scripts/install.sh` (including `--uninstall` login-shell guard).
- Cross-platform GitHub Release binaries for `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, and `aarch64-apple-darwin`, plus `[package.metadata.binstall]` and crates.io `0.1.1` release.
- Eleven-crate Rust workspace enforcing `#![forbid(unsafe_code)]` outside `osh-sys` and `osh-jit`, a 750-line file cap, and zero production `.unwrap()` calls.
- Built-in Tier-2 Forge JIT compiler using published crates.io packages `osh-forge-ir`, `osh-forge-codegen`, `osh-forge-x86_64`, and `osh-forge-aarch64` (`0.2.2`), with no LLVM runtime dependency.
- Zsh 5.9.3 differential `.ztst` suite at `1454/1454` (`100.0%`, zero timeouts).
- Official upstream Zsh 5.9.3 `Test/ztst.zsh` at `59 pass`, `1 skip` (`P01privileged.ztst`), `1` known gap (`A05execution.ztst`, 1 case), and `4` `xpass_only` files (`D03procsubst.ztst`, `D04parameter.ztst`, `D06subscript.ztst`, and `E03posix.ztst`).
- Standard Zsh modules including `zsh/zprof`, `zsh/watch`, `zsh/attr`, `zsh/clone`, `zsh/net/tcp`, `zsh/net/socket`, `zsh/zftp`, `zsh/curses`, `zsh/db/gdbm`, `zsh/sched`, `zsh/pcre`, and `zsh/regex`.
- GNU Bash 5.3 official test suite at `86/86` with `0` differing lines, plus `bind -x` and macro support.
- Interactive ZLE line editor with DEC 2026 synchronized frames, OSC 133 prompt markers, Shift+Enter / Alt+Enter multiline input, `osh doctor` / `osh cache`, syntax highlighting, autosuggestions, programmable completion, and FD watch multiplexing.
- Streaming lazy `.zwc` execution and `mmap` bytecode cache bundles with `CACHEDIR.TAG`.
- Seven TLA+ state-machine specs, 20 negative-control mutants, live Rust trace conformance (`everystate conform`), and Miri Tree Borrows verification (`osh-core`, `osh-hir`, `osh-zle`, and `osh-jit`).

## Next milestones

1. **Runtime seam narrowing (`0.1.3`, landed on `main`).** Moved remaining non-seam helpers imported by `osh-builtins` from `osh-vm` behind `EvalHost` default methods and enforced the allowlist in `scripts/check-structure.sh`.
2. **Cross-install `osh login-shell` and release reliability (`0.1.3`, landed on `main`).** Recognized other `osh` installs and dangling `*/libexec/osh/<dialect>` shims in `osh login-shell`, and consolidated macOS release builds onto a single `macos-latest` runner to avoid queue contention.
3. **Interactive ZLE and completion ergonomics.** Keep expanding real-world dogfooding coverage for prompts, plugins, completion widgets, and interactive startup latency.

### Upstream Zsh 5.9.3 baseline policy

- **`A05execution.ztst` (1 pinned known gap).** Upstream `Test/A05execution.ztst:399-400` marks `wait %%` returning `0` as a `# TBD` bug in Zsh 5.9.3. OneShell intentionally keeps the POSIX-correct `127` exit status and pins that single case in `scripts/ztst-upstream-baseline.json`.
- **4 `xpass_only` files.** `D03procsubst.ztst`, `D04parameter.ztst`, `D06subscript.ztst`, and `E03posix.ztst` pass upstream `XFail` cases; they stay gated under `xpass_only` in `scripts/ztst-upstream-baseline.json` so real regressions still fail CI.

## Non-goals

- **Fish shell dialect.** OneShell targets Bourne and POSIX-family shells (`zsh`, `bash`, `sh`, and `dash`). Fish parsing and runtime compatibility are out of scope.
- **Runtime LLVM dependency.** The built-in Forge JIT backend stays pure Rust and mandatory.
