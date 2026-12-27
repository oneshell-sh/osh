//! Concise `--help` text for host-only `osh mcp`.

pub(super) const MCP_HELP: &str = "\
Usage: osh mcp [zsh|bash|sh|dash] [OPTIONS]

Run a persistent multi-shell MCP stdio JSON-RPC 2.0 server over stdin/stdout.
All four shells (bash, zsh, sh, dash) are available per tool call; the optional
positional shell sets the default slot when a call omits \"shell\" (default: bash).

Options:
  --cwd <dir>                    Initial working directory
  --max-output <bytes>           Default per-stream capture limit (default: 1048576)
  --max-job-output <bytes>       Per-stream background job output limit (default: 16777216, 0=unlimited)
  --max-response-bytes <bytes>   Hard JSON-RPC response line limit (0=unlimited, or >= 256)
  --audit-log <path>             Append 0600 JSONL audit records (or OSH_MCP_AUDIT_LOG env var)
  --timeout-ms <ms>              Default wall-clock timeout in ms (default: 0)
  --truncate <head|tail|middle>  Default truncation mode (default: middle)
  --no-jit                       Disable Tier-2 JIT compilation
  --clear-env                    Start with empty environment (plus --env & PWD)
  --env KEY=VAL                  Set/override exported variable (repeatable)
  --no-external                  Disable external command execution
  --no-write-redir               Deny write-capable redirections
  --no-network                   Deny /dev/tcp, /dev/udp, and network modules
  --allow-cmd <name|path>        Allow only matching external commands (repeatable)
  --deny-cmd <name|path>         Deny matching external commands (repeatable)
  --allow-write-dir <dir>        Restrict writes to dir subtree (repeatable)
  -h, --help                     Show this help message and exit

Tools:
  inspect, exec, snapshot, restore, state, snapshots, reset, job

Exit codes:
  0   Clean shutdown on EOF or broken pipe
  2   CLI usage or startup error

Example:
  osh mcp --cwd /path/to/workspace --allow-write-dir /path/to/workspace
";
