//! Bundled OneShell Agent Skill (`SKILL.md`) installer for `osh setup --skill`.

use std::path::{Path, PathBuf};

use super::rc::{RcEditOutcome, write_file_atomic};

/// Concise self-contained Agent Skill bundled directly inside the `osh` binary.
pub const BUNDLED_SKILL_MD: &str = "\
---
name: osh
description: Install, verify, activate, diagnose, safely switch login shell, roll back OneShell (osh), or use its native multi-shell MCP server (osh mcp) for stateful agent shell workflows.
---

# OneShell (`osh`) Setup & Operations Skill

Safety invariants:
- Prefer **Tier A** reversible activation (`osh setup --path` or terminal emulator config) by default.
- Ask for explicit user confirmation before running `sudo`, editing `/etc/shells`, or running `osh login-shell set`.
- Never register bare `osh` as a login shell; use only a dialect shim (`.../libexec/osh/zsh` or `.../libexec/osh/bash`).
- Keep the current terminal session open until a **new** login session is verified.
- Always revert the login shell before uninstalling if the account login shell points to `osh`.

## Quick setup & status

```sh
osh setup --dry-run   # preview planned changes without writing files
osh setup --yes       # non-interactive Tier A setup (shims + smoke test + managed PATH block)
osh setup status      # read-only readiness checklist
osh doctor            # full diagnostics (PATH shadow, shim targets, cache, terminal UX)
```

## AI Agent / MCP integration

```sh
osh setup mcp --print   # show config snippets without editing files
osh setup mcp --all     # configure detected clients (claude, codex, cursor, antigravity, opencode)
osh mcp --timeout-ms 60000 --max-output 32768 --truncate middle
```

Tools (8): `inspect`, `exec` (supports `background: true`), `job` (`list`, `status`, `output`, `kill`), `snapshot`, `restore`, `snapshots`, `state`, `reset`.

## Login shell & safe rollback

```sh
osh login-shell set zsh --dry-run   # or bash
osh login-shell set zsh             # requires explicit user confirmation
osh login-shell revert --dry-run
osh login-shell revert
osh setup undo --mcp                # remove managed RC blocks and osh MCP entries
```
";

/// Returns the default cross-agent skill file path (`~/.agents/skills/osh/SKILL.md`).
#[must_use]
pub fn default_skill_path(home: &Path) -> PathBuf {
    home.join(".agents")
        .join("skills")
        .join("osh")
        .join("SKILL.md")
}

/// Installs or updates `SKILL.md` inside `dest_dir` idempotently.
///
/// # Errors
///
/// Returns an error message if reading or atomic writing fails.
pub fn install_skill(dest_dir: &Path, dry_run: bool) -> Result<(PathBuf, RcEditOutcome), String> {
    let target = dest_dir.join("SKILL.md");
    let outcome = match std::fs::read_to_string(&target) {
        Ok(existing) if existing == BUNDLED_SKILL_MD => RcEditOutcome::Unchanged,
        Ok(_) => RcEditOutcome::Updated,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => RcEditOutcome::Added,
        Err(e) => return Err(format!("cannot read {}: {e}", target.display())),
    };
    if !dry_run && matches!(outcome, RcEditOutcome::Added | RcEditOutcome::Updated) {
        write_file_atomic(&target, BUNDLED_SKILL_MD)?;
    }
    Ok((target, outcome))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_skill_is_idempotent() {
        let dir = std::env::temp_dir().join(format!("osh-skill-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (path, first) = install_skill(&dir, false).unwrap();
        assert_eq!(first, RcEditOutcome::Added);
        assert!(path.is_file());

        let (_, second) = install_skill(&dir, false).unwrap();
        assert_eq!(second, RcEditOutcome::Unchanged);

        std::fs::write(&path, "old content").unwrap();
        let (_, third) = install_skill(&dir, false).unwrap();
        assert_eq!(third, RcEditOutcome::Updated);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
