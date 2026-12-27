# Luma

**A tiny, native Rust + Win32 + Direct2D/DirectWrite/DirectComposition launcher, utility bar, and Dell monitor controller for Windows 11.**

Luma brings a macOS Spotlight-style overlay to Windows 11 without Electron, WebView2, or bloated background daemons. On a single-monitor workstation where Windows Start Search feels sluggish and Dell Display and Peripheral Manager (DDPM) consumes **~1.63 GB of RAM across 14 background processes** (plus ~954 MB on disk and 3 automatic services), Luma aims to deliver instant search, inline utilities, and hardware DDC/CI monitor control in one stripped native executable with zero idle CPU usage.

> **Status:** Early `v0.1.0` developer preview — actively built and measured against strict [Day-0 performance budgets](./PERF_BUDGETS.md).

---

## Features

- **Universal App Search (Corrupted-`.lnk` Resilient)** — Indexes Start Menu `.lnk` shortcuts, `App Paths` registry entries, UWP `AppsFolder` apps, and optional `PATH`/custom executable directories on a background thread while safely handling broken or unreadable `.lnk` files.
- **Fast Fuzzy Ranking + Frecency** — Powered by [`nucleo-matcher`](https://crates.io/crates/nucleo-matcher) with prefix/acronym bonuses and a time-decayed launch frecency store (`%LocalAppData%\luma\frecency.dat`).
- **Inline Calculator, Units, DPI & Color Swatch** — Zero-dependency Pratt expression evaluator supporting arithmetic, hex/binary literals, `% of`, DPI scaling math, unit conversions, and live `#RGB`/`#RRGGBB`/`#RRGGBBAA` color swatches with `RGB` and `HSL` readouts.
- **Privacy-First Clipboard History** — In-memory 64-item ring buffer supporting text, URLs, code snippets, and color values. Automatically skips entries flagged with Windows clipboard privacy exclusion markers (used by password managers such as 1Password, Bitwarden, and KeePass). Never written to disk.
- **Quick File Preview** — Bounded lazy background search across `Documents`, `Downloads`, and `Desktop` (ignoring `node_modules`, `.git`, `target`, `dist`, `build`, etc.), with inline text snippet previews in the right-hand pane.
- **Windows Settings & System Commands** — Settings deep links, power actions (with confirmation guards where appropriate), live process terminator, and active window switcher.
- **Dell U3225QE DDC/CI & Easy Arrange** — Direct `dxva2.dll` monitor control for brightness (`0x10`), contrast (`0x12`), audio line-out volume (`0x62`), input source (`0x60`), color preset (`0x14`), sharpness (`0x87`), power mode (`0xD6`), display mode (`0xDC`), and read-only diagnostics (`0xC0`, `0xC9`, `0xDF`). Includes per-monitor mutex serialization, 50 ms command spacing, retry/backoff with jitter, and pure Win32 Easy Arrange layouts (`50/50 Split`, `3-Column`, `70/30 Focus`, `2×2 Grid`).
  - Hardware-safe by default: factory/reset codes (`0x04/0x05/0x06/0x08/0x0A/0xB0`) and unverified vendor registers (`0xE0..0xFF`) are blocked from automatic writes.
- **Native Glass & 120 Hz+ Spring Animations** — Direct2D + DirectWrite + DirectComposition overlay with Windows 11 Mica/Acrylic backdrop, system light/dark theme tracking, Per-Monitor DPI v2 scaling, reduced-motion respect, spring physics targeting monitor refresh rate, and a blocking `GetMessageW` loop when hidden or settled.

---

## Keyboard Shortcuts & Commands

| Shortcut / Input | Action |
| :--- | :--- |
| `Alt+Space` | Toggle Luma overlay (configurable in `config.toml`; falls back to another hotkey or tray icon if taken) |
| `Esc` | Exit current sub-view (Actions, Monitor, Settings, Clipboard) or dismiss overlay |
| `Tab` | Toggle the Action Drawer for the selected result |
| `Enter` | Execute the primary action (launch app, copy value, apply layout, toggle plugin) |
| `Ctrl+Shift+Enter` | Launch or execute elevated (Administrator) |
| `Ctrl+O` | Reveal selected item in File Explorer |
| `Ctrl+Shift+C` | Copy selected item's path |
| `Ctrl+Shift+P` | Toggle live Performance HUD (FPS, frame-time sparkline, RAM, idle CPU%, wake ms, query µs) |
| `Ctrl+1` – `Ctrl+6` | Jump to category pill (`All`, `Apps`, `Files`, `Calc`, `Monitor`, `System`); `Ctrl+Tab` / `Ctrl+Shift+Tab` cycle pills |
| `Left` / `Right` | Adjust inline slider or monitor brightness (when input is empty or in Monitor view; also `Ctrl+Left/Right` and `Alt+Left/Right` anytime) |
| `Up` / `Down` / `PgUp` / `PgDn` | Move selection by 1 row / 5 rows |
| `Ctrl+V` / `Ctrl+Backspace` | Paste into query / delete previous word |
| `monitor` or `dell` (prefix: `mon `) | Open the Monitor Control view / filter monitor commands |
| `settings` or `plugins` | Open the plugin toggle & settings view |
| `cb <query>` | Search the in-memory clipboard history |

---

## Day-0 Performance Budgets

Performance, binary size, memory footprint, and frame pacing are tracked from commit #1. Live measured snapshots live in [`perf/HISTORY.md`](./perf/HISTORY.md), and the full contract is in [`PERF_BUDGETS.md`](./PERF_BUDGETS.md):

| Metric | Target | Hard Ceiling | How Measured |
| :--- | :---: | :---: | :--- |
| Stripped release `luma.exe` size | <= 1.1 MB | <= 1.5 MB | `scripts/perf_report.ps1` + PE section breakdown |
| Idle resident RAM (Working Set / Private) | <= 14 MB / <= 10 MB | <= 20 MB WS | `GetProcessMemoryInfo` in `--perf-smoke` |
| Idle CPU (hidden or settled) | 0.00% | <= 0.05% | `GetProcessTimes` over 2 s settled soak |
| Cold wake (`Alt+Space` → first frame) | <= 12 ms | <= 20 ms | QPC delta in `src/perf/mod.rs` |
| Search latency (2,000 indexed items) | <= 2.0 ms | <= 5.0 ms | `cargo test --release` + `--perf-smoke` |
| Animation pacing & smoothness | >= 120 FPS (monitor Hz), p99 <= 8.33 ms | 0 jank frames (>1.25× vsync) | 240-frame QPC ring buffer + live Perf HUD (`Ctrl+Shift+P`) |

### Running Benchmarks & Telemetry

```powershell
# Full build + PE section breakdown + release tests + --perf-smoke -> updates perf/HISTORY.md
powershell -ExecutionPolicy Bypass -File scripts\perf_report.ps1 -Label my-change

# Skip rebuild or tests when re-measuring an existing binary
powershell -ExecutionPolicy Bypass -File scripts\perf_report.ps1 -SkipBuild -SkipTests -Label smoke-check

# Direct smoke test (creates a real window with probe-only monitor mode; ZERO DDC/CI writes)
.\target\x86_64-pc-windows-msvc\release\luma.exe --perf-smoke --out perf\latest.json

# Launch interactively with the Performance HUD enabled
.\target\x86_64-pc-windows-msvc\release\luma.exe --perf-hud
```

---

## Build from Source

### Prerequisites

- **Windows 11** (64-bit)
- **Rust toolchain** supporting **Edition 2024** with the `x86_64-pc-windows-msvc` target (MSVC C++ Build Tools installed)

### Compile

```powershell
cargo build --release
```

The workspace `.cargo\config.toml` defaults to `x86_64-pc-windows-msvc` with `/OPT:REF` and `/OPT:ICF`, and `Cargo.toml` enables `opt-level = "z"`, `lto = "fat"`, `codegen-units = 1`, `panic = "abort"`, and `strip = true`. The compiled binary is placed at:

```text
target\x86_64-pc-windows-msvc\release\luma.exe
```

### Optional Feature Flags

All five built-in plugins are enabled by default. You can trim features at compile time:

```powershell
cargo build --release --no-default-features --features "plugin-calc,plugin-monitor"
```

Available flags: `plugin-calc`, `plugin-system`, `plugin-clipboard`, `plugin-monitor`, `plugin-files`.

### Package a Release Archive

```powershell
# Build release binary, stage files + profiles/, create ZIP, and write SHA256SUMS.txt
powershell -ExecutionPolicy Bypass -File scripts\package_release.ps1 -Build

# Package an already-built release binary
powershell -ExecutionPolicy Bypass -File scripts\package_release.ps1
```

Outputs are written to `dist\luma-v<version>-win64\`, `dist\luma-v<version>-win64.zip`, and `dist\SHA256SUMS.txt`.

---

## Configuration & Local Data

Luma stores human-readable TOML configuration under `%AppData%\luma\` and regenerable cache/ranking data under `%LocalAppData%\luma\`. Missing files fall back cleanly to built-in defaults.

| Path | Purpose |
| :--- | :--- |
| `%AppData%\luma\config.toml` | Launcher hotkey, backdrop (`Mica`/`Acrylic`), theme, result count, search roots, plugin toggles |
| `%AppData%\luma\monitor_profiles.toml` | Per-monitor EDID PnP overrides, quirks, input/preset labels, and explicit opt-in flags for experimental registers |
| `%LocalAppData%\luma\frecency.dat` | Time-decayed app launch frecency (`LUMA_FRECENCY_V1`, capped at 4,096 entries) |
| `%LocalAppData%\luma\icons.cache` | Binary cache of extracted `64×64` premultiplied BGRA icons (`LUMAICON`, capped at 512 entries) |

### Example `%AppData%\luma\config.toml`

```toml
hotkey = "Alt+Space"
use_acrylic = false
theme = "System"            # "System" | "Dark" | "Light"
max_results = 8
custom_exe_dirs = []
scan_path_bins = false
# file_search_roots defaults to Documents, Downloads, and Desktop when omitted

[enabled_plugins]
calc = true
system = true
clipboard = true
monitor = true
files = true
```

### Example `%AppData%\luma\monitor_profiles.toml`

Luma ships with a built-in profile for the **Dell U3225QE (`DEL436F`, FW `0x4101`)** matching the community reference at [`profiles/dell/DEL436F_U3225QE.yaml`](./profiles/dell/DEL436F_U3225QE.yaml). To override values or opt into experimental registers on your own unit:

```toml
[[profiles]]
pnp_id = "DEL436F"
vendor = "Dell"
model = "U3225QE"
verified_firmware_c9 = [16641] # 0x4101
allow_experimental_kvm = false # opt-in required for Dell 0xE7 writes
allow_experimental_pbp = false # opt-in required for Dell 0xE8/0xE9 writes

[profiles.quirks]
mask_vcp_60_low_byte = true
ignore_vcp_60_max = true
skip_caps_string = true
retry_on_errors = [3223725449, 3223725451] # 0xC0262589, 0xC026258B
min_command_spacing_ms = 50
max_retries = 3

[[profiles.inputs]]
code = 15 # 0x0F (verified live as 0x0F0F)
label = "DP 1"
verified = true

[[profiles.inputs]]
code = 27 # 0x1B (unverified standard Dell code)
label = "TB4 / USB-C"
verified = false

[[profiles.inputs]]
code = 17 # 0x11 (unverified standard Dell code)
label = "HDMI 1"
verified = false
```

---

## Roadmap

### v0.1 (Current)
- Single-binary Win32 + Direct2D/DirectWrite/DirectComposition overlay with Mica/Acrylic backdrop and 120 Hz+ springs
- App indexing (`.lnk`, `App Paths`, `AppsFolder`, optional `PATH`/custom dirs), `nucleo-matcher`, and frecency
- Built-in plugins: Calculator/Colors, Privacy-First Clipboard, Bounded File Preview, System Commands/Process Killer/Window Switcher, and Dell U3225QE DDC/CI + Easy Arrange
- Day-0 perf smoke harness, live Perf HUD, and community monitor profile schema

### v1.0
- Meet or beat every target in [`PERF_BUDGETS.md`](./PERF_BUDGETS.md) (≤ 14 MB idle WS, 0.00% idle CPU, ≤ 12 ms cold wake)
- In-app settings UI for hotkey, theme, search roots, and monitor profile calibration
- Expanded community-verified monitor profiles (e.g., Dell P2719H, P2722H, P2421DC, and other UltraSharp/MCCS displays)
- Read-only `dump-caps` / `diff-watch` helper flow for safe OSD mapping of color presets (`0x14`), display modes (`0xDC`), ALS (`0x66`), KVM (`0xE7`), and PBP/PIP (`0xE8`/`0xE9`)
- Signed release builds, installer/WinGet package, and automatic startup toggle

### v2.0
- Per-app and time-of-day brightness/color-preset automation rules
- Named custom Easy Arrange zone templates and multi-monitor tiling presets
- Optional feature-gated USB HID peripheral support and CLI/JSON automation hooks
- Optional GPU vendor I2C escape hatches (ADL2 / NVAPI / IGCL) behind feature flags for systems where `dxva2.dll` cannot reach the display

---

## Contributing & License

Contributions — especially hardware-verified monitor profiles — are welcome! Read [`CONTRIBUTING.md`](./CONTRIBUTING.md) before opening a pull request.

Luma is released under the [MIT License](./LICENSE). It is an independent open-source project and is not affiliated with or endorsed by Dell Inc. or Apple Inc.
