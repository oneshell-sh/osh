<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/oneshell-sh/.github/main/assets/lockup-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/oneshell-sh/.github/main/assets/lockup-light.svg" />
    <img src="https://raw.githubusercontent.com/oneshell-sh/.github/main/assets/lockup-light.svg" alt="OneShell" height="48" />
  </picture>
</p>

<p align="center">
  <strong>Keep your dotfiles. Lose the lag.</strong><br />
  One drop-in binary for Zsh, Bash, POSIX sh, and dash.
</p>

<p align="center">
  <a href="https://github.com/oneshell-sh/osh/releases/latest"><img src="https://img.shields.io/github/v/release/oneshell-sh/osh?style=flat&label=release&labelColor=18181B&color=2563EB" alt="release" /></a>
  <a href="https://crates.io/crates/osh"><img src="https://img.shields.io/crates/v/osh?style=flat&labelColor=18181B&color=52525B" alt="crates.io" /></a>
  <a href="https://github.com/oneshell-sh/osh/blob/main/LICENSE-MIT"><img src="https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-52525B?style=flat&labelColor=18181B" alt="license" /></a>
</p>

<p align="center">
  <a href="https://oneshell.sh">Website</a> &middot;
  <a href="https://oneshell.sh/docs">Docs</a> &middot;
  <a href="https://oneshell.sh/benchmarks">Benchmarks</a> &middot;
  <a href="https://oneshell.sh/blog">Blog</a> &middot;
  <a href="https://oneshell.sh/blood">Blood Edition</a> &middot;
  <a href="https://oneshell.sh/docs#faq">FAQ</a> &middot;
  <a href="https://oneshell.sh/setup.md">Agent Setup</a>
</p>

<p align="center">
  <sub>Note: OneShell (<code>osh</code> at <a href="https://oneshell.sh">oneshell.sh</a>) is a separate project from Oils for Unix (<a href="https://oils.pub">oils.pub</a>), which also ships a shell named <code>osh</code>.</sub>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/oneshell-sh/.github/main/assets/bench-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/oneshell-sh/.github/main/assets/bench-light.svg" />
    <img src="https://raw.githubusercontent.com/oneshell-sh/.github/main/assets/bench-light.svg" alt="OneShell benchmark comparison: Zsh 50k calls 122x faster, Bash 200k loop 95x faster, zsh-syntax-highlighting 2.05x faster, Oh My Zsh startup 1.21x faster" width="720" />
  </picture>
  <br />
  <sub>Official v0.1.1 release binary (cc5dc3f), warm JIT, AMD Ryzen 7 8845HS, Linux x86-64. Lower is better. Full 23 benchmarks on <a href="https://oneshell.sh/benchmarks">oneshell.sh/benchmarks</a>.</sub>
</p>

## Install

**Script** (Linux x86-64/arm64, macOS arm64/x86-64):

```sh
curl -fsSL https://oneshell.sh/install.sh | bash
```

**Homebrew** (Homebrew 6.0+ requires `brew trust`; omit on older Homebrew):

```sh
brew tap oneshell-sh/tap && brew trust oneshell-sh/tap && brew install osh
```

**cargo-binstall** (shims are created in `~/.cargo/libexec/osh`):

```sh
cargo binstall osh && osh install-shims
```

**Agent-assisted setup**:

```text
Read https://oneshell.sh/setup.md and set up osh safely on this machine.
```

**Agent Skill (`SKILL.md`)** for Claude Code, Codex, Antigravity, OpenCode, and Cursor: [`skills/osh/SKILL.md`](https://github.com/oneshell-sh/osh/blob/main/skills/osh/SKILL.md) (also bundled in release tarballs).

> **Note:** If you switch your login shell with `chsh`, revert it first using `PATH=/usr/bin:/bin` before uninstalling. See the full [installation, `chsh`, upgrade, and uninstall guide](https://github.com/oneshell-sh/osh/blob/main/docs/install.md).

## Compatibility

OneShell is a single BusyBox-style multicall binary with a built-in Tier-2 Forge JIT compiler (`osh-forge-*`) that requires no LLVM runtime library.

| Suite | Result | Notes |
| --- | --- | --- |
| Zsh 5.9.3 differential (`.ztst`) | `1,454 / 1,454 executed (100.0%)` | `0` timeouts; `384` env skips (`1,838` parsed) |
| Upstream `Test/ztst.zsh` (65 files) | `59 pass, 1 skip, 1 gap, 4 xpass` | Skip: `P01privileged`; gap: `A05execution` (1 case) |
| Live `/usr/bin/zsh` parity | `0 diffs` | Builtins, options, `zmodload -Ld` |
| GNU Bash 5.3 official suite | `86 / 86` | `0` differing lines |

The 4 `xpass_only` files where `osh` passes upstream `XFail` cases are `D03procsubst.ztst`, `D04parameter.ztst`, `D06subscript.ztst`, and `E03posix.ztst`.

<details>
<summary>26 built-in Zsh modules</summary>

`zsh/attr`, `zsh/clone`, `zsh/curses`, `zsh/datetime`, `zsh/db/gdbm`, `zsh/mathfunc`, `zsh/nearcolor`, `zsh/net/socket`, `zsh/net/tcp`, `zsh/param/private`, `zsh/parameter`, `zsh/pcre`, `zsh/regex`, `zsh/sched`, `zsh/stat`, `zsh/system`, `zsh/termcap`, `zsh/terminfo`, `zsh/watch`, `zsh/zftp`, `zsh/zle`, `zsh/zleparameter`, `zsh/zprof`, `zsh/zpty`, `zsh/zselect`, `zsh/zutil`.

</details>

<details>
<summary>Interactive Zsh and Bash features</summary>

- **Zsh navigation**: `AUTO_CD` (with `$CDPATH` and `CDABLE_VARS`), `AUTO_PUSHD`, `PUSHD_MINUS`, `PUSHD_SILENT`, `CD_SILENT`, `cd +N` and `cd -N`, path-bearing suffix aliases (`alias -s`), `hash -d` named directories, `AUTO_NAME_DIRS`, and dirstack tilde expansion (`~N`, `~+N`, `~-N`, `~-0`).
- **Bash interactive**: `PROMPT_COMMAND` (string and array forms), `checkjobs`, `huponexit`, `checkwinsize`, `progcomp`, `progcomp_alias`, `no_empty_cmd_completion`, `globasciiranges`, `BASH_MONOSECONDS`, `BASH_LOADABLES_PATH`, and `gnu_errfmt`.

</details>

<details>
<summary>Memory safety and formal verification</summary>

- Nine of the eleven crates enforce `#![forbid(unsafe_code)]`. Only `osh-sys` and `osh-jit` contain `unsafe` code.
- Seven TLA+ state-machine models and 20 negative-control mutants pass with `everystate`.
- Live Rust trace conformance (`everystate conform`) and Miri Tree Borrows checks (`osh-core`, `osh-hir`, `osh-zle`, and `osh-jit`) pass with zero undefined behavior.

</details>

## Native MCP Server (`osh mcp`)

`osh mcp` runs a persistent, non-blocking multi-shell MCP stdio JSON-RPC 2.0 server with four lazily forked, isolated worker slots (`bash`, `zsh`, `sh`, `dash`). Control-plane requests (`initialize`, `ping`, `tools/list`, static `inspect`, `job`, and `notifications/cancelled`) never block on shell execution, and detached background jobs enforce a per-stream disk quota (`--max-job-output`, default `16 MiB`).

**Tools (8):** `inspect`, `exec` (with `background: true`), `snapshot`, `restore`, `state`, `snapshots`, `reset`, and `job` (`list`, `status`, `output`, `kill`).

```json
{
  "mcpServers": {
    "osh": {
      "command": "osh",
      "args": ["mcp", "--timeout-ms", "60000", "--max-output", "32768", "--truncate", "middle"]
    }
  }
}
```

See [docs/agent.md](https://github.com/oneshell-sh/osh/blob/main/docs/agent.md) for all flags, security boundaries, and benchmarks.

## Documentation

| Document | Contents |
| --- | --- |
| [docs/agent.md](https://github.com/oneshell-sh/osh/blob/main/docs/agent.md) | Native multi-shell `osh mcp` server flags, tools, security boundaries, and benchmarks |
| [docs/install.md](https://github.com/oneshell-sh/osh/blob/main/docs/install.md) | Installer flags, Homebrew, `cargo-binstall`, `PATH`, `chsh`, upgrades, and uninstall |
| [CONTRIBUTING.md](https://github.com/oneshell-sh/osh/blob/main/CONTRIBUTING.md) | 11-crate workspace layout and full verification suite |
| [docs/architecture.md](https://github.com/oneshell-sh/osh/blob/main/docs/architecture.md) | Crate DAG, design boundaries, concurrency invariants, and requirement matrix |
| [docs/ir-spec.md](https://github.com/oneshell-sh/osh/blob/main/docs/ir-spec.md) | Core types, options, state, HIR, bytecode cache, and JIT reference |
| [docs/roadmap.md](https://github.com/oneshell-sh/osh/blob/main/docs/roadmap.md) | Shipped `0.1.3` scope, upcoming milestones, and non-goals |
| [CHANGELOG.md](https://github.com/oneshell-sh/osh/blob/main/CHANGELOG.md) | Release notes from `0.1.0` through `0.1.3` |
| [SECURITY.md](https://github.com/oneshell-sh/osh/blob/main/SECURITY.md) | Supported versions and private vulnerability reporting |

## Blog and related projects

- [OneShell (osh): Drop-in Zsh and Bash with a Tier-2 JIT](https://oneshell.sh/blog/introducing-oneshell)
- [How osh JIT-compiles hot shell loops without LLVM](https://oneshell.sh/blog/inside-osh-tier2-jit-and-formal-verification)
- [We had a fast shell in Rust. Then we rewrote it in Blood.](https://oneshell.sh/blog/rewriting-oneshell-in-blood)
- [oneshell-sh/osh-blood](https://github.com/oneshell-sh/osh-blood): experimental Blood `v0.0.23` rewrite (`v0.1.0-alpha.2`, not for production or login shells).

## Building from source

Requires Rust 1.88 or later. Run `scripts/install-local.sh` for a native LTO build (supports `--pgo`), or `cargo build --release --locked --bin osh` for a portable binary. See [CONTRIBUTING.md](https://github.com/oneshell-sh/osh/blob/main/CONTRIBUTING.md) for the crate layout and test suite.

## License

Dual-licensed under [MIT](https://github.com/oneshell-sh/osh/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/oneshell-sh/osh/blob/main/LICENSE-APACHE).
