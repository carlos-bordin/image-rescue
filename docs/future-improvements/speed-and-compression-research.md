# Speed and compression: research handoff

Date: 2026-12-21. Code read at commit 3ff5f68. Research only: no project code was changed.
Extends sections 4 and 5 of `macrium-parity-and-beyond.md`. **Corrects** the pack-size advice in `format-v2-research.md` (see 2.3).

Labels: **[tested]** measured by me, **[calc]** calculated from measurements, **[docs]** from documentation or search results, **[idea]** not measured.

## 1. Conclusions

1. **Reading is the easiest big win.** We read one piece at a time. On fragmented data, 16 reads in flight were 4 to 8 times faster on this NVMe SSD (P1).
2. **Already-compressed data wastes most of the CPU.** At level 18 it runs at 5.5 MB/s per core to save 1.3 % more than level 1 does. Detect it and skip the effort (P2).
3. **Small packs can cost 17 %, not the 2-3 % I reported earlier.** Putting similar chunks in the same pack wins it back (P4). Do not switch to 4 MiB packs without that.
4. **A second full image can be almost free:** copy the compressed packs of the previous image that are still valid. The new image is complete and independent (P6).
5. **Back up fast, shrink later:** write at level 1-3 while the snapshot is open, recompress afterwards in the background (P7).
6. A small filter for x86 code makes Windows files about 2-4 % smaller at almost no CPU cost, but needs a format change (P5).
7. Of the crazier ideas, unpacking zip/jar files (-43 %) and JPEGs (-22 %) before compression works, but at 2-4 MB/s per core. Only for an "archive" preset (section 4).

## 2. Tasks, in order of value for effort

| # | Task | Format change | Gain | Size |
|---|---|---|---|---|
| P1 | Several reads in flight | No | 4-8x on fragmented SSD data; small on sequential | M |
| P2 | Detect incompressible chunks | No | About 50x less CPU on them than at level 18 | S |
| P3 | Aligned chunking, hashing in the workers | No | Cutting 5.7x faster, dedup slightly better | S-M |
| P4 | Group similar chunks into packs | No | Up to 10 % smaller with 4 MiB packs | M |
| P7 | Fast backup, then shrink | No | Snapshot open for minutes, not hours | M |
| P6 | Reuse packs of the previous image | No | 2-9x less compression time (15 % to 1 % changed) | M-L |
| P8 | Small settings | No | See below | S each |
| P5 | x86 filter | **Yes, v2** | 2-4 % smaller on Windows files | S |

Build the repeatable benchmark first (parity doc, section 5). P1 to P3 decide whether the disk or the CPU is the limit, and that decides the value of the rest.

### 2.1 P1: reads in flight

Today `ReadAhead` runs one thread that reads at most 1 MiB, waits, then reads the next extent (`source.rs`, `disk.rs`). That is queue depth 1.

**[tested]** 7.6 GiB file on the NVMe disk, unbuffered, read-only, useful MB/s:

| Pattern | QD1 | QD2 | QD4 | QD8 | QD16 | QD32 |
|---|---|---|---|---|---|---|
| 1 MiB, sequential | 1542 | 1957 | 1948 | 1988 | 1717 | 1631 |
| 64 KiB pieces, 128 KiB gaps | 283 | 540 | 817 | 1163 | **1216** | 1189 |
| 16 KiB pieces, 64 KiB gaps | 101 | 195 | 322 | 536 | 820 | 940 |

- Turn the extent list into requests, keep N in flight, deliver results **in order**. The 4 KiB zero test and the chunker stay behind that.
- The test used N threads with ordinary reads, one handle each. Simple and enough. IoRing needs Windows 11, and one project measured only 0-2.4 % between the two **[docs]**.
- Start with 8 for SSDs, **1-2 for hard disks** (they must read in disk order) and 1 in rescue order on failing disks.
- Reading *through* gaps up to about 64 KiB in one large request gave 392 MB/s useful for the 16 KiB pattern: worse than QD8. Skip on SSD; on hard disks it should help **[idea]**.
- Not tested: a VSS snapshot device, SATA, USB. Volsnap may limit the gain.

### 2.2 P2 and P3: CPU per byte

**P2 [tested]**, 45 MiB of JPEG wallpapers and `.crate` files:

| Level | Size | MB/s per core |
|---|---|---|
| 18 | 42.33 MiB | 5.5 |
| 9 | 42.70 | 55 |
| 1 | 42.90 | 296 |

Probe each chunk with level 1 (or a sample of it). If it saves less than about 3 %, send it to a separate "dense" pack compressed at level 1. The separate pack matters: mixed packs drag dense data through the slow level. v1 already stores a codec per pack, and zstd levels need no marking. On disks full of photos, video and games this is the largest CPU saving there is.

**P3 [tested]**, 577 MiB of win + apps + sxs, one thread:

| Chunker | Speed | Unique data (lower is better) |
|---|---|---|
| FastCDC 32/128/512 KiB (today) | 3452 MB/s | 98.37 % |
| **Cut only at 4 KiB boundaries, 32/128/512** | **19667 MB/s** | **96.67 %** |
| Same, 16/64/512 | 18535 | 96.07 % |
| Fixed 64 KiB | - | 98.08 % |

- Rule: hash each 4 KiB cluster; cut after a cluster when the low 5 bits are 0 and at least 8 clusters are collected; force a cut at 128. It works because NTFS files start on cluster boundaries. It would lose on data shifted by odd byte counts (databases, tar files inside other files).
- Align to the *volume's* clusters: partitions are normally 1 MiB aligned, but check. With clusters under 4 KiB, use FastCDC.
- BLAKE3 took 4349 MB/s on one thread, 21510 on six. Hash in a worker pool; keep dedup decisions in stream order.
- The producer thread is limited to about 1.9 GB/s today (cut + hash) **[calc]**. That only matters with a fast SSD at levels 1-3.
- FORMAT describes FastCDC in the header: document the new cutter there. Readers use only the stored lengths; confirm with a restore test.

### 2.3 P4: similar chunks together (and the pack-size correction)

**[tested]** 192 MiB per sample, level 9, MiB:

| Sample | 4 MiB, in order (planned) | 4 MiB, similar | 4 MiB, similar + x86 | 64 MiB, in order (today) | 64 MiB, similar + x86 |
|---|---|---|---|---|---|
| win | 65.03 | 64.57 | 63.07 | 63.07 | 61.11 |
| **apps** | **60.72** | **54.56** | 54.17 | 54.46 | 52.42 |
| sxs | 85.59 | 85.01 | 82.40 | 82.45 | 79.48 |

At level 18 on apps: 64 MiB packs 48.95, 16 MiB packs 56.37, 4 MiB packs 57.40 (**+17 %**). My earlier sample hid this. It held fewer near-identical files; programs often ship several versions of the same large file.

**Consequence for A1/A2 in `format-v2-research.md`:** keep 64 MiB packs for `max` until P4 exists. With P4 and P5, 4 MiB packs were as small as today's images in all three samples, and browsing stays fast.

How it works:
1. Per chunk: a gear hash over 32-byte windows; keep 1 of 128 positions; 12 min-hashes. Speed 1250-1500 MB/s on one thread; run it in the workers.
2. A chunk joins the group of the earlier chunk that shares the most min-hashes, at least 2. Otherwise it starts its own group.
3. Hold a window of unique chunks (tested: the whole 192 MiB sample; use about 256 MiB, less when RAM is short) and write packs group by group.
4. Chunk IDs must ascend with pack order in v1, so give out temporary IDs and renumber STREAM and the chunk lengths at the end.

Sorting by *type* (text, code, dense) gave nothing: -0.8 % to +0.8 %. Restoring to a hard disk gets a little more seeking, limited to the window. Measure it.

### 2.4 P5: x86 filter (format v2)

Programs call functions by relative distance, so the same target looks different each time. Turning the distance into an absolute position makes it repeat. LZX and 7-Zip do the same.

**[tested]** 4 MiB packs, change in size, all packs restored exactly:

| Level | win | apps | sxs |
|---|---|---|---|
| 3 | -2.2 % | -0.1 % | -3.5 % |
| 9 | -2.2 % | -0.1 % | -3.5 % |
| 18 | -2.1 % | -0.1 % | -3.5 % |

Encoding cost was within noise; decoding fell to about 300-430 MB/s per core. My filter: for bytes E8/E9, `v` in `[-p, n-p)` becomes `v+p`, and `v` in `[n-p, n)` becomes `v-n`, where `p` is the position and `n` the pack length. That is a one-to-one mapping, so it always reverses. Use a new codec number ("zstd + x86"). v1 readers refuse unknown codecs, so this belongs in v2. Try it per pack and keep the smaller result at low levels, or decide from the share of E8 bytes.

### 2.5 P6: a new full image from the old one

When the destination holds an earlier image of the same disk:

1. Read its pack tables only.
2. Chunk and hash the new snapshot as usual. Every byte is still read, so nothing is trusted blindly.
3. A pack of which at least 75 % is still needed is copied as it is, without decompressing. The rest is compressed normally.

**[tested]** 192 MiB, level 12, 6 threads:

| Changed | Packs copied | Size against a fresh image | Compression time |
|---|---|---|---|
| 1 % | 45 of 47 | +1.4 % | 0.3 s instead of 2.8 s |
| 5 % | 37 of 47 | +3.8 % | 0.7 s instead of 3.1 s |
| 15 % | 25 of 47 | +6.2 % | 1.3 s instead of 2.4 s |

- The result is a **normal full image**. The old one can be deleted. This is not the incremental chain you dropped.
- Check a copied pack before using it: record CRC, and in the final full verify every chunk hash as today. **Never copy from an image that failed a check.**
- The gain grows with the level: at 18 compression is about 4 MB/s per core.
- Limit: old and new image on the same hard disk means reading and writing at once. Copy in large blocks (64 MiB).
- Dead chunks pile up over generations. Rebuild fully when waste passes about 10 %.
- **Extreme version:** on ReFS, block cloning copies packs without moving data; on SMB shares the server can copy internally. Veeam does this under the name Fast Clone **[docs]**. It needs cluster-aligned packs and a checksum scheme that does not read the whole file (v2 record hashes).

### 2.6 P7: fast now, small later

Phase 1: back up at level 1-3 and verify. Phase 2: `recompress` reads that image and writes a smaller one at the chosen level, at low priority, resumable, on any PC. Replace the first only after the second passes a full verify.

| | Level 1 | Level 3 | Level 9 | Level 18 |
|---|---|---|---|---|
| Size against L18 (win / apps / sxs) | +28 / +14 / +31 % | +14 / +10 / +16 % | +7 / +5 / +8 % | 0 |
| MB/s per core | 256-358 | 69-234 | 18-42 | 3.0-3.8 |

For 150 GB on 8 cores, level 18 needs about 80-100 minutes of CPU time; at levels 1-3 the disks are the limit **[calc]**. Benefits: the snapshot is short-lived (it cannot be lost to a full storage area), the PC is usable sooner, and a complete image exists early. Costs: temporary space for both files, and more writing.

### 2.7 P8: small settings

- **Turn long-distance matching off for packs of 4 MiB or less.** Size changed by 0.5 % or less, and level 3 went from 50 to 79 MB/s per core **[tested]** (part of that is the next point).
- **Reuse one compressor per worker.** `codec::compress` creates a new one for every pack. Little effect at level 18.
- **Levels** (4 MiB packs): 13-15 cost up to four times the CPU of level 12 for under 0.4 %. Good steps are 1, 3, 6-7, 9, 12, 16, 18. Level 7 is 0.5-0.9 % larger than 9 and 17-48 % faster **[tested]**.
- **Tell Windows not to slow us down:** switch off power throttling (`SetProcessInformation`, `ProcessPowerThrottling`) during a job. On CPUs with efficiency cores a minimised window can otherwise land on the slow ones **[docs/idea]**.
- **Verify while writing:** at slow levels the destination is idle most of the time. Read back finished packs, unbuffered, a few GiB behind the writer. The separate verify then only covers the end **[idea]**. Not on failing or almost full disks.
- **Preallocate the image file** in 1 GiB steps to avoid fragments on hard disks, and cut it at the end **[idea]**.
- **Auto level:** pick from measured source, CPU and destination speed. Adjust per pack, since every pack may use its own level.

## 3. Order of building

P1, P2, P8 -> measure -> P3, P4 -> repeat the pack-size test -> P7 -> P6. P5 goes in with format v2.

## 4. Crazier ideas and verdicts

| Idea | Result | Verdict |
|---|---|---|
| Unpack deflate (zip, jar, docx, png) and rebuild it exactly: `preflate-rs`, Microsoft | **[tested]** 60 MiB of jars: 53.8 -> 30.5 MiB at L16 (**-43 %**). Unpacking 3 MB/s per core, rebuilding 13. For `.crate` files 24 of 31 MiB were refused and the gain was 4 % | "Archive" preset only. It needs whole streams, but files are scattered on disk: use the NTFS file map to gather them |
| Repack JPEGs: `lepton_jpeg`, Microsoft | **[tested]** 151 files, 38 of 39 MiB accepted, all identical: **-22 %**. 4 MB/s per core both ways | Same preset. Slow restore: about 30 MB/s on 8 cores **[calc]**, so never by default |
| LZMA with x86 filter instead of zstd | **[tested]** 1-7 % smaller than L18 + x86. Decodes at 55-65 MB/s per core, zstd at 300-900 | No: slower restores for little |
| Similar chunks stored as differences from each other | Not tested. P4 catches much of it without dependencies between packs | Later, if ever |
| Skip junk: temp files, browser and update caches, recycle bin | Easy to find through the NTFS file map; those files would come back as zeros | Option with a visible list, **off by default** |
| Leave out Windows' own files and fetch them from a Windows ISO at restore | Possible by hash, but a restore without that exact ISO fails | No: breaks "one file restores everything" |
| Skip reading unchanged files (change journal) | Fastest second backup possible, but trusts the journal; Windows without us, Linux or a crash can break that | No, or as an expert option after P6 |
| Compress on the graphics card | High levels do not map well to it; needs drivers that rescue media lacks **[opinion]** | No |
| OpenZL (Meta) | Strong on numeric tables, falls back to zstd elsewhere; no data found for programs **[docs]** | Watch |
| Write to two destinations at once | Halves the destination limit only with two slow disks, and losing one loses the image | No. Two *full copies* at once is useful |
| Restore on demand: boot at once, copy the rest in the background | Needs a boot-time disk driver, which must be signed | No |
| Faster zstd build (AVX2, clang, PGO), large memory pages | Not tested | Try with the benchmark; no design impact |

## 5. Owner decisions (all settled 2026-12-21)

| Question | Decision |
|---|---|
| Reuse packs of the previous image (P6) | **Yes.** Every image stays complete on its own |
| "Fast backup, shrink later" (P7) | **Yes, as an option** |
| Pack size for `max` | **Keep 64 MiB until similar chunks are grouped (P4)** and the real-disk size test passes. Replaces the earlier 4 MiB approval |
| "Archive" preset with zip and JPEG repacking | **Not now.** Look at it again after format v2 |

## 6. Limits of these tests

Ryzen 7 5700G, 16 GB RAM, one NVMe disk, 6 threads, build session possibly active. Sizes are exact; speeds varied by up to about 2x between runs, so compare only within one table. Samples are 45-192 MiB of files in folder order, not a real disk image. No snapshot, USB, network or hard-disk test, and no complete backup was timed.

Before changing defaults: one real Windows disk image, today's code against each step, three runs each, with a restore compared byte for byte.

Benchmark programs: `prototypes/speed` and `prototypes/repack`. The samples were deleted; `corpus` builds new ones, so exact sizes will differ.

Sources: [preflate-rs](https://github.com/microsoft/preflate-rs), [lepton_jpeg_rust](https://github.com/microsoft/lepton_jpeg_rust), [OpenZL releases](https://github.com/meta/openzl/releases), [Veeam Fast Clone](https://helpcenter.veeam.com/docs/vbr/userguide/backup_repository_block_cloning.html), [IoRing comparison](https://github.com/Apolog1ze-Dev/QwFNfer/pull/16), [BuildIoRingReadFile](https://learn.microsoft.com/en-us/windows/win32/api/ioringapi/nf-ioringapi-buildioringreadfile).
