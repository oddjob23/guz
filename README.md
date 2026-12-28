# Guz

**Ultra-lightweight native Rust Windows 11 launcher, utility bar, and display controller.**

Built with pure Win32 + Direct2D + DirectWrite + DirectComposition: **no Electron, no WebView2, no async runtime, 0.00% idle CPU**, and under **1 MB** single-file binary with zero external runtime dependencies.

![Guz: Fast Native Windows 11 Launcher & Utility Bar](docs/assets/guz-hero.png)

<table>
  <tr>
    <td><img src="docs/assets/guz-monitor.png" alt="Guz Monitor &amp; Display Control" /></td>
    <td><img src="docs/assets/guz-light-actions.png" alt="Guz Light Mode Accent Sync &amp; Action Drawer" /></td>
  </tr>
  <tr>
    <td align="center"><sub><b>Monitor &amp; Display Control</b>: DDC/CI sliders, inputs, presets &amp; Easy Arrange</sub></td>
    <td align="center"><sub><b>Windows Theme &amp; Accent Sync</b>: Light/Dark Mica + Hold-to-Delete Action Drawer</sub></td>
  </tr>
</table>

---

## Features

- **58 dp Spotlight Bar (`Alt+Space`):** Pure single-line search bar when empty; expands smoothly only when searching or cycling categories (`←` / `→` or `Ctrl+1..7`).
- **Fuzzy App, File & Media Search:** Indexes Start Menu `.lnk` shortcuts, UWP/MSIX `shell:AppsFolder` apps, App Paths, and user folders (`Documents`, `Downloads`, `Desktop`, `Pictures`, `Videos`, `Music`) in a compact packed RAM index (~85 bytes/file: 250k files default, up to 1.5M+ files in 128 MB or 3M files in 256 MB) with configurable roots, exclusions, file/RAM limits, typo tolerance, frecency ranking, image dimension previews, and media filters (`img`, `vid`, `audio`, `media`). Deduplicates Microsoft Store vs Win32 entries automatically.
- **Built-In Windows Shortcut Hints:** Instead of duplicating OS features, searching `language`, `screenshot`, `emoji`, `snap`, `task manager`, or `shortcuts` surfaces native Windows 11 shortcuts (`Win+Space`, `Win+Shift+S`, `Win+.`, `Win+Z`, `Ctrl+Shift+Esc`) with alternates and one-click copy.
- **Inline Calculator, Units & Color Swatches:** Instant math, hex/binary literals, unit conversions, DPI scaling helpers, and color previews (`#60a5fa`).
- **Privacy-First Clipboard History (`clip` / `Ctrl+6`):** 64-item ring buffer that automatically skips password-manager entries (`ExcludeClipboardContentFromMonitorProcessing`, `Clipboard Viewer Ignore` / KeePass, `CanIncludeInClipboardHistory = 0`, `CanUploadToCloudClipboard = 0`).
- **Contextual Action Drawer (`Tab`):** Reveal in Explorer, copy target path/AUMID, run elevated, and **press-and-hold (0.75 s) Recycle Bin delete** with safety guards (never deletes OS/drive/profile roots or wildcards).
- **Safe Monitor & Display Control (`monitor`):** Non-blocking DDC/CI brightness, contrast, volume, inputs, presets, and **Easy Arrange** window tiling on the active monitor. Read-only safe by default; blocks factory-reset VCP registers (`0x04/0x05/0x06/0x08/0x0A/0xB0`).
- **Game Mode & Auto-Pause:** Event-driven `SetWinEventHook(EVENT_SYSTEM_FOREGROUND)` unregisters `Alt+Space` automatically in fullscreen/borderless games and any `disabled_apps` entry in `config.toml`, passing keys straight through to your game. Manual toggle in the tray menu and `Ctrl+,` Settings.
- **Full Text-Input Shortcuts:** `Ctrl+A`, `Shift`/`Ctrl`/`Home`/`End` selection, `Ctrl+C`/`X`/`V`, `Ctrl+Backspace`/`Delete`, `Ctrl+Z`/`Y`, blinking caret synced to Windows `GetCaretBlinkTime()`.

---

## Keyboard Shortcuts

| Shortcut | Action |
| :--- | :--- |
| `Alt + Space` | Toggle Guz (configurable in `config.toml`) |
| `←` / `→` (empty bar) or `Ctrl + 1..7` | Switch category pill (`All`, `Apps`, `Files`, `Calc`, `Monitor`, `Clip`, `System`) |
| `Tab` | Open / close Action Drawer (or cycle focus in Monitor Control) |
| `Enter` / `Ctrl + Enter` / `Shift + Enter` | Primary action / Run as Administrator / Secondary action |
| `Hold Enter` (on Delete action) | Press-and-hold 0.75 s to move file/broken shortcut to Recycle Bin |
| `Ctrl + C` / `Ctrl + O` | Copy selected text or target path / Reveal in Explorer |
| `Ctrl + ,` or `guz settings` | Open Guz Settings & Hotkey Guard |
| `Ctrl + Shift + P` | Toggle live Performance HUD sparkline |
| `Esc` | Close drawer → clear query → hide overlay |

---

## Installation

### Option 1: Per-User Installer (Recommended)
Download `GuzSetup-vX.Y.Z-x64.exe` from GitHub Releases (installs to `%LocalAppData%\Programs\Guz`, no admin UAC required, optional *Start with Windows* checkbox).

### Option 2: Portable ZIP
Download `guz-vX.Y.Z-win64.zip`, verify its SHA-256 against `SHA256SUMS.txt`, extract, and run `guz.exe`. Links static CRT, so no VC++ Redistributable is required.

### Option 3: Build from Source
Requires Windows 11 (x64), Rust Edition 2024 (`x86_64-pc-windows-msvc`), and MSVC Build Tools / Windows SDK (`rc.exe`).
```powershell
git clone https://github.com/oddjob23/guz.git
cd guz
powershell -ExecutionPolicy Bypass -File scripts\perf_report.ps1 -Label local
powershell -ExecutionPolicy Bypass -File scripts\package_release.ps1
```

See [`docs/DISTRIBUTION.md`](docs/DISTRIBUTION.md) for code signing (SignPath Foundation / Microsoft Trusted Signing), Microsoft Defender submission, WinGet, and Scoop publishing.

---

## Configuration (`%AppData%\guz\config.toml`)

```toml
hotkey = "Alt+Space"
theme = "System"            # System | Dark | Light
use_acrylic = false
max_results = 8
pause_in_fullscreen = true
disabled_apps = ["League of Legends.exe", "cs2.exe", "mstsc.exe"]
scan_path_bins = false

# File & Media Index controls (~85 bytes/file in packed RAM slabs)
file_search_max_files = 250000
file_search_max_ram_mb = 128
file_search_max_depth = 12
file_search_exclude_dirs = ["node_modules", ".git", "target", ".venv", "dist", "build"]
# file_search_roots = ["C:\\Users\\you\\Documents", "D:\\Media"]
```

---

## Performance & Footprint Budgets

Measured on every build via `scripts\perf_report.ps1` and tracked in [`PERF_BUDGETS.md`](PERF_BUDGETS.md):

| Metric | Target | Hard Ceiling |
| :--- | :---: | :---: |
| Stripped release `guz.exe` | <= 1.1 MB | <= 1.5 MB |
| Idle resident RAM (trimmed WS) | <= 14 MB WS | <= 20 MB WS |
| Idle CPU (hidden / settled) | 0.00% | <= 0.05% |
| Wake (`Alt+Space` → first frame) | <= 12 ms | <= 20 ms |
| 2,000-item fuzzy query | <= 2.0 ms | <= 5.0 ms |

---

## Security & Privacy

- **100% local & offline:** zero network calls, zero telemetry, zero analytics.
- **No personal paths in binaries:** release builds strip debug directories (`/DEBUG:NONE`) and remap local source/user paths (`--remap-path-prefix`).
- **OneDrive-safe previews:** skips cloud-only `OFFLINE` / `RECALL_ON_DATA_ACCESS` files so typing never stalls on downloads.
- **Safe deletion:** Recycle Bin only (`FOF_ALLOWUNDO`), rejects drive/OS/profile roots and wildcards, requires 0.75 s press-and-hold.
- **Hardware-safe DDC/CI:** never probes/writes factory reset registers or undocumented vendor codes on unknown monitors.

## License

[MIT](LICENSE)
