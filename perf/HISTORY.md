# Guz Performance History

| Timestamp (UTC) | Label | EXE (KB) | Sections | WS (MB) | Priv (MB) | Idle CPU% | Wake (ms) | Query (us) | FPS | p95 (ms) | p99 (ms) | Jank | Status |
| :--- | :--- | ---: | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :--- |
| 2026-12-27 21:37:02 | guz-v0.1.0-audited | 1035.5 | `.text=748.5KB, .rdata=238KB, .pdata=23.5KB, .rsrc=16KB, .reloc=5KB, .data=3KB, .fptable=0.5KB` | 1.37 | 35.68 | 0.0000 | 12.496 | 242.5 | 551.10 | 3.122 | 5.097 | 0 | PASS (ActiveWS=65.39MB, WarmWake=12.497ms, Init=113.530ms) |
| 2026-12-27 22:04:33 | windows-theme-sync | 1039 | `.text=751.5KB, .rdata=238.5KB, .pdata=23.5KB, .rsrc=16KB, .reloc=5KB, .data=3KB, .fptable=0.5KB` | 0.91 | 26.09 | 0.0000 | 188.667 | 407.2 | 311.98 | 7.841 | 13.890 | 2 | WARN: Wake > 20 ms (188.667 ms) (ActiveWS=51.11MB, WarmWake=188.672ms, Init=73.389ms) |
| 2026-12-27 22:05:21 | windows-theme-sync | 1039 | `.text=751.5KB, .rdata=238.5KB, .pdata=23.5KB, .rsrc=16KB, .reloc=5KB, .data=3KB, .fptable=0.5KB` | 0.29 | 25.76 | 0.0000 | 9.977 | 584.1 | 126.05 | 14.205 | 125.491 | 5 | PASS (ActiveWS=50.00MB, WarmWake=9.982ms, Init=67.322ms) |
| 2026-12-28 07:11:53 | installer-auto-close | 1039 | `.text=751.5KB, .rdata=238.5KB, .pdata=23.5KB, .rsrc=16KB, .reloc=5KB, .data=3KB, .fptable=0.5KB` | 0.29 | 25.61 | 0.0000 | 7.327 | 308.0 | 690.05 | 1.830 | 2.859 | 0 | PASS (ActiveWS=50.17MB, WarmWake=7.330ms, Init=57.055ms) |
| 2026-12-28 07:17:31 | media-search | 1045.5 | `.text=757KB, .rdata=239KB, .pdata=24KB, .rsrc=16KB, .reloc=5KB, .data=3KB, .fptable=0.5KB` | 0.29 | 24.55 | 0.0000 | 8.771 | 285.0 | 705.51 | 1.827 | 5.633 | 0 | PASS (ActiveWS=49.98MB, WarmWake=8.773ms, Init=64.623ms) |
| 2026-12-28 07:27:29 | design-parity-1to1 | 1052.5 | `.text=764KB, .rdata=239.5KB, .pdata=23.5KB, .rsrc=16KB, .reloc=5KB, .data=3KB, .fptable=0.5KB` | 0.25 | 25.23 | 0.0000 | 8.959 | 299.5 | 739.82 | 1.822 | 1.963 | 0 | PASS (ActiveWS=49.41MB, WarmWake=8.961ms, Init=54.012ms) |
