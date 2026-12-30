# Snapshots (VSS) and used space: research handoff

Date: 2026-12-21. Code read at commit 568673c. Research only: no project code was changed.
Extends sections 3.2, 3.3, F3 and F4 of `macrium-parity-and-beyond.md`.

Labels: **[code]** read in our source, **[docs]** Microsoft documentation or sample source, **[tested]** run by me,
**[untested]** needs an administrator session or real Windows volumes, **[opinion]** my recommendation.

## 1. Conclusions

1. We can report a clean backup when a VSS writer failed. `DoSnapshotSet` succeeding does not mean the writers did. Fix first (S1).
2. When VSS fails because of writers, retry once, then retry without writers and label the image "crash-consistent" (S2).
3. If Windows deletes the snapshot during a backup, reads start failing. The planned bad-sector handling must **not** treat that as a bad disk, or it would fill the image with "unreadable" areas (S3).
4. Used space on FAT12/16/32, exFAT and ext2/3/4 can be read by a small parser of our own. It works in rescue media and on volumes Windows has not mounted. A prototype passed **[tested]**.
5. ReFS: I found no Microsoft statement that `FSCTL_GET_VOLUME_BITMAP` is right on ReFS. Keep storing it whole until test T5 passes. This corrects the parity doc, which stated it as fact.
6. Dynamic disks and Storage Spaces can be detected from partition types alone (U5).

## 1a. Already being built: review of the uncommitted code

> **Update:** commit dfb35ca addresses R1 to R6. The elevated tests are still open. Kept for reference.

While this was written, the build session had S1, U1, U2 and U5 in its working tree (`vss.rs`, `analyze.rs`, `fatmap.rs`). I read that version and compiled an unmodified copy of `fatmap.rs` in a scratch project. Line up these points before committing:

| # | Finding | Fix |
|---|---|---|
| R1 | **Bug.** `writer_failed_at` is off by one. In the SDK (`vss.h`) the failed states are 6 identify, 7 prepare backup, 8 prepare snapshot, 9 freeze, 10 thaw, 11 post snapshot, 12 backup complete, 13 pre-restore, 14 post-restore, 15 shutdown. The code starts at 7, so state 6 is missed and every other failure gets the wrong name. | Shift the table by one. 5 = waiting for backup complete, the normal state after a snapshot |
| R2 | A writer is reported only if its *state* is a failed one. A non-responding writer may carry only the error code (`why`). | Report if the state failed **or** `why` is negative. Report a failed `GetWriterStatus` call too, instead of skipping it |
| R3 | **[tested]** A FAT/exFAT volume that changes between planning and reading gives an image with errors: 30 files added in between showed up in the folders but were unreadable, and the checker failed on all five volumes. The 36 older files were intact every time. No warning is given. | S4 (snapshot), else lock. At least re-read the tables after the partition was read: if they changed, redo that partition or warn |
| R4 | `fatmap.rs` ignores the dirty flags. For exFAT after a crash the bitmap can miss clusters in use. | exFAT dirty: store whole. FAT dirty: accept and log, since the FAT itself says what is used |
| R5 | The two FATs are not compared. | If they differ, store whole |
| R6 | `BackupComplete` is also sent when the job failed or was cancelled (it is in `Drop`). | Send it only after success; otherwise just release (minor for a copy-type backup) |

**Passed [tested]:** on cleanly unmounted FAT16, FAT32, FAT32 with 4096-byte sectors, and exFAT (default and 128K clusters), `fatmap.rs` with 0xAA in all skipped areas gave a clean checker result and 66 of 66 identical files. Treating bad-marked clusters as unused, as it does, is better than my prototype.
S2, S3, S4, S5, U3 and U4 were not in that version.

## 2. Tasks, in order

| # | Task | Files | Size |
|---|---|---|---|
| S1 | Read writer status; call `BackupComplete` | `wincore/vss.rs`, `jobs.rs`, META | S |
| S3 | Tell "snapshot lost" apart from "bad sector". **Do before or with the failing-disks work** | `vss.rs`, `analyze.rs` | S |
| U5 | Refuse dynamic disks and Storage Spaces | `analyze.rs`, `disk.rs` | S |
| S2 | Retry, then writer-less snapshot | `vss.rs`, GUI and log text | S |
| U1 | FAT12/16/32 used space | new parser module, `analyze.rs` | S |
| U2 | exFAT used space | same | S |
| S4 | Snapshot FAT/exFAT/ReFS when VSS accepts them | `analyze.rs` | S |
| S5 | Preflight and clear causes | `vss.rs`, GUI | M |
| U3 | ext2/3/4 used space | parser module | M |
| U4 | ReFS used space | `analyze.rs` | S, only after T5 |

Put the parsers behind a plain "read at offset" interface so that they can be unit-tested on image files without Windows or admin rights.

## 3. Snapshots

### S1. Writer status

Today **[code]**: `create()` runs GatherWriterMetadata, PrepareForBackup, DoSnapshotSet. It never reads writer status and never calls `BackupComplete`.

Target sequence **[docs]**:

```
InitializeForBackup, SetContext(VSS_CTX_BACKUP), SetBackupState(copy), GatherWriterMetadata
StartSnapshotSet, AddToSnapshotSet..., PrepareForBackup -> check writers
DoSnapshotSet -> check writers
... read the snapshot ...
BackupComplete (only if DoSnapshotSet succeeded) -> check writers, DeleteSnapshots, Release
```

"Check writers" = `GatherWriterStatus` + wait, `GetWriterStatusCount`, `GetWriterStatus` for each, `SysFreeString` on the name, `FreeWriterStatus`.

Vtable indices, same numbering as `vss.rs`, counted in SDK 10.0.26100 `vsbackup.h` (my count reproduces every index already in the file):
`AbortBackup 12, GatherWriterStatus 13, GetWriterStatusCount 14, FreeWriterStatus 15, GetWriterStatus 16, BackupComplete 24, Query 40, DisableWriterClasses 42`.
`AbortBackup` and `FreeWriterStatus` take no arguments.

`GetWriterStatus(i, *instance_id, *writer_id, *BSTR name, *state, *hr_failure)`. Judge by `hr_failure`, and log `state`:

| Code | Name | Retry? |
|---|---|---|
| 0x800423F0 | INCONSISTENTSNAPSHOT (writer needs a volume we did not include) | No. Normal when an application's data is on another disk; warn |
| 0x800423F1 | OUTOFRESOURCES | Yes |
| 0x800423F2 | TIMEOUT | Yes |
| 0x800423F3 | RETRYABLE | Yes |
| 0x800423F4 | NONRETRYABLE | No |
| 0x80042319 | WRITER_NOT_RESPONDING | One retry **[opinion]** |
| 0x80042409 | WRITER_STATUS_NOT_AVAILABLE | One retry **[opinion]** |

Result: a failed writer never blocks the image, but it is named in the log, the finish page and META (field in S2). A `BackupComplete` failure is only a warning, because the image is already written.

### S2. Retry ladder

Retryable from `DoSnapshotSet` **[docs]**: FLUSH_WRITES_TIMEOUT 0x80042313, HOLD_WRITES_TIMEOUT 0x80042314, PROVIDER_VETO 0x80042306, UNEXPECTED_PROVIDER_ERROR 0x8004230F. Also wait and retry on SNAPSHOT_SET_IN_PROGRESS 0x80042316 **[opinion]**.
Microsoft suggests waiting ten minutes, up to three times. That is too long with a person watching, so **[opinion]**:

1. Normal snapshot.
2. On a retryable failure: wait 30 s with a visible countdown, use a **new** `IVssBackupComponents`, try again.
3. Still failing, for a writer or timeout reason: take it without writers.
4. Still failing: stop and explain. Never fall back silently to reading the live disk.

Without writers = `SetContext(VSS_CTX_FILE_SHARE_BACKUP)` (0x10), skipping GatherWriterMetadata, PrepareForBackup and BackupComplete. This context is documented as non-persistent and without writers; that those calls can be skipped is **[untested]** (T2).
Do not use step 3 for INSUFFICIENT_STORAGE 0x8004231F, VOLUME_NOT_SUPPORTED 0x8004230C, access denied or REBOOT_REQUIRED 0x80042327: writers are not the cause.

A writer-less image is like the disk after a power cut: NTFS and the registry recover from their logs, databases usually do. Store in META, additively: `"consistency": "application" | "crash" | "live"` plus `"writers_failed": [names]`. Show it when the image is selected for restore.

Macrium: has automatic retry without writers, and an option to exclude all writers. **Better:** ours names the failed writer and records the consistency in the image, so it is known at restore time, not only in a log.

### S3. Snapshot lost during the job

Cause: old blocks are copied to a storage area before being overwritten. If that area cannot grow in time or hits its limit, volsnap deletes the snapshot (System log, source `volsnap`: event 25 could not grow in time, 36 hit the configured limit, 24 low space, 14 I/O failure). Vendors report varying read errors: "file not found", "device not ready". **Do not rely on one error code.**

Rule: on *any* read error from a snapshot device, before treating it as a bad sector:

1. Call `GetSnapshotProperties(snapshot id)`. OBJECT_NOT_FOUND 0x80042308 means lost. **[untested]**, T3.
2. Also re-read the volume's first sector through the snapshot device. If that fails too, it is lost.
3. Lost: stop with "Windows deleted the snapshot because ...", quoting the newest volsnap event since the start of the job.
4. Not lost: hand over to the failing-disks logic.

`CompositeSource::read_at` rewraps errors as text and drops `raw_os_error` **[code]**. Keep the code and which backend failed.
Do not continue the same image from a new snapshot: it would mix two moments in time. Restart, or rescan with chunk reuse as in the resume design.

### S4. Which volumes to snapshot

- Today only NTFS and unlocked BitLocker are asked **[code]**. The code already calls `IsVolumeSupported` and skips refusals, so pass every mounted volume.
- Microsoft: non-persistent snapshots work on non-NTFS volumes if an NTFS volume can hold the storage area. Some vendors say FAT is unsupported. **[untested]**, T4.
- One set for the whole disk, so all partitions share the same moment. If the set fails with FAT/exFAT/ReFS included, retry with NTFS only.
- On a disk with only FAT/exFAT volumes, the storage area lands on another volume. That is fine, but never on the volume receiving the image if avoidable.

### S5. Preflight and messages

- Before starting: is the VSS service disabled, is there free space on the storage volume, is its limit very low? Documented minimum area: 320 MB on volumes over 500 MB (32 MB on smaller ones).
- Warn, do not block. Never change the user's shadow storage limit or delete restore points without asking.
- Error text: cause, then action, then the code in small print.
- Keep non-persistent snapshots: they go away with our process, even after a crash. Persistent ones are NTFS-only and leave leftovers.

## 4. Used space

### Rules for every filesystem

- Everything outside the cluster area is stored: boot area, FATs, and the tail after the last cluster.
- Any failed check means "store the partition whole", with the reason in the log. Never guess.
- Free clusters are recorded as Unallocated, exactly like NTFS today.
- Boundaries should be sorted extents, not one flag per cluster in memory (the prototype is naive here).

### U1. FAT12/16/32

- First cluster: `(reserved + fats * fat_size + root_dir_sectors) * bytes_per_sector`; `root_dir_sectors = ceil(root_entries * 32 / bytes_per_sector)`.
- Type comes from the cluster count (<4085 FAT12, <65525 FAT16, else FAT32), **not** from the text label that `detect_fs` uses.
- Entry `c` (from 2) is free only if its value is 0 (FAT32: mask with 0x0FFFFFFF). Bad-cluster marks can count as unused: the FAT keeps the mark and nothing tries to read them.
- FAT32 flags at offset 40: if bit 7 is set, the low 4 bits select the only active FAT.
- Store whole if: geometry does not fit the partition, FAT too small for the clusters, media byte mismatch, or the two FATs differ. Dirty: see R4.
- **Dirty is recorded in two places; check both:** the boot sector byte at 65 (FAT32) or 37 (FAT12/16), bit 0; and FAT entry 1, top bit (0x08000000 on FAT32, 0x8000 on FAT16), cleared when dirty. My first version checked only the FAT entry and accepted a mounted volume as clean.
- A volume being written to is often dirty, and a snapshot (S4) may carry the flag too: T4 must check. If snapshots of exFAT are always dirty, accept the flag for snapshots when all other checks pass.
- Windows' own driver answers `FSCTL_GET_VOLUME_BITMAP` on FAT with bit 0 = cluster 2 (seen in Microsoft's fastfat sample). The offset of cluster 2 is `FSCTL_GET_RETRIEVAL_POINTER_BASE`, **in sectors**. Do not feed FAT through `ntfs_extents`: it assumes cluster 0 is at byte 0 and would store the wrong areas. Use the FSCTL only as a cross-check in tests.

### U2. exFAT

- Heap offset: u32 at 88 (sectors). Cluster count: u32 at 92. Root cluster: u32 at 96. Flags: u16 at 106. Sector and cluster shifts: bytes 108 and 109.
- Follow the root directory's FAT chain to the entry of type 0x81 (first cluster at +20, length at +24). That is the allocation bitmap: bit 0 = cluster 2, 1 = used. **Used space is not in the FAT.**
- Store whole if: dirty (flags bit 1), number of FATs is not 1, bitmap length is not `ceil(clusters / 8)`, or the bitmap does not mark itself and the root directory as used.
- Ignore the flags in the backup boot sector; the specification calls them stale.

### U3. ext2/3/4

Worth it because dual-boot disks are a real case here. While Windows runs, the Linux partitions are normally cleanly unmounted.

- Superblock at 1024, group descriptors, then one block bitmap per group.
- Groups with the BLOCK_UNINIT flag have no valid bitmap. Mark their superblock and descriptor copies as used. Always mark every group's bitmaps and inode table, wherever they are.
- Store whole if: the journal needs recovery (incompat 0x4), not cleanly unmounted, or any unknown feature, including bigalloc, meta_bg and external journal.
- LUKS, Btrfs, XFS and LVM stay whole.

### U4. ReFS

- Read-only candidate: `FSCTL_GET_VOLUME_BITMAP` on the snapshot device, cluster size from `FSCTL_GET_REFS_VOLUME_DATA`. No own parser: the format is undocumented.
- Risk: whether the bitmap covers all ReFS metadata is unknown. Only T5 can tell.
- Windows may upgrade the ReFS version when it mounts a volume, and older Windows or rescue media may then not read it (user reports). Restoring raw sectors is unaffected.

### U5. Dynamic disks and Storage Spaces

| Type | Value |
|---|---|
| LDM metadata | `5808C8AA-7E8F-42E0-85D2-E1E90434CFB3` |
| LDM data | `AF9B60A0-1431-4F62-BC68-3311714A69AD` |
| Storage Spaces | `E75CAF8F-F680-4CEE-AFA3-B001E56EFC2D` |
| MBR dynamic disk | type `0x42` |

GPT values are from the SDK headers. Refuse in `plan_disk` with the reason; allow only an explicit "copy every sector" from rescue media. A volume that spans several disks (already detected in `volume.rs`) should give the same message.

### Consistency of FAT/exFAT without a snapshot

1. Rescue media: nothing else should be writing. Read directly.
2. Running Windows, VSS refuses the volume: take `FSCTL_LOCK_VOLUME` just while that partition is read, then release. A lock flushes pending writes and fails if files are open. Suited to the EFI partition (seconds); do not hold it on a big data volume.
3. Lock refused: read live, compare the tables before and after (R3), and warn if they changed.

## 5. What was tested

`prototypes/used.py` (test script: `prototypes/used-space-test.sh`) is a reference for the rules above, not production code. Test: create a filesystem in an image file on Linux, write 41 files, delete 5, unmount; copy the image with **all free clusters overwritten by 0xAA**; run the official checker; compare the SHA-256 of all 36 files.

The prototype refuses every dirty volume; R4 explains why the FAT rule can be softer.

| Filesystem | Stored | Checker | Files | Copy taken while mounted |
|---|---|---|---|---|
| FAT12, 8 MiB | 2.3 MiB | clean | identical | refused (dirty) |
| FAT16, 64 MiB | 12.9 MiB | clean | identical | refused (dirty) |
| FAT32, 128 MiB | 12.9 MiB | clean | identical | refused (dirty) |
| FAT32, 4096-byte sectors, 512 MiB | 13.0 MiB | clean | identical | refused (dirty) |
| exFAT, 4K and 128K clusters | 13.0 / 16.1 MiB | clean | identical | refused (dirty) |
| ext2, ext3, ext4 (4K), ext4 (1K) | 21 to 45 MiB | clean | identical | refused (journal or not clean) |
| ext4 with meta_bg | - | - | - | refused, as intended |

"Stored" is the cluster area only. FAT12 used smaller files. ext3 and ext4 (1K) ran with an earlier copy of the script; the ext code was not changed afterwards.

**Not tested:** anything with VSS, Windows-formatted volumes, ReFS, real disks. This session had no administrator rights.

## 6. Tests for an administrator session

Throwaway VHDX files only. Resolve the number with `(Get-VHD path).DiskNumber` right before each write. Never a physical disk.

- **T1** Writers: normal backup, list all writers and states. Then stop a service that owns a writer during the snapshot and check that it is reported.
- **T2** `VSS_CTX_FILE_SHARE_BACKUP` without the writer calls: snapshot appears, is readable, and disappears when the process is killed.
- **T3** Lost snapshot: NTFS VHDX, `vssadmin resize shadowstorage` to the minimum, overwrite data during a slow read. Record the read error code, the `GetSnapshotProperties` result and the event ID.
- **T4** For FAT32, exFAT and ReFS: `IsVolumeSupported`, a real snapshot, and whether the dirty flag is set inside it. Test one set mixing NTFS and FAT32.
- **T5** ReFS: fill, delete, snapshot, copy only clusters the bitmap marks used, put 0xAA in the rest, attach the copy, compare hashes, run `refsutil`. Repeat with 4K and 64K clusters and with block-cloned files. One failure = keep ReFS whole.
- **T6** Windows-formatted FAT32 and exFAT: our parser against `FSCTL_GET_VOLUME_BITMAP`, bit by bit, then `chkdsk` on a restored copy.
- **T7** Dynamic VHDX pair and a Storage Spaces pool made of VHDX files: both refused with the right reason.

## 7. Owner decisions (all approved 2026-12-21)

| Question | Decision |
|---|---|
| If VSS keeps failing because of writers, continue automatically without them? | **Yes**, with "crash-consistent" shown in the result, the log and the image (S2) |
| Include ext2/3/4 now? | **Yes**, after FAT and exFAT (U3) |
| Dynamic disks and Storage Spaces | **Refuse in Windows**; allow an explicit every-sector copy only from rescue media (U5) |

## 8. Sources

Microsoft Learn: `IVssBackupComponents` pages for GatherWriterStatus, GetWriterStatus, BackupComplete, DoSnapshotSet, IsVolumeSupported; *Overview of Pre-Backup Tasks*; *Shadow Copy Context Configurations*; *Volume Shadow Copy Service* (storage area must be on NTFS); *Registry Keys and Values for Backup and Restore*; FSCTL_GET_VOLUME_BITMAP; FSCTL_GET_RETRIEVAL_POINTER_BASE; *exFAT file system specification*; *ReFS overview*.
Microsoft source: Windows-driver-samples `filesys/fastfat` (`fsctrl.c`, `verfysup.c`, `fat.h`), read for behaviour only. SDK 10.0.26100 headers `vsbackup.h`, `vsserror.h` and the partition GUIDs.
Snapshot loss, from search summaries only: Veeam KB4573, Dell NetWorker 000217883 and 000217935, Hornetsecurity on volsnap errors.
Macrium: knowledge base pages *Advanced settings* and *Backup defaults*.
The ext layout is from general knowledge, checked only by the tests in section 5.
