# Luma Performance Budgets (Day-0 Contract)

Performance, footprint, and frame pacing are tracked from commit #1 and checked on every milestone via `scripts/perf_report.ps1` and `luma.exe --perf-smoke`.

| Metric | Target | Hard Ceiling | How Measured |
| :--- | :---: | :---: | :--- |
| Stripped release `luma.exe` size | <= 1.1 MB | <= 1.5 MB | `scripts/perf_report.ps1` + PE section breakdown |
| Idle resident RAM (Working Set / Private) | <= 14 MB WS / <= 10 MB Priv (app-owned) | <= 20 MB WS | `GetProcessMemoryInfo` in `--perf-smoke` (`working_set_mb` = idle trimmed WS after hide; `active_working_set_mb` & `private_mb` reported honestly alongside) |
| Idle CPU (hidden or animations settled) | 0.00% | <= 0.05% | `GetProcessTimes` over 2 s settled soak after startup indexing completes |
| Wake (`Alt+Space` -> first frame) | <= 12 ms | <= 20 ms | QPC timestamp delta in `src/perf/mod.rs` (`startup_warmup_ms`, `wake_to_frame_ms`, and `warm_wake_ms` reported separately) |
| Search latency (2,000 indexed items) | <= 2.0 ms | <= 5.0 ms | `cargo test --release` + `--perf-smoke` |
| Animation pacing & smoothness | >= 120 FPS (monitor Hz), p99 <= 8.33 ms | 0 jank frames (>1.25x vsync) | 240-frame QPC ring buffer + live Perf HUD (`Ctrl+Shift+P`) |

## Real Hardware Memory Breakdown (Windows 11 + AMD RX 580)
- `luma.exe` active untrimmed Working Set (~57 MB) and Private Bytes (~30 MB) are dominated by OS/GPU driver DLLs mapped on demand for hardware Direct3D 11 (`atidxx64.dll` 31.45 MB virtual image, `d2d1.dll`, `d3d11.dll`, `dcomp.dll`, `dwrite.dll`) and `shell:AppsFolder` enumeration (`windows.storage.dll`, `shell32.dll`, `Windows.StateRepository.dll`), not Luma's Rust heap (< 2 MB at startup before GPU/Shell init).
- On hide to tray, Luma gently trims unused resident pages (`SetProcessWorkingSetSize(-1, -1)`), dropping idle resident WS below 1 MB while waking from trim in ~4–6 ms (`warm_wake_ms`). Both `active_working_set_mb` and `idle_trimmed_working_set_mb` (plus committed `private_mb`) are reported honestly on every `--perf-smoke` run.

## Optimization Guardrails
- Zero `tokio` / async runtime; use OS threads + `mpsc` + blocking `GetMessageW` at idle.
- Zero `image` / `serde_json` / `rusqlite` bloat in MVP.
- Strict `windows` crate feature allowlist; audit with `scripts/perf_report.ps1` after every feature merge.
- Zero heap allocations per frame inside `FrameTracker` and animation tick loops.
- Zero blocking I/O, shell COM, or DDC/CI I2C traffic on the UI thread.
