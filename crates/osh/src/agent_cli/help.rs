//! Concise `--help` text for host-only `osh inspect`, `osh exec`, and `osh agent`.

pub(super) const INSPECT_HELP: &str = "\
Usage: osh inspect [OPTIONS] [-c CMD | --file PATH]

Parse a script without executing it and emit an osh.inspect.v1 JSON report.
Reads from stdin when neither -c nor --file is supplied.

Options:
  --dialect <zsh|bash|sh|dash>   Parser dialect (default: bash)
  --no-external                  Flag external command invocations
  --no-write-redir               Flag write-capable redirections
  --no-network                   Flag /dev/tcp, /dev/udp, and network modules
  --allow-cmd <name|path>        Allow only matching external commands (repeatable)
  --deny-cmd <name|path>         Deny matching external commands (repeatable)
  --allow-write-dir <dir>        Restrict static write targets to dir (repeatable)
  -c <cmd>                       Inspect inline command string
  --file <path>                  Inspect script file
  -h, --help                     Show this help message and exit

Exit codes:
  0   Parsed cleanly and policy allowed
  1   Parse error or static policy violation
  2   CLI usage or file read error

Example:
  osh inspect --dialect bash --no-write-redir -c 'echo $(ls -la) > out.txt'
";

pub(super) const EXEC_HELP: &str = "\
Usage: osh exec [OPTIONS] [-c CMD | --file PATH]

Execute a command under host-enforced policy and emit an osh.exec.v1 JSON line.
Reads from stdin when neither -c nor --file is supplied.

Options:
  --dialect <zsh|bash|sh|dash>   Shell dialect (default: bash)
  --cwd <dir>                    Initial working directory
  --max-output <bytes>           Per-stream capture limit (default: 1048576)
  --timeout-ms <ms>              Wall-clock timeout in ms (default: 0, disabled)
  --truncate <head|tail|middle>  Truncation mode when capped (default: head)
  --no-jit                       Disable Tier-2 JIT compilation
  --clear-env                    Start with empty environment (plus --env & PWD)
  --env KEY=VAL                  Set/override exported variable (repeatable)
  --no-external                  Disable external command execution
  --no-write-redir               Deny write-capable redirections
  --no-network                   Deny /dev/tcp, /dev/udp, and network modules
  --allow-cmd <name|path>        Allow only matching external commands (repeatable)
  --deny-cmd <name|path>         Deny matching external commands (repeatable)
  --allow-write-dir <dir>        Restrict writes to dir subtree (repeatable)
  -c <cmd>                       Execute inline command string
  --file <path>                  Execute script file
  -h, --help                     Show this help message and exit

Exit codes:
  0   JSON result emitted (check .ok, .exit_code, .timed_out, .policy_denied)
  2   CLI usage, invalid cwd, or file read error

Example:
  osh exec --timeout-ms 5000 --truncate middle --allow-write-dir /tmp/ws -c 'echo ok > /tmp/ws/a'
";

pub(super) const AGENT_HELP: &str = "\
Usage: osh agent [OPTIONS]

Run a persistent NDJSON stateful shell host speaking osh.agent.v1 on stdin/stdout.

Options:
  --dialect <zsh|bash|sh|dash>   Default shell dialect (default: bash)
  --cwd <dir>                    Initial working directory
  --max-output <bytes>           Default per-stream capture limit (default: 1048576)
  --timeout-ms <ms>              Default wall-clock timeout in ms (default: 0)
  --truncate <head|tail|middle>  Default truncation mode (default: head)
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

Operations:
  hello, ping, inspect, exec, state, snapshot, restore, snapshots, reset, close

Exit codes:
  0   Clean shutdown via close or EOF
  2   CLI usage or startup error

Example:
  echo '{\"id\":1,\"op\":\"hello\"}' | osh agent --dialect bash
";
