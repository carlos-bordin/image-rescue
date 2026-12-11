# Research 04 - codec benchmark #1 (zstd levels)

2026-12-11. i5-8500 (6 cores), 15.8 GB RAM. cimg release build, 6 threads, 64 MiB packs, CDC 32/128/512 KiB.
Sample: 2.0 GiB of real Windows files (System32, SysWOW64, WinSxS, Program Files), 4 KiB-aligned. Almost no exact duplicates (12,414 unique of 12,508 chunk refs), so this measures compression, not dedup.

| level / window_log | image MiB | ratio | MB/s (data) | peak RAM |
|---|---|---|---|---|
| 1 / 20 | 919 | 2.22x | 351 | - |
| 3 / 24 | 810 | 2.52x | 235 | - |
| 9 / 25 | 723 | 2.82x | 111 | - |
| 12 / 27 | 703 | 2.91x | 56 | 1.66 GiB |
| 15 / 27 | 700 | 2.92x | 31 | 1.82 GiB |
| 17 / 27 | 674 | 3.04x | 19 | 1.87 GiB |
| 19 / 27 | 647 | 3.16x | 13.2 | ~1.9 GiB (est.) |

Extrapolated to 150 GB of used data on this CPU: level 9 ~23 min, level 12 ~46 min, level 17 ~2.2 h, level 19 ~3.2 h. Level 19 is 12% smaller than level 9 for ~8x the time.

Decision (presets): fast = level 3, balanced = level 9 / w25, max = level 17 / w27 (default), ultra = level 19 / w27. The default max is within the ~2 h the user accepted; ultra is opt-in.

Not yet tested: LZMA2, bigger packs (128 MiB), CDC averages, real NTFS-image data (needs elevated disk read), dedup-heavy data.
