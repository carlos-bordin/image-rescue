# Macrium Reflect vs Image Rescue: feature-by-feature, and how to be better

Written 2026-12-21 against commit `4e3ef68`. The uncommitted GUI disk-map work (`theme.rs`, `diskview.rs`) is not assessed.
Extends `docs/research/06-macrium-comparison.md` and `07-feature-improvements.md`; IDs such as B3 or C1 refer to `07`.

**How to read it**

- "Macrium" means Reflect X (v10) unless marked `v8`. Facts come from Macrium's own knowledge base, its v8 user guide and its published `.mrimgx` spec (section 24). Nothing was measured by running Macrium for this document.
- "We" was checked by reading our code, unless marked *(docs)*. No build or test was run.
- Verdict: **Ahead**, **Even**, **Behind**, **Missing**.
- **[gate]** = out of scope in DESIGN 7 today, so it needs an owner decision first.
- Effort: S, M, L (relative size only).
- **Dropped by the owner on 2026-12-21:** incremental/differential images, scheduling (with its retention rules), and restoring single partitions. They stay listed as differences, but are not planned.

---

## 1. Summary

**Where we already win. Do not regress these.**

| Strength | Macrium |
|---|---|
| Verify runs after every backup, uncached, BLAKE3 per chunk plus a whole-file hash | Verify is optional, MD5 per block |
| The target disk is read back and compared after restore and clone | No such option in its restore/clone settings |
| Delta write works on any filesystem (compares 64 KiB blocks) | Rapid Delta is NTFS only |
| Dedup plus zstd: 13.52 GB (max) or 16.16 GB (fast) on the owner's disk *(docs)* | 20.86 GB at High on the same disk (v8) *(docs)* |
| An interrupted restore can be resumed | Resumable *imaging* only; no resumable restore found in the docs |
| Boot-mode, storage-driver and Secure Boot db/dbx checks around a restore | Certificate choice when building media; no equivalent restore check found |
| Target's old drivers are saved before it is overwritten | Not found |
| One static `.exe`, no service or kernel driver | Installer, service, filter drivers |
| Reads and writes `.mrimg`, applies `.wim`/`.esd` | Own formats |

**Biggest gaps**

1. Safety defects in our own code (section 2).
2. No image encryption (approved 2026-12-21, not built).
3. Only one partition can be resized during a restore, and MBR cannot be converted to GPT.
4. Browsing needs a full restore into a VHDX; Macrium mounts instantly.
5. No restore started from the running Windows, and no boot-menu rescue entry.
6. exFAT, ReFS, FAT32 and ext volumes are stored whole.

Dropped, so not counted: incrementals, scheduling, single-partition restore.

---

## 2. Fix first: defects found in our code

These matter more than any new feature.

| # | Problem | Consequence | Fix | Effort |
|---|---|---|---|---|
| F1 | A backup over an existing file truncates it at the start (`RetryFile::create`), and a failure or cancel deletes it (`jobs.rs:340`, `:420`). The GUI only asks "overwrite?". | **The previous good image is lost before the new one exists.** | Write `<name>.partial`, verify it, flush, then rename over the old file. Delete only the `.partial` on failure. Check free space for old + new together. | S |
| F2 | One unreadable source sector aborts the backup (`RawDisk::read_at` returns the error). | Failing disks, the ones that most need imaging, cannot be imaged. | See 3.4. | M |
| F3 | VSS writers' status is never read, and `BackupComplete` is never called (`vss.rs`). | A failed SQL/registry writer goes unnoticed; the snapshot may be only crash-consistent. | B3: `GatherWriterStatus` after the snapshot, list failed writers in log and META; call `BackupComplete`. | S |
| F4 | DESIGN 3 says dynamic disks, RAID and Storage Spaces are "detected and refused", but `plan_disk` has no such check. | Members are stored raw and live, without a snapshot, and may not restore into a working volume. | Detect LDM and Storage Spaces partition types. Refuse with a clear reason, or allow an explicit raw copy. | S |
| F5 | The partition table is not deliberately written last. | An interrupted restore can leave a disk that looks valid but is not. | Write the first MiB and the GPT/MBR last, after the data flush. Until then leave an "unfinished restore" marker that the GUI recognizes. | M |
| F6 | Compression workers = logical CPUs, whatever the RAM (C3). | About 1.9 GiB peak with 6 threads at L17; more cores can exhaust WinPE, which has no pagefile. | Cap workers by about half of free RAM; lower the count, not the preset. | S |
| F7 | `verify()` takes no cancel flag. | A long verify can only be stopped by killing the program. | Pass the cancel flag like the other jobs. | S |
| F8 | The GUI "Fast" preset calls `Compression::fast()` (level 1, 1 MiB window), whose comment says "for tests and tiny inputs". `research/04` chose level 3. | "Fast" gives larger images than designed. | Benchmark L1 and L3 on real data, choose one, and make code and docs agree. | S |
| F9 | Clone writes no log file. | Nothing to inspect when a clone does not boot. | Same `Log` as restore, saved beside the exe or on the stick. | S |

Acceptance for F1: kill the process, cancel, fill the disk and unplug the share at 50 %. The old image must still verify each time.

---

## 3. Backup: source side

### 3.1 What can be selected

| | Macrium | We | How to be better |
|---|---|---|---|
| Whole disk | Yes | Yes. **Even** | |
| Selected partitions, several disks in one image | Yes | Whole single disk only | Not planned: single-partition restore is dropped, so a whole-disk image stays the only kind. |
| USB flash drives | Yes (v8+), live read | Disk list has no removable-media path of its own; untested | Test it and state that it is a live read. |
| File and folder backup | Yes (`.mrbakx`) | **Missing [gate]** | Low priority: our dedup already makes full images cheap. |
| Forensic (every sector) copy | Yes | **Missing** | Add "all sectors" for data recovery. Dedup and zero-run skipping keep it small, which Macrium's per-block codec cannot match on repeated data. S |

### 3.2 Snapshot (VSS)

Details and tasks: `snapshots-and-used-space-research.md`.

| | Macrium | We | How to be better |
|---|---|---|---|
| Consistent live image | VSS for supported volumes | VSS for NTFS and unlocked BitLocker; the rest is read live. **Behind** | Ask VSS per volume (`IsVolumeSupported`) instead of keying on NTFS, so ReFS is covered too. |
| Writer failure | Optional automatic retry without writers; writers can be excluded | Error only. **Behind** | Retry without writers, but *say so* in the result, log and META ("crash-consistent"). Name the writer and its owning service. |
| VSS diagnostics | Separate VSS log | Notes in the backup log | Preflight: stopped services, shadow storage limit, existing snapshots, free space. Report the cause, not an HRESULT. |
| Snapshot lost mid-job | Resumable images keep persistent snapshots | Job fails | Detect it and name the cause (usually the diff area filled up). Offer a larger area or one on another volume. |
| Filesystem check first | Optional, FAT32 and NTFS | **Missing** | Cheap version by default: volume dirty bit, `$Bitmap` against the `$MFT` data runs. Record "source was dirty" in META, so nobody later blames the image. M |

### 3.3 Used blocks per filesystem

Details and tasks: `snapshots-and-used-space-research.md`.

| Filesystem | Macrium | We | How to be better |
|---|---|---|---|
| NTFS | Used clusters | Used clusters through the snapshot. **Even** | Also handle NTFS volumes without a mount point; they are stored whole today. |
| FAT32 / exFAT | Used clusters | Whole partition (the 512 MiB ESP in the owner's log). **Behind** | B5: read the FAT or the exFAT bitmap. S for FAT32, M for exFAT. |
| ReFS | Used clusters (v8: server editions) | Whole partition. **Behind** | `FSCTL_GET_VOLUME_BITMAP` is the candidate, but not confirmed on ReFS. Keep storing it whole until test T5 passes. S |
| ext2/3/4 | Used blocks | Whole partition. **Behind** | Read superblock and group bitmaps. Useful here: this project already meets dual-boot disks. Check the journal state; fall back to whole when unsure. M |
| Btrfs, XFS, LUKS, unknown | Every sector | Every sector. **Even** | Detect LUKS and say "encrypted, will not compress". |

Rule for all of these: if a bitmap fails its sanity check, store the partition whole. Never guess.

### 3.4 Unreadable sectors

- **Macrium:** the image fails by default; "ignore bad sectors" continues, optionally logging each cluster.
- **We:** fail, with no option. **Behind**
- **Better:** read all healthy areas first and return to the bad ones last, never splitting blocks on the spot. List the lost ranges by file name, check disk health first, and never report a plain success. Design and tests: `failing-disks-research.md`.

### 3.5 Exclusions

- **Macrium:** pagefile and hiberfil always. X adds presets (Downloads, Temp, browser cache, SoftwareDistribution, Recycle Bin) and wildcards, by deleting files from the snapshot with its own VSS writer. If it retries without writers, the exclusions are silently not applied to the image.
- **We:** pagefile, swapfile, hiberfil and VSS storage. No user exclusions. **Behind**
- **Better:** resolve the files' clusters from the snapshot's MFT and leave those clusters out. No writer, no service, nothing deleted. Preview the space saved per preset, and list the exclusions in META and in the restore dialog. The hard part is a consistent result: excluded files must be removed from the MFT copy or read as zeros; zeros are the simple first version and must be labelled. M

---

## 4. Image format and compression

| | Macrium | We | How to be better |
|---|---|---|---|
| Codec | v8: own LZ. X: the public reader uses zstd | zstd, 4 presets. **Ahead** | |
| Dedup | None described; blocks are compressed one by one | Content-defined chunks, 32/128/512 KiB. **Ahead** | |
| Random access | Small independent blocks, so mounting is cheap | 64 MiB solid packs: good ratio, costly random reads. **Behind** | Use 4 MiB packs: **no format change needed**, but only together with grouping similar chunks: alone they cost up to 17 % (`speed-and-compression-research.md`, P4). M |
| Incompressible data | Compression can be set to none | Compressed at the full level anyway | C2: probe each chunk and send already-compressed data to separate, stored packs. M |
| File splitting | Fixed size, or automatic for FAT32/DVD | FAT32 refused. **Missing** | Split sets with a set ID and a hash per part, and report exactly which part is missing or damaged. M, format change |
| File names | ID prefix plus variables such as `{PCNAME}`, `{ISODATE}` | User types a name | Default `PCNAME_disk0_2026-12-21_1430.cimg`, which also makes F1 rarer. S |
| Comment | Yes, editable later | META allows it; no UI | A field in the backup dialog; edits go to a sidecar so the hashed image never changes. S |
| Openness | X format documented, MIT reader | `FORMAT.md` | Publish a tiny standalone extractor (`cimg` -> raw/VHDX), so images outlive the program. S |

---

## 5. Backup speed

Details, measurements and tasks: `speed-and-compression-research.md`.

Published X times, SATA SSD to NVMe, 500 GB: Medium 11:59 (v8 25:24), High 21:16 (v8 34:33). Our reference points *(docs)*: 61.57 GiB in 5 min (fast) and 16 min (max). Different data and hardware, so these are **not** comparable.

| | Macrium | We | How to be better |
|---|---|---|---|
| Pipeline | Multithreaded in X | Compression is parallel; one thread reads, chunks and hashes | C1: read-ahead thread with 2-4 buffers, then hash chunks in the worker pool. M |
| Our `.mrimg` writer | n/a | Reads a batch, compresses it, then writes it, in strict turns (`mrimg_write.rs`). The owner's job took 44:22 for 95 GiB | Overlap the three stages. S |
| Destination writes | Tests cached against direct I/O once per drive, keeps the faster | One method | Measure during the first GiB and switch live. No setup dialog, and it adapts to a fragmented or busy disk. S |
| Load control | Process priority, write rate limit | **Missing** | "Run in background": low CPU *and* low I/O priority (`PROCESS_MODE_BACKGROUND_BEGIN`), plus an optional MB/s cap for networks. S |
| Preset choice | None / Medium / High | fast / balanced / max / ultra | "Auto": measure source, CPU and destination early, then use the highest level that does not slow the job. A slow USB disk gets strong compression for free. M |

Build one repeatable benchmark first (same VHDX, same destination, cold cache, three runs), and compare Macrium only in a VM as DESIGN 10 requires.

---

## 6. Integrity, verify and repair

| | Macrium | We | How to be better |
|---|---|---|---|
| Hash | MD5 | BLAKE3 per chunk plus whole file. **Ahead** | |
| Verify after backup | Optional | Always, bypassing the OS cache. **Ahead** | V1: decode in parallel. M |
| Verify a folder / set | `mrverify` with wildcards, recursion, log, exit code | One image at a time. **Behind** | `cimg verify <folder> --recursive --json`, plus "Verify all" in the image list. S |
| Verify history | Logs | Not recorded | V2: save date, hash and result; show "last verified" in the list and flag old ones. S |
| Repair a damaged image | Replaces a bad block from the live filesystem if the original data is still there | `salvage` only reports. **Behind** | (a) Same idea: look up lost chunks by BLAKE3 hash on the source disk **or in any other image**. (b) V3: write a new image with only the lost chunks zeroed, listing affected files. (c) Parity records (for example 2 %), which repair damage with no source at all (approved 2026-12-21, on by default). M / M / L |
| Prove it boots | viBoot (17.1) | **Missing** | An automatic boot test: see 17.1 |

Macrium's 10.0.8750 release reportedly fixed possible corruption of *uncompressed* backups made by 8731 (seen only in search results). Optional verification would have left that undiscovered: keep ours mandatory.

---

## 7. Interruptions and resume

| | Macrium | We | How to be better |
|---|---|---|---|
| Network or USB drop during backup | Retries for 0-60 min | Retries about 2 min in total. **Behind** | Configurable, with "Retry now" and the reason on screen. S |
| Resume after reboot or crash | X: checkpoints every 1-30 min plus a persistent snapshot (NTFS; other filesystems restart); `.mrimgx` only | **Missing.** CHECKPOINT is reserved in FORMAT but unused | See below. L |
| Resume a restore | Not found | Yes, by log + delta. **Ahead** | Skip packs whose data is already on the target (D1). M |

Resuming a backup without a persistent snapshot: write a checkpoint after each N packs. On restart, take a *new* snapshot and re-read the source; chunks already in the partial file dedup against it, so only new data is compressed and written. This costs a re-read but works for every filesystem, survives a lost snapshot, and always yields one consistent point in time.

---

## 8. Destinations and network

| | Macrium | We | How to be better |
|---|---|---|---|
| Local, USB, SMB | Yes | Yes. **Even** | |
| Drive identity | Drive letter or volume GUID; alternative locations for rotation | Path only | Remember the volume GUID and offer "any of these backup disks". S |
| Credentials | Saved network share settings | Asked in the dialog | Use Windows Credential Manager; never store our own copy. S |
| Low space | Can purge old sets first | Warns below half of used size | Estimate from the last image of the same disk, and recheck during the job so the warning comes early. S |
| Second copy | Folder synchronization | **Missing** | "Copy to a second place, then verify the copy" after a backup: the simplest 3-2-1. M |
| Cloud | Azure file shares through SMB (v8 guide) | Anything Windows can mount | Leave out. |

---

## 9. Incremental, differential, synthetic full: DROPPED

Macrium has full, differential and incremental images, found by comparing MFTs or through a kernel driver (CBT). We make full images only, and that is now a decision: every image stands alone, so there is no chain to break or manage.

## 10. Scheduling and retention: DROPPED

Macrium has schedules, templates and retention rules. We do not plan them. Two small ideas survive without a scheduler:

- One readable JSON file per saved job, with no passwords in it, for repeating a manual backup. S
- "Last backup of this PC: 40 days ago" when the program opens, from the image list. S

---

## 11. Protecting the images

- **Macrium:** Image Guardian, a filter driver that lets only Macrium-signed processes modify backup files on local volumes. On shares it works only if installed on the machine that hosts them.
- **We:** **Missing**. A driver conflicts with "one portable exe".
- **Better without a driver:** (a) backup disk kept offline: bring it online for the job, take it offline afterwards; (b) optional ACL so only an elevated administrator can change images; (c) document immutable NAS snapshots, which also stop an attacker with admin rights, unlike a local driver; (d) alarm when an image's stored hash or size changed. S-M

## 12. Encryption and passwords (approved 2026-12-21)

Design: `format-v2-research.md`, section 8.

- **Macrium:** AES-128/192/256 in CBC mode, with PBKDF2-SHA256 (600,000 iterations in the public spec; the help page says 260K). The salt comes from the image ID. The spec describes an HMAC for checking the password and MD5 for data blocks, but no authentication tag on the encrypted blocks.
- **We:** **Missing**. BitLocker volumes are stored decrypted (as in Macrium), so an image of an encrypted laptop is readable by anyone holding the backup disk. The GUI should say this plainly now.
- **Better:** authenticated encryption (XChaCha20-Poly1305 or AES-256-GCM) per pack, Argon2id with a random salt, a random data key wrapped by the password so it can be changed without rewriting the image, and a printable recovery key as a second wrap. Encrypt the index and META too (file names, PC name), leaving only what the image list needs. Bind pack number and image ID as associated data. Use an audited crate. L, format change.
- Until then: recommend BitLocker To Go on the backup disk.

---

## 13. Restore

### 13.1 Layout and sizing

| | Macrium | We | How to be better |
|---|---|---|---|
| Larger disk | Resizes all NTFS/FAT32 partitions proportionally, or exact copy | `--grow`: one NTFS partition. **Behind** | Default: give the space to Windows and keep Recovery at the end. S on top of today's code |
| Smaller disk | Shrinks NTFS/FAT32 | Shrinks one NTFS partition through a temporary VHDX (needs space). **Even** | S2: show "fits disks from 87 GB". Later, relocate clusters while streaming, so no temporary space is needed. L |
| Partition layout | Drag, reorder, move, resize, delete, undo, drive letter, free space before/after, 1 MiB or CHS alignment | Automatic grow/shrink of one partition. **Behind** | No full editor. Show a before/after disk map, and let the user set the size of each NTFS partition. Live validation: "will not boot: ESP missing". M |
| One partition only | Yes, beside existing partitions | No | **Dropped.** Browsing (17.2) covers getting single files back. |
| MBR <-> GPT | Manual: diskpart, drag partitions, then Fix Boot | Refused, explained by the boot-mode check. **Behind** | One checkbox, "convert to UEFI/GPT": new ESP + MSR, move partitions, `bcdboot`. Macrium's documentation needs about ten manual steps. M |
| Sector size 512 <-> 4K | Not checked | Refused. | Keep refusing with an explanation. NTFS depends on it. |

### 13.2 Speed and correctness

| | Macrium | We | How to be better |
|---|---|---|---|
| Multithreaded restore | X: yes | `.cimg`: pipelined, up to 4 decode workers. `.mrimg`: one block at a time on one thread (33:49 for the owner's 61 GiB) | M3: decode `.mrimg` blocks in parallel. Let the `.cimg` worker count follow RAM instead of a fixed 4. M |
| Delta | NTFS only, not when shrinking; compares filesystem structures, so it reads little | Any filesystem, but reads the whole target. **Ahead** in coverage, **behind** in reading | D2: decide per partition. D1: skip decoding packs already on the target. M |
| Read-back | Not offered | On by default. **Ahead** | After a delta restore, re-read only what was written, plus a sample. |
| TRIM | Yes, including USB SSDs | **Missing** | R3: TRIM unallocated ranges after the restore. Do it *after* read-back and only inside the target partitions. S |
| Verify before restoring | Optional | Optional | If the same file hash passed recently (V2), say so and default to off; otherwise default to on. |
| Disk ID | Always avoids duplicates: a new ID on collision, with BCD updated | Exact copy keeps the ID; Windows then takes one disk offline. **Behind** | Detect the collision before writing. Restore: keep the ID. Clone: offer a new ID and fix BCD and `MountedDevices` with the existing `bootfix`. M |

### 13.3 Restoring from the running Windows

- **Macrium:** restores data disks in Windows. For the system disk it prepares a boot-menu WinPE, reboots, restores unattended and reboots back.
- **We:** physical targets are never allowed from the desktop GUI. **Missing**
- **Better:** "Restart and restore": write a job file (image volume GUID, image hash, target identity: model, serial, size), do every check while still in Windows, boot the rescue WIM once, and re-check the identities there. Any mismatch stops and shows the normal dialog. Restore must never start by itself on a second boot, so the job file is consumed first.
- This changes a safety rule, so it needs an owner decision and tests on the other machine. L

### 13.4 Dynamic disks

Macrium restores volume by volume into dynamic volumes prepared beforehand, or converts them to basic. Microsoft has deprecated dynamic disks. Refuse clearly (F4) and later allow "image a simple dynamic volume as a basic partition".

---

## 14. Clone

| | Macrium | We | How to be better |
|---|---|---|---|
| Disk to disk, live | Yes | Yes, with read-back. **Ahead** | K2c: overlap reads and writes. S |
| Delta clone | NTFS only; can be scheduled | Any filesystem | Offer "update my clone" for a remembered pair of disks. S |
| Smaller target | Yes, GPT and MBR | GPT only; MBR refused | Lift the MBR limit with `bootfix`. M |
| Some partitions, new layout | Yes | No | **Dropped**, with single-partition restore. |
| Afterwards | TRIM, new disk ID, shutdown | None of these | See 13.2 and section 21. Also tell the user: "disconnect one of the disks before the first boot". |

---

## 15. New hardware and boot repair

| | Macrium | We | How to be better |
|---|---|---|---|
| Driver injection | ReDeploy (v8: paid editions): mass storage only; manual INF choice per device | Storage plus the rest of the folder through DISM, boot-start services, `StartOverride`. **Even or better**, not proven on much hardware | Show a table: device, hardware ID, driver found, source, boot-critical. Add "choose INF" for one device. M |
| Where drivers come from | Folders, removable media, Windows' own store | Folder, plus drivers saved from the target's old Windows. **Ahead** | Also search the image's own DriverStore. S |
| Troubleshooting options | No reboot on BSOD, show drivers, boot log, disable CPU driver, HAL, AHCI | AHCI/NVMe automatic | Add "stop on blue screen" and "boot log", with an automatic undo after the first good boot. Skip HAL: obsolete since Windows 8. S |
| Fast Startup | Not mentioned | Hibernation is detected | N3: turn it off for the first boot. S |
| Several Windows installs | User picks | Check that the GUI offers the choice | Show edition, build and PC name for each. |
| Boot repair | Wizard for BIOS and UEFI; the user picks the options | Automatic, both modes. **Even** | Back up the BCD first and show a diagnosis ("BCD points to a missing partition") before changing anything. P3: create a missing ESP. M |
| Recovery environment | Not covered in the pages read | Offsets fixed on MBR | Test WinRE after every layout change and report it. S |

---

## 16. BitLocker

| Case | Macrium | We | How to be better |
|---|---|---|---|
| Unlocked source | Stored decrypted | Same. **Even** | |
| Locked source | Can be stored raw, full size, stays encrypted | Refused. **Behind** | Offer raw as an explicit choice: "large, cannot be browsed or resized". S |
| Restore onto the unlocked original volume | "Live restore" keeps the encryption | Restored decrypted; re-encrypt by hand. **Behind** | Write through the unlocked volume when volume and size match. M-L |
| Restored decrypted | Warning and padlock icon | Warning | L2: say exactly how to turn it back on, and offer a one-click `manage-bde -on` after the first boot. S |
| Rescue media | Unlock, and *automatic* unlock using a key stored on the media | Recovery key typed by the user, masked and never logged. **Safer** | Keep typing as the default: a key on the stick defeats BitLocker. |

---

## 17. Using an image without restoring it

### 17.1 Boot as a VM

- **Macrium:** viBoot creates a Hyper-V or VirtualBox VM directly on the image within moments, using its own driver. Changes go to a differencing disk, which can itself be backed up.
- **We:** **Missing** (`export-vhdx` exists).
- **Better:** make it a *test*, not only a tool. Export to VHDX (later: 17.2), create the VM with no network, wait for the heartbeat, take a screenshot, delete the VM, and record "boot-tested on <date>" next to the verify result. Macrium leaves that check to the person. Choose Gen1/Gen2 from the image's boot mode (W2). M, only on PCs with Hyper-V.

### 17.2 Browse and mount

| | Macrium | We | How to be better |
|---|---|---|---|
| Open in Explorer | Instant mount through a driver; chosen letters; right-click menu; CLI | Restores everything into a read-only VHDX first. **Behind** | See below |
| Writable mount | Yes, changes are discarded | No | A differencing VHDX on top gives the same. S |
| Restricted folders | Option to bypass NTFS permissions | Check behaviour with another PC's image | Copy out with backup privilege instead of changing ACLs. S |
| Find a file | Browse only | Browse only | Search by name inside an image, and "show all versions of this file" across images. Neither product has it. M |

Options for instant browsing, best first:
1. **In-app file browser:** read NTFS directly from the image (we already parse the MFT) and copy files out. No driver, no free space, works in WinPE. M-L
2. **Local iSCSI target** served from our exe to Windows' own initiator: a real drive letter without our own driver (already in `07`). L **[gate]**
3. **W1:** keep the browse VHDX and reuse it. S, a good stopgap.

Options 1 and 2 need fast random reads, so switch to 4 MiB packs first (section 4).

---

## 18. Rescue media

| | Macrium | We | How to be better |
|---|---|---|---|
| Sources | WinRE, WinPE download, custom WIM | ADK WinPE, local WinRE (USB only). | Allow an ISO from WinRE. S |
| Targets | USB (non-destructive), ISO, CD/DVD, Windows boot menu | USB, ISO; update keeps the Images partition | I4: boot-menu entry. Also required for 13.3. M |
| Out-of-date check | Shows status and rebuild triggers; warns when this PC's devices lack drivers | Not shown. **Behind** | At start with a stick inserted: "made for another PC / older version / missing driver X", with one-click update. S |
| Device table | Per device, with overrides | Automatic harvest | Show what was included and what was skipped, and why. S |
| Load a driver in the rescue system | "Unsupported devices" list, load INF or scan a folder | Drivers load from the stick's folder | The same list in our GUI, plus "scan all disks", including the DriverStore of the installed Windows. M |
| Wi-Fi | Yes with WinRE, can copy profiles | **Missing** | WinRE only. Ask before copying Wi-Fi passwords. M |
| Network setup | Can copy the PC's IP/DNS settings; iSCSI; SMBv1 | DHCP | Static IP dialog. Skip SMBv1 (insecure). S |
| Secure Boot | 2011 or 2023 certificate, or best for this PC | Both; reads the PC's db/dbx. **Even or better** | Pick automatically and explain why. Warn if the *target* PC may differ. |
| Keyboard and language | UI languages | English, US layout in WinPE | I2: use the PC's keyboard layout. Matters when typing passwords and recovery keys. S |
| RAM | Not stated | WinPE defaults | I2: 512 MiB scratch space. S |
| Self-test | None described | None | Boot the finished ISO in a VM until our GUI reports ready. M |
| ARM64 | X: yes, with WinRE | x64 only. **Missing** | Rust can target it, but there is no test hardware. Wait for a real need. L |
| PXE | Documented for v8 | **Missing** | Document using our `boot.wim` with an existing PXE server; no code. S |

---

## 19. Macrium interoperability

| | State | Next |
|---|---|---|
| Read `.mrimg` full | Yes: import, restore, shrink | M3: speed |
| Read `.mrimg` incremental/differential, split | Refused | M1, M2. Most useful for people leaving Macrium. M each |
| Encrypted `.mrimg` | Refused | Only with the owner's password and a clean-room description. Low priority |
| Write `.mrimg` | Yes: none, medium, high; checked by MRVerify *(docs)* | Overlapped pipeline (section 5); MBR logical partitions |
| Read `.mrimgx` | **Missing** | **Good opportunity:** layout, JSON schema and encryption are published, and the reference reader is MIT-licensed. DESIGN 10 was written for v8, so confirm that using this spec is fine; keep the licence notice if any code is reused. M |
| Write `.mrimgx` | **Missing** | Only if Reflect X must read our images. Low priority |

Better than Macrium here: convert old sets to `.cimg` in one batch, verify each, and report the space saved. Each restore point becomes its own full image, so convert only the points worth keeping.

## 20. Windows images (WIM/ESD)

Not a Macrium feature in the material read. We apply WIM/ESD on UEFI/GPT. To complete it: BIOS/MBR layout (A1), Recovery partition (A2), "add drivers" (A3), split `.swm` (A4).

---

## 21. Interface, automation and logs

| | Macrium | We | How to be better |
|---|---|---|---|
| Disk view | Graphical map | Being built in the other session | Use the same map to choose, confirm and show results. |
| Existing backups | Tree of sets, search folders, comment, logs | List: date, source, size, Windows. | Add last verified, boot-tested, comment, "open log" and a remembered folder list. S |
| Wrong-disk protection | Disk picker with a warning | Protected disks, typed number, repeated identity check. **Ahead** | Keep. Also show the contents being erased ("Windows 11, PC-NAME, 149 GB used"). |
| When finished | Shut down, hibernate, sleep, restart | **Missing** | G2. Only after verify has passed; stay on if it failed. S |
| Progress | Progress and rates | Progress in window | G4 taskbar progress. Show the current bottleneck (source, CPU or destination). S |
| Command line | XML jobs; validate, wait if busy; exit codes; PowerShell/VBScript generation | Broad CLI | `--json` output, documented exit codes, `--dry-run` on every write, `--wait`. S |
| Sleep during a job | Not checked | GUI prevents it, CLI does not | Same call in the CLI. S |
| Logs | HTML, searchable, purged by age | Text beside the image | Keep text; add a JSON summary and "Save diagnostics" (logs, disk layout, versions, serials masked). S |
| Explorer | Right-click menu | **Missing** | Optional per-user registration, easy to remove, so portability stays. S |
| Themes, languages | Light/dark, several languages | English | Put strings in one table first; Portuguese is a natural second language. M |
| Accessibility | Not assessed | Real Win32 controls | Test with keyboard only, Narrator, high contrast and 200 % scaling. S |

## 22. Trust and distribution

| | Macrium | We | How to be better |
|---|---|---|---|
| Signing | Signed binaries | `make-kit.ps1` records SHA-256 only | Authenticode signature; otherwise SmartScreen warns. Costs money: owner decision. |
| Updates | Built-in updater | Manual kit copy | "Newer kit available" check for the stick; never update by itself. S |
| Price | Subscription (editions and prices not verified) | Free, no activation | Keep every recovery function free and offline. |
| Regression safety | Internal | Unit tests and manual test documents | A nightly VHDX matrix: {GPT, MBR} x {same, larger, smaller} x {NTFS, FAT32, exFAT, ReFS, BitLocker} x {kill at 10/50/90 %}, then file hashes and a VM boot. This protects quality more than any feature. L |

---

## 23. Recommended order

| Step | Work | Why | Gate |
|---|---|---|---|
| 1 | F1, F3, F4, F6, F7, F8, F9 | Data-loss and honesty defects, mostly small | - |
| 2 | F2 bad sectors, F5 table last, automated VHDX matrix | Reliability in the moments that matter | - |
| 3 | FAT32/exFAT/ReFS used blocks, read-ahead (C1), overlapped `.mrimg` writing and parallel decoding (M3), TRIM (R3) | Closes visible speed and size gaps | - |
| 4 | Verify history, batch verify, disk ID handling, "when done", background mode, default names | Daily comfort, small | - |
| 5 | Boot-menu rescue, stick status, keyboard layout, driver loading in WinPE | Makes rescue dependable | - |
| 6 | 4 MiB packs, then in-app file browser; VM boot test | Beats mount and viBoot without a driver | - |
| 7 | MBR to GPT conversion, sizing of several partitions, before/after disk map | Restores onto newer PCs | - |
| 8 | Parity records (on by default), then optional encryption | Needed for backups that leave the house | Approved 2026-12-21; format change |
| 9 | "Restart and restore", `.mrimgx` reading | Completes parity | **Owner** |

Only step 8 (and cheap resume, section 7) changes the format. Design: `format-v2-research.md`. Old images stay readable forever.

**Decisions for the owner**

1. ~~Whether to open encryption.~~ Decided 2026-12-21: yes, optional. (Incrementals, scheduling and single-partition restore: dropped the same day.)
2. Whether "Restart and restore" may ever write a physical disk without someone typing the disk number again.
3. Whether the MIT-licensed `.mrimgx` specification may be used under DESIGN 10.
4. Whether to pay for a code-signing certificate.

**Deliberately not copying:** kernel drivers (CBT, Image Guardian), a resident service, SMBv1, HAL selection, and BitLocker keys stored on the rescue stick. Each costs portability or security and has an alternative above.

---

## 24. Sources and limits

**Macrium**

- Reflect X knowledge base, `https://kbx.macrium.com/macrium-reflect-x/`: new features, image/clone/restore options, backup defaults, advanced settings, verifying, validating, Rapid Delta Restore/Clone, partition management, disk write performance, viBoot, Image Guardian, Changed Block Tracker, BitLocker, ReDeploy, dynamic disks, disk IDs, MBR to GPT, browsing, restoring within Windows, schedules, file naming, rescue media.
- Format, encryption and licence: `https://github.com/macrium/mrimgx_file_layout`
- Reflect v8.0 user guide (PDF, October 2021).

**Not verified**

- The FAQ and release-note pages blocked automated access. Edition limits, prices and the 8731/8750 corruption note come from search results only.
- "Not found" means not in the pages read. It does not prove that Macrium lacks the feature.
- Macrium's speeds are its own published figures; ours come from project documents and the owner's logs.
- Efforts are estimates from reading the code. Proposed designs are untested.
