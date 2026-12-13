# 06 - Image Rescue vs Macrium Reflect 8: feature comparison and roadmap

Date: 2026-12-13. Owner request: "check our existing features against macrium, and find out how to
improve ours to match overall greatness or surpass". Macrium column: Reflect 8 (Free unless
marked "paid"), from its documentation as generally known plus what was observed here
(Reflect 8.0.6353 installed on the dev PC, `.mrimg` analysis in `05-mrimg-format.md`). Not a
runtime UI pass (that still needs the VM, DESIGN 9b).

## Where we already match or beat it

| Area | Macrium Reflect 8 | Image Rescue | Verdict |
|---|---|---|---|
| Full disk image, used blocks only | yes (intelligent sector copy) | yes (NTFS `$Bitmap` via VSS; pagefile/hiberfil skipped) | match |
| Integrity | MD5 per 64 KiB block, optional verify pass | BLAKE3 per chunk + whole-image hash, automatic uncached read-back verify after every backup, 3 verify levels, `salvage` | **better** |
| Compression | own LZ codec, none/medium/high | zstd presets + content-defined dedup | owner's disk: see benchmark in HANDOVER (same data, both tools) |
| Restore onto bigger disk | resize partitions in the UI | `--grow <part>`: moves later partitions, extends NTFS, rebuilds backup GPT; WinRE verified after move | match (one partition) |
| Rescue media | WinPE/WinRE builder, USB writer | WinPE ISO, 2011- and 2023-signed variants, `drivers\` + offline DISM, boots on OptiPlex 7020 with Secure Boot | match (no USB writer: Rufus) |
| Safety | disk picker | protected disks (system, image drive, boot stick), typed disk number in WinPE, desktop restores only onto virtual disks, fresh re-check before write | **better** |
| BitLocker | images volume content; options vary | decrypted view via VSS, clear refusal when locked, warning in result | match |
| Other formats | `.mrimg` only | restores `.mrimg` (Reflect 8 full images) straight onto a disk or imports it, applies `.wim/.esd` | **better** |
| Browse an image | mount as drive letter (driver) | restore into a read-only VHDX, Explorer opens (`export-vhdx --browse`; zero areas not written) | match (needs free space) |
| Disk-to-disk clone | yes | `cimg clone`, GUI "Clone disk...", VSS source, grow, same gates as restore | match |
| Boot repair | "Fix Windows boot problems" | `cimg boot-repair`, GUI "Repair boot..." (bcdboot onto the ESP, UEFI) | match (UEFI only) |
| Backup size on the same disk | 20.86 GB (high) | 13.52 GB (max) on the owner's 61.6 GiB image; VSS shadow-storage files left out | **better** |
| Portability | installer, service, drivers | one static `.exe`, no install, no service | **better** |

## Gaps, ranked by value for how the owner uses it (backup PCs, restore/clone onto other machines)

1. DONE 2026-12-13 (`export-vhdx`). **Browse an image / restore single files** (Macrium: mount image as a drive letter, Free).
   Plan: `cimg export-vhdx <img> <out.vhdx>` restores the image into a new dynamic VHDX (only
   data is written; same code path as a verified restore), and "Browse image..." in the GUI
   attaches it read-only and opens Explorer; "Detach test virtual disk..." closes it. Costs the
   data size in free space and restore time; a real block-device driver is out of scope. Also
   gives Macrium's "convert image to VHD" (boot the VHDX in Hyper-V to test an image).
2. DONE 2026-12-13 (`clone`). **Disk-to-disk clone** (Macrium Free). Today: backup + restore (two steps, needs space).
   Plan: stream the backup planner's extents straight into the restore target with the layout
   engine (grow supported), same gates as restore (virtual disks on the desktop, physical only
   in WinPE with typed number). Reuses `plan_disk` + `RemapSink`; no image file.
3. DONE 2026-12-13 (`boot-repair`, GPT/UEFI only). **Boot repair after restore** ("Fix Windows boot problems", Free). Plan: `bcdboot` from the
   restored Windows onto the restored ESP, `/offline`, same rules as WIM apply (DESIGN 5/6);
   button in WinPE "Repair boot of disk N". Needed when the ESP was lost or the target firmware
   differs; a same-mode restore already boots (owner verified).
4. **Restore to different hardware** (ReDeploy, paid). FIRST VERSION DONE 2026-12-13 (HANDOVER 4n, `wincore::redeploy`, GUI "New hardware...", `cimg prepare-hw`); not yet run on real hardware. Plan was: DESIGN 5 "optional offline driver
   injection": `dism /Image:<W> /Add-Driver /Recurse` from a folder after restore; storage
   controller boot-start fix (`StartOverride`) for AHCI/RAID/NVMe switches.
5. **Incremental / differential images** (differential Free, incremental paid). Our format is
   content-addressed (BLAKE3 chunks), so a child image that stores only chunks missing from its
   parent is natural ("chained" `.cimg`); restore reads parent + child. Needs a FORMAT version
   bump and a retention model; design with the owner first (DESIGN 7 lists it out of v1).
6. **Scheduling + retention** (Free). Windows Task Scheduler entry running `cimg backup` with
   a name pattern and "keep last N". Small once (5) exists; full backups only before that.
7. **Shrink on restore** (Macrium can shrink NTFS to fit a smaller disk). Needs NTFS
   relocation or restoring by files; large. Workaround today: `wim-apply` of a captured WIM.
8. Encryption (paid), file-and-folder backup (paid), Image Guardian (paid), email reports: low
   value for a personal rescue tool; not planned.

## Ways to surpass, not just match

- Import from competitors (done: `.mrimg`; next candidates: plain VHD/VHDX as a source image,
  Clonezilla partclone images if ever needed).
- DONE 2026-12-13 (read-back after restore/clone, HANDOVER 4l). Verification that proves the restore, not only the file: after a restore, compare the target
  against the image hashes (read back the written extents) - Macrium does not.
- Pre-restore compatibility check (DESIGN 5/6: Secure Boot db vs boot manager signer, Windows
   build vs CPU/TPM) - Macrium does not warn.
- Dedup across images (chained images share chunks) beats per-file compression for many
  backups of the same PC.

## Order chosen for 2026-12-13

1 (browse / export VHDX) now: small, reuses verified code, writes only files Claude creates.
Then 3 and 2 when the owner can test on hardware; 5 needs an owner design decision.
