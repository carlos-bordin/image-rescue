# 07 - Improvements to existing features (proposal for owner decision)

Written 2026-12-13 at the owner's request ("find at least 2 improvements per existing feature, report
back so we can decide what to apply"). Each item has an ID so the owner can answer "apply B1, R2, ...".
**Status:** the recommended first batch and the next tier (end of this file) were applied on 2026-12-13; everything else is
still a proposal.

Columns:
- **Src**: `DESIGN` = the design doc promises it and the code does not do it yet; `open` = already
  listed as open in HANDOVER / `06-macrium-comparison.md`; `new` = found in this review.
- **Effort**: S (hours), M (a day or so), L (several days).
- **Test**: `here` = scratch VHDX / Hyper-V VM on this PC; `owner` = needs the owner's hardware.
- Statements about library behaviour (zstd, BLAKE3, fastcdc, iSCSI) are marked "verify" where
  they still need checking before implementation.

Items that need a DESIGN 7 decision (incremental/differential, scheduling, partition selection,
mount driver, encryption) are listed separately at the end and do not count toward the per-feature
minimum.

---

## 1. Backup (planner + VSS) — `wincore::analyze`, `vss.rs`, `jobs::backup`

| ID | Improvement | Why / grounding | Src | Effort | Test |
|---|---|---|---|---|---|
| B1 | **Check the destination before reading a byte**: refuse FAT32 (4 GiB file limit), warn when free space is below an estimate (used data / ~2.3x), warn when the image file is on the disk being backed up (CLI has no such note; GUI only a text line). | DESIGN 5 says "FAT32 refused up front"; no FAT32/free-space check exists outside `shrink.rs` (`jobs.rs:128`, `gui/main.rs:348`). Today a backup to a FAT32 stick fails at 4 GiB after many minutes. | DESIGN | S | here |
| B2 | **Write Windows facts into META**: Windows build/edition, computer name, firmware mode, boot-manager signer (2011/2023 CA), plus an optional user comment. | FORMAT 3 promises these fields; `analyze.rs:543` writes disk + partitions only. Feeds G1 (image list), K1 (Secure Boot check), the Windows-11-on-old-hardware warning (DESIGN 5). Additive JSON, no format change. | DESIGN | S | here |
| B3 | **Check VSS writer status after the snapshot** (`GatherWriterStatus`) and log failed writers as warnings. | `vss.rs:142-211` gathers metadata and snapshots but never checks writer results; a failed writer (e.g. SQL, Hyper-V) gives a silently crash-consistent image. | new | S | here |
| B4 | **Backup log** `<image>.backup.log` (plan lines, warnings, VSS notes, ratio, verify result), like the existing `.restore.log`. | Only `.restore.log` exists (`jobs.rs:1214`). | new | S | here |
| B6 | **Reclaim the VSS store files on restored volumes**: after restore/clone, delete `System Volume Information\{guid}{3808876b-...}` on the target's NTFS volumes (SeRestorePrivilege), so the up to 15 GiB they keep allocated shows as free again. | HANDOVER 4h "next idea", untested. | open | S | here |
| B5 | **Smart FAT32/exFAT handling**: read the FAT / exFAT allocation bitmap and store only used clusters. | DESIGN 3 lists FAT/exFAT smart handling; HANDOVER item 4 still open. The ESP is small, but external/data disks with big exFAT partitions are stored whole today. | DESIGN | M | here |

## 2. Container writer / compression — `imgcore::writer`, `codec.rs`

| ID | Improvement | Why / grounding | Src | Effort | Test |
|---|---|---|---|---|---|
| C1 | **Read-ahead thread**: read the source (VSS snapshot) in a separate thread with 2-4 buffers so disk reads overlap chunking and hashing. | The producer reads, chunks and hashes in one thread (`writer.rs:243-305`); read latency stalls the pipeline at every chunk boundary. | new | S | here |
| C2 | **Route incompressible chunks to separate packs** stored or at level 1 (fast probe per chunk, e.g. zstd L1 on a sample). | Max preset is ~19 MB/s on 6 cores; Windows disks hold many already-compressed files (.cab, .msu, .zip, media, compressed WinSxS). The pack codec is per pack, so no format change. Gain must be measured on a real image first. Implementation note: verify requires `first_chunk_id` = running total and restore relies on chunk ids ascending with pack order, so with two open pack buffers ids must be assigned when a pack is sealed and `refs` remapped before STREAM is written. | new | M | here |
| C3 | **RAM-aware worker count**: cap compression threads by free RAM (each L17/w27 worker plus 2 queued 64 MiB packs). | DESIGN 3 promises "memory budget adaptive, up to about half of free RAM"; code uses one worker per CPU regardless (`writer.rs:149`). WinPE runs from RAM and is the riskiest place for an out-of-memory abort. | DESIGN | S | here (VM with low RAM) |

## 3. Verify / salvage — `imgcore::reader`

| ID | Improvement | Why / grounding | Src | Effort | Test |
|---|---|---|---|---|---|
| V1 | **Parallel verify**: one reader thread, N decode+BLAKE3 workers (packs are independent zstd frames), ordered result. | `reader.rs:172` decodes pack by pack in one thread. Helps on fast media (NVMe/USB SSD, 10 GbE); a USB HDD stays I/O bound. Same machinery serves R1. | new | M | here |
| V2 | **Remember a passed verify**: sidecar or log line with the image's `file_hash`, size, date; GUI shows "last verified 2026-12-10". | Lets the owner see image health without a 10-minute run. Never replaces the mandatory pre-restore verify. | new | S | here |
| V3 | **Salvage into a usable image**: write a new `.cimg` from a damaged one with lost chunks zero-filled, plus a list of disk ranges (later: file names via the MFT) that were lost. | `salvage` only reports today (`reader.rs:569`). | new | M | here |

## 4. Restore of `.cimg` (+ grow) — `reader::restore`, `jobs.rs`, `target.rs`

| ID | Improvement | Why / grounding | Src | Effort | Test |
|---|---|---|---|---|---|
| R1 | **Pipeline the restore**: read packs, decode on N threads, write in a third thread, so image reads, CPU and target writes overlap. | Today read -> decompress -> write run one after another (`reader.rs:343-430`); total time is the sum instead of the slowest stage. | new | M | here |
| R2 | **Resume an interrupted restore** (USB unplugged, power loss) = rerun with delta forced on: the restore log records "interrupted" (image uuid, target identity, layout), and the retry on the same disk turns delta on even though `delta_default` would say off (the layout was half written). Delta re-checks every granule, so it is safe whatever Windows wrote in between; D1 makes it cheap. Not "skip packs below k": after an abort the locks drop and Windows mounts and writes the half-restored volumes (HANDOVER 3), so skipped ranges could be stale. | FORMAT 5 mentions resume by last pack id; nothing implements any resume. | new | M | here |
| R3 | **TRIM free space on SSD targets** after restore: send `IOCTL_STORAGE_MANAGE_DATA_SET_ATTRIBUTES` (TRIM) for the `Unallocated` ranges while the disk is still locked, or ReTrim the new volumes afterwards. | Free clusters on a reused SSD still hold old data the SSD considers live (slower writes, more wear). Macrium has an "SSD TRIM" restore option. | new | S | here (VHDX supports TRIM, verify) |
| R4 | **Automatic boot repair after restore when needed** (layout moved, target firmware differs, BCD points elsewhere), with result in the restore log. | DESIGN 5 "After restore: automatic boot repair"; HANDOVER 4j: not automatic yet. | DESIGN | M | here + owner |

## 5. Shrink on restore — `wincore::shrink`

| ID | Improvement | Why / grounding | Src | Effort | Test |
|---|---|---|---|---|---|
| S1 | **Shrink for clone and for direct `.mrimg` restore** (same temp-VHDX method). | Clone onto a smaller SSD is the most common clone case; clone has no shrink path, `.mrimg` refuses a smaller disk (`jobs.rs:649`). | new | M | here |
| S2 | **Show the smallest possible target** in the image info and restore dialog ("fits disks from 87 GB"), computed from per-partition stored bytes + the margin. | `shrink.rs:212` already computes the margin; the user only learns the limit by trying a disk. | new | S | here |
| S3 | **Consolidate free space before shrinking** (`defrag /X` on the temp VHDX volume) when `diskpart shrink` stops short. | Windows shrink is limited by immovable files; the temp VHDX is ours to defrag. Measure the gain first. | new | S | here |

## 6. Disk-to-disk clone — `jobs::clone`, `stream_to_target`

| ID | Improvement | Why / grounding | Src | Effort | Test |
|---|---|---|---|---|---|
| K1c | **Read the source only once**: hash each written block (e.g. BLAKE3 per 1 MiB) during the write pass, then read back the target and compare hashes instead of reading the source again. | `jobs.rs:549-555` replays the whole source for the read-back, so a clone reads the source twice. Cuts clone time by about a third. Works because clone writes in disk order; also fits `.mrimg` direct restore if its write order is sequential (check). `.cimg` restore needs RB1 instead. | new | M | here |
| K2c | **Overlap source reads and target writes** (two threads, double buffer). | `stream_to_target` is a single read-then-write loop (`jobs.rs:518`). | new | S | here |
| K3c | Shrink for clone: see S1. | | | | |

## 7. Read-back verification — `CompareSink`, `RemapSink::readback`

| ID | Improvement | Why / grounding | Src | Effort | Test |
|---|---|---|---|---|---|
| RB1 | **`.cimg` read-back without a second decode**: read only each pack's head + chunk table (seek past the payload), BLAKE3-hash the target bytes at every placement of each chunk (through the layout remap) and compare with the table hash; layout overrides keep the byte compare. Same mechanism as D1. (Per-granule hashes recorded while writing do not work here: restore writes in pack order, so a granule is filled piecemeal by many packs. That simpler method fits clone only, see K1c.) | HANDOVER 4l: "Cost: a second decode + full read". Removes the decompress and most image reads of the second pass; the target is still read in full. | new | M | here |
| RB2 | **Skip granules that delta write already found equal**: they were just read from the target and compared byte for byte. | After a delta re-sync (1 MiB written of 2.4 GiB) the read-back still reads all 2.4 GiB. | new | S | here |
| RB3 | **Read-back for Browse / export-vhdx** too. | HANDOVER 4l: "export-vhdx (browse) does no read-back". | open | S | here |

## 8. Delta write — `imgcore::DeltaDevice`

| ID | Improvement | Why / grounding | Src | Effort | Test |
|---|---|---|---|---|---|
| D1 | **Phase 2: skip reading/decoding packs whose chunks are all already on the target** (hash target bytes at each placement, seek past the payload). | Designed in `06` item 5, not built. Most useful when the image is on a NAS and the verify step is skipped. | open | M | here |
| D2 | **Decide the auto-off per partition**, not for the whole disk: the 1 GiB / >50 % switch (`DeltaDevice::stopped`) is global today, so a reformatted partition early on the disk (e.g. a different ESP or Recovery) turns delta off for C: as well. Reset the counters at each partition boundary of the plan. | HANDOVER 4y follow-up a2be1bd. | new | S | here |
| D3 | **Delta-driven resume** (R2) and **read-back of written granules only** (RB2) both build on delta. Plus a test task: run the `.mrimg` delta path once (compiled, never run, HANDOVER 4y). | | open | S | here (needs an .mrimg sample) |

## 9. Browse an image / export-vhdx

| ID | Improvement | Why / grounding | Src | Effort | Test |
|---|---|---|---|---|---|
| W1 | **Reuse the browse VHDX** for the same image uuid (keep it in a cache folder, re-attach read-only) so a second browse is instant; "Close" offers delete. | Every browse restores all data again (HANDOVER 4f). | new | S | here |
| W2 | **"Boot this image in a VM"**: export to VHDX, then create a Hyper-V VM (Gen1 or Gen2 picked by `boot_mode()`, Secure Boot template for Gen2) and start it. Proves a backup actually boots; like Macrium's viBoot. | Hyper-V tooling and the VM recipes from 4v/4w already exist. Desktop only, needs Hyper-V. | new | M | here |
| W3 | RB3 (read-back for export). | | | | |

## 10. Macrium `.mrimg` import / direct restore — `imgcore::mrimg`

| ID | Improvement | Why / grounding | Src | Effort | Test |
|---|---|---|---|---|---|
| M1 | **Differential/incremental chains** (read the parent full + diffs). Macrium Free makes differentials, so the owner's sets may include them. | Refused today (`mrimg.rs:5`). Reading is allowed by DESIGN 10; needs new black-box samples. | new | L | here (samples made with Reflect) |
| M2 | **Split image sets** (`-00-00`, `-01-00`, ...). | Refused today; common when Macrium writes to FAT32 or uses a split size. | new | M | here |
| M3 | **Parallel block decode** (MD5 + LZ per block on N threads). | `mrimg.rs:515` decodes blocks one at a time on demand. | new | M | here |
| M4 | Shrink for direct `.mrimg` restore: see S1. | | | | |

## 11. BitLocker

| ID | Improvement | Why / grounding | Src | Effort | Test |
|---|---|---|---|---|---|
| L1 | **Unlock in WinPE with the recovery key** (WinPE-SecureStartup optional component + `manage-bde -unlock`), so a BitLocker PC can be backed up from the rescue stick. | HANDOVER 4b option 3, open. Windows 11 turns on device encryption by default on many laptops; today those can only be backed up from the running Windows. | open | M | here (VM with BitLocker VHDX) |
| L2 | **After restoring a decrypted volume, say exactly how to re-encrypt** (and whether this PC has a TPM) in the result box and log. | Today: a generic warning (`analyze.rs:411`). | new | S | here |

## 12. Apply a Windows image (.wim/.esd)

| ID | Improvement | Why / grounding | Src | Effort | Test |
|---|---|---|---|---|---|
| A1 | **BIOS/MBR layout option** (active NTFS system partition, `bcdboot /f BIOS`, reuse the 4v code). | HANDOVER 4c "NOT yet: BIOS/MBR layout". | open | S | here (Gen1 VM) |
| A2 | **Recovery (WinRE) partition**: copy `Winre.wim` from the applied image to a Recovery partition and register it offline (`reagentc /setreimage ... /target`). | HANDOVER 4c; matches Windows Setup's layout. | open | M | here |
| A3 | **"Add drivers" checkbox** reusing `redeploy::prepare_for_hardware` on the applied disk. | HANDOVER 4c "driver injection" open; the code already exists for "New hardware". | open | S | here |
| A4 | **`.swm` split WIMs** (`/SWMFile`). | Refused today (DESIGN 5). | open | S | here |

## 13. Boot repair — `jobs::boot_repair`, 4j/4v

| ID | Improvement | Why / grounding | Src | Effort | Test |
|---|---|---|---|---|---|
| P1 | **Re-register WinRE offline after a Recovery move on MBR** (`reagentc /setreimage /target`) as part of repair, and after `--grow`/shrink on MBR. | Known break: "MBR WinRE BCD entry breaks when Recovery moves" (HANDOVER 4x). | open | S | here (Gen1 VM) |
| P2 | **Check boot files after repair/restore**: Authenticode signer of `bootmgfw.efi` / `bootx64.efi` (WinVerifyTrust) and, in UEFI WinPE, compare with the firmware `db`/`dbx` (GetFirmwareEnvironmentVariable). Warn, never block. | DESIGN 6.3 and 6.4; nothing in the code reads signatures or firmware variables. Same check serves the boot-compat feature (H1). | DESIGN | M | here (Gen2 VM) + owner |
| P3 | **Create a missing ESP** on GPT (shrink Windows by 260 MiB, format, bcdboot), for disks cloned without one. | Repair refuses today when no ESP is found. | new | M | here |

## 14. New hardware (ReDeploy-like) — `wincore::redeploy`

| ID | Improvement | Why / grounding | Src | Effort | Test |
|---|---|---|---|---|---|
| N1 | **Rescue the target PC's own drivers before overwriting it**: in WinPE, before the restore, copy storage/network driver packages from the Windows already on the target disk (its DriverStore) to the stick, then inject them after the restore. | The old Windows on that PC is the best source of its RST/VMD/NVMe drivers; today the user must find them manually. | new | M | here (VHDX with an older Windows) + owner |
| N2 | **Offer "New hardware" straight from the restore result** when the boot check warns (one click, same disk). | HANDOVER 4n "hook into restore as an option" open; 4u already detects the case. | open | S | here |
| N3 | **Disable Fast Startup** (HiberbootEnabled=0) in the restored Windows when the hardware changed, so the first boot is a full boot. | Cheap insurance next to the existing hiberfil handling; same offline hive code. | new | S | here |

## 15. Boot compatibility checks — `redeploy::boot_check`, `pe::firmware_mode`

| ID | Improvement | Why / grounding | Src | Effort | Test |
|---|---|---|---|---|---|
| H1 | **Secure Boot signer check before restore** (image boot manager signer from META B2 vs the PC's `db`/`dbx`). | DESIGN 6.4 / 06 "Secure Boot signer check still open". | DESIGN | M | here (Gen2 VM) + owner |
| H2 | **Windows-build vs hardware warning** (e.g. Win11 image on a PC without TPM 2.0), using B2's build field + TPM presence. | DESIGN 5 "Pre-restore warning if the image's Windows build may not run on the target hardware". | DESIGN | S | here |
| H3 | **Show the checks on the desktop too** for virtual targets (today WinPE only), so they get regular testing. | HANDOVER 4u: "WinPE-only display paths are untested". | new | S | here |

## 16. Rescue ISO builder — `wincore::rescue`

| ID | Improvement | Why / grounding | Src | Effort | Test |
|---|---|---|---|---|---|
| I1 | **Build from this PC's WinRE when the ADK is missing** (`reagentc /info` -> `Winre.wim`). | DESIGN 9 decided "multiple sources incl. local WinRE"; today build refuses without the ADK (HANDOVER 4m) and the owner's test PC may not have it. Macrium builds from WinRE. | DESIGN | M | here + owner boot |
| I2 | **WinPE settings**: scratch space 512 MiB (`dism /Set-ScratchSpace`), keyboard layout and locale from the build PC (`/Set-InputLocale`), plus a layout picker in the rescue GUI (`wpeutil SetKeyboardLayout`). | No scratch/locale settings in `rescue.rs`; default WinPE scratch is small, and passwords for network shares are typed with the US layout on a non-US keyboard. | new | S | here (VM) |
| I3 | **Optional components**: WinPE-SecureStartup (for L1) and WinPE-WMI if needed. | None added today. | new | S | here |
| I4 | **Boot-menu entry on the local disk** ("Image Rescue" in the Windows boot menu, ramdisk boot of the rescue `boot.wim`). | 06 matrix: "missing"; Macrium has it. | open | M | here (VM) |

## 17. Rescue USB writer — `wincore::usb`

| ID | Improvement | Why / grounding | Src | Effort | Test |
|---|---|---|---|---|---|
| U1 | **"Update rescue files" mode that keeps the Images partition**: on an existing Image Rescue stick, replace only the boot partition's files (no repartition, no format of Images). | Rewriting a stick today repartitions it and formats Images (`usb.rs:594`), so the backups on it are lost. | new | S | here |
| U2 | **"Save this PC's drivers to the stick"** (harvest into the stick's `drivers\` folder) without rebuilding. | Lets one stick collect drivers from every PC the owner restores onto; "New hardware" already reads that folder. | new | S | here |

## 18. Driver harvest — `wincore::harvest`

| ID | Improvement | Why / grounding | Src | Effort | Test |
|---|---|---|---|---|---|
| DH1 | **Also take storage drivers that are in the DriverStore but not present** (RST/VMD/RAID packages, size-capped), as an option. | Today only present devices count; a stick built on one PC then lacks drivers for the next. | new | S | here |
| DH2 | **Show what was added and skipped** in the build summary and as `drivers.txt` on the media. | Today visible only via `cimg controllers` / DISM output. | new | S | here |
| DH3 | U2 and N1 above extend harvest to sticks and target disks. | | | | |

## 19. Network folders — `wincore::net`

| ID | Improvement | Why / grounding | Src | Effort | Test |
|---|---|---|---|---|---|
| NF1 | **Network status and static IP in WinPE**: show adapters + IP; set a static address via `netsh` when there is no DHCP. | `net.rs` has no IP configuration; hints only list error codes. | new | S | here (VM, internal switch) |
| NF2 | **Remember the last share** (UNC + user, never the password) on the stick / in `%APPDATA%`, prefilled in the dialog. | Retyping UNC paths in WinPE every time. | new | S | here |
| NF3 | **Survive a short network drop during backup/restore** (retry the read/write a few times before failing; for restore together with R2). | A Wi-Fi/SMB hiccup kills hours of work today. | new | M | here |

## 20. GUI and workflow — `crates/gui`

| ID | Improvement | Why / grounding | Src | Effort | Test |
|---|---|---|---|---|---|
| G1 | **Image list instead of a file dialog**: scan all drives (and mapped shares) for `.cimg`/`.mrimg`, show date, source disk, size, Windows info (B2), last verify (V2). | DESIGN 4: "The restore tool discovers image drives itself"; today restore uses a file dialog only (`gui/main.rs:341`). | DESIGN | M | here |
| G2 | **"When done: shut down / restart"** option for long backups and restores. | Backups at max preset take hours. | new | S | here |
| G3 | **Richer target summary**: for each current partition show file system, label, used space and "holds Windows <build>, PC name <X>" (offline hive read). | `target_summary` (`jobs.rs:889`) lists offset/size/name only. The main protection against picking the wrong disk. | new | S | here |
| G4 | **Taskbar progress** (ITaskbarList3) on the desktop. | Minor comfort. | new | S | here |

---

## Owner decisions (gated by DESIGN 7, not counted above)

- Incremental/differential `.cimg` chains (needs a FORMAT version bump).
- Scheduling + retention.
- Partition selection (image or restore single partitions; would also make browse of one partition faster).
- Recovery records (parity data inside the `.cimg` so a bad sector on the backup drive can be repaired): new record kind, minor format change.
- Encryption of images.
- Instant browse without copying: serve the image to Windows' built-in iSCSI initiator over 127.0.0.1 from a user-mode target in our exe (random reads via an LRU cache of decoded packs). No driver and no free space needed, but DESIGN 7 settled browsing as "restore into a read-only VHDX". Verify initiator availability (desktop, WinPE) first. Effort L.

## Recommended first batch (ranked by value for "back up PCs, restore onto other machines")

1. **B1 + B2 + B4**: destination checks, Windows facts in META, backup log. Small, closes DESIGN gaps, and B2 unlocks G1/H1/H2.
2. **R1 + RB1 + RB2** (+ K1c/K2c for clone): restore/clone speed. Read-back currently doubles the time of every restore; this is the biggest everyday time saving.
3. **R2 + NF3**: resume after interruption / survive network drops. Protects multi-hour jobs on USB and SMB.
4. **N1 + N2 + U2**: driver rescue from the target's old Windows and one-click "New hardware". Directly serves restoring onto other machines.
5. **G1 + G3**: image list and a richer target summary: fewer wrong-file and wrong-disk mistakes in WinPE.

Next tier: S1 (shrink for clone), I1 (WinRE source without ADK), L1 (BitLocker unlock in WinPE), U1 (update stick keeping Images), P1/P2.

## Status of the first batch (applied 2026-12-13)

| ID | Done as | Tested here |
|----|---------|-------------|
| B1 | `jobs::check_backup`: FAT32 / missing folder refused, free < used/2 warned, image on the source disk warned; GUI confirm shows used/free | refusal, both warnings, disk-full failure on VHDXs |
| B2 | META `boot_mode` + `windows[]` (product, version, build, edition, computer) via `wincore::regf` + `wininfo`; `cimg plan` prints it | live NVMe (read-only), VHDX backup |
| B4 | `<image>.backup.log` | VHDX backup |
| R1 | pipelined `Image::restore` (reader thread, <= 4 decode workers, ordered writes) | unit test incl. damage and sink errors, VHDX restores |
| RB1, RB2, K1c | `HashLog` + `verify_written`; delta-equal ranges skipped; clone reads the source once | unit tests (flipped byte, overlap, delta skip, masked remap == plain); VHDX restore, delta restore (re-read 1.3 MiB of 867 MiB), grow, clone; chkdsk clean |
| K2c | not done (optional) | |
| R2 | STARTED/FINISHED lines in the restore log; unfinished -> delta forced, summary line | killed mid-write on a VHDX; rerun skipped 1.1 GiB, read-back OK |
| NF3 | `imgcore::retry::RetryFile` for image write/read and Macrium sources | unit tests; verify over a mapped share survived unmap + re-map (os error 59, retried, passed) |
| N1 | `savedrivers` before restore / .mrimg restore / clone in WinPE | offline DriverStore on a VHDX (vendor package saved, Microsoft's skipped); WinPE path: owner (`BATCH1-TEST.md` C) |
| N2 | restore/clone result with boot warnings offers New hardware | owner (needs WinPE + other hardware, F) |
| U2 | GUI "Save drivers to stick", `cimg save-drivers` | CLI and GUI onto a fake stick (VHDX with the marker) |
| G1 | image list dialog (verify, restore, browse) | GUI on the desktop |
| G3 | per-partition letter / FS / label / used / Windows in the target summary; image date + Windows | dry runs |

## Status of the next tier (applied 2026-12-13)

| ID | Done as | Tested here |
|----|---------|-------------|
| U1 | `usb::prepare_usb_update` / `--update` / GUI checkbox (auto-ticked on an Image Rescue stick): file-level replace of the boot partition, `drivers\` and the marker kept, Images untouched, bootsect again | VHDX stick: CLI (ISO) and GUI (ADK build); image and drivers kept, 195/195 files identical to the ISO, chkdsk clean, Gen2 Secure Boot VM boots it |
| S1 | `shrink::ShrinkSource` (image, `.mrimg`, disk); clone fills the temp VHDX by a normal clone (VSS on a desktop); GUI "Shrink and clone...", CLI `clone --shrink`, `restore-disk x.mrimg --shrink`; MBR sources refused for clone-shrink (disk-signature twin) | GPT 8 -> 4 GB clone by CLI and GUI: same disk GUID, 22/22 files identical, chkdsk 0, Recovery moved left; MBR refusal. `.mrimg` path untested (no sample) |
| P1 | `wincore::bootfix`: after any write that moves MBR partitions, BCD device elements (incl. WinRE ramdisk), MountedDevices and ReAgent.xml get the new offsets (RegLoadAppKey + backup/restore rights, no bcdedit); `LayoutPlan.mbr_moves` | Gen1 VM, MBR fixture with a WinRE ramdisk default entry: grow-restore by the old build stops at a text screen, by this build boots WinRE; MBR shrink-restore 3 -> 2.5 GB boots WinRE; unit tests on a real bcdedit blob |
| P2 | `wincore::secboot`: DER walk of the PE signature, Authenticode SHA-256 (checked against the signed digest), firmware db/dbx; warning lines after restore/clone (WinPE) and Repair boot (WinPE); `cimg secboot-check <file>... / --disk N` | this PC's db/dbx (PCA 2011 + UEFI CA 2023, 484 hashes): both Windows boot managers OK, unsigned file flagged, ESP of a VHDX without a letter; unit tests for not-in-db / revoked |
| L1 | `wincore::bitlocker` (key check, unlock via manage-bde, key masked, never logged); planner reads an unlocked BitLocker volume live when there is no snapshot; GUI asks for the key in "Back up disk..." (masked); `cimg bitlocker-unlock` (stdin) | BitLocker scratch VHDX: wrong key refused, right key (CLI, GUI), backup `--no-vss` -> restore: plain NTFS, 20/20 files identical, chkdsk 0, key not in image or logs. Unlock inside WinPE: owner (`BATCH2-TEST.md` F) |
| I3 | WinPE-WMI + WinPE-SecureStartup (+ en-us) added in `build_media` (not fatal if missing) | test ISO: 4 packages, manage-bde.exe in the image |
| I1 | `rescue::winre_wim` (`reagentc /info`, read only) + backup-semantics copy; boot files from `%SystemRoot%\Boot`; WinRE's winpeshl.ini replaced; USB only; automatic without the ADK, `usb-write --build --winre`; test hook `IMAGERESCUE_TEST_NO_ADK` | CLI build (62 s, BIOS code from WinRE's bootsect) boots in Gen2 Secure Boot and Gen1 VMs; GUI (hook) item + update; WinRE still Enabled, recovery partition without a letter |

Owner steps: `docs/BATCH2-TEST.md` (in the kit).
