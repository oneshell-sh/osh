# Security policy

## Supported versions

| Version | Supported |
| --- | --- |
| `0.1.x` | Yes |

## Report a vulnerability

Report suspected vulnerabilities privately through GitHub Security Advisories at https://github.com/oneshell-sh/osh/security/advisories/new. Do not open public issues for security bugs.

Include these details in your report:

- A minimal reproduction script.
- The output of `osh --version`.
- Your operating system and CPU architecture.
- The observed impact.

Maintainers acknowledge reports within 72 hours and coordinate fixes and disclosure timelines with the reporter.

## Security boundaries in scope

- Multi-dialect lexer, parser, expansion engine, and bytecode VM safety.
- `osh-sys` syscall boundary, privilege handling, and file-descriptor isolation.
- `osh-jit` W^X code-arena protection and OSR deoptimization bridge.
- Private file-descriptor table isolation and `SavedFdFrame` rollback behavior.
- Interactive ZLE terminal raw-mode handling and watched file-descriptor dispatch.
