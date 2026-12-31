# Security Policy

## Supported Versions

VeloSpace is currently in pre-1.0 development. Security fixes target the latest `main` branch and newest release tag.

| Version | Supported |
| :--- | :--- |
| `0.1.x` / `main` | Yes |

## Security Architecture Notes

Because VeloSpace can inspect protected Windows system volumes when explicitly elevated, it enforces several safety boundaries:

- **Least-privilege default:** `velospace.exe` declares `asInvoker` in `app.manifest` and never forces UAC elevation at startup.
- **Session file ACLs:** Persisted `.vsp` session arenas apply explicit DACLs restricting access to the current user SID and `NT AUTHORITY\SYSTEM`.
- **Integrity checks:** Double-buffered `.vsp` headers and exclusion records are verified with `XXH3-64` checksums before use.
- **Destructive action guard:** Deletion of protected system paths is guarded by `SystemDeleteGuardDialog` and explicit confirmation.

## Reporting a Vulnerability

**Please do not report security vulnerabilities through public GitHub issues.**

Instead, please use **GitHub Private Vulnerability Reporting** (`Security` → `Advisories` → `Report a vulnerability` on this repository).

Please include:

1. A description of the vulnerability and its potential impact.
2. Steps to reproduce or a minimal proof of concept.
3. Affected Windows version, architecture (`x64` / `ARM64`), and whether VeloSpace was running elevated.

We aim to acknowledge reports within **72 hours** and share a remediation timeline once the issue is verified.
