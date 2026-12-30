# Research handoff: start here

Everything in this folder is research. The code and `HANDOVER.md` win where they disagree.
Status checked 2026-12-21 at commit 3ff5f68, from commit messages, `DESIGN.md` 10b and parts of the code, not by testing.

## Documents

| File | About | Read when |
|---|---|---|
| `macrium-parity-and-beyond.md` | Every feature against Macrium, defects F1-F9, ideas | Choosing what to do next |
| `snapshots-and-used-space-research.md` | VSS, used space per filesystem (S1-S5, U1-U5) | Touching `vss.rs`, `analyze.rs`, `fatmap.rs` |
| `failing-disks-research.md` | Bad sectors, rescue read order (D1-D9) | Touching reads or error handling |
| `speed-and-compression-research.md` | Reading, chunking, packs (P1-P8) | Touching `source.rs`, `writer.rs`, `codec.rs` |
| `format-v2-research.md` | Parity, resume, encryption, browsing (A1-A6, B1-B5) | Any format change |
| `prototypes/` | Test and benchmark code. Reference only, not production quality | Reproducing a number |

Each document has a task table with files, its owner decisions, and what was *not* tested.

## Status

| Done in code (disk and VSS tests still open) | Partly | Not started, as far as I can see |
|---|---|---|
| F1-F9, S1, S3, U1, U2 | U5: refused everywhere; the every-sector copy from rescue media is missing | S2, S4, S5, U3, U4 |
| A3, A4 (damaged header, footer, index) | D1-D9: simple skipping exists; check each task against the code | P1-P7, A5, A6, B1-B5 |
| | P8: long matching kept in Fast; other settings open | |

## Recommended order

1. Run `docs/SAFETY-BATCH-TEST.md` part A in an administrator session, plus T1-T7 of the snapshot document. Nothing built so far has met a real volume.
2. S2 (retry without writers), S4 (snapshot FAT/exFAT).
3. Repeatable benchmark, then P1, P2, P8.
4. Rest of D1-D9.
5. P3, P4, then the real-disk pack-size test.
6. A5, A6 (file browser), P7, P6, U3.
7. Format v2: B1 to B5, with P5.

U4 (ReFS) only if test T5 passes.

## Where documents disagree

- **Pack size:** `speed-and-compression-research.md` wins. `max` stays at 64 MiB, level 17, until P4 is built. For test A11 of the safety sheet this means: measure if you like, but do not switch on its result alone.
- **Order:** this file replaces section 23 of the parity document.
- **Exclusions:** the parity document's older mentions of incrementals, scheduling and single-partition restore are dropped.

## Owner decisions

Settled ones are in each document. **Still open, ask before starting:**

1. May "Restart and restore" write a disk without someone typing the disk number again?
2. May the MIT-licensed `.mrimgx` specification be used (DESIGN 10 was written for v8)?
3. Pay for a code-signing certificate?

## Rules that always apply

`CLAUDE.md` disk safety: never `--allow-physical`, never write a physical disk on the development PC, only throwaway VHDX files, and read the disk number again before each write. DESIGN 10: no copied or decompiled Macrium code.
