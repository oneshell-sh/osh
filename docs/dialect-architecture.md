# Multi-Dialect Architecture (Shape A)

OneShell (`osh` Rust and `osh-blood` Blood) executes POSIX `sh`, `dash`, GNU Bash 5.3, `rbash`, Zsh 5.9.3, and `ksh` emulation on a single pipeline (`cli -> parse -> hir -> state -> vm -> builtins -> jit`).

Instead of scattering raw `dialect == ...` branches, multi-dialect semantics are modeled as **5 single-owner contracts** flowing one way:

```text
argv[0] + env(POSIXLY_CORRECT) + CLI flags
   |
   v  (1) InvocationProfile / ShellProfile   [cli]
BaseDialect + StartupProfile
   |
   v  (2) ShellOptions / OptionBank          [core/state, Copy]
   +---> (3) SyntaxPolicy / SyntaxOptions    [parse, Copy]
   +---> (4) EvalPolicy + policy_key: u64    [vm/jit/cache, Copy]
   +---> (5) BuiltinSpec + SpecialClass      [builtins, .rodata]
```

## Contracts

1. **`ShellProfile` (`PosixSh | Dash | Bash | Rbash | Zsh | Ksh`)**
   - Distinguishes `Dash` from `PosixSh`, and `Rbash` from `Bash`, at the CLI boundary while keeping `DialectId` (`Posix | Bash | Zsh`) as the compact base family seed.
2. **`ShellOptions` / `OptionBank`**
   - Single mutable owner of runtime option bits, emulation mode, active `ShellProfile`, and restricted flag.
3. **`SyntaxPolicy` / `SyntaxOptions`**
   - Immutable `Copy` snapshot consumed by the parser (`GrammarFamily`, alias mode, glob/quote/loop/identifier flags).
4. **`EvalPolicy` + `policy_key() -> u64`**
   - Flat `Copy` snapshot of runtime semantics (`array_base`, `word_split`, `extended_glob`, `null_glob`, `special_builtin: SpecialBuiltinMode`, `echo_mode: EchoMode`, `posix_mode`, `posix_builtins`, `restricted`, etc.).
   - `policy_key()` deterministically packs every semantic field into a 64-bit integer used as the invalidation/deopt guard for Tier-2 JIT entries and policy/bytecode caches.
5. **`BuiltinSpec` + `SpecialClass`**
   - Separates POSIX special builtins (`PosixSpecial`) from Bash-POSIX-only specials (`BashPosixSpecial`, e.g., `source`) and Zsh `POSIX_BUILTINS` semantics (`times`).

## 6-Mode Conformance Matrix

Verified by `conformance/dialect_matrix.py` against host `/bin/dash`, `/bin/bash`, `/usr/bin/zsh`:

| Mode | Invocation | Key pinned behaviors |
| --- | --- | --- |
| `sh` | `osh sh -c ...` | `x=1 :` persists `x=1`; word split on; literal `a\nb` or POSIX policy |
| `dash` | `osh dash -c ...` | `echo "a\nb"` expands `\n`; `local` in functions; `x=1 :` persists; no `source`/`shopt` |
| `bash` | `osh bash -c ...` | `echo "a\nb"` literal; `x=1 :` does not persist; 0-based arrays |
| `bash --posix` | `osh bash --posix -c ...` / `POSIXLY_CORRECT=1` | `echo "a\nb"` literal; `x=1 :` persists; `enable -ps` includes `source` & `times` |
| `zsh` | `osh zsh -c ...` | `echo "a\nb"` expands `\n`; `x=1 :` does not persist; no unquoted split; 1-based arrays |
| `zsh emulate -L sh` | `osh zsh -c 'emulate -L sh; ...'` | `x=1 :` persists; unquoted word split on; `setopt KSH_ARRAYS` flips to 0-based |

## Structural Ratchets

- `osh/scripts/check-structure.sh`: `OSH_MAX_RAW_DIALECT_CHECKS` caps raw `dialect ==/!= DialectId::` checks in non-test production code.
- `osh-blood/scripts/check-structure.sh`: Gate #8 forbids negated dialect checks; Gate #12 forbids raw `EvalPolicy`-covered option reads; Gate #16 (`OSH_MAX_RAW_DIALECT_CHECKS`) caps raw positive/negative dialect checks in non-test production code.
