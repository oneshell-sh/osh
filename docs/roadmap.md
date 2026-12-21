# OneShell (osh) roadmap

This document tracks what shipped in `0.1.0`, what comes next, and what is out of scope.

## Shipped in 0.1.0

- Single-binary multicall dispatch for `osh`, `zsh`, `bash`, `rbash`, `sh`, and `dash` with isolated shim installation via `scripts/install.sh` and `scripts/install-local.sh`.
- Eleven-crate Rust workspace enforcing `#![forbid(unsafe_code)]` outside `osh-sys` and `osh-jit`, a 750-line file cap, and zero production `.unwrap()` calls.
- Built-in Tier-2 Forge JIT compiler using published crates.io packages `osh-forge-ir`, `osh-forge-codegen`, `osh-forge-x86_64`, and `osh-forge-aarch64` (`0.2.2`), with no LLVM runtime dependency.
- Zsh 5.9.2 differential `.ztst` suite at `1443/1443` (`100.0%`, zero timeouts).
- Official upstream Zsh 5.9.2 `Test/ztst.zsh` at `59 pass`, `1 skip` (`P01privileged.ztst`), `1` known gap (`A05execution.ztst`, 1 case), and `4` `xpass_only` files (`D03procsubst.ztst`, `D04parameter.ztst`, `D06subscript.ztst`, and `E03posix.ztst`).
- Standard Zsh modules including `zsh/zprof`, `zsh/watch`, `zsh/attr`, `zsh/clone`, `zsh/net/tcp`, `zsh/net/socket`, `zsh/zftp`, `zsh/curses`, `zsh/db/gdbm`, `zsh/sched`, `zsh/pcre`, and `zsh/regex`.
- GNU Bash 5.3 official test suite at `86/86` with `0` differing lines.
- Interactive ZLE line editor, syntax highlighting, autosuggestions, programmable completion, and FD watch multiplexing.
- Seven TLA+ state-machine specs, 20 negative-control mutants, live Rust trace conformance (`everystate conform`), and Miri Tree Borrows verification (`osh-core`, `osh-hir`, `osh-zle`, and `osh-jit`).

## Next milestones

1. **Cross-platform CI and release artifacts.** Run `.github/workflows/ci.yml` and `.github/workflows/release.yml` on GitHub-hosted runners to verify and publish `aarch64-apple-darwin` and `aarch64-unknown-linux-gnu` archives alongside `x86_64-unknown-linux-gnu`.
2. **Crates.io workspace release.** Publish `osh-core` through `osh` at `0.1.0`. All workspace manifests and `osh-forge-*` dependencies are already prepared for crates.io.
3. **Close the remaining upstream Zsh gap.** Fix the single tracked failing case in `A05execution.ztst` and decide whether to keep or gate the 4 `xpass_only` files where `osh` passes upstream `XFail` cases.
4. **Interactive ZLE and completion ergonomics.** Keep expanding real-world dogfooding coverage for prompts, plugins, completion widgets, and interactive startup latency.
5. **Runtime seam narrowing.** Move remaining non-seam helpers imported by `osh-builtins` from `osh-vm` into `osh-state` or dedicated host methods.

## Non-goals

- **Fish shell dialect.** OneShell targets Bourne and POSIX-family shells (`zsh`, `bash`, `sh`, and `dash`). Fish parsing and runtime compatibility are out of scope.
- **Runtime LLVM dependency.** The built-in Forge JIT backend stays pure Rust and mandatory.
