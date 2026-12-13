# HANDOVER: read this first in a clean session

Written 2026-12-11 by Claude Code at the owner's request (they left the machine). This file plus `docs/DESIGN.md` and `docs/FORMAT.md` is everything needed to continue.

## 1. What this project is

A portable Windows disk-imaging tool, similar in workflow to Macrium Reflect:
1. Image the whole current disk into one compact `.cimg` file (used clusters only, dedup, max compression, verified).
2. Produce a rescue **ISO** (user writes it to a USB stick with Rufus) that boots WinPE and restores an image onto another disk.

All requirements were agreed with the owner through a long grilling session. **`docs/DESIGN.md` is the source of truth** (scope, restore rules, Secure Boot strategy, out-of-scope list). Do not re-litigate decisions in it; extend it.

Owner preferences: **be terse, execute instead of explaining** (talk at length only when asking a question or giving a final report). Ask before installing software. Never touch a physical disk destructively without explicit confirmation.

## 2. State at handover

Done and tested:
- `docs/FORMAT.md`: `.cimg` v1.0 spec (records, header/footer, diskmap, stream, index, integrity levels, pack-ordered restore).
- `crates/imgcore`: container writer (FastCDC dedup, BLAKE3, parallel zstd solid packs, zero-run detection), reader, 3-level verify (quick / structural / full, uncached read-back), salvage scan, pack-ordered restore to a `BlockSink`. 11 integration tests in `crates/imgcore/tests/container.rs`, all passing.
- `crates/cimg`: dev CLI: `create`, `info`, `verify`, `restore`, `salvage` (plain files); `disks`, `bitmap`, `plan`, `backup` (Windows disks).
- End-to-end real-data check: 2 GiB of Windows files, create then verify then restore, SHA-256 identical. Balanced preset 2.84x at ~97 MB/s.
- Benchmark (see `docs/research/04-codec-benchmark-1.md`): presets fast=L3, balanced=L9/w25, **max=L17/w27 (default, owner approved)**, ultra=L19/w27. Level 19 was too slow for the 1-2 h target.
- `crates/wincore` (Windows layer): physical disk enumeration + layout (`disk.rs`), unbuffered raw reads (`RawDisk`), volume to disk-offset mapping (`volume.rs`), NTFS cluster bitmap and file extents (`ntfs.rs`), **VSS snapshot requestor** hand-bound over the COM vtable (`vss.rs`; vtable order verified against the SDK header `vsbackup.h`), disk planner producing the extent list + composite source (`analyze.rs`).
- `cimg plan 0` was run on the dev PC (elevated): created VSS snapshots of both NTFS volumes, planned 36,681 extents (162 GiB data, 76 GiB unallocated, 1.02 GiB pagefile/swapfile excluded), and cleaned up the snapshots.
- Research docs: `docs/research/01..04` (ADK/Secure Boot signing, Macrium static analysis, Macrium engine/builder behavior, codec benchmark).

NOT done / NOT verified (in rough priority order):
1. ~~Real backup~~ **DONE 2026-12-11**: `cimg backup 0 ... --preset balanced` on the live dev PC via VSS: 147.3 GiB data -> 61.8 GiB (2.38x) in 16 min, full uncached verify passed, snapshots cleaned up. **Full cycle VERIFIED on owner hardware 2026-12-11 (Dell OptiPlex 7020, rescue USB from the 2011 ISO, commit 0e8a511, Secure Boot on): backup + verify from WinPE, restore onto a larger spare physical disk with grow of C:, restored disk boots, C: fills the disk, WinRE Enabled.** The owner runs this on the other machine following `docs/BOOT-TEST.md` (planner now refuses BitLocker volumes) (that needs the raw-disk restore path below; test on a spare disk/VHD, never the system disk). Image is at the session scratchpad `...\scratchpad\bench\system.cimg` (may be gone).
2. ~~Restore to a raw disk~~ **DONE 2026-12-11**: `imgcore::AlignedSink` (sector-aligned write combining + read-modify-write of partial sectors; CDC placements are byte-granular) over `wincore::target::DiskTarget` (lock+dismount every volume on the disk, refuse if a lock fails, never force; unbuffered write-through; flush + `IOCTL_DISK_UPDATE_PROPERTIES` *before* releasing the locks). `check_target` refuses: disks holding Windows / the image / the running exe / the system (ESP) partition, non-VHD disks unless `--allow-physical`, sector-size mismatch, and any target the layout planner (item 3) rejects. Before writing, `DiskTarget::open` re-checks the volume list and re-queries identity + layout on the write handle (disk numbers get reused); an aborted restore still flushes + updates properties before unlocking (`Drop`). CLI: `cimg restore-disk <img> <disk#>` = dry-run summary; `--yes` runs the full verify first (unless `--skip-verify`), then check -> lock -> write back to back, and appends to `<image>.restore.log`. Verified on VHDs: 3 GiB GPT+NTFS image restored over a mounted MBR/NTFS VHD is byte-identical to the `FileSink` reference (with `--zero-unallocated`), chkdsk clean; all refusals exercised. Boot stick protection in WinPE: marker file `ImageRescue-media.txt` plus (2026-12-12) the WinPE boot source `HKLM\SYSTEM\CurrentControlSet\Control\PEBootRamdiskSourceDrive` (untested in a real WinPE boot).
3. **Restore layout engine** (part done 2026-12-11: `imgcore::layout` + `RemapSink`; targets larger or smaller than the source when the partitions fit, GPT fields taken from the source header, protective MBR/primary header/backup GPT rebuilt at the new end, hybrid MBR and dynamic disks refused unless same size; `restore --target-size` for file tests; verified on 512 and 4Kn VHDs: data identical to the FileSink reference, Windows shows the new tail as free, `Update-Disk` leaves the backup GPT untouched. Note: Windows mounts the restored NTFS volumes right after the locks are released and writes metadata, so raw compares of a VHD differ in MFT/LogFile pages; use file targets as the data oracle. **Grow done 2026-12-11**: `--grow <part#>` (NTFS only) moves every later partition (e.g. Recovery) to the 1 MiB-aligned end, rewrites both entry arrays + CRCs, then extends the partition and filesystem after the restore (native since 2026-12-11: IOCTL_DISK_GROW_PARTITION + FSCTL_EXTEND_VOLUME, also in WinPE; was PowerShell `Resize-Partition`); if that fails (e.g. target offline after a disk-ID collision) the restore still counts as done and the log says how to extend later. Verified on VHDs: MSR + NTFS C: + Recovery source, 2 GiB to 4 GiB, C: extended to fill, both volumes chkdsk clean, moved Recovery data identical to the reference; non-NTFS grow refused; MBR grow refused with an extended partition. Untested: the offline/collision branch (Windows 11 kept the target online). Checked: restored targets keep the source GPT disk GUID even when restored and grown with the source attached (Windows 11 does not rewrite it on rescan). `extend_partition` re-checks disk identity before writing. WinRE after a Recovery move: VERIFIED on hardware 2026-12-11 (`reagentc /info` = Enabled after restore+grow, no re-registration needed). Volume lock now retries ~4 s (fresh mounts are briefly held open by Explorer) but never forces. Still open): write the partition table to the target (IOCTL_DISK_CREATE_DISK / SET_DRIVE_LAYOUT_EX), larger-disk handling (unallocated by default, optional "Grow C:"), rewrite backup GPT at new end, GPT<->MBR conversion, boot repair (`bcdboot`), offline driver injection (DISM), pre-restore Secure Boot db/dbx vs bootmgr signer check, Windows-build compatibility warning.
4. **Filesystem-aware stores for FAT/exFAT** (EFI is FAT32, stored whole today; fine for now).
4b. **BitLocker** (DONE 2026-12-11, option 1): backup from running Windows reads BitLocker partitions only through their VSS snapshot (decrypted view), never the raw ciphertext; the NTFS tail past the snapshot's readable end (backup boot sector) is rebuilt in memory from sector 0 (`analyze::bitlocker_tail`). Image holds plaintext (warning in log and GUI result box); restored partition is plain NTFS, BitLocker off. Locked volume: clear refusal before VSS. WinPE (no snapshot): refused, "back up from running Windows". Verified on a scratch VHDX (XTS-AES-128, password protector, 2.45 GiB of DLLs): 3867 files byte-identical after restore, chkdsk clean, backup boot sector = primary, BitLocker FullyDecrypted on target; grow restore 3 -> 5 GiB chkdsk clean. Not done: option 3 (unlock with recovery key in WinPE; needs WinPE-SecureStartup OC + manage-bde), re-encrypting after restore.
4c. **Apply a Windows image (.wim/.esd)** (DONE 2026-12-11, owner request: "i have .wim files i'd like to test cloning into"): `wincore::wim` (`list_images` via `dism /English /Get-WimInfo`, `prepare_apply`, `apply_to_disk`), `DiskTarget::write_new_gpt`, `target::set_gpt_type`; CLI `cimg wim-info <f>` and `cimg wim-apply <f> <index> <disk#> [--yes]` (dry run without --yes); GUI button "Apply Windows image..." with edition list, summary, typed disk number for physical disks (WinPE only). Layout UEFI/GPT: ESP 260 MiB (created as basic data, formatted FAT32, bcdboot, then retyped to ESP so Windows drops its letter), MSR 16 MiB, Windows NTFS rest. bcdboot always gets `/s` and `/f UEFI`; `/nofirmwaresync /offline` unless WinPE + physical target (online bcdboot picked the 2023-signed EFI_EX boot manager because this PC's Secure Boot DB has the 2023 CA; `/offline` without `/bootex` gives the 2011-signed files from the image, verified by hash). Cancel kills dism (GUI-tested, ~1 s). Verified here on scratch VHDX `W.vhdx` with the ADK winpe.wim via CLI and GUI (11 s): all 17,276 files present with identical sizes, 200-file hash sample identical, chkdsk 0 on ESP and Windows, BCD osloader points at the Windows partition, `bcdedit /enum firmware` identical before and after. Notes: Media Creation Tool `.esd` files list setup/WinPE indexes before the editions; picking one "succeeds" but is not an installable Windows; since 2026-12-12 the summary warns (dism `Installation : WindowsPE`, or name contains Setup / Windows PE; verified with the ADK winpe.wim).  Files without the `MSWIM` header are refused up front (owner picked Macrium `.mrimg` files via "All files" in WinPE on 2026-12-12 and only got DISM errors); `.mrimg` gets a "use Macrium's rescue media or back up with Image Rescue" message. In WinPE onto a physical disk bcdboot still selects online (by that machine's DB): intended, untested. NOT yet: a real `install.wim`/`.esd` (owner has some; test steps in `docs/WIM-TEST.md`), boot of the result, apply from WinPE onto a physical disk, BIOS/MBR layout, `.swm`, driver injection, a Recovery (WinRE) partition.
5. **Windows info in META** (build, firmware mode, bootmgr signer) for the pre-restore checks.
6. **ISO builder**: first version DONE 2026-12-11; **owner hardware result: the 2011 ISO (commit 0e8a511, boot manager 28000.376) boots on the Dell OptiPlex 7020 with Secure Boot ON, Image Rescue starts, all disks listed** (`wincore::rescue`, `cimg rescue-iso`, GUI "Create rescue ISO..."). ADK 10.1.26100.9457 + WinPE add-on installed here; winpe.wim is at `amd64\en-us\winpe.wim` (WinPE 10.0.26100). ISO builds in ~30 s (383 MiB); checked read-only: tree, marker, winpeshl.ini, exes in the WIM, EFI boot manager = WIM bootmgfw.efi (2011 PCA). NOT yet: booted anywhere; `--bootex` (2023) variant not built yet; restore onto physical disks in WinPE: ENABLED 2026-12-11 by owner decision (GUI only, WinPE only, disk number must be typed; desktop stays VHD-only; typed-confirm path untested until a WinPE boot); WinRE as alternate source. Plan: `MakeWinPEMedia`/`oscdimg`, two variants (2011-signed default, `/bootex` 2023-signed), x64 only, `winpeshl.ini` launches our tool, `drvload` from `drivers\` plus offline `dism /Add-Driver`, optional WinRE as alternate source. See `docs/research/01` and `03`.
7. **GUI**: first version DONE 2026-12-11: `crates/gui` -> `ImageRescue.exe` (plain Win32, manifest requireAdministrator, static CRT). Disk list with per-disk status, back up (preset), verify, restore onto virtual disks only (confirmation screen with layout summary, optional grow, verify-first), new/detach test VHDX, progress + cancel (cancel returns in ~1 s, partial image deleted), log pane. Driven end to end on scratch VHDs here (restore+grow chkdsk clean, backup verified, cancel, verify, detach). `docs/BOOT-TEST.md` is now click steps. Still open: a Macrium-like layout needs a **runtime pass on Macrium Reflect in a Hyper-V VM** (ask the owner first); restore to physical disks stays disabled in the GUI until the owner hardware tests pass.
8. **Hyper-V test VMs** (Gen1 BIOS, Gen2 UEFI+Secure Boot) not created. Real-hardware targets: Lenovo M920s and Dell OptiPlex 7020 (owner has them).
9. Open facts: (answered: moving the recovery partition keeps WinRE Enabled, no `reagentc` needed.) Does 2023-signed media boot on the 7020 firmware?
10. Codec follow-ups: try LZMA2, 128 MiB packs, CDC averages on a real NTFS image once step 1 exists.

## 3. Build and test

Windows 11, elevated PowerShell/terminal required for disk and VSS work.

```
cargo build --release          # target\release\cimg.exe, static CRT (verified: no vcruntime/ucrt/msvcp imports)
cargo test --release           # imgcore container tests
target\release\cimg.exe disks
target\release\cimg.exe plan 0           # VSS + planner, read-only
target\release\cimg.exe backup 0 D:\x.cimg --preset balanced
target\release\cimg.exe verify D:\x.cimg --full
```
Toolchain (already installed on the dev PC; reinstall if cloning to a new machine): Rust stable (`winget install Rustlang.Rustup`), Visual Studio 2022 Build Tools with the C++ workload + Windows SDK 10.0.26100 (`Microsoft.VisualStudio.2022.BuildTools`). `.cargo/config.toml` forces `+crt-static`.

## 4. Repo layout

```
Cargo.toml, .cargo/config.toml     workspace, static CRT
crates/imgcore/                    container + engine (platform independent)
crates/wincore/                    Windows layer: disks, volumes, NTFS, VSS, planner
crates/cimg/                       dev CLI (will be joined by the GUI)
docs/DESIGN.md                     agreed design (source of truth)
docs/BOOT-TEST.md, WIM-TEST.md    owner test steps (GUI clicks)
docs/FORMAT.md                     .cimg format spec
docs/research/                     01 ADK+Secure Boot, 02/03 Macrium analysis, 04 benchmark
tools/research/                    scripts used for the Macrium static analysis and benchmarks
HANDOVER.md                        this file
```
Not in the repo (gitignored): `docs/MacriumRescue.iso` and `docs/v8.0.6353_reflect_setup_free_x64.exe` (proprietary, 1.2 GB; the owner has them locally in `docs/`), and `docs/research/evidence/` (REA session export containing local paths).

## 5. Gotchas learned

- **PowerShell 5.1 quirks**: a native command writing to stderr shows as `NativeCommandError` even on success; `Start-Process -PassThru` may leave `ExitCode` null (judge success by output files/logs); quote paths with spaces in `-ArgumentList` (the dev PC's user profile path contains a space). Resetting `$env:Path` to User+Machine drops Python: call `C:\Python315\python.exe` by full path.
- **Elevation**: the physical-drive IOCTLs need `GENERIC_READ` even for queries (FILE_READ_ATTRIBUTES gives access denied).
- **windows-sys 0.101 lacks `IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS`** (defined as `0x00560000` in `volume.rs`). The `windows` crate has no `IVssBackupComponents`; `vss.rs` calls `CreateVssBackupComponentsInternal` from vssapi.dll and indexes the vtable by hand.
- NTFS backup boot sector sits after the last whole cluster; `analyze.rs` always stores that tail. **The VSS snapshot device cannot be read past `total_clusters*cluster_size`** (EOF, os error 38), so the composite source reads that tail from the physical disk (found by a failed full backup at 95%).
- A chunk can straddle two extents; restore handles it through "placements" (see FORMAT.md section 5).
- hiberfil.sys: first 64 KiB must be `Zero`, rest `Unallocated`, otherwise a same-disk restore could resume from stale hibernation data. (The dev PC currently has no hiberfil.sys, so this path is untested on real data.)
- Verify-after-write must read uncached or it only proves RAM; `uncached.rs` does that (`FILE_FLAG_NO_BUFFERING`).
- Dev PC facts: i5-8500, 6 cores, 15.8 GB RAM, one 238 GB NVMe (GPT, UEFI): EFI 200 MB, MSR 16 MB, C: 237 GB (~162 GB used), Recovery 927 MB; Windows 11 26H2 release build. Hyper-V is present.
- Macrium analysis summary (clean-room, no code copied): its rescue ISO is x64 WinPE-class built from the PC's WinRE (2011-signed boot chain), drivers injected offline with DISM, restore UI launched via `winpeshl.ini`; engine uses `FSCTL_GET_VOLUME_BITMAP`; compression looks deflate-class (zlib; unproven). Do not analyze or implement `.mrimg`.

- **Second dev machine (2026-12-11)**: work continued on a different PC: Ryzen 7 5700G, disk 0 = Kingston SATA 480 GB with **Linux partitions (never touch)**, disk 1 = 1 TB NVMe (Windows, ESP). Profile path `C:\Users\User1` (no space). Rust was installed there via rustup (not on PATH in already-open shells: prepend `%USERPROFILE%\.cargo\bin`); VS 18 (2026) Build Tools + SDK 26100 already present; no Python 315; Hyper-V enabled. Disk numbers shift as VHDs attach: always resolve them with `(Get-VHD path).DiskNumber` right before a write.
- **bcdboot**: without `/s` it targets the running system's ESP; on UEFI it also adds a firmware NVRAM entry unless `/nofirmwaresync` (option exists on this build, help text is localized). New volumes of a freshly created GPT get letters from Windows automatically (ESP excluded: SetVolumeMountPointW on an ESP fails with error 87), so `wim.rs` reuses an existing letter and creates the ESP as basic data first. Tool output here is Portuguese: always pass `/English` to dism and judge format/chkdsk by exit code.
- Restoring onto an attached VHD gives it the source disk's GPT GUID; detach the source VHD before mounting the target for file-level checks.

## 6. Rules for the next session

- Read `docs/DESIGN.md` section 5 (restore safety) before writing any code that writes to a disk. Develop write paths against files and Hyper-V VHDs first, never the dev PC's system disk.
- Commit small, keep tests green (`cargo test --release`), update `docs/DESIGN.md` section 10b (status) when something lands.
- Ask the owner before installing ADK or anything else; no destructive disk action without explicit approval.
- The owner asked for terse communication.
