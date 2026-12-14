# 06 - Image Rescue vs Macrium Reflect 8: feature comparison and roadmap

First written 2026-12-13, refreshed later the same day (second owner request: "enhance
everything our program does to its best, check our existing features against macrium, and find
out how to improve ours to match overall greatness or surpass"). Macrium column: Reflect 8 (Free
unless marked "paid"). Sources: its documentation as generally known, plus what was observed
here: Reflect 8.0.6353 installed on the dev PC, `.mrimg` analysis in `05-mrimg-format.md`. There
has been no runtime UI pass yet; that still needs a VM (DESIGN 9b).

Status: **have** = equal or better; **partial**; **missing**; **gated** = out of v1 in DESIGN 7,
so the owner decides.

## Feature matrix

| Area | Macrium Reflect 8 | Image Rescue | Status |
|---|---|---|---|
| Full disk image, used blocks only | intelligent sector copy | NTFS `$Bitmap` via VSS. Pagefile, hiberfil, swapfile and VSS diff areas are skipped | have |
| Pick partitions to image | yes: tick partitions | whole disk only (DESIGN 3) | gated |
| Restore one partition from an image | yes | whole disk only | gated |
| Integrity | MD5 per block, optional verify | BLAKE3 per chunk plus a whole-image hash, automatic uncached verify after every backup, 3 levels, `salvage` | **better** |
| Read back the disk after restore/clone | no | yes, byte compare, on by default | **better** |
| Compression / size | own LZ codec; 20.86 GB on the owner's disk | zstd plus content-defined dedup; 13.52 GB on the same disk | **better** |
| Restore onto a bigger disk | resize in the UI | `--grow`: moves later partitions, extends NTFS | have (one partition) |
| Restore onto a smaller disk | shrinks NTFS | shrinks the largest (or chosen) NTFS partition in a temporary VHDX, later partitions move left | DONE 2026-12-13 |
| Disk-to-disk clone | yes | `clone`, VSS source, grow, read-back | have |
| Delta restore / clone (write only changed blocks) | Rapid Delta (paid) | free; on by default when the target already has the image's layout; reads the target and writes only differing 64 KiB granules, then the full read-back | DONE 2026-12-13 (write saving only; source still read in full) |
| Differential / incremental images | differential Free, incremental paid | no | gated (DESIGN 7) |
| Scheduling, retention | yes (Free) | no | gated (DESIGN 7) |
| Browse an image | mount as a drive letter (driver) | restore into a read-only VHDX, then Explorer opens it | have (needs free space; a driver is out of scope) |
| Convert to VHD(X) | yes | `export-vhdx` | have |
| Rescue media builder | WinPE/WinRE, USB or ISO | WinPE ISO or USB built directly; 2011- and 2023-signed variants; robust stick writer (see HANDOVER 4o-4r) | have |
| Drivers of this PC in rescue media | auto-harvested (storage + network) | auto-harvested, on by default: present PCI/USB storage, network (not Wi-Fi) and USB controllers whose INF WinPE lacks, copied from the DriverStore, added with offline DISM; plus an optional drivers folder | have (2026-12-13) |
| Network shares | "map network drive" in the rescue UI | "Network folder..." (GUI) / `net-map` (CLI): native WNet calls, works in WinPE; images on a share can be backed up to and restored from; a share of this PC is matched to its local disk by volume serial (protection still applies) | have (2026-12-13) |
| Boot menu entry for rescue on the local disk | yes (WinRE/WinPE on the local disk) | no | missing |
| Boot repair | "Fix Windows boot problems" (UEFI and BIOS) | `boot-repair` / "Repair boot...": GPT -> bcdboot UEFI onto the ESP; MBR -> bcdboot BIOS onto the active (or Windows) partition, bootsect /nt60 /mbr, partition marked active | have (2026-12-13; BIOS repair boot-tested in a Gen1 VM) |
| Restore to different hardware | ReDeploy (paid) | "New hardware...": DISM driver injection plus boot-start storage services | have (first version, untested on real hardware) |
| Boot compatibility checks | no | rescue environment: before restore/clone the image's boot mode (UEFI/GPT vs BIOS/MBR) vs how this PC started; after restore/clone the restored Windows vs this PC's storage controllers (driver present, starts at boot), pointing to "New hardware..."; `cimg boot-check` | **better** (2026-12-13; Secure Boot signer check still open) |
| Safety | disk picker | protected disks, a typed disk number for real disks in WinPE, fresh re-check before each write | **better** |
| BitLocker | images the volume content | decrypted view via VSS, clear refusal when locked | have |
| Other formats | `.mrimg` only | restores and imports `.mrimg`, applies `.wim/.esd` | **better** |
| Portability | installer, service, drivers | one static `.exe`, no install | **better** |
| Encryption, file-and-folder backup, Image Guardian, email | paid | no | not planned (DESIGN 7) |

## Work queue (in scope, ranked by the owner's use: back up PCs, restore onto other machines)

1. DONE 2026-12-13. **Network shares** (rescue and desktop): a "Map network folder..." dialog (`WNetAddConnection2W`,
   UNC path, user and password, drive letter), so the image pickers can use the share.
2. DONE 2026-12-13. **Driver harvest into rescue media**: the build PC's present storage and network devices.
   The driver package of each comes from the DriverStore (`oem*.inf` via SetupAPI); it is added
   with the same offline DISM step as the drivers folder. Without network drivers, item 1 is
   useless on most PCs. (This was a "later candidate" in DESIGN 9b.)
3. DONE 2026-12-13 (without a format change: checks read the image layout and the restored Windows). **Windows info in the image** (build, firmware mode, boot manager signer), then **pre-restore
   warnings**: a UEFI/BIOS mismatch with the PC running the restore, a 2023-signed boot manager
   when the target may not trust it, and a pointer to "Repair boot" / "New hardware".
4. DONE 2026-12-13. **BIOS/MBR boot repair**: `bcdboot /f BIOS`, `bootsect /nt60`, active partition.
4b. DONE 2026-12-13. **Shrink on restore** (`wincore::shrink`): restore into a temporary dynamic
   VHDX in a local NTFS work folder, `diskpart shrink` there (Windows moves the files), clone onto
   the target with the later partitions moved left, delete the VHDX. The target is not touched
   until the shrink is verified. GUI offers it when the layout does not fit; CLI `--shrink`.
5. DONE 2026-12-13. **Delta restore** (`imgcore::DeltaDevice`): restore, `.mrimg` restore and
   clone read the target first and write only the 64 KiB granules that differ (an unreadable
   granule is written). Default on when the target's partition table equals the one being
   written; `--delta`/`--no-delta`. Measured on an NVMe-backed VHDX (2.4 GiB of data): plain
   9 s, delta 10 s, 1 MiB written instead of 2.4 GiB. So it saves writes (slow USB/SMR disks,
   SSD wear), not time on fast disks. It switches itself off after 1 GiB if more than half
   differed. GUI: "Write only what differs" box in the restore/clone confirmation.
   Phase 2, not done: skip reading and decompressing image packs whose chunks are already on
   the target. Feasible without a format change: a pack record holds its chunk BLAKE3 table
   before the compressed bytes, and the index has each pack's file offset, so the restore
   could read header + table, hash the target bytes at every placement (through the layout
   remap) and seek past the payload when all match (BLAKE3 of the target replaces the record
   CRC). Gain is limited: the GUI verifies the whole image before writing, so at most half of
   the image reads go away (more when the image is on a slow NAS and verify is skipped).

## Owner decisions needed (DESIGN 7 lists these as out of v1)

- Differential/incremental images as chained `.cimg`. Chunks already present in the parent are
  not stored again; this needs a FORMAT version bump.
- Scheduling plus retention (Task Scheduler entry, "keep last N").
- Partition selection (image or restore single partitions).
- ~~Shrink on restore~~: unlocked by the owner 2026-12-13 (DESIGN 7).
- A Hyper-V VM for a runtime UI pass of Macrium and the hardware tests.
