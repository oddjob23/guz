# Luma Performance History

| Timestamp (UTC) | Label | EXE (KB) | Sections | WS (MB) | Priv (MB) | Idle CPU% | Wake (ms) | Query (us) | FPS | p95 (ms) | p99 (ms) | Jank | Status |
| :--- | :--- | ---: | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :--- |
| 2026-12-27 18:06:06 | baseline-0 | 140.5 | .text=102.5KB, .rdata=32KB, .pdata=3.5KB, .reloc=1KB, .data=0.5KB | 4.21 | 0.65 | 0.0000 | 0.000 | 0.0 | 0.00 | 0.000 | 0.000 | 0 | PASS |
| 2026-12-27 18:19:34 | wave2-integrated | 825.5 | .text=631.5KB, .rdata=171KB, .pdata=18.5KB, .reloc=3KB, .data=0.5KB | 56.43 | 29.70 | 0.6346 | 43.219 | 135.5 | 2230.66 | 1.275 | 1.738 | 0 | WARN: RAM WS > 20 MB ceiling (56.43 MB); Idle CPU > 0.05% (0.6346%); Wake > 20 ms (43.219 ms) |
