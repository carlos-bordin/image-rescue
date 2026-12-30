# Image format v2: research findings and recommended design

Date: 2026-12-21. Handoff for whoever implements this: it stands on its own.
Related: `docs/FORMAT.md` (v1 spec), `macrium-parity-and-beyond.md` (same folder; F-numbers and sections below refer to it), `docs/research/04-codec-benchmark-1.md`.

**State:** research only. No project code was changed, nothing is implemented, and the full v2 spec (B1) still has to be written. The owner settled the four open choices on 2026-12-21 (section 9). `crates/imgcore` was the same as at commit `4e3ef68`.
**Out of scope (owner, 2026-12-21):** incrementals, scheduling, single-partition restore.

---

> **Correction, 2026-12-21:** on a second program sample, 4 MiB packs made images **17 % larger** at level 18, not smaller. Do not do A1/A2 for `max` before similar chunks are grouped (task P4 in `speed-and-compression-research.md`).

## 1. Conclusions

1. **Fast browsing needs no format change.** v1 already stores `pack_size` in the header and accepts small packs. Images made with 4 MiB packs by today's `imgcore` verified and restored byte for byte.
2. **4 MiB packs plus zstd level 18 beat today's `max` preset** (64 MiB, level 17) on all three samples tried: 0.8-3 % smaller, for about 0-12 % more CPU time.
3. **v1 has a serious weakness:** one bad byte in STREAM, DISKMAP, INDEX, FOOTER or HEADER makes the whole image unrestorable with our code, even if every pack is intact.
4. **v2 is worth it for three things:** surviving damage (metadata copies, parity), encryption, and cheap resume.
5. **Resuming a backup needs no saved checkpoint state.** Re-read the source and dedup against the packs already written.

## 2. What to do, in order

| # | Task | Format change | Where |
|---|---|---|---|
| A1 | Default `pack_bytes` 64 MiB -> 4 MiB for all presets | No | `writer.rs`, `CreateOptions::default`; check callers that set it |
| A2 | `max` preset: level 17 -> 18, still window_log 27 | No | `codec.rs`, `Compression::max` |
| A3 | Salvage must continue after a damaged record (search for the next SYNC). Today it stops at the first one, although FORMAT 3 promises a resync | No | `reader.rs`, `salvage` |
| A4 | Rebuild INDEX from the pack tables when it is damaged | No | `reader.rs` |
| A5 | A random-access reader that loads the maps once and keeps an LRU of decoded packs | No | new, beside `Image::read_disk_range` |
| A6 | In-app file browser on top of A5 | No | parity doc 17.2 |
| B1 | Write the v2 spec, following the decisions in section 9 | - | `docs/FORMAT.md` |
| B2 | v2 **reader** first; ship it in the exe and on rescue sticks | v2 | `format.rs`, `reader.rs` |
| B3 | Metadata copies, record hashes, parity, repair command | v2 | |
| B4 | Resume | v2 (possible in v1, slower) | |
| B5 | Encryption, optional; after B2-B4 | v2, approved 2026-12-21 | |

Do A1 and A2 together: A1 alone makes images 2-4 % larger.
Before A1/A2 become the default, repeat the size test on one real NTFS disk image (section 10).

Fix F1 (overwriting destroys the old image) before B4: resume also needs the `.partial` file that F1 introduces.

---

## 3. Pack size

Method: real files, 4 KiB aligned, run through the same FastCDC (32/128/512 KiB) + BLAKE3 dedup as our writer, then cut at chunk boundaries. Size change is against one solid 64 MiB frame at the same level. Speed is CPU time per core. Every frame was decompressed and compared.

Samples: **win** = System32, SysWOW64, .NET, Fonts etc.; **apps** = Program Files; **sxs** = WinSxS; **small** = Rust source packages.

| Frame | win L3 | apps L3 | win L9 | apps L9 | win L17 | apps L17 | sxs L17 | small L17 |
|---|---|---|---|---|---|---|---|---|
| 16 MiB | +0.4 % | +0.6 % | +1.1 % | +1.4 % | - | - | - | - |
| 8 MiB | +1.2 % | +1.0 % | +2.3 % | +2.0 % | +2.2 % | +2.1 % | - | +10 % |
| **4 MiB** | +2.2 % | +1.4 % | +3.3 % | +2.6 % | +2.8 % | +2.8 % | +3.0 % | +12.5 % |
| 2 MiB | +3.2 % | +2.8 % | +4.6 % | +4.8 % | +3.9 % | +4.2 % | - | +15 % |
| 1 MiB | +5.1 % | +4.3 % | +6.7 % | +6.7 % | +5.2 % | +5.9 % | - | +18 % |

`small` is an extreme case (ratio 13x, 9.6 -> 10.8 MiB): many versions of nearly the same source files. The loss is large in percent, tiny in bytes.

**Winning the size back with level 18** (128 MiB per sample):

| Sample | L17, 64 MiB (today) | L17, 4 MiB | **L18, 4 MiB** | L19, 4 MiB |
|---|---|---|---|---|
| win | 36.2 MiB, 2.9 MB/s | 37.2, 3.8 | **35.1, 2.6** | 35.1, 2.2 |
| apps | 42.4 MiB, 3.0 MB/s | 43.6, 3.9 | **42.0, 2.9** | 41.9, 2.6 |
| sxs | 50.6 MiB, 3.2 MB/s | 52.1, 4.3 | **50.2, 3.2** | - |

- L19 gained almost nothing over L18 with 4 MiB packs, so `ultra` should keep large packs or be dropped. L19 with 64 MiB was not measured here.
- L18 was not run on `small`.

**Tried and rejected:** using the pack's first 4 or 8 MiB as a shared prefix for 1 MiB frames. It barely helped on win (5.0 % instead of 5.1 % at L3) and cut level 9 speed from about 30 to 4-6 MB/s per core.

**Memory and speed of the whole writer** (`create_image`, `max`, 8 threads, 384 MiB source; source size subtracted):

| Packs | Time | Peak commit |
|---|---|---|
| 64 MiB | 26.8 s | 1254 MiB |
| 4 MiB | 15.4 s | 707 MiB |

The speed gain is overstated: the 64 MiB run had only about 6 packs for 8 threads. Expect about +30 % per core at equal level, and roughly today's speed at L18. The memory drop helps F6 but does not replace a RAM-based worker cap.

## 4. Random access (browsing)

Real `.cimg` files made by `create_image` at level 9 from the 522 MiB `apps` sample; prototype reader with a 256 MiB cache; every file compared with the original.

| Pack | Image size | 100 random files (3.1 MiB): read from image | Time | Worst file | 200 neighbouring files |
|---|---|---|---|---|---|
| 64 MiB | 171.4 MiB | 1023 MiB | 6.75 s | 206 ms | 0.23 s |
| 8 MiB | 174.8 (+2.0 %) | 97 MiB | 0.50 s | 23 ms | 0.04 s |
| **4 MiB** | 177.3 (+3.5 %) | 53 MiB | 0.30 s | 10 ms | 0.03 s |
| 1 MiB | 184.0 (+7.4 %) | 19 MiB | 0.10 s | 3 ms | 0.02 s |

Times come from the OS cache on an SSD. On a USB hard disk (assume 100 MB/s, 12 ms seek) a cache miss would cost about 25 ms at 4 MiB against about 220 ms at 64 MiB, plus decoding. That is a calculation, not a measurement.

**Choice: 4 MiB.** 1 MiB costs twice the size for a gain nobody would notice.

Notes for A5:
- `Image::read_disk_range` reloads DISKMAP, STREAM and INDEX and rebuilds all placements **on every call**. Correct, but unusable for browsing. Load once.
- Lookup: disk offset -> data extent -> position in S -> binary search in a prefix sum of chunk lengths -> chunk ID -> pack via INDEX. One u64 per reference: about 32 MB for 500 GiB of used data.
- Check each chunk's BLAKE3 when a pack enters the cache. This keeps our integrity promise without a full verify first.
- Old images with 64 MiB packs must still work: just slower, with a cache of at least two packs.

---

## 5. Damage: what happens today

One byte flipped in a copy of a 122-pack v1 image, then `Image::open`, `restore` and `salvage`:

| Damaged record | Open / restore | Salvage finds |
|---|---|---|
| Pack 61 of 122 | Restore stops with a CRC error | 61 of 122 packs; it stops there |
| STREAM | Restore fails | 122 packs, but their positions on the disk are lost |
| DISKMAP | Restore fails | 122 packs, but their positions on the disk are lost |
| INDEX | Restore fails | 122 packs; INDEX can be rebuilt from them |
| FOOTER | Open fails | 122 packs; the records it points to can be found by scanning |
| HEADER | Open fails | Salvage fails too |

STREAM and DISKMAP exist only once and cannot be derived from anything else. They are a few MB in an image of any size, so storing them twice costs nothing.

## 6. v2 design: surviving damage

**Metadata copies.** Write META, DISKMAP, STREAM, INDEX and the header block twice, the copies separated by at least one parity group. The footer holds the offsets of both sets. If the footer is lost, find them by scanning backwards for SYNC.

**Record header with its own checksum**, and a separate checksum for the pack's chunk table, so heads and tables can be trusted without reading the payload. Resume and salvage both need this.

**File hash over record hashes.** v1's `file_hash` covers every byte in order, so a resumed backup would have to read back everything already written. In v2 each record carries a BLAKE3 hash and the footer stores the hash of the ordered list (offset, length, hash). It detects the same damage, and verify can run in parallel.

**Parity (Reed-Solomon).** Crate `reed-solomon-simd` 3.1.0. Prototype on a real `.cimg`, 64 KiB shards, all lost shards rebuilt and compared:

| Data + parity shards | Extra size | Group | Longest repairable burst | Encode, per core | Repair |
|---|---|---|---|---|---|
| 1024 + 11 | 1.1 % | 64 MiB | 0.7 MiB | 2147 MB/s | 330-360 MB/s |
| 1024 + 21 | 2.1 % | 64 MiB | 1.3 MiB | 2147 MB/s | 330 MB/s |
| **2048 + 41** | **2.0 %** | 128 MiB | 2.6 MiB | 1718 MB/s | 330 MB/s |
| 2048 + 103 | 5.0 % | 128 MiB | 6.4 MiB | 1432 MB/s | 300 MB/s |

Recommended: **2048 + 41, on by default.** Encoding cost is negligible beside compression.

- A PARITY record covers an absolute byte range of the file, metadata included, and stores a hash per data shard and per parity shard. Reed-Solomon can only repair shards *known* to be bad; the hashes say which. Store the hash list at both ends of the record.
- Treat a read error from the drive as a lost shard, not as a fatal error.
- The last group is shorter; pad it with virtual zeros.
- A group must be held in RAM: about 128 MiB, plus the encoder's own work space of similar size (from reading the crate, not measured). Fall back to 1024 + 21 when RAM is short.
- `cimg repair <image> <new image>`: write a repaired copy by default, never modify the only copy.
- The UI must say what parity does **not** cover: a dead or lost drive.

## 7. v2 design: resume

Tested by cutting an image at 60 %, collecting the chunk hashes from the pack tables only, and chunking a changed source (0.2 % of its 4 KiB blocks altered at random, a harsh case):

- Recovering the state read 69 KiB and took 1 ms for 76 packs.
- 296 MiB of the 522 MiB source was reused; about 311 MiB had been kept.
- Chunking plus hashing ran at 1.4-2.0 GB/s on one core, so the source disk is the limit.

Procedure:
1. Backups write to `<name>.partial` (from F1), with a flush about every 1 GiB.
2. On resume, check that the source disk (model, serial, size) and chunking settings match. Otherwise start over.
3. Walk the record headers and cut the file after the last complete record. Fully check everything after the last flush point.
4. Take a **new** VSS snapshot, build new extents, load `seen` from the pack tables, and process the whole source again. Known chunks are referenced, new ones appended.
5. Write metadata, verify, rename.

The image shows one consistent moment: that of the new snapshot. Packs that nothing references any more waste a little space and are harmless; v1's restore already allows unreferenced chunks. The CHECKPOINT record is not needed for this.

Compared with Macrium X: no persistent snapshot to manage, and it works on any filesystem. The cost is reading the source again.

In v1 the same works, but `file_hash` forces one full read of the partial file.

**A wrong hash in a pack table would create a false dedup match.** That is why tables need their own checksum in v2, and why the final full verify must stay mandatory.

## 8. v2 design: encryption

Speeds, one core, 4 MiB buffers; wrong associated data was rejected in every test:

| Cipher | Encrypt / decrypt |
|---|---|
| AES-256-GCM (`aes-gcm` 0.11.1) | 1393 / 1451 MB/s |
| **XChaCha20-Poly1305** (`chacha20poly1305` 0.11.0) | 940 / 950 MB/s |

| Argon2id (`argon2` 0.6.0, `parallel`) | Time |
|---|---|
| 64 MiB, t=3, p=4 (RFC 9106 second recommended option) | 46 ms |
| **256 MiB, t=3, p=4** | 206 ms |
| 512 MiB, t=3, p=4 | 363 ms |

**Use XChaCha20-Poly1305 with a random 24-byte nonce per record.** The deciding point is safety, not speed: with AES-GCM and "nonce = pack number", a *resumed* backup would encrypt a different pack N under the same key and nonce, which breaks GCM. Random 96-bit GCM nonces are limited to 2^32 uses per key (NIST SP 800-38D 8.3). XChaCha's 192-bit nonces can simply be random. Both ciphers are far faster than compression.

- **Keys:** a random 256-bit data key per image, stored wrapped in key slots: password (Argon2id, random 16-byte salt, parameters stored) and a printable recovery key. Changing the password rewrites one slot. Store the slots twice.
- **Order:** compress, encrypt, then parity and record hashes over the *encrypted* bytes. An image can then be checked and repaired without the password.
- **Encrypted:** pack contents *and chunk tables* (plain hashes would reveal which known files are present), META, DISKMAP, STREAM, INDEX.
- **Associated data:** image UUID, record kind, record offset, length. Stops records being swapped or moved.
- **Footer:** authenticate the record list with a key derived from the data key, so removed or replaced records are noticed. An attacker can recompute plain hashes.
- **Still visible:** that it is a `.cimg`, disk size, date, total size, compressed pack sizes. The image list can only show "encrypted image" until unlocked.
- Never log keys. Wipe them from memory. A lost password and lost recovery key mean lost data: the UI must say so before starting.
- Argon2 needs its memory in WinPE too. If allocation fails, show that reason, not "wrong password".
- The READMEs of both cipher crates cite one NCC Group audit without significant findings. Whether it covers these versions was not checked.

## 9. Compatibility and owner decisions

- Raise the major version to 2. v1 readers then refuse v2 files cleanly; they would reject the new records anyway.
- Read v1 forever; keep v1 test images in the test suite.
- **Old rescue sticks cannot read v2 images.** Ship the v2 reader first and update the sticks. Until then keep v1 as the default, and have the GUI warn when it writes v2.

**Decided by the owner on 2026-12-21:**

1. **4 MiB packs and level 18 for `max`** (A1/A2): yes, *on condition that* the real-disk size test in section 10 passes first. **Changed by the owner on 2026-12-21:** keep 64 MiB for `max` until P4 in `speed-and-compression-research.md` is built, then run that test.
2. **Parity on by default**, at 2 % extra size: yes.
3. **Encryption**: yes, as an option, built after B2-B4. This opens the DESIGN 7 gate for encryption only.
4. **PC name of a locked encrypted image**: hidden in the image list, which shows only "encrypted image" until it is unlocked.

`docs/DESIGN.md` section 7 still lists encryption as out of scope; update it when the work starts.

## 10. Tests still needed

- [ ] Section 3 on a **real NTFS disk image** (a VHDX with Windows installed is enough). These samples were files in directory order, 128-320 MiB per run, and contained no user data such as photos or mail.
- [ ] Browsing from a real USB hard disk and from SMB.
- [ ] Total backup time at L18/4 MiB on a disk of 60 GiB or more.
- [ ] Peak RAM with parity enabled.
- [ ] v2 acceptance: flip a byte in *each* record type -> restore still works; zero 2 MiB anywhere -> repair gives an identical file; kill at 10/50/90 % -> resume -> verify -> restore is identical; wrong password, swapped records and cut-off files are all rejected.

## 11. Reproducing the numbers

PC: Ryzen 7 5700G (8 cores), 16 GB RAM, with Defender and another build running at times. Size results are exact; treat speeds as +/- 20 %.

The benchmark crate is in `prototypes/format-v2`. It uses `imgcore` by path and only touches ordinary files.

| Program | Purpose |
|---|---|
| `corpus <out> <MiB> <seed> <dirs>` | Build a sample and its file list |
| `frames <level> <threads> <packs> s64,f8,f4,... <samples>` | Section 3 |
| `ram <sample> <packMiB> <threads> <out>` | Memory and total speed |
| `proto make / check / browse / damage / resume / parity / crypto` | Sections 4-8 |

Quick check without it: `cimg create <file> <out.cimg> --preset max --pack-mib 4`.

External sources: [RFC 9106 (Argon2)](https://www.rfc-editor.org/rfc/rfc9106.txt), [NIST SP 800-38D (GCM)](https://nvlpubs.nist.gov/nistpubs/Legacy/SP/nistspecialpublication800-38d.pdf), [XChaCha draft](https://www.ietf.org/archive/id/draft-irtf-cfrg-xchacha-03.txt), [zstd seekable format](https://github.com/facebook/zstd/blob/dev/contrib/seekable_format/zstd_seekable_compression_format.md) (not needed: small packs do the same job).
