# Shared Conformance Suite

Single source of truth for behavioral, MCP contract, PTY, and Zsh hot-path
benchmark harnesses shared by `oneshell-sh/osh` (Rust) and
`oneshell-sh/osh-blood` (Blood).

## Suites (`conformance/run.py`)

| `--suite` | Runs |
| --- | --- |
| `ci` | `test-dialect-isolation.py` + `test-mcp-contract.py` |
| `pty` | `test-pty-zle.py` (`zsh`/`bash`/`sh`), `test-pty-jobctl.py`, `test-pty-autosuggest.py`, `test-pty-atuin.py` |
| `bench` | `bench-zsh-hot.py` (9-scene `Z1`–`Z8` + `Z7b` Zsh benchmark) |
| `all` | `ci` + `pty` |

```bash
python3 conformance/run.py --osh ./path/to/osh --edition blood --suite ci
python3 conformance/run.py --osh ./path/to/osh --edition rust --suite ci
```

## Edition capability gating

Both `osh` (Rust) and `osh-blood` (Blood) enforce all **6/6** checks in
`test-mcp-contract.py` and all **170/170** checks in `test-dialect-isolation.py`
with zero exemptions.

## Syncing edits across repos

1. Edit files under `conformance/` in one repo (typically `osh-blood`).
2. Regenerate the manifest:
   ```bash
   python3 conformance/sync.py --update-manifest
   ```
3. Sync to the peer repo and verify parity:
   ```bash
   python3 conformance/sync.py --sync ../osh
   python3 conformance/sync.py --check --peer ../osh
   ```
`scripts/check-structure.sh` in both repos enforces `conformance/sync.py --check`.
