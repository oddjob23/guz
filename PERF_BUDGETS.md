# Luma Performance Budgets (Day-0 Contract)

Performance, footprint, and frame pacing are tracked from commit #1 and checked on every milestone via `scripts/perf_report.ps1` and `luma.exe --perf-smoke`.

| Metric | Target | Hard Ceiling | How Measured |
| :--- | :---: | :---: | :--- |
| Stripped release `luma.exe` size | <= 1.1 MB | <= 1.5 MB | `scripts/perf_report.ps1` + PE section breakdown |
| Idle resident RAM (Working Set / Private) | <= 14 MB / <= 10 MB | <= 20 MB WS | `GetProcessMemoryInfo` in `--perf-smoke` |
| Idle CPU (hidden or animations settled) | 0.00% | <= 0.05% | `GetProcessTimes` over 2 s settled soak |
| Cold wake (`Alt+Space` -> first frame) | <= 12 ms | <= 20 ms | QPC timestamp delta in `src/perf/mod.rs` |
| Search latency (2,000 indexed items) | <= 2.0 ms | <= 5.0 ms | `cargo test --release` + `--perf-smoke` |
| Animation pacing & smoothness | >= 120 FPS (monitor Hz), p99 <= 8.33 ms | 0 jank frames (>1.25x vsync) | 240-frame QPC ring buffer + live Perf HUD (`Ctrl+Shift+P`) |

## Optimization Guardrails
- Zero `tokio` / async runtime; use OS threads + `mpsc` + blocking `GetMessageW` at idle.
- Zero `image` / `serde_json` / `rusqlite` bloat in MVP.
- Strict `windows` crate feature allowlist; audit with `scripts/perf_report.ps1` after every feature merge.
- Zero heap allocations per frame inside `FrameTracker` and animation tick loops.
- Zero blocking I/O, shell COM, or DDC/CI I2C traffic on the UI thread.
