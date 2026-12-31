---
name: osh
description: Install, verify, activate, diagnose, safely switch login shell, roll back OneShell (osh), or use its native multi-shell MCP server (osh mcp) for stateful agent shell workflows. Use whenever a user asks to install osh, set up or replace their shell with osh, troubleshoot osh shims/cache/JIT/terminal UX, uninstall osh safely, or run agent scripting via osh mcp.
---

# OneShell (`osh`) Setup & Operations Skill

Follow these safety invariants on every task:
- Prefer **Tier A** reversible activation (interactive trial, `PATH`, or terminal emulator config) by default.
- Ask for explicit user confirmation before running `sudo`, editing `/etc/shells`, or running `osh login-shell set`.
- Never register bare `osh` as a login shell. Only register a dialect shim (`.../libexec/osh/zsh` or `.../libexec/osh/bash`).
- Keep the current terminal session open until a **new** login session is verified.
- Always revert the login shell before uninstalling if the account login shell points to `osh`.

Prebuilt `v0.1.8` targets: `x86_64-unknown-linux-gnu` (`glibc 2.28+`), `aarch64-unknown-linux-gnu` (`glibc 2.28+`), `aarch64-apple-darwin`, and `x86_64-apple-darwin`. Older Linux systems build from source (Rust 1.88+).

## 1. Inspect environment (read-only)

```sh
uname -s
uname -m
command -v osh && osh --version
command -v osh && osh doctor
command -v osh && osh login-shell status

# Account login shell record
# Linux:
getent passwd "$USER" | cut -d: -f7
# macOS:
dscl . -read "/Users/$USER" UserShell
```

Record the existing login shell before making any change.

## 2. Install

Pick one method matching the user's preference:

- **Hosted installer script** (Linux x86-64/ARM64 `glibc 2.28+`, macOS ARM64/Intel):
  ```sh
  curl -fsSL https://oneshell.sh/install.sh | bash -s -- --dry-run
  curl -fsSL https://oneshell.sh/install.sh | bash
  ```
  Flags: `--blood` (installs the Blood edition from `oneshell-sh/osh-blood` to `~/.local/bin` with shims; pass `--dest` / `--no-shims` for a side-by-side install), `--version <tag|latest>`, `--dest <dir>` (default `~/.local/bin`), `--shims-dir <dir>`, `--no-shims`, `--dry-run`, `--uninstall`.
  Add `~/.local/bin` to `PATH` if missing. Shims live in `~/.local/libexec/osh`.

- **Homebrew** (macOS and Linux):
  ```sh
  brew tap oneshell-sh/tap && brew trust oneshell-sh/tap && brew install osh
  ```
  Homebrew 6.0+ requires `brew trust` (use `brew trust --formula oneshell-sh/tap/osh` for a single formula; omit `brew trust` on Homebrew < 6.0).
  Shims live in `$(brew --prefix)/opt/osh/libexec/osh`.

- **`cargo-binstall`**:
  ```sh
  cargo binstall osh && osh install-shims
  ```
  Binary: `${CARGO_HOME:-$HOME/.cargo}/bin/osh`. Shims: `${CARGO_HOME:-$HOME/.cargo}/libexec/osh` (NOT `~/.local/libexec/osh`). Confirm with `osh shims-dir`.

- **Build from source** (Rust 1.88+):
  ```sh
  git clone https://github.com/oneshell-sh/osh.git && cd osh && scripts/install-local.sh
  ```

## 3. Verify non-destructively

```sh
osh --version
osh doctor
osh shims-dir
osh zsh -fc 'print -r -- ok'
osh bash -c 'echo ok'
osh dash -c 'echo ok'
"$(osh shims-dir)/zsh" -lic exit
```

## 4. Activate

### Tier A: reversible activation (default)

- **Try interactively**: `osh zsh` or `osh bash` (loads existing `~/.zshrc` or `~/.bashrc`; type `exit` to return).
- **Guided setup (managed `PATH` block)**:
  ```sh
  osh setup --dry-run   # preview without writing
  osh setup --yes       # non-interactive Tier A (shims + smoke test + `# >>> osh >>>` block)
  osh setup status      # read-only readiness summary
  ```
- **Manual `PATH` activation**:
  ```sh
  export PATH="$(osh shims-dir):$PATH"
  ```
- **Terminal emulator**: run `osh setup snippet` or point Ghostty, iTerm2, WezTerm, Kitty, Alacritty, or tmux directly at `"$(osh shims-dir)/zsh"` (or `/bash`).

### Tier B: default login shell (requires explicit user confirmation)

Stop and obtain user approval before modifying `/etc/shells` or running `chsh`.

```sh
osh login-shell set zsh --dry-run   # preview checks, /etc/shells, and chsh command
osh login-shell set zsh             # or: bash
```

`osh login-shell set` smoke-tests `"$SHIM" -lic exit` first, records the previous shell in `${XDG_CONFIG_HOME:-$HOME/.config}/osh/previous-shell`, registers the shim in `/etc/shells` without duplicates, and runs `chsh`.

Keep the current terminal open. Open a **new** login session and verify:

```sh
echo "$SHELL"
"$SHELL" --version
# Zsh shim:  zsh 5.9.3 (osh 0.1.8)
# Bash shim: GNU bash, version 5.3.0(1)-osh
osh --version
```

Manual fallback (older `osh` versions or Linux without `chsh`):

```sh
SHIM="$(osh shims-dir)/zsh"   # or /bash; never bare osh
"$SHIM" -lic exit \
  && { grep -qxF "$SHIM" /etc/shells || printf '%s\n' "$SHIM" | sudo tee -a /etc/shells >/dev/null; } \
  && chsh -s "$SHIM"          # or: sudo usermod -s "$SHIM" "$USER"
```

## 5. Diagnose & troubleshoot

- Inspect setup, shims, `PATH` order, cache, and terminal flags: `osh doctor`
- Inspect login-shell state and saved previous shell: `osh login-shell status`
- Inspect or clear bytecode caches: `osh cache status` / `osh cache clear`
- Disable Tier-2 JIT for one command: `osh --no-jit zsh -lic exit` (or across processes: `OSH_NO_JIT=1`)
- Disable DEC 2026 sync frames and OSC 133 prompt markers: `OSH_TERM_INTEGRATION=0`

## 6. Safe rollback & uninstall

Revert the login shell **first**:

```sh
osh login-shell revert --dry-run
osh login-shell revert
```

Manual fallback using system `PATH` (never bare `command -v zsh`, which can hit an `osh` shim):

```sh
chsh -s "$(PATH=/usr/bin:/bin command -v zsh || PATH=/usr/bin:/bin command -v bash || echo /bin/sh)"
# Root recovery if login fails:
# sudo chsh -s /bin/sh <username>
```

Verify the account login shell no longer points to `osh` (`osh login-shell status`), then uninstall matching the install method:

```sh
# Hosted script:
curl -fsSL https://oneshell.sh/install.sh | bash -s -- --uninstall

# Homebrew:
brew uninstall osh

# cargo-binstall / Cargo (defaults to ${CARGO_HOME:-$HOME/.cargo}/libexec/osh):
SHIMS_DIR="$(osh shims-dir)" && cargo uninstall osh && rm -rf "$SHIMS_DIR"
```

Finally remove any managed `# >>> osh >>>` block / MCP entries (`osh setup undo --mcp`) and any manual `PATH` export referencing `libexec/osh`.

## 7. Multi-shell MCP server (`osh mcp`)

For structured scripting, static pre-checks, persistent shell sessions, and detached async jobs, use the native non-blocking MCP stdio JSON-RPC 2.0 server:

```sh
# All four shells (bash, zsh, sh, dash) run in isolated lazy worker slots via "shell".
# Optional positional shell sets the default slot (default: bash).
osh setup mcp --print   # preview configs for Claude, Codex, Cursor, Antigravity, OpenCode
osh setup mcp --all     # configure detected clients idempotently
osh mcp --timeout-ms 60000 --max-output 32768 --truncate middle
```

Recommended agent configuration:
- `--timeout-ms 60000`: 60s default turn deadline (override per call with `timeout_ms`).
- `--max-output 32768 --truncate middle`: 32 KiB per-stream context guard keeping header errors and tail summaries (`middle` is the default; override per call).
- `--max-job-output 16777216`: 16 MiB default per-stream background job disk quota (`0` = unlimited); excess bytes are drained without writing to disk.
- Optional sandbox flags: `--cwd <dir>`, `--allow-write-dir <dir>`, `--no-external`, `--no-write-redir`, `--no-network`, `--allow-cmd`/`--deny-cmd`.

Tools (8 total):
- `inspect`: statically parse a script and evaluate `ExecPolicy` without executing it (use before complex or risky commands).
- `exec`: run in a persistent stateful shell slot (retaining `cwd`, vars, functions, aliases across turns) or pass `background: true` for detached execution.
- `job`: `list`, `status`, `output` (incremental `stdout_offset`/`stderr_offset`, `stdout_truncated`/`stderr_truncated`, and non-blocking `wait_ms`), and `kill` for background jobs.
- `snapshot` / `restore` / `snapshots`: save, roll back, and list named in-memory checkpoints (cwd, vars, functions, options).
- `state` / `reset`: inspect current shell metadata (optional `include_env`) or reset one slot (or all active slots when `shell` is omitted).

Boundaries:
- Keep interactive TTY/PTY sessions and `sudo` workflows on native terminal tools.
- `ExecPolicy` restricts shell-level commands, redirections, write dirs, and network modules, not already-allowed native binaries after `execve`.
- Pass `osh mcp --help` (or `osh mcp bash --help`) for all flags.
