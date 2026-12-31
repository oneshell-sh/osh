---
name: verify
description: Drive and verify osh (Rust-edition OneShell CLI, interactive PTY/ZLE, native MCP reactor with ExecPolicy, and doctor/cache commands) in isolated scratch directories using .agents/skills/verify/scripts/verify-osh.py. Use whenever verifying user-facing behavior of osh after edits, refactors, or releases.
---

# Verify `osh`

`osh` is a short-lived multicall shell CLI and stdio MCP server written in Rust. There is no long-running daemon to keep alive: build once, run each drive in an isolated scratch directory under `/var/tmp`, capture proof under `/var/tmp/osh-verify-evidence/`, and remove only the scratch directory.

## Launch

Build the binary once (note: `forge` wraps `cargo`, so binaries land under `target/forge/debug/osh`, not `target/debug/osh`):

```bash
cargo build --locked -p osh
export OSH_BIN="$PWD/target/forge/debug/osh"
export RUN_ID="run-$(date +%s)-$$"
export SCRATCH="/var/tmp/osh-verify-scratch-$RUN_ID"
export EVIDENCE="/var/tmp/osh-verify-evidence/$RUN_ID"
```

Keep scratch and evidence under `/var/tmp`, never `/tmp` tmpfs.

## Doctor

Run the read-only health check before driving any feature (and again after any surprising failure):

```bash
python3 .agents/skills/verify/scripts/verify-osh.py doctor --bin "$OSH_BIN"
```

A healthy binary exits `0` with `"ok": true` and passing `version`, `doctor`, `zsh_echo`, and `mcp_initialize` checks.

## Drive

Read `.agents/skills/verify/features/README.md` and the relevant feature file before driving. Common invocations:

- Multi-dialect CLI:
  ```bash
  python3 .agents/skills/verify/scripts/verify-osh.py cli --bin "$OSH_BIN" --dialect zsh --cmd 'echo ok' --scratch "$SCRATCH" --evidence "$EVIDENCE" --feature multi-dialect-cli
  ```
- Interactive PTY/ZLE:
  ```bash
  python3 .agents/skills/verify/scripts/verify-osh.py pty --bin "$OSH_BIN" --dialect zsh --send 'echo pty_ok\r' --expect 'pty_ok' --scratch "$SCRATCH" --evidence "$EVIDENCE" --feature interactive-pty-zle
  ```
- MCP reactor & policy:
  ```bash
  python3 .agents/skills/verify/scripts/verify-osh.py mcp --bin "$OSH_BIN" --tool exec --args '{"shell":"zsh","command":"echo mcp_ok"}' --scratch "$SCRATCH" --evidence "$EVIDENCE" --feature mcp-reactor-policy
  ```
- Shared conformance CI suite:
  ```bash
  python3 conformance/run.py --edition rust --suite ci --osh "$OSH_BIN"
  ```

## Evidence

- Store every captured proof artifact under `/var/tmp/osh-verify-evidence/$RUN_ID/<feature>/`.
- Exercise real CLI, PTY, and MCP entry points with isolated `HOME`, `ZDOTDIR`, `TMPDIR`, and `XDG_CACHE_HOME`.
- Record command, stdout, stderr, exit code, and raw PTY/JSON-RPC transcripts. For policy checks, confirm both the denial exit code/violation and the filesystem side effect (file absent or untouched).
- Proof artifacts MUST survive `cleanup`.

## Cleanup

Remove only the scratch directory created by this run:

```bash
python3 .agents/skills/verify/scripts/verify-osh.py cleanup --scratch "$SCRATCH"
```

`cleanup` refuses any path outside `/var/tmp/osh-verify-scratch-*` and never touches `/var/tmp/osh-verify-evidence/`. Never use name-based kills (`pkill -f`, `kill $(pgrep ...)`).

## Helpers

- [`.agents/skills/verify/scripts/verify-osh.py`](./scripts/verify-osh.py) (executable, Python 3 stdlib only):
  - `doctor --bin <path> [--scratch <dir>]`
  - `cli --bin <path> --dialect <zsh|bash|rbash|sh|dash|ksh> --cmd <script> --evidence <dir> --feature <id> [--scratch <dir>] [--timeout <sec>]`
  - `pty --bin <path> --dialect <zsh|bash> --send <escaped-bytes> [--expect <substr>] --evidence <dir> --feature <id> [--scratch <dir>] [--timeout <sec>]`
  - `mcp --bin <path> --tool <exec|inspect|job|state|snapshot|restore|snapshots|reset> --args <json> [--flag=<mcp-flag>...] --evidence <dir> --feature <id> [--scratch <dir>] [--timeout <sec>]`
  - `cleanup --scratch <dir>`
