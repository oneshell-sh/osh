# Interactive PTY and ZLE

Interactive `osh` sessions render prompts under `xterm-256color`, handle line editing and bracketed paste, and restore terminal state on exit.

## Sub-features

- `pty-prompt` renders an interactive prompt and executes typed commands.
- `pty-paste` accepts bracketed paste and mid-line edits without emitting raw stderr noise.
- `pty-exit` exits cleanly on `exit` and leaves no stray child process.

## How to get to it (user POV)

- Launch `osh zsh -i` or `osh bash -i` in a terminal emulator (`TERM=xterm-256color`).

## Driving it with verify-osh.py

Preconditions:

- `verify-osh.py doctor --bin "$OSH_BIN"` reports `"ok": true`.

- **Interactive Zsh command execution.** Run `python3 .agents/skills/verify/scripts/verify-osh.py pty --bin "$OSH_BIN" --dialect zsh --send 'echo pty_ok\r' --expect 'pty_ok' --scratch "$SCRATCH" --evidence "$EVIDENCE" --feature interactive-pty-zle`. Exit code `0` and JSON output shows `"matched": true`.
- **Proof.** Check `pty-*.log` and `pty-*.json` under `$EVIDENCE/interactive-pty-zle/`.

## Gotchas

- `verify-osh.py` spawns via multicall `[dialect, "-i"]` and isolates `HOME`/`ZDOTDIR`, so user plugins (such as `you-should-use` or `zsh-syntax-highlighting`) are not loaded by default.
- `cmd_pty` checks substring matching after the injected keys; inspect `pty-*.log` to verify absence of raw stderr noise.
- For formal `FgJobControl` and `ZleFdWatchFairness` invariants, run `./scripts/check-formal.sh --all`.
