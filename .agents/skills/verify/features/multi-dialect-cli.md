# Multi-dialect CLI

The multicall `osh` binary executes scripts under `zsh`, `bash`, `sh`, and `dash` dialect semantics while keeping dialect-specific syntax and builtins isolated.

## Sub-features

- `dialect-zsh` runs Zsh parameter expansions including parse-time anchored `//#`, `//%`, `/#%`, `//#%`, escaped `//\%`, and non-anchored dynamic `$p`.
- `dialect-bash` runs Bash parameter expansions keeping `//#` and `//%` unanchored.
- `dialect-posix` runs POSIX `sh` and `dash` scripts without Bash/Zsh leakage (binary also supports `rbash` and `ksh` applets).
- `pad-width-cap` rejects excessive `printf` widths and Zsh `${(l:...)}`/`${(r:...)}` widths above 16 MiB promptly.

## How to get to it (user POV)

- Run `osh zsh -c <script>`, `osh bash -c <script>`, `osh sh -c <script>`, or `osh dash -c <script>`.
- Invoke a dialect shim symlink (such as `.../libexec/osh/zsh -c <script>`).

## Driving it with verify-osh.py

Preconditions:

- `verify-osh.py doctor --bin "$OSH_BIN"` reports `"ok": true`.

- **Zsh anchored, escaped, and dynamic replace.** Run `python3 .agents/skills/verify/scripts/verify-osh.py cli --bin "$OSH_BIN" --dialect zsh --cmd 's="Found %alias_type here"; w="Found"; p="%here"; printf "%s|%s|%s|%s|%s|%s\n" "${s//#Found/X}" "${s//%here/END}" "${s//\%alias_type/alias}" "${s//$p/END}" "${w/#%Found/X}" "${w//#%Found/Y}"' --scratch "$SCRATCH" --evidence "$EVIDENCE" --feature multi-dialect-cli`. Exit code `0` and stdout equals `X %alias_type here|Found %alias_type END|Found alias here|Found %alias_type here|X|Y`.
- **Bash unanchored double-slash.** Run `python3 .agents/skills/verify/scripts/verify-osh.py cli --bin "$OSH_BIN" --dialect bash --cmd 's="Found %alias_type here"; printf "%s|%s\n" "${s//#Found/X}" "${s//%here/END}"' --scratch "$SCRATCH" --evidence "$EVIDENCE" --feature multi-dialect-cli`. Exit code `0` and stdout equals `Found %alias_type here|Found %alias_type here`.
- **16 MiB pad-width caps (`printf` and Zsh `(l:)`).** Run `python3 .agents/skills/verify/scripts/verify-osh.py cli --bin "$OSH_BIN" --dialect zsh --cmd 'printf "%999999999s" a' --scratch "$SCRATCH" --evidence "$EVIDENCE" --feature multi-dialect-cli` and `python3 .agents/skills/verify/scripts/verify-osh.py cli --bin "$OSH_BIN" --dialect zsh --cmd 'x=a; echo "${(l:999999999::x:)x}"' --scratch "$SCRATCH" --evidence "$EVIDENCE" --feature multi-dialect-cli`. Both exit `1` promptly without hanging (`Value too large for defined data type` and `pad width 999999999 exceeds maximum allowed (16777216)`).
- **Shared conformance suite.** Run `python3 conformance/run.py --edition rust --suite ci --osh "$OSH_BIN"`. Reports `dialect-isolation` `170 passed, 0 failed` and `mcp-contract` `6/6`.

## Gotchas

- `cargo` is wrapped by `forge`, so the binary lives at `target/forge/debug/osh` (not `target/debug/osh`).
- `osh` rejects `-z` as an applet name; pass the dialect as the first positional argument.
- Always verify Zsh/Bash semantic fixes against `/usr/bin/zsh` and `/usr/bin/bash`.
