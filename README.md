# Guz

A fast app launcher, file search, and monitor controller for Windows 11, written in Rust directly on Win32 and Direct2D.

I built this because Windows Search is slow, Electron launchers eat hundreds of megabytes of RAM sitting in the tray, and vendor monitor apps take forever to open just to change brightness. Guz compiles to a single ~1.1 MB executable with no runtime dependencies, uses ~0% CPU when hidden, and follows your Windows theme and accent color.

![Guz launcher](docs/assets/guz-hero.png)

<table>
  <tr>
    <td><img src="docs/assets/guz-monitor.png" alt="Monitor controls" /></td>
    <td><img src="docs/assets/guz-light-actions.png" alt="Light mode and action drawer" /></td>
  </tr>
</table>

## What it does

Press `Alt+Space` to open a single search bar. You can drag it anywhere on screen and it remembers the position (reset it anytime from the tray menu).

- Search Start Menu apps, Microsoft Store/UWP apps, and user folders (`Documents`, `Downloads`, `Desktop`, `Pictures`, `Videos`, `Music`) with typo tolerance, frecency ranking, and Store vs desktop deduplication. Prefix with `img`, `vid`, `audio`, or `media` to narrow to media files.
- Control DDC/CI monitors (`monitor` or `dell`): brightness, contrast, volume, input source, color presets, and basic window tiling. Factory reset VCP codes are blocked.
- Evaluate math (`(1280 * 0.75) + 40`), hex/binary, unit conversions, and hex colors (`#60a5fa`) inline.
- Browse the last 64 clipboard entries (`clip` or `Ctrl+6`). Password-manager and Windows clipboard ignore flags are respected so secrets stay out of history.
- Look up built-in Windows shortcuts (`language`, `screenshot`, `emoji`, `snap`, `task manager`) instead of duplicating OS features.
- Press `Tab` on any result for actions: reveal in Explorer, copy path, run as admin, or hold `Enter` for 0.75 s to send a file or broken shortcut to the Recycle Bin.
- Automatically pauses `Alt+Space` while a fullscreen or borderless game is focused, or for any executable listed in `disabled_apps` (also toggleable from the tray menu or `Ctrl+,`).

## Install

Download from [GitHub Releases](https://github.com/oddjob23/guz/releases):

- `GuzSetup-vX.Y.Z-x64.exe` installs per-user into `%LocalAppData%\Programs\Guz` (no admin prompt), registers a Start Menu shortcut, and optionally starts with Windows.
- `guz-vX.Y.Z-win64.zip` is a portable zip: extract anywhere and run `guz.exe`. Static CRT is linked in, so no VC++ redistributable is needed. SHA-256 hashes are in `SHA256SUMS.txt`.

## Shortcuts

| Keys | Action |
| :--- | :--- |
| `Alt + Space` | Show or hide Guz |
| `Right` / `End` (at end of text) | Accept inline autofill suggestion |
| `Left` / `Right` (empty bar) or `Ctrl + 1..7` | Switch category (`All`, `Apps`, `Files`, `Calc`, `Monitor`, `Clip`, `System`) |
| `Tab` | Open action drawer, or move focus in Monitor Control |
| `Enter` / `Ctrl + Enter` / `Shift + Enter` | Run / Run as admin / Secondary action |
| Hold `Enter` (on Delete) | Send file or broken shortcut to Recycle Bin |
| `Ctrl + C` / `Ctrl + O` | Copy selection or path / Reveal in Explorer |
| `Ctrl + ,` or `guz settings` | Open settings |
| `Esc` | Close drawer, clear query, or hide |

Standard text editing shortcuts (`Ctrl+A`, `Ctrl+Z`/`Y`, `Ctrl+Backspace`/`Delete`, word selection) work in the input box.

## Configuration

Config lives at `%AppData%\guz\config.toml`. You only need to include values you want to override:

```toml
hotkey = "Alt+Space"
theme = "System"            # System | Dark | Light
use_acrylic = false
remember_window_position = true
max_results = 8
pause_in_fullscreen = true
disabled_apps = ["League of Legends.exe", "cs2.exe", "mstsc.exe"]
scan_path_bins = false

# File and media indexer
file_search_max_files = 250000
file_search_max_ram_mb = 128
file_search_max_depth = 12
file_search_exclude_dirs = ["node_modules", ".git", "target", ".venv", "dist", "build"]
# file_search_roots = ["C:\\Users\\you\\Documents", "D:\\Media"]
```

## Building from source

Needs Windows 11 (x64), Rust (`x86_64-pc-windows-msvc`), and the Windows SDK (`rc.exe` for the embedded icon and manifest).

```powershell
git clone https://github.com/oddjob23/guz.git
cd guz
cargo build --release
```

To run the local perf check and build a release zip:

```powershell
powershell -ExecutionPolicy Bypass -File scripts\perf_report.ps1 -Label local
powershell -ExecutionPolicy Bypass -File scripts\package_release.ps1
```

Performance budgets and history are in [`PERF_BUDGETS.md`](PERF_BUDGETS.md) and [`perf/HISTORY.md`](perf/HISTORY.md). Distribution notes (signing, WinGet, Scoop) are in [`docs/DISTRIBUTION.md`](docs/DISTRIBUTION.md).

## Notes

Guz is offline-only, skips cloud-only OneDrive files during preview so typing won't trigger downloads, and only deletes to the Recycle Bin. Release builds strip debug info and remap local build paths.

## License

[MIT](LICENSE)
