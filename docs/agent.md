# OneShell agent runtime (`inspect`, `exec`, `agent`)

OneShell (`osh`) exposes three multicall host commands for AI coding agents, test runners, and CI orchestration. Standard dialect applets (`zsh`, `bash`, `rbash`, `sh`, `dash`, `ksh`) are unchanged.

Both the Rust edition (`osh`) and the Blood edition (`osh-blood`) implement the same wire schemas (`osh.inspect.v1`, `osh.exec.v1`, `osh.agent.v1`).

## Security boundary

`ExecPolicy` guards shell-level external command dispatch, redirections, write directories, and network pseudo-devices (`/dev/tcp/`, `/dev/udp/`, `zsh/net/*`, `zsh/zftp`). It does **not** sandbox an already-allowed native binary after `execve`. Use a container, microVM, or OS sandbox when running untrusted native executables.

## Commands

### `osh inspect`

Parses a script with the native dialect frontend without executing it and emits one JSON line (`osh.inspect.v1`):

```sh
osh inspect --dialect bash --no-write-redir -c 'echo $(ls -la) > out.txt'
```

Exit codes: `0` when parsing succeeds and policy allows the script; `1` on syntax error or static policy violation (valid JSON is still written to stdout); `2` on invalid CLI arguments or unreadable `--file`.

### `osh exec`

Runs one command string or file in a clean, non-interactive, no-RC session with deadlock-free stdout/stderr capture (`memfd_create` on Linux, unlinked temp file fallback elsewhere) and emits one JSON line (`osh.exec.v1`):

```sh
osh exec --dialect bash \
  --cwd /path/to/workspace \
  --allow-write-dir /path/to/workspace \
  --timeout-ms 5000 \
  --max-output 65536 \
  --truncate middle \
  -c 'echo out; echo err >&2'
```

Key flags (all accept `--flag value` and `--flag=value`):

- `--dialect <zsh|bash|sh|dash>` (default `bash`)
- `--cwd <dir>`
- `--max-output <bytes>` (default `1048576`)
- `--truncate <head|tail|middle>` (default `head`)
- `--timeout-ms <ms>` (default `0`, disabled; kills child process group on expiry and returns `timed_out: true`, `exit_code: 124`)
- `--no-jit`
- `--no-external`, `--no-write-redir`, `--no-network`
- `--allow-cmd <name>`, `--deny-cmd <name>` (repeatable)
- `--allow-write-dir <dir>` (repeatable; resolves existing ancestors and dangling symlinks up to 40 hops)
- `--clear-env`, `--env KEY=VAL` (repeatable)

Exit code is `0` whenever a valid JSON response is emitted (`2` on CLI usage error or unreadable `--cwd`/`--file`).

### `osh agent`

Runs a persistent stateful NDJSON session over stdin/stdout (`osh.agent.v1`). Protocol descriptors (`0`, `1`, `2`) are duplicated onto high `FD_CLOEXEC` slots (`>= 10`) at startup so child processes cannot corrupt the protocol stream. Capture descriptors and `/dev/null` are reused across turns via `ftruncate(0)` and `lseek(0)`. Environment diffs skip full table scans whenever `ScopeStack::export_epoch` is unchanged.

Supported `op` values:

| Op | Request fields | Purpose |
| --- | --- | --- |
| `hello` / `ping` | `id` | Returns engine, version, dialect, cwd, pid, and `capabilities` |
| `inspect` | `id`, `command`, optional `dialect` | Static HIR inspection and policy check |
| `exec` | `id`, `command`, optional `stdin`, `max_output`, `timeout_ms`, `truncate`, `cwd`, `env` | Execute in persistent state; per-turn `cwd` and `env` restore after the turn; `exit N` sets `exit_requested: true` without ending the server |
| `state` | `id`, optional `include_env` | Current dialect, cwd, exit code, exported env count, functions, aliases, optional env map |
| `snapshot` | `id`, `name` | Save named in-memory checkpoint (max 16) |
| `restore` | `id`, `name` | Restore saved state and cwd |
| `snapshots` | `id` | List saved snapshot names (sorted) |
| `reset` | `id` | Reset session state, cwd, and snapshots to startup defaults |
| `close` | `id` | Acknowledge and exit `0` |

## Wire fields

`osh.exec.v1` and `osh.agent.v1` `exec` responses include:

- `ok`, `exit_code`, `exit_requested`, `timed_out`
- `stdout`, `stderr`, `stdout_bytes`, `stderr_bytes`, `stdout_truncated`, `stderr_truncated`
- `cwd_before`, `cwd`, `env_changed`, `env_unset` (excludes shell-internal `_`)
- `spawned` (resolved external paths, capped at 256 per turn)
- `duration_ms`, `policy_denied`, `error`

Standardized `policy_denied` messages:

- `external commands disabled: <name>`
- `command denied: <name>`
- `command not allowed: <name>`
- `write redirection denied: <path>`
- `write outside allowed dirs: <path>`
- `network access denied: <target>`
- `network module denied: <mod>`

## Python client

Use the zero-dependency client in [`scripts/osh_agent_client.py`](../scripts/osh_agent_client.py):

```python
from osh_agent_client import OshAgent

with OshAgent("osh", dialect="bash", cwd="/tmp/work", allow_write_dirs=["/tmp/work"]) as sh:
    sh.snapshot("base")
    res = sh.exec("export FOO=1; echo ok")
    sh.restore("base")
```

Run `python3 scripts/osh_agent_client.py --selftest --bin osh` to verify an installed binary.

## MCP server

[`scripts/osh_mcp_server.py`](../scripts/osh_mcp_server.py) wraps `OshAgent` in a zero-dependency MCP server using line-delimited JSON-RPC 2.0 over `stdin`/`stdout`. It lazily starts one persistent `osh agent` session on the first `tools/call` and closes it cleanly on EOF.

CLI flags (matching `osh agent`):

- `--bin <path>` (default `osh`)
- `--dialect <zsh|bash|sh|dash>` (default `bash`)
- `--cwd <dir>`
- `--max-output <bytes>` (`>= 0`)
- `--timeout-ms <ms>` (`>= 0`)
- `--truncate <head|tail|middle>`
- `--no-jit`, `--no-external`, `--no-write-redir`, `--no-network`
- `--allow-cmd <name>`, `--deny-cmd <name>`, `--allow-write-dir <dir>` (repeatable)
- `--clear-env`, `--env KEY=VAL` (repeatable)

Exposed MCP tools:

| Tool | Required | Optional | Purpose |
| --- | --- | --- | --- |
| `inspect` | `command` | `dialect` (`zsh\|bash\|sh\|dash`) | Static parse and policy check (`isError: true` if syntax fails or `policy.allowed` is false) |
| `exec` | `command` | `stdin`, `max_output`, `timeout_ms`, `truncate`, `cwd`, `env` | Execute in persistent session; per-turn `cwd`/`env` restore after the turn |
| `snapshot` | `name` | — | Save named in-memory checkpoint |
| `restore` | `name` | — | Restore named checkpoint and cwd |
| `state` | — | `include_env` | Current dialect, cwd, exit code, exported env count, functions, aliases |
| `snapshots` | — | — | List saved snapshot names |
| `reset` | — | — | Reset session state, cwd, and snapshots |

Example stdio invocation and MCP client config:

```sh
python3 scripts/osh_mcp_server.py --bin osh --dialect bash --cwd /path/to/workspace --allow-write-dir /path/to/workspace
```

```json
{
  "mcpServers": {
    "oneshell": {
      "command": "python3",
      "args": [
        "/path/to/osh/scripts/osh_mcp_server.py",
        "--bin", "osh",
        "--dialect", "bash",
        "--cwd", "/path/to/workspace",
        "--allow-write-dir", "/path/to/workspace"
      ]
    }
  }
}
```

Verify the MCP server against any `osh` binary with:

```sh
python3 scripts/test_osh_mcp.py --bin osh
```

## Rust embedding API

```rust
use osh::agent_exec::{AgentSessionConfig, TruncateMode, TurnOptions, build_agent_session, exec_turn_in_session};
use osh_core::DialectId;
use osh_state::ExecPolicy;
```

Run `osh inspect --help`, `osh exec --help`, or `osh agent --help` for concise CLI usage.

## Benchmarks (R2 verified)

Measured on Linux x86_64 (`--rounds 7`, median).

### `bench-agent.py` (end-to-end IPC, 7-round median)

| Workload | Rust (`osh`) | Blood (`osh-blood`) | Baseline comparison |
| --- | --- | --- | --- |
| `agent echo hi` (clean env) | 12.0 µs | 10.9 µs | — |
| `agent echo hi` (100 env) | 10.7 µs | 10.7 µs | — |
| `agent exec 4KB payload` | 33.0 µs | 38.7 µs | — |
| `agent inspect nested` | 17.0 µs | 16.0 µs | — |
| `agent snap+export+restore` (100 env) | 34.9 µs | 36.6 µs | — |
| 50x cold spawn `osh exec` | 814 µs/call | 581 µs/call | `/usr/bin/bash`: 1,005 µs, `/usr/bin/zsh`: 973 µs |
| 200k arithmetic loop | 0.40–0.68 ms | 0.29 ms | Bash 5.3: 192–203 ms |

### Pure server CPU (`file -> /dev/null`)

| Workload | Rust (`osh`) | Blood (`osh-blood`) |
| --- | --- | --- |
| `:` | 0.95 µs | 1.12 µs |
| `echo hi` | 1.10 µs | 1.24 µs |
| `$(echo sub)` | 2.80 µs | 1.92 µs |
| `64KB ping` JSON | 41.6 µs | 99.1 µs |
| `64KB stdout` | 29.6 µs | 51.1 µs |
| `64KB assign` | 87.3 µs | 240.9 µs |
| `64KB inspect` | 75.7 µs | 133.1 µs |
| `300KB spill` | 251.9 µs | 219.8 µs |

### Syscalls per turn (`strace -c`, 200x `echo hi`)

- Rust (`osh`): **1.56** syscalls/turn
- Blood (`osh-blood`): **1.41** syscalls/turn
