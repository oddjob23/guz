# Guz Performance Budgets (Day-0 Contract)

Performance, footprint, and frame pacing are tracked continuously and checked via `scripts/perf_report.ps1` and `guz.exe --perf-smoke`.

| Metric | Target | Hard Ceiling | How Measured |
| :--- | :---: | :---: | :--- |
| Stripped release `guz.exe` size | <= 1.1 MB | <= 1.5 MB | `scripts/perf_report.ps1` + PE section breakdown |
| Idle resident RAM (Working Set / Private) | <= 14 MB WS / <= 10 MB Priv (app-owned) | <= 20 MB WS | `GetProcessMemoryInfo` in `--perf-smoke` (`working_set_mb` = idle trimmed WS after hide; `active_working_set_mb` & `private_mb` reported honestly alongside) |
| Idle CPU (hidden or animations settled) | 0.00% | <= 0.05% | `GetProcessTimes` over 2 s settled soak after startup indexing completes |
| Wake (`Alt+Space` -> first frame) | <= 12 ms | <= 20 ms | QPC timestamp delta in `src/perf/mod.rs` (`startup_warmup_ms`, `wake_to_frame_ms`, and `warm_wake_ms` reported separately) |
| Search latency (2,000 indexed items) | <= 2.0 ms | <= 5.0 ms | `cargo test --release` + `--perf-smoke` |
| Animation pacing & smoothness | >= 120 FPS (monitor Hz), p99 <= 8.33 ms | 0 jank frames (>1.25x vsync) | 240-frame QPC ring buffer + live Perf HUD (`Ctrl+Shift+P`) |

## Optimization Guardrails
- Zero `tokio` / async runtime; use OS threads + `mpsc` + blocking `GetMessageW` at idle.
- Zero `image` / `serde_json` / `rusqlite` bloat.
- Strict `windows` crate feature allowlist; static CRT (`+crt-static`) with zero `VCRUNTIME140.dll` import.
- Zero heap allocations per frame inside `FrameTracker` and animation tick loops.
- Zero blocking I/O, shell COM, or DDC/CI I2C traffic on the UI thread.
