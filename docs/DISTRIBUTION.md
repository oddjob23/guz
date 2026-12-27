# Distributing Guz on Windows (Zero False-Positive Checklist)

Windows applies two checks to downloaded executables:
1. **SmartScreen** (reputation check for unsigned downloads marked with Mark-of-the-Web).
2. **Windows Defender / AV heuristics** (checks PE resources, imports, and API patterns).

## Already Built Into Guz
- **Embedded PE `.rsrc` section** (`build.rs`, `assets/guz.rc`, `assets/guz.manifest`, `assets/guz.ico`) with `VS_VERSION_INFO`, multi-size icon (16/32/48/256 px), Windows 10/11 `<supportedOS>`, `PerMonitorV2` DPI, `longPathAware`, and `asInvoker` manifest.
- **Static VC runtime (`+crt-static`)** — zero dependency on `VCRUNTIME140.dll`, runs on clean Windows 11 machines.
- **Stripped debug info & remapped paths** (`/DEBUG:NONE`, `--remap-path-prefix`) — zero local usernames or PDB paths embedded in `guz.exe`.
- **Absolute `%SystemRoot%` paths** for `shutdown.exe`, `ipconfig.exe`, and `explorer.exe` (prevents CWE-426 binary planting).
- **No UPX / packers** — uncompressed ~860 KB native PE.
- **Per-user Inno Setup installer** (`installer/guz.iss`) — installs to `%LocalAppData%\Programs\Guz` without admin UAC, optional autostart, clean uninstall.
- **SHA-256 checksums** (`dist/SHA256SUMS.txt`) generated automatically on every release.

## Recommended Publishing Steps

### 1. Code Signing (Eliminates SmartScreen Popups)
- **Free for open source — SignPath Foundation:** https://signpath.io/foundation/
  - Requires a public OSI-licensed GitHub repo (MIT qualifies) and reproducible builds via GitHub Actions (`.github/workflows/release.yml` is already set up with a commented SignPath step).
- **Low-cost instant trust — Microsoft Trusted Signing (~$9.99/mo):** https://azure.microsoft.com/en-us/products/trusted-signing
  - Grants immediate SmartScreen reputation from release #1.
- **Microsoft Store (`runFullTrust` MSIX, ~$19 one-time):** Microsoft signs the package and handles automatic updates.

### 2. Submit Unsigned Beta Builds to Microsoft Security Intelligence
If releasing before code signing is active, submit the ZIP/EXE as a false-positive prevention check:
- https://www.microsoft.com/en-us/wdsi/filesubmission → select **Software developer** → upload `guz.exe` and link the public GitHub repo.

### 3. Publish via Package Managers (No Browser Mark-of-the-Web Warning)
- **WinGet:** Update `<owner>` and `<SHA256_HEX_UPPERCASE>` in `packaging/winget/Guz.Guz.yaml` and open a PR to `microsoft/winget-pkgs`.
- **Scoop:** Host `packaging/scoop/guz.json` in your own Scoop bucket (`scoop bucket add guz https://github.com/<owner>/scoop-guz`) or submit to `ScoopInstaller/Extras`.

## Release Flow
```powershell
# Local build, tests, perf smoke, and portable ZIP
powershell -ExecutionPolicy Bypass -File scripts\perf_report.ps1 -Label v0.1.0
powershell -ExecutionPolicy Bypass -File scripts\package_release.ps1

# Push a tag to trigger .github/workflows/release.yml
git tag v0.1.0
git push origin v0.1.0
```
