# Luma Performance History

| Timestamp (UTC) | Label | EXE (KB) | Sections | WS (MB) | Priv (MB) | Idle CPU% | Wake (ms) | Query (us) | FPS | p95 (ms) | p99 (ms) | Jank | Status |
| :--- | :--- | ---: | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :--- |
| 2026-12-27 18:06:06 | baseline-0 | 140.5 | .text=102.5KB, .rdata=32KB, .pdata=3.5KB, .reloc=1KB, .data=0.5KB | 4.21 | 0.65 | 0.0000 | 0.000 | 0.0 | 0.00 | 0.000 | 0.000 | 0 | PASS |
| 2026-12-27 18:19:34 | wave2-integrated | 825.5 | .text=631.5KB, .rdata=171KB, .pdata=18.5KB, .reloc=3KB, .data=0.5KB | 56.43 | 29.70 | 0.6346 | 43.219 | 135.5 | 2230.66 | 1.275 | 1.738 | 0 | WARN: RAM WS > 20 MB ceiling (56.43 MB); Idle CPU > 0.05% (0.6346%); Wake > 20 ms (43.219 ms) |
| 2026-12-27 18:24:56 | wave3-optimized | 828 | .text=633.5KB, .rdata=171.5KB, .pdata=18.5KB, .reloc=3KB, .data=0.5KB | 0.30 | 28.67 | 0.0000 | 6.919 | 269.6 | 659.82 | 1.823 | 4.549 | 1 | PASS (ActiveWS=55.71MB, WarmWake=6.922ms, Init=66.739ms) |
| 2026-12-27 18:25:46 | v0.1.0-final | 828 | .text=633.5KB, .rdata=171.5KB, .pdata=18.5KB, .reloc=3KB, .data=0.5KB | 0.30 | 26.66 | 0.0000 | 7.106 | 270.6 | 692.75 | 1.798 | 3.080 | 0 | PASS (ActiveWS=49.14MB, WarmWake=7.109ms, Init=56.947ms) |
| 2026-12-27 18:46:20 | input-shortcuts | 832.5 | .text=637.5KB, .rdata=172KB, .pdata=18.5KB, .reloc=3KB, .data=0.5KB | 0.29 | 25.15 | 0.0000 | 7.956 | 363.5 | 732.94 | 1.750 | 1.967 | 0 | PASS (ActiveWS=47.76MB, WarmWake=7.958ms, Init=55.392ms) |
| 2026-12-27 18:49:53 | fix-close-lag-and-clear | 833.5 | .text=638KB, .rdata=172.5KB, .pdata=18.5KB, .reloc=3KB, .data=0.5KB | 0.29 | 25.34 | 0.0488 | 9.265 | 246.1 | 695.53 | 1.823 | 2.170 | 0 | PASS (ActiveWS=49.88MB, WarmWake=9.267ms, Init=55.793ms) |
| 2026-12-27 19:00:36 | ux-polish-7fixes | 841 | .text=644KB, .rdata=173.5KB, .pdata=19KB, .reloc=3KB, .data=0.5KB | 0.29 | 26.86 | 0.0000 | 6.212 | 248.9 | 691.98 | 1.794 | 1.909 | 0 | PASS (ActiveWS=50.12MB, WarmWake=6.215ms, Init=57.609ms) |
| 2026-12-27 19:03:23 | hold-to-delete | 845.5 | .text=648KB, .rdata=174KB, .pdata=19KB, .reloc=3KB, .data=0.5KB | 0.30 | 27.84 | 0.0000 | 9.627 | 312.2 | 644.23 | 1.898 | 3.725 | 0 | PASS (ActiveWS=51.94MB, WarmWake=9.629ms, Init=58.094ms) |
| 2026-12-27 19:04:59 | fix-compact-layout | 846 | .text=648.5KB, .rdata=174KB, .pdata=19KB, .reloc=3KB, .data=0.5KB | 0.25 | 26.40 | 0.0000 | 9.316 | 286.3 | 714.52 | 1.815 | 1.906 | 0 | PASS (ActiveWS=50.92MB, WarmWake=9.318ms, Init=66.092ms) |
| 2026-12-27 19:06:42 | clipboard-ux | 847 | .text=649.5KB, .rdata=174KB, .pdata=19KB, .reloc=3KB, .data=0.5KB | 0.30 | 27.03 | 0.0000 | 9.713 | 277.7 | 697.99 | 1.850 | 2.031 | 0 | PASS (ActiveWS=51.31MB, WarmWake=9.715ms, Init=58.857ms) |
| 2026-12-27 19:07:50 | neutral-copy | 847 | .text=649.5KB, .rdata=174KB, .pdata=19KB, .reloc=3KB, .data=0.5KB | 0.30 | 27.04 | 0.0000 | 9.595 | 280.7 | 672.85 | 1.938 | 3.166 | 0 | PASS (ActiveWS=51.31MB, WarmWake=9.598ms, Init=58.801ms) |
