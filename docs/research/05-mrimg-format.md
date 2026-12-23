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
  `00`, `u16 7` (version; only 7 seen), 16 bytes = MD5 of the file from `ptr` (the header after
  the `mrbm` block) up to and including the `u16 7` (observed 2026-12-14 on every sample; the
  writer computes it, the reader refuses an image where it does not match, since 2026-12-22).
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
  and at anchor-10 `u32 block size` (65536 up to at least 117 GiB volumes; 69632 on a 236.9 GiB
  and 90112 on a 298.9 GiB NTFS volume; the rule is not known, the field is read). After the anchor:
  `03 00 00 00 01 00 00 00`, then the 30-byte system area field (below), `u32 record count`, records.
- System area field: `u16 file part` (0), `u64 file offset`, `u32 length`, `MD5`. All zero for NTFS.
  For FAT32 (ESP and a test volume) it is the area before the cluster heap (boot sector, reserved
  sectors, FATs; 4 MiB seen), stored raw at that file offset, MD5 over the raw bytes; the index
  records then start at partition offset + length (the cluster heap). Without this, FAT volumes
  come out shifted (found by the GPT round trip).
- Record count = ceil(partition length / block size), seen +0..+2 (the extra records are empty);
  for FAT the records still number ceil(partition length / bs), the ones past the end are empty.
- Index record (30 bytes): `u64 file offset`, `MD5` (16, of the uncompressed block),
  `u32 (compressed length & 0xFFFFFF) | flag << 24` (flag 1 always), `u16` (0 always; file
  number in split sets, inferred). Not-stored blocks (free space with intelligent copy) are all
  zero except flag 1. Record i covers partition bytes [heap + i*bs, heap + (i+1)*bs), heap = system area length
  (0 for NTFS), clipped to the partition end.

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
- GPT sample (300 GB dynamic VHDX: 100 MB FAT32, MSR, 298.9 GiB NTFS, 1 GiB NTFS; high,
  intelligent): import, restore to a 300 GB VHDX: LBA 0-33 and the last 33 sectors byte-identical
  to the source (rebuilt backup GPT), FAT32 partition raw-identical, 647 files identical, chkdsk 0
  on all volumes; restore into 400 GB with `--grow 3`: healthy GPT, chkdsk 0.
- Owner images (Reflect 8.0.6353, high, intelligent, GPT, 256 GB LITEON, 5-6 partitions incl.
  FAT32 ESP): all three parse; `43F692603B1091AB` (20.9 GB): all 61.57 GiB decode, every block MD5 OK.

## Not supported (refused with a message)

Encryption/password, incremental/differential, split sets (`u16` != 0), file and folder
backups, footer version != 7, sector size != 512, MBR extended partitions, unknown block types.

## Writing (2026-12-14, owner lifted the "no writing" rule, DESIGN 10)

Implementation: `crates/imgcore/src/mrimg_write.rs` (format), `compress_block` in `mrimg.rs`
(codec), `crates/wincore/src/mrout.rs` (disk and partition facts), `jobs::backup` when the output
ends in `.mrimg`. Same method as above: black-box (byte-exact rebuilds of Reflect's own metadata
from parsed fields, then Reflect's own `MRVerify.exe` as the oracle). No Macrium code was read
for this beyond shipped strings (MRVerify's option names `file,f` / `logfile,l`).

**Proof of model (observed):** a script that parses every metadata field and writes them back
rebuilds the metadata of 7 Reflect images byte for byte (MBR raw / intelligent / high, GPT none /
high, two older samples, one owner image). `MRVerify.exe -f <img> -l <log>` (writes
`success "<file>"` / `failure "<file>" Data verification failed - Block N, File offset X`) accepts
Image Rescue images at none / medium / high from a GPT disk (FAT32 ESP + MSR + 2 NTFS), an MBR
disk (2 NTFS) and a 1.3 TB GPT disk (250 GiB + 1,050 GiB NTFS, block sizes 0x12000 / 0x4B000); a copy with one flipped data byte fails, so it really decodes and hashes the blocks.

Header after `mrbm` (all observed unless marked):
- image id (8 random bytes), `u32 0`, CString image path (CString = MFC CArchive: `u8` length, or
  `FF` + `u16`, or `FF FFFF` + `u32`, then ANSI bytes).
- 32 bytes: `00 00 00 00 00 00 40 1f 00 00 00 00 00 00 00 00`, `u32 compression`, `30 2a`,
  `u16` 1 = all sectors / 0 = intelligent, `03 00 00 00 00 00 00 00` (constants: inferred
  meaning unknown, identical in every sample).
- CString XML (Reflect's backup definition, ends with `\n`; comments are optional: our XML has
  none and Reflect accepts it). Values that matter: `compression`, `intelligent`, the source
  `image_entry` list (`<disk id="GPT GUID or MBR signature as 8 hex">WinDisk+1</disk>`,
  `<partition BitLocker="0">k</partition>`), `backup_set_date` (= header timestamp),
  `bitmap_location` (= metadata start), `backup_uuid`, `netbios`.
- `u32` Unix time, 16 zeros, `01 01 00 00 00`, `u32` Windows disk number, 4 zeros.
- 5 CStrings: serial, vendor, product, revision exactly as `IOCTL_STORAGE_QUERY_PROPERTY` returns
  them (padding kept), full name = the non-empty ones joined with one space, trailing spaces trimmed.
- `DISK_GEOMETRY` (u64 cylinders, u32 media type, u32 tracks/cyl, u32 sectors/track, u32 bytes/sector).
- The first 63 sectors of the disk (32,256 bytes; covers MBR, GPT header and entries), 8 zeros,
  `u32` number of imaged partitions.

Descriptor per partition (observed field by field on MBR and GPT; q/w names are ours):
- `u64 offset`, `u64 end` (inclusive), 8 zeros; 16-byte MBR entry (MBR disk: the real slot entry;
  GPT: pseudo entry with type `07` NTFS/exFAT, `0C` FAT32, `99` anything else, LBA, sector count);
  `u32` MBR signature (0 on GPT), `u64 offset`, `u8` drive letter (0 = none);
  CString `\??\Volume{guid}` (empty when none), CString label.
- `u16` partition table index (0-based), `u16` type, `u32` disk number, 7 zeros, `80`,
  `u32` timestamp, `u64 offset`, `u64 length`.
- q0 = start of the indexed area (FAT: cluster heap; else the partition offset);
  q1 = FAT1 offset (partition + reserved sectors), else 0;
  q2 = NTFS: absolute offset of the first `$MFT` cluster (boot sector LCN; equal on all 6 sample
  volumes, inferred meaning), else 0; q3 = end inclusive.
- `u32` w0 = NTFS file record size else 0; w1 = sectors per cluster (raw: 8); w2 = 512;
  w3 = free clusters (NTFS: clusters not stored; Reflect counts the VSS diff-area files as free);
  w4 = clusters (NTFS: length / cluster; FAT: heap clusters; raw: length / 4096); w5 = 1 for NTFS;
  w6 = 0; w7 = block size; w8 = 1; `u16 0`.
- Anchor CString (image path), `03 00 00 00 01 00 00 00`, system area field, `u32` record
  count, records (as in "Metadata" above).
- Record count: 64 KiB blocks round up to a multiple of 16; other sizes ceil(len / bs). The last
  block counts as a full block. Block size: 64 KiB unless that needs more than 0x380000 blocks,
  then the smallest multiple of 4096 that fits. That rule gives Reflect's value for 236.9, 250 and
  298.9 GiB volumes (0x11000, 0x12000, 0x16000) but not for a 1,050 GiB one (rule 0x4B000, Reflect
  0x4E000, also when that volume is imaged alone); no single block-count limit fits all four, so
  the real rule is unknown. Fifth point (2026-12-14, Reflect backup of this PC's real 953 GiB C:):
  Reflect 0x47000 (71 clusters), rule 0x45000. Data (volume clusters -> Reflect clusters per block):
  62,093,312 -> 17; 65,536,000 -> 18; 78,366,644 -> 22; 249,743,616 -> 71; 275,250,688 -> 78.
  Untested fit: the smallest block with `30 * records + clusters / 64` at or below about 110.6 MB
  matches all five (a memory budget?). The writer uses the rule; MRVerify accepts the 0x4B000 image (the size
  is read from the descriptor, so any multiple of 4096 within the limit works).
- Which blocks are stored: intelligent copy stores every block holding a used cluster (zero-filled
  ones too); unformatted/MSR/other partitions are stored whole; data is written in order.

Codec rules Reflect's decoder needs (observed on its own output, 3,000+ blocks, and confirmed with
MRVerify: an image breaking them fails at its first block):
- Every control word has bit 31 set; bits after the last item are 0.
- A match distance is never below 4 and a run length is always a multiple of 4 (the decoder copies
  4 bytes at a time). Reflect never uses the 3-byte form for a 3-byte match.
- The last 10 bytes of a block are literals (no token ends after `len - 10`).
- Blocks that do not shrink are written as type 2 (stored).

Not written: encryption, incremental/differential, split sets, 4Kn disks (refused), MBR logical
partitions (refused), BitLocker metadata (the image holds the decrypted volume, as `.cimg`).
Restore of a written image by Reflect itself and its boot: owner test (`docs/MRIMG-WRITE-TEST.md`);
Reflect's browse/mount could not be tried here (its mount driver `psmounterex` is refused by Windows
on this PC: certificate revoked, 0x800b010c).
