# MCP reactor and policy

`osh mcp` exposes stateful multi-shell execution and static inspection over stdio JSON-RPC with `ExecPolicy` enforcement (`--no-write-redir`, `--allow-write-dir`, `--deny-cmd`, `--no-network`).

## Sub-features

- `mcp-init` responds to JSON-RPC `initialize` with `protocolVersion`.
- `mcp-exec` executes shell commands and enforces `ExecPolicy` on redirections and `zsh/mapfile` writes/unsets.
- `mcp-inspect` statically evaluates policy violations, including nested `command`/`builtin`/`exec` wrapper chains and dynamic `unset "mapfile[$f]"`.

## How to get to it (user POV)

- Configure an MCP client to launch `osh mcp` with policy flags over stdio.

## Driving it with verify-osh.py

Preconditions:

- `verify-osh.py doctor --bin "$OSH_BIN"` reports `"ok": true`.

- **Basic exec.** Run `python3 .agents/skills/verify/scripts/verify-osh.py mcp --bin "$OSH_BIN" --tool exec --args '{"shell":"zsh","command":"echo mcp_ok"}' --scratch "$SCRATCH" --evidence "$EVIDENCE" --feature mcp-reactor-policy`. Exit code `0` and response contains `mcp_ok`.
- **Mapfile write denial.** Run `python3 .agents/skills/verify/scripts/verify-osh.py mcp --bin "$OSH_BIN" --tool exec --args "{\"shell\":\"zsh\",\"command\":\"zmodload zsh/mapfile; mapfile[$SCRATCH/mf]=hi\"}" --flag=--no-write-redir --scratch "$SCRATCH" --evidence "$EVIDENCE" --feature mcp-reactor-policy`. Response reports `exit_code: 126` and `$SCRATCH/mf` does not exist.
- **Inspect nested wrapper denial.** Run `python3 .agents/skills/verify/scripts/verify-osh.py mcp --bin "$OSH_BIN" --tool inspect --args '{"shell":"zsh","command":"builtin command rm -rf /"}' --flag=--deny-cmd --flag=rm --scratch "$SCRATCH" --evidence "$EVIDENCE" --feature mcp-reactor-policy`. Response reports `policy.allowed: false`.
- **Proof.** Check `mcp-*.json` under `$EVIDENCE/mcp-reactor-policy/`.

## Gotchas

- Pass each leading-dash MCP flag with `=`, e.g. `--flag=--no-write-redir`, so `argparse` does not parse it as a `verify-osh.py` option.
- Always check the filesystem side effect alongside `exit_code`.
