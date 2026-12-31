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

Shared assertions run identically on both editions. Verified edition-only
extensions live in `EDITION_CAPS` inside `test-mcp-contract.py` and print
`[CAP:blood-only]` when skipped on `--edition rust` so gaps remain visible.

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
