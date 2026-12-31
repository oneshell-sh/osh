# Doctor and cache

`osh` provides read-only version, diagnostic, and cache status commands so users can verify binary identity, runtime health, and shell setup without mutating system state.

## Sub-features

- `version-info` prints the `osh` version and supported dialects.
- `doctor-health` checks binary and runtime health without modifying `$HOME` or `/etc/shells`.
- `login-shell-status` reports the account login shell read-only.

## How to get to it (user POV)

- Run `osh --version`, `osh doctor`, or `osh login-shell status` in a terminal.

## Driving it with verify-osh.py

Preconditions:

- `OSH_BIN` points to an executable `osh` binary.

- **Doctor bundle.** Run `python3 .agents/skills/verify/scripts/verify-osh.py doctor --bin "$OSH_BIN"`. Output JSON contains `"ok": true` with passing `version`, `doctor`, `zsh_echo`, and `mcp_initialize` checks.
- **Cache, shims, and login shell read-only check.** Run `python3 .agents/skills/verify/scripts/verify-osh.py cli --bin "$OSH_BIN" --dialect zsh --cmd "\"$OSH_BIN\" cache status && \"$OSH_BIN\" shims-dir && \"$OSH_BIN\" login-shell status" --scratch "$SCRATCH" --evidence "$EVIDENCE" --feature doctor-and-cache`. Exit code `0` and stdout reports cache dir, shims dir, and account shell status without modifying system files.

## Gotchas

- Never run `osh login-shell set` during automated verification.
- `osh doctor` always exits `0`; inspect `checks.doctor.detail` rather than relying on exit code alone.
- `verify-osh.py` isolates `HOME`/`ZDOTDIR`/`TMPDIR`/`XDG_CACHE_HOME` while inheriting caller `PATH`.
