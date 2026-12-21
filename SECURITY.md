# Security Policy

## Supported Versions

| Version | Supported |
| --- | --- |
| `0.1.x` | Yes |

## Reporting a Vulnerability

Please report security vulnerabilities privately through GitHub Security Advisories:

https://github.com/oneshell-sh/osh/security/advisories/new

Do not open public issues for suspected security vulnerabilities. Include a minimal reproduction script, the `osh --version` output, your platform/architecture, and the observed impact.

We will acknowledge receipt within 72 hours and coordinate a fix and disclosure timeline with you.

## Security Boundaries in Scope

- Multi-dialect lexer, parser, expansion engine, and bytecode VM safety
- `osh-sys` syscall boundary and privilege/file-descriptor isolation
- `osh-jit` W^X code-arena protection and OSR deoptimization bridge
- Private file-descriptor table isolation and `SavedFdFrame` rollback semantics
- Interactive ZLE terminal raw-mode handling and watched-FD dispatch
