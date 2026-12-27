# OneShell MCP Server (`osh mcp`)

OneShell (`osh`) exposes a single host command for AI coding agents and automation: **`osh mcp`**, a native built-in multi-shell MCP stdio server speaking line-delimited JSON-RPC 2.0. Standard shell applets (`zsh`, `bash`, `rbash`, `sh`, `dash`, `ksh`) remain pure upstream-flag interfaces.

## Architecture

- **4-slot lazy multi-shell runtime**: Independent persistent sessions for `bash`, `zsh`, `sh`, and `dash`. The default slot (positional shell argument, defaulting to `bash`) initializes eagerly at startup; the remaining three initialize lazily on first stateful tool use (`exec`, `snapshot`, `restore`, `state`).
- **Pure static `inspect`**: AST/HIR inspection and static policy checks do not initialize or switch any shell slot.
- **Uninitialized `snapshots`**: Returns `{"ok":true,"shell":"<target>","snapshots":[]}` without creating the slot.
- **Per-slot isolation**: Each initialized slot owns its own `ShellSession` (variables, exported env, functions, aliases, options, last exit code), `cwd`, and named snapshots (max 16 per slot).
- **Zero-overhead fast paths**: Same-slot turns skip `chdir`; cross-slot switches sync `cwd` only when it differs; protocol descriptors (`0`, `1`, `2`) are duplicated onto high `FD_CLOEXEC` slots at startup.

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
- `--truncate <head|tail|middle>` — Default truncation mode (default: `head`)
- `--timeout-ms <ms>` — Default wall-clock timeout in ms (default: `0`, disabled)
- `--no-jit` — Disable Tier-2 JIT compilation
- `--clear-env`, `--env KEY=VAL` — Clean environment with optional overrides
- `--no-external`, `--no-write-redir`, `--no-network`
- `--allow-cmd <name>`, `--deny-cmd <name>` (repeatable)
- `--allow-write-dir <dir>` (repeatable; resolves ancestors and symlinks)

MCP client config:

```json
{
  "mcpServers": {
    "oneshell": {
      "command": "osh",
      "args": [
        "mcp",
        "--cwd", "/path/to/workspace",
        "--allow-write-dir", "/path/to/workspace"
      ]
    }
  }
}
```

## Tools

Every tool accepts an optional `"shell"` (`"zsh" | "bash" | "sh" | "dash"`) targeting its shell slot (defaulting to the server default). Responses emit clean MCP-native `structuredContent` objects mirrored verbatim in `content[0].text`.

| Tool | Required | Optional | Purpose |
| --- | --- | --- | --- |
| `inspect` | `command` | `shell` | Static parse and policy check (`isError: true` on syntax error or policy denial) |
| `exec` | `command` | `shell`, `stdin`, `max_output`, `timeout_ms`, `truncate`, `cwd`, `env` | Execute in persistent shell session; per-turn `cwd`/`env` restore after the turn |
| `snapshot` | `name` | `shell` | Save named in-memory checkpoint (max 16 per slot) |
| `restore` | `name` | `shell` | Restore named checkpoint and cwd |
| `state` | — | `shell`, `include_env` | Current shell, cwd, exit code, exported env count, functions, aliases, optional env |
| `snapshots` | — | `shell` | List saved snapshot names (sorted) |
| `reset` | — | `shell` | Reset one shell slot, or all active slots when `shell` is omitted |

### Standardized `policy_denied` messages

- `external commands disabled: <name>`
- `command denied: <name>`
- `command not allowed: <name>`
- `write redirection denied: <path>`
- `write outside allowed dirs: <path>`
- `network access denied: <target>`
- `network module denied: <mod>`

## Benchmarks

Measured with `scripts/bench_mcp_vs_bash.py` on Linux x86_64 (`taskset -c 0`, `--rounds 7 --turns 200`, median per-op):

| Workload | Rust (`osh mcp`) | Blood (`osh mcp`) | `/usr/bin/bash -c` | Speedup vs bash |
| --- | ---: | ---: | ---: | ---: |
| `mcp exec echo hi` (x200) | 14.6 µs | 14.1 µs | 682.4 µs | **48.4x** |
| `mcp exec 4KB echo` (x200) | 33.6 µs | 43.7 µs | 720.0 µs | **21.4x** |
| `mcp snap+mut+restore` (x200) | 42.2 µs | 44.9 µs | — | ratio 1.06x |
| `mcp inspect+exec` (x200) | 32.5 µs | 32.7 µs | — | ratio 1.01x |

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
