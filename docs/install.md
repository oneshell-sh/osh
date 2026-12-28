# Installing and managing OneShell (`osh`)

This guide covers prebuilt installation, source builds, post-install verification, multicall shim activation, setting `osh` as your default login shell, upgrades, and rollback-first uninstallation.

## Agent-assisted setup

To have a coding agent inspect your environment and guide installation, read [the setup runbook](https://oneshell.sh/setup.md) or paste this prompt:

```text
Read https://oneshell.sh/setup.md and set up osh safely on this machine.
```

## Install a prebuilt release

### Hosted installer script

Run the installer script to download a GitHub Release archive, verify its SHA256 checksum, validate the staged binary, install `osh` into `~/.local/bin`, and create multicall shims (`zsh`, `bash`, `rbash`, `sh`, `dash`):

```sh
curl -fsSL https://oneshell.sh/install.sh | bash
```

You can also run [scripts/install.sh](../scripts/install.sh) from a checkout:

```sh
scripts/install.sh [options]
```

Supported flags and environment variables:

| Flag / variable | Description |
| --- | --- |
| `--blood` | Install the Blood edition from `oneshell-sh/osh-blood` into `--dest` (default: `~/.local/bin`) with multicall shims; includes pre-releases (pass `--dest` / `--no-shims` for a side-by-side install) |
| `--replace` | Accepted as a backward-compatible no-op (`--blood` installs into `--dest` directly) |
| `--version <tag\|latest>` | Install a specific release tag (default: `latest`) |
| `--dest <dir>` | Binary install directory (default: `~/.local/bin`) |
| `--shims-dir <dir>` | Override the multicall shims directory |
| `--no-shims` | Skip creating `zsh`, `bash`, `rbash`, `sh`, and `dash` shims |
| `--setup` | Launch `osh setup` after installation completes |
| `--dry-run` | Print planned actions without network requests or writes |
| `--uninstall` | Remove `osh` and matching symlinks from the shims directory |
| `GITHUB_TOKEN` / `GH_TOKEN` | Avoid GitHub API rate limits or download from a private repository (or authenticate `gh`) |

Prebuilt archives are published for `x86_64-unknown-linux-gnu` (`glibc 2.28+`), `aarch64-unknown-linux-gnu` (`glibc 2.28+`), `aarch64-apple-darwin`, and `x86_64-apple-darwin`. Older Linux distributions should build from source with `scripts/install-local.sh`.

### Homebrew

```sh
brew tap oneshell-sh/tap
brew trust oneshell-sh/tap
brew install osh
```

Homebrew 6.0+ requires trusting third-party taps first (omit `brew trust` on Homebrew < 6.0, or run `brew trust --formula oneshell-sh/tap/osh` to trust only this formula). Homebrew places the multicall shims at `$(brew --prefix)/opt/osh/libexec/osh`.

### cargo-binstall

Install the prebuilt GitHub Release binary into `~/.cargo/bin/osh` (or `$CARGO_HOME/bin/osh`, falling back to building from source when no prebuilt archive exists for your target), then create the multicall shims:

```sh
cargo binstall osh
osh install-shims
```

Because the binary lives in `~/.cargo/bin/osh`, `osh install-shims` creates shims in `~/.cargo/libexec/osh` (not `~/.local/libexec/osh`). Run `osh shims-dir` to confirm the active shim directory.

### Agent Skill (Claude Code, Codex, Antigravity, OpenCode, Cursor)

OneShell ships a self-contained Agent Skill at [`skills/osh/SKILL.md`](../skills/osh/SKILL.md) (also bundled in release tarballs). Inspect it before installing, then place it in your agent's skills directory (for example `~/.agents/skills/osh/SKILL.md`, `~/.claude/skills/osh/SKILL.md`, or `~/.codex/skills/osh/SKILL.md`):

```sh
mkdir -p ~/.agents/skills/osh
curl -fsSL https://raw.githubusercontent.com/oneshell-sh/osh/v0.1.4/skills/osh/SKILL.md \
  -o ~/.agents/skills/osh/SKILL.md
```

For one-off agent setup without installing the skill, point the agent at `https://oneshell.sh/setup.md`.

## Build from source

Building from source requires Rust 1.88 or later. Run the local installer to compile with full LTO and `-C target-cpu=native`:

```sh
scripts/install-local.sh
```

Pass `--pgo` to run a two-stage profile-guided optimization build with `llvm-profdata`, or pass `--dest <dir>`, `--shims-dir <dir>`, `--no-shims`, or `--dry-run`.

To produce a portable release binary without `-C target-cpu=native`, run Cargo directly:

```sh
cargo build --release --locked --bin osh
```

See [CONTRIBUTING.md](../CONTRIBUTING.md) for the workspace layout and full verification suite.

## Guided setup (`osh setup`)

Run the built-in guided setup to install shims, smoke-test the target dialect, and configure reversible Tier A activation (`# >>> osh >>>` managed `PATH` block), optional AI MCP configs, and the bundled Agent Skill:

```sh
osh setup              # interactive wizard on a TTY
osh setup --dry-run    # preview planned changes without writing files
osh setup --yes        # non-interactive Tier A setup (never triggers chsh)
osh setup status       # read-only readiness checklist
osh setup snippet      # print shell PATH, terminal emulator, and MCP snippets
osh setup mcp --print  # preview MCP configs for Claude/Codex/Cursor/Antigravity/OpenCode
osh setup mcp --all    # configure detected AI MCP clients idempotently
osh setup --skill      # install bundled SKILL.md to ~/.agents/skills/osh/SKILL.md
osh setup undo --mcp   # remove managed RC blocks and osh MCP entries
```

## Post-install verification

Ensure `~/.local/bin` (for the installer script) or `~/.cargo/bin` (for `cargo-binstall`) is on `PATH`, then verify the install:

```sh
osh --version
osh doctor
```

## Activating shims via `PATH`

Prepend the shim directory to `PATH` to invoke `osh` as `zsh`, `bash`, `rbash`, `sh`, or `dash`:

- Installer script: `~/.local/libexec/osh`
- `cargo-binstall`: `~/.cargo/libexec/osh`
- Homebrew: `$(brew --prefix)/opt/osh/libexec/osh`

```sh
export PATH="$(osh shims-dir):$PATH"
```

To create shims in a custom directory, run:

```sh
osh --install-shims <dir>
```

You can also invoke each dialect explicitly through the `osh` binary without modifying `PATH`:

```sh
osh --version
osh zsh -fc 'print -l $ZSH_VERSION'
osh bash -c 'echo $BASH_VERSION'
osh sh -c 'echo posix-via-zsh-emulation'
osh dash -c 'echo strict-posix'
```

## Setting `osh` as your default login shell

Use the built-in safe command (never register bare `osh`). It smoke-tests the dialect shim with `-lic exit`, records your previous shell, registers the shim in `/etc/shells` without duplicates, and runs `chsh`:

```sh
osh login-shell set zsh --dry-run   # preview without modifying system files
osh login-shell set zsh             # or: bash
```

In a new login session, confirm with:

```sh
echo "$SHELL"
"$SHELL" --version
# Zsh shim:  zsh 5.9.3 (osh 0.1.4)
# Bash shim: GNU bash, version 5.3.0(1)-osh
osh --version
```

Manual equivalent (for older releases or environments without `chsh`):

```sh
SHIM="$(osh shims-dir)/zsh"   # or /bash; never bare osh
"$SHIM" -lic exit \
  && { grep -qxF "$SHIM" /etc/shells || printf '%s\n' "$SHIM" | sudo tee -a /etc/shells >/dev/null; } \
  && chsh -s "$SHIM"             # or: sudo usermod -s "$SHIM" "$USER" (Linux without chsh)
```

## Upgrading

Re-run the command matching your install method:

- Hosted installer: `curl -fsSL https://oneshell.sh/install.sh | bash` (or `scripts/install.sh` from a checkout)
- Homebrew: `brew upgrade osh`
- `cargo-binstall`: `cargo binstall osh`
- Source build: `scripts/install-local.sh`

## Uninstalling (rollback first)

Revert your login shell **first**:

```sh
osh login-shell revert
# Manual fallback using system PATH:
# chsh -s "$(PATH=/usr/bin:/bin command -v zsh || PATH=/usr/bin:/bin command -v bash || echo /bin/sh)"
```

Then remove the package and shims for your install method:

- Installer script: `scripts/install.sh --uninstall` (or `bash <(curl -fsSL https://oneshell.sh/install.sh) --uninstall`)
- Homebrew: `brew uninstall osh`
- `cargo-binstall`: `SHIMS_DIR="$(osh shims-dir)" && cargo uninstall osh && rm -rf "$SHIMS_DIR"` (defaults to `${CARGO_HOME:-$HOME/.cargo}/libexec/osh`)
