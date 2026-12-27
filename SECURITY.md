# Security Policy

## Supported Versions

Only the latest release built from `main` is actively supported with security fixes.

## Reporting a Vulnerability

Please **do not** open a public GitHub issue for security vulnerabilities.

Instead, use **GitHub Private Vulnerability Reporting** under the repository's **Security → Advisories → Report a vulnerability** tab:
- https://github.com/oddjob23/guz/security/advisories/new

Include reproduction steps, Windows version, and affected component (launcher, Recycle Bin guard, DDC/CI monitor worker, clipboard filter, or installer).

## Security & Privacy Guarantees

- **100% offline & zero telemetry:** Guz makes zero network requests.
- **Reproducible, hardened Windows builds:**
  - Linked with static VC runtime (`+crt-static`, zero `VCRUNTIME140.dll` import).
  - Embedded PE version info, icon, and `asInvoker` Win11 manifest (`assets/guz.manifest`).
  - Stripped debug directories (`/DEBUG:NONE`) and remapped local paths (`--remap-path-prefix`).
  - Built exclusively from protected `main` via SHA-pinned GitHub Actions with published `SHA256SUMS.txt`.
- **Safe system interactions:**
  - Recycle Bin deletion rejects wildcards, UNC/device paths, drive roots, OS/profile roots, and directories, and requires a 0.75 s press-and-hold.
  - System utilities (`shutdown.exe`, `ipconfig.exe`, `explorer.exe`) resolve absolute `%SystemRoot%` paths to prevent CWD binary planting.
  - Clipboard history respects `ExcludeClipboardContentFromMonitorProcessing`, `Clipboard Viewer Ignore` (KeePass), `CanIncludeInClipboardHistory = 0`, and `CanUploadToCloudClipboard = 0`.
  - DDC/CI monitor control blocks factory-reset registers (`0x04/0x05/0x06/0x08/0x0A/0xB0`) and unverified vendor codes (`0xE0..=0xFF`) by default.
