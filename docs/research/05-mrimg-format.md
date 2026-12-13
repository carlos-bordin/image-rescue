# 05 - Macrium Reflect image format (`.mrimg`), as observed

Date: 2026-12-13. Black-box analysis (owner decision in DESIGN section 10): `.mrimg` files were
made on the dev PC by Macrium Reflect Free 8.0.6353 (`reflect.exe -e -w -full <def.xml>`) from
scratch VHDs with known content, plus read-only inspection of the owner's own images. No
Macrium code was decompiled or copied; only shipped strings were scanned (the XML backup
definition template in `ReflectBin.exe`). Implementation: `crates/imgcore/src/mrimg.rs`.

"Observed" = seen in every sample listed at the end; "inferred" = consistent with the samples
but not independently confirmed. All integers little-endian.

## File layout (observed)

```
[partition data blocks ...][metadata: "mrbm" block, header, XML, disk info, descriptors+index][footer 48 bytes]
```

- Data starts at file offset 0; blocks of each partition in partition order.
- Footer (last 48 bytes): `u64 ptr` (metadata start + 512), `"__79241006_2651_11D4_"` (21 bytes),
  `00`, `u16 7` (version; only 7 seen), 16 bytes (hash of something, not checked).
- Metadata starts at `ptr - 512` with ASCII `mrbm`.

## Metadata (observed)

- At +512: image id (8 bytes, shown by Reflect as hex, e.g. `43F692603B1091AB`), `u32 0`,
  `u8 len` + path of the image file at backup time.
- The full XML backup definition (`<?xml ...` to `</backup_definition>` and a newline).
  Fields used: `compression` (0 none, 1 medium, 2 high), `aes`, `password`, `backup_type`,
  `method` (0 full, 1 incremental, 2 differential), `intelligent`, `reflect="v8.0.6353"`.
- Disk info, right after the XML newline: 33 bytes (u32 tag, zeros, `01 01`, ...), five
  `u8 len` strings (serial, vendor, product, revision, full name), Windows `DISK_GEOMETRY`
  (u64 cylinders, u32 media type, u32 tracks/cyl, u32 sectors/track, u32 bytes/sector),
  then sector 0 (512 bytes). GPT disks: then the primary GPT header (512) and the entry
  array (entries x size, 128 x 128 seen). Exact disk size: GPT `AlternateLBA + 1`; MBR disks
  only have the geometry (cylinder-rounded), so the importer uses max(geometry, last partition
  end) rounded up to 1 MiB.
- One descriptor per imaged partition, in partition order. Anchor: the image path again
  (`u8 len` + path). Before it (variable layout): a pseudo MBR entry (16 bytes; type 0x99 seen
  for an unformatted partition), disk signature, `u64 partition offset`, `u8 len` volume GUID
  path, `u8 len` label, file system info (u64 length, offset, bytes/cluster, cluster count),
  and at anchor-10 `u32 block size` (65536; 69632 on a 236.9 GiB NTFS C:). After the anchor:
  `03 00 00 00 01 00 00 00`, 30 bytes, `u32 record count`, records.
- Record count = ceil(partition length / block size), sometimes +1 (the extra record is empty).
- Index record (30 bytes): `u64 file offset`, `MD5` (16, of the uncompressed block),
  `u32 (compressed length & 0xFFFFFF) | flag << 24` (flag 1 always), `u16` (0 always; file
  number in split sets, inferred). Not-stored blocks (free space with intelligent copy) are all
  zero except flag 1. Record i covers partition bytes [i*bs, (i+1)*bs).

## Blocks (observed)

- Compression none: the stored bytes are the raw block, no header.
- Compression medium/high: 9-byte header `u8 type, u32 stored length (incl. header),
  u32 uncompressed length`, then payload. Type 3 = compressed, type 2 = stored raw.
  A compressed block can be slightly larger than the raw size (69694 for a 69632 block).
- Codec (same stream format for medium and high; high just finds longer matches): a u32
  control word, then 31 items (bit 0 first, bit 31 is a marker): bit 0 = literal byte,
  bit 1 = token. Token forms by low bits of the first byte b0:

| low bits | bytes | meaning |
|---|---|---|
| `..00` | 1 | copy 3 from distance b0>>2 |
| `..01` | 2 | copy 3, distance u16>>2 |
| `..10` | 2 | copy ((u16>>2)&15)+3, distance u16>>6 |
| `.011` | 3 | copy (b0>>3)+3, distance u16 at +1 |
| `0111` | 4 | copy ((u32>>4)&0x7FF)+3, distance u32>>15; if u32 == 7: 12 bytes, u32 length at +4, u32 distance at +8 |
| `1111` | 3 | run of byte at +2, length (b1<<4)|(b0>>4); if that is 0: 7 bytes, u32 length at +3 |

  The 1- and 2-byte forms match QuickLZ level 3; the rest differ.

## Verification done

- Samples (MBR, 32 MiB unformatted partition with a self-identifying pattern or 32 MiB of real
  DLL bytes, plus a 95 MiB NTFS partition): all sectors / intelligent copy, compression none /
  medium / high. Every stored block of every sample decodes and matches its MD5. Import to
  `.cimg`, restore to a file: partition 1 byte-identical to the source; restore to a VHDX:
  all NTFS files hash-identical, chkdsk 0.
- Owner image (Reflect 8.0.6353, high, intelligent, GPT, 256 GB LITEON disk, 5 partitions,
  20.9 GB file): structure parsed, partitions matched to the GPT; see HANDOVER for the full
  MD5 check result.

## Not supported (refused with a message)

Encryption/password, incremental/differential, split sets (`u16` != 0), file and folder
backups, footer version != 7, sector size != 512, MBR extended partitions, unknown block types.
