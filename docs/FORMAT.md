# .cimg image format, version 1.0 (draft for review)

Own format, clean-room (not derived from Macrium `.mrimg`). All integers little-endian. One file, never split.

## 1. Model

A disk is a byte range `[0, disk_size)`. The image stores:
- **Extents**, in disk order, each `Data`, `Zero` or `Unallocated`.
  - `Data`: bytes are stored. The bytes of all Data extents, concatenated in disk order, form the **used stream S**.
  - `Zero`: bytes are all zero; nothing stored (restore writes zeros).
  - `Unallocated`: content is irrelevant (free clusters, pagefile/swapfile bodies, the rest of hiberfil.sys); nothing stored; restore leaves it untouched by default, or zero-fills when asked.
  - **Rule for the analyzer (not the container):** the first 64 KiB of `hiberfil.sys` (its resume header) must be `Zero`, not `Unallocated`. On a same-disk restore the old clusters are still there, and a valid stale header would make Windows try to resume from old hibernation data. This is how "clear the resume header" is implemented.
- While reading the source, the writer also turns any run of zero bytes of at least 64 KiB (4 KiB granularity) inside a `Data` extent into a `Zero` extent, so empty files and preallocated space cost nothing.
- S is cut into **chunks** by content-defined chunking (FastCDC, min 32 KiB / avg 128 KiB / max 512 KiB; parameters live in the header). Each distinct chunk (BLAKE3-256) is stored once; repeats are references.
- Unique chunks are gathered into **packs** (4 MiB uncompressed for preset max, 64 MiB for the others; the size is in the header) and each pack is compressed as one solid frame, so the compressor sees similar chunks together (zstd long window). Dedup removes exact repeats; the solid pack captures near repeats. Since 2026-12-22 chunks that hardly compress may be in packs of their own, compressed at a lower level; readers need not know.

The layer above (disk analyzer) decides the extent list: it always marks partition tables, GPT headers (primary and backup), EFI, MSR and recovery as `Data`, and uses the filesystem bitmap to mark free space `Unallocated`. The container does not parse filesystems.

## 2. File layout

```
[Header 4096 B] [Record]* [FOOTER record]
```

Header (4096 B, written once, never rewritten so a partial file stays valid):

| off | size | field |
|---|---|---|
| 0 | 8 | magic `CIMG\r\n\x1a\x00` |
| 8 | 2+2 | format version major, minor (1, 0) |
| 12 | 4 | header_len (4096) |
| 16 | 16 | image uuid |
| 32 | 8 | created, unix seconds |
| 40 | 4 | logical sector size of source disk |
| 44 | 8 | source disk size, bytes |
| 52 | 1 | hash algo (1 = BLAKE3-256) |
| 53 | 1 | default codec (1 = zstd) |
| 54 | 2 | reserved |
| 56 | 4+4+4 | CDC min, avg, max |
| 68 | 4 | pack_size (KiB, uncompressed) |
| 72 | 4 | feature flags (must-understand bits; reader refuses unknown) |
| 76 | 32 | tool name/version, NUL padded |
| 108 | 3984 | reserved zero |
| 4092 | 4 | CRC32 of bytes 0..4092 |

A reader refuses a higher **major** version and refuses unknown must-understand feature bits; unknown minor version is fine.

## 3. Records

```
u32 sync = 0x474D4943 ("CIMG")   u8 kind   u8 flags   u16 reserved   u64 payload_len
payload[payload_len]
u32 crc32 over (header 16 B + payload)
```

The sync word lets a salvage scan resync after damage. Kinds:

- **1 META**: UTF-8 JSON: source description (disk model, serial, partition style, partition list with type GUIDs and offsets, volume info: filesystem, BitLocker state, Windows build, boot-manager signer, firmware mode), tool settings. Free-form but versioned by a `schema` field.
- **2 PACK**: `u32 pack_id, u8 codec, u8 flags, u16 rsvd, u64 first_chunk_id, u32 chunk_count, u64 uncompressed_len, u64 compressed_len`, then `chunk_count x { hash[32], u32 len }`, then the compressed bytes. Codec 0 stored, 1 zstd, 2 LZMA2 (reserved). Self-describing: the whole chunk table is recoverable by scanning packs alone.
- **3 DISKMAP**: `u32 count`, then `count x { u64 disk_offset, u64 length, u8 kind }` (0 Data, 1 Zero, 2 Unallocated), disk order, contiguous, covering `[0, disk_size)`.
- **4 STREAM**: `u64 ref_count`, then `ref_count` chunk ids as LEB128 varints, in S order.
- **5 INDEX**: `u32 pack_count x { u32 pack_id, u64 file_offset, u64 first_chunk_id, u32 chunk_count, u64 uncompressed_len }`, then all unique-chunk lengths (varint, in chunk id order).
- **6 CHECKPOINT**: reserved for resumable backups of static sources.
- **7 FOOTER** (last record, payload 160 B): bytes 0-31 four `u64` offsets of the META, DISKMAP, STREAM, INDEX records; bytes 32-63 four `u64`: `disk_size, used_bytes (|S|), unique_chunks, ref_count`; bytes 64-95 `file_hash` = BLAKE3-256 of every byte from file offset 0 up to the FOOTER record; bytes 96-159 reserved, must be zero. The footer is found by reading the last 180 bytes of the file.

Order written: META first, then PACKs as the pipeline produces them, then DISKMAP, STREAM, INDEX, FOOTER.

## 4. Integrity levels

1. **Quick**: header CRC, footer CRC, footer offsets valid. (Seconds.)
2. **Structural**: every record CRC32, and `file_hash`. (One sequential read of the image, no decompression.)
3. **Full**: decompress every pack, recompute every chunk BLAKE3, check against pack table and STREAM reference lengths and the DISKMAP total. Required before a restore touches the target; also run automatically after a backup.

A truncated or footer-less file can be opened in **salvage** mode: scan records from offset 4096, keep valid PACKs, report what was recovered.

**Damaged files** (2026-12-21, no format change). Salvage goes on after damage: it looks for the
next sync word whose record passes its CRC. A damaged header, footer or INDEX does not prevent a
restore: the records are found by scanning and the INDEX is rebuilt from the chunk tables of the
PACKs. DISKMAP and STREAM exist once; without them only the chunks can be recovered.

**META may be the last record before DISKMAP.** Readers find it through the footer. A backup that
skips unreadable sectors writes it at the end, with `"unreadable": [[disk_offset, length], ...]`;
those ranges are stored as zeros. `"damage"` (2026-12-22, optional) says what they held, per partition:
`{"partition", "fs", "lost", "lost_records", "elsewhere", "more", "files": [[kind, path, lost_bytes], ...]}`
with kind `table`, `windows`, `file`, `folder` or `gone`; partition 0 = outside the partitions; no `files`
= not known. `"repaired": [text, ...]` (optional): tables taken from the disk's spare copies. PACKs may then hold the disk's data out of disk order; STREAM is in disk order as always.

## 5. Restore

Restore is driven **by pack, not by stream**, so the image drive is read sequentially exactly once and no cache is needed:

1. Walk STREAM, accumulating the offset in S, and translate each reference through DISKMAP into **placements** `(chunk_id, disk_offset, offset_inside_chunk, length)`. A chunk can have many placements (dedup) and one placement can be split in two when a chunk straddles two extents. Sort by `chunk_id` (about 24 bytes per placement).
2. Read the PACK records in file order. Unique chunk ids ascend with pack order, (since 2026-12-22 not with the order of the disk: similar chunks are packed together) so one forward cursor over the sorted placements suffices. Decompress each pack once, verify each chunk's BLAKE3, and write the chunk to **every** placement.
3. Write zeros for `Zero` extents; skip `Unallocated` or zero-fill it when asked.

Everything after the integrity pre-check is a pure function of the file, and resuming a restore only needs the id of the last completed pack. Placement on a larger disk, GPT/MBR conversion and boot repair are done by the layer above, not the container.

**Verifying a fresh backup** must read the file back **uncached** (flush, reopen with `FILE_FLAG_NO_BUFFERING`, sector-aligned reads), otherwise the check reads RAM instead of the USB drive.

## 6. Open points for the benchmark phase

Default codec/level/window (zstd 19 with window_log 27 vs LZMA2), pack size (64 vs 128 MiB), CDC average (64/128/256 KiB). The header and pack `codec` field carry these, so changing defaults does not change the format.
