# OneShell MCP Server (`osh mcp`)

OneShell (`osh`) exposes a single host command for AI coding agents and automation: **`osh mcp`**, a native built-in multi-shell MCP stdio server speaking line-delimited JSON-RPC 2.0. Standard shell applets (`zsh`, `bash`, `rbash`, `sh`, `dash`, `ksh`) remain pure upstream-flag interfaces.

## Architecture

- **Non-blocking `poll` control-plane reactor**: Reads JSON-RPC 2.0 over non-blocking stdio, handles `initialize`, `ping`, `tools/list`, static `inspect`, unspawned `snapshots`/`reset`, `job` management, `notifications/cancelled`, and `notifications/progress` without ever blocking on shell execution.
- **4 lazily forked resident workers**: Independent OS worker processes for `bash`, `zsh`, `sh`, and `dash`, spawned lazily on first stateful tool call (`exec`, `snapshot`, `restore`, `state`, background `exec`). Workers run in isolated process groups communicating over binary IPC pipes.
- **Fault isolation & clean shutdown**: A crashed worker fails only its in-flight request (`"shell worker terminated unexpectedly"`) and respawns lazily on the next call without affecting the reactor or other shell slots. On stdin EOF, the reactor drains queued and in-flight requests, kills/reaps running background jobs, removes its private `0700` temp dir, and closes/reaps all workers.
- **Cancellation & progress**: `notifications/cancelled` removes queued requests or delivers `SIGUSR2` to the in-flight worker (with a 500 ms `SIGKILL` grace fallback), suppressing the JSON-RPC response and preserving worker `ShellState`. Requests carrying `params._meta.progressToken` emit `notifications/progress` every 250 ms plus a final tick before completion.
- **Detached background jobs**: `exec(..., background: true)` double-forks a detached process group inheriting the slot's live `ShellState`, streams stdout/stderr to `$TMPDIR/osh-mcp-<pid>/job-<id>.{out,err}`, and atomically writes exit metadata to `job-<id>.status`. When `--max-job-output` is non-zero (default `16 MiB`), a supervisor in the same process group enforces the per-stream disk quota while draining excess pipe bytes and records `stdout_truncated`/`stderr_truncated` in `job-<id>.status`.

## Security boundary

`ExecPolicy` guards shell-level external command dispatch, redirections, write directories, and network pseudo-devices (`/dev/tcp/`, `/dev/udp/`, `zsh/net/*`, `zsh/zftp`). It does **not** sandbox an already-allowed native binary after `execve`. Use a container, microVM, or OS sandbox when running untrusted native executables.

## Invocation

```sh
osh mcp [zsh|bash|sh|dash] [OPTIONS]
```

All four shells (`bash`, `zsh`, `sh`, `dash`) are always available per tool call via the `"shell"` argument regardless of the startup default. Passing `--dialect` exits with code `2`.

Flags (all accept `--flag value` and `--flag=value`):

- `--cwd <dir>` — Initial working directory
- `--max-output <bytes>` — Default per-stream capture limit (default: `1048576`)
- `--max-job-output <bytes>` — Per-stream background job output disk quota (default: `16777216`, `0` = unlimited)
- `--max-response-bytes <bytes>` — Hard JSON-RPC response line limit (`0` = unlimited, or `>= 256`)
- `--audit-log <path>` — Append `0600` JSONL audit records for `exec` and `exec_bg` (or set `OSH_MCP_AUDIT_LOG`)
- `--truncate <head|tail|middle>` — Default truncation mode (default: `middle`)
- `--timeout-ms <ms>` — Default wall-clock timeout in ms (default: `0`, disabled)
- `--no-jit` — Disable Tier-2 JIT compilation
- `--clear-env`, `--env KEY=VAL` — Clean environment with optional overrides
- `--no-external`, `--no-write-redir`, `--no-network`
- `--allow-cmd <name>`, `--deny-cmd <name>` (repeatable)
- `--allow-write-dir <dir>` (repeatable; resolves ancestors and symlinks)

## Tools

Responses emit clean MCP-native `structuredContent` objects mirrored verbatim in `content[0].text`. All tools except `job` accept an optional `"shell"` (`"zsh" | "bash" | "sh" | "dash"`).

| Tool | Required | Optional | Purpose |
| --- | --- | --- | --- |
| `inspect` | `command` | `shell` | Static parse and policy check in reactor (never spawns a worker) |
| `exec` | `command` | `shell`, `stdin`, `max_output`, `timeout_ms`, `truncate`, `cwd`, `env`, `background` | Execute in persistent shell worker or launch detached background job |
| `snapshot` | `name` | `shell` | Save named in-memory checkpoint (max 16 per slot) |
| `restore` | `name` | `shell` | Restore named checkpoint and cwd |
| `state` | — | `shell`, `include_env` | Current shell, cwd, exit code, exported env count, functions, aliases, optional env |
| `snapshots` | — | `shell` | List saved snapshot names (sorted); returns `[]` without spawning unused slots |
| `reset` | — | `shell` | Reset one shell slot, or all active slots when `shell` is omitted |
| `job` | `action` | `job_id`, `stdout_offset`, `stderr_offset`, `max_bytes`, `wait_ms` | List, inspect status (with `stdout_truncated`/`stderr_truncated`), read incremental output, or kill detached background jobs |

## Benchmarks

Measured with `scripts/bench_mcp_vs_bash.py` on Linux x86_64 (`taskset -c 0`, `--rounds 7 --turns 200`, median per-op):

| Workload | Rust (`osh mcp`) | Blood (`osh mcp`) | `/usr/bin/bash -c` | Speedup vs bash |
| --- | ---: | ---: | ---: | ---: |
| `mcp exec echo hi` (x200) | 25.5 µs | 24.2 µs | 770.7 µs | **31.9x** |
| `mcp exec 4KB echo` (x200) | 45.7 µs | 56.6 µs | 763.7 µs | **16.7x** |
| `mcp snap+mut+restore` (x200) | 72.5 µs | 73.9 µs | — | ratio 1.02x |
| `mcp inspect+exec` (x200) | 46.1 µs | 46.1 µs | — | ratio 1.00x |

## Verification

```sh
osh mcp --help
python3 scripts/test_osh_mcp.py --bin target/release/osh
```

## Rust embedding API

```rust
use osh::agent_exec::{AgentSessionConfig, TruncateMode, build_agent_session, exec_in_session};
use osh::agent_mcp::{run_mcp_server, run_mcp_server_and_exit};
```
