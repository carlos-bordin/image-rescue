# Image Cloning Software - Design Agreement (v1)

Status: CONFIRMED by the user on 2026-12-11 after a grilling session.
This file is the source of truth. Findings from research (ADK, REA of Macrium) are appended in `docs/research/`.

## 1. Goal

A portable disk-imaging tool, similar in workflow to Macrium Reflect, that:
1. Images the whole current disk into a single compact image file, using sector/cluster-aware trimming and dedup, keeping everything needed to rebuild the disk.
2. Produces a rescue ISO (written to a pendrive by the tool itself, or with Rufus) that boots WinPE and restores an image onto another disk.

## 2. Platform and stack

- Language: Rust, native, static CRT. No .NET, no vcredist. One portable `.exe`.
- GUI: plain Win32, shared between the Windows app and the WinPE restore tool. CLI also provided.
- App runs on Windows 10 or later, x64 only. Needs admin. Reads the live system through a VSS snapshot.
- Rescue environment: WinPE x64 only (no x86 WinPE), built from the Windows ADK. ADK version to be chosen after the Secure Boot signing check (see section 9).
- Dev/test: Hyper-V Gen1 (BIOS) and Gen2 (UEFI + Secure Boot) VMs, plus real machines: Lenovo M920s and Dell OptiPlex 7020.

## 3. Image format (own format, versioned)

- Whole physical disk: partition table, EFI, MSR, Windows, recovery, layout of unallocated gaps.
- Only used clusters stored. NTFS `$Bitmap` (and FAT/exFAT allocation tables) decide what is used. Free clusters skipped.
- `pagefile.sys` and `hiberfil.sys` contents skipped; hibernation resume header cleared on restore so the machine boots fresh.
- Unknown/unsupported filesystems: raw sector copy.
- Content-defined chunk dedup + max-ratio compression. Codec (zstd long-window vs LZMA2) chosen by benchmarking a real image of the user's disk. Memory budget adaptive, up to about half of free RAM.
- Integrity: BLAKE3 per chunk plus a whole-image hash. Image is read back and verified automatically after writing.
- Always a single file. Never split. No encryption in v1.
- Optional export: WIM of the Windows partition only (file level, for DISM use).
- Format carries a version number so it can evolve.
- Default preset is max ratio; a faster "balanced" preset exists. Time cost accepted (estimate 1-2 h for 150 GB on 6 cores).

Supported disks: MBR and GPT; 512-byte and 4K logical sectors; NTFS/FAT16/FAT32/exFAT with smart handling; other filesystems raw.
Detected and refused: dynamic disks, software RAID, Storage Spaces, Intel RST RAID volumes.
BitLocker: volumes must be unlocked; image holds the decrypted view; restored volume is unencrypted with a warning first; locked volumes refused.

## 4. Rescue media

- Output is an ISO. Writing it to a USB stick: built in since 2026-12-13 (owner: "i'd like to stop using rufus"): `cimg usb-write`, GUI "Create rescue USB...". Same result as Rufus defaults (MBR, FAT32, UEFI + legacy BIOS via `bootsect /nt60 /mbr`), plus an optional NTFS "Images" partition on the rest of the stick. Since 2026-12-13 (owner: "directly build the rescue media, without having to import an ISO") the USB writer can also build the media itself: `cimg usb-write --build <disk#> [--bootex] [--drivers DIR]`, GUI "Rescue media: Build it now from the Windows ADK" (default when the ADK + WinPE add-on are installed; not in WinPE). Same steps as the ISO builder (`rescue::build_media`, steps 0-6) but the media folder is copied to the stick instead of oscdimg. Order: re-check the disk, build (minutes; the disk is not opened, cancel = nothing written), inspect the built files (UEFI loader present, no file >= 4 GiB, fits the confirmed boot partition), re-check the disk again, then partition. The confirmation shows an estimate (ADK Media + winpe.wim + programs + drivers). Rufus still works. Safety exception to section 5: on a running Windows this erases a physical disk, but only USB/SD/MMC disks, never protected ones (except an older Image Rescue stick, which may be rewritten outside WinPE), typed disk number in the GUI, `--allow-physical` in the CLI.
- WinPE x64, boots on legacy BIOS and UEFI, compatible with Secure Boot (Microsoft-signed boot manager, unmodified).
- `drivers\` folder on the stick loaded at boot with `drvload`. The ISO can be rebuilt with extra drivers for a specific machine. Boot diagnostics log saved.
- Stick holds only WinPE. 16 GB and 64 GB sticks behave identically.
- Images live on a separate USB-attached HDD/M.2 drive. Restore needs two USB ports. The restore tool discovers image drives itself.

## 5. Restore rules

- Image drive filesystem: NTFS or exFAT. FAT32 refused up front (file size limit).
- Target size rule: accept any target that fits the source partition layout (end of last partition plus backup GPT area). A few MB smaller than the source disk is fine if the layout fits. No shrinking in v1; anything that does not fit is refused.
- Larger target: extra space left unallocated by default. Option "Grow C:" moves the recovery partition to the new end and extends C: (WinRE re-registration risk to be verified). Backup GPT always rewritten at the new last sector.
- Refused: logical sector size mismatch (512 vs 4K).
- GPT<->MBR conversion when target firmware mode requires it, with a warning that BIOS mode drops Secure Boot.
- After restore: automatic boot repair; optional offline driver injection from a user driver folder via DISM.
- Restore onto other hardware (2026-12-13, `wincore::redeploy`, GUI "New hardware...", `cimg prepare-hw`): separate action on the restored disk, meant for the rescue stick on the new PC. Lists that PC's PCI storage controllers (class code `PCI\CC_01xx`, so also driverless RAID/VMD ones) and whether the restored Windows has a driver (inbox storahci/stornvme/pciide, an installed oem*.inf, or one in the drivers folder; token match of hardware/compatible IDs). Adds the drivers folder (default: the stick's `drivers`) with `dism /Image /Add-Driver /Recurse` (scratch dir on the target, removed), then in the offline SYSTEM hive (`reg load`, unloaded in a guard) for `Select\Current`/`Default` control sets: Start=0 and StartOverride removed for storahci, stornvme and the services (`AddService`) of drivers covering this PC's controllers (outside WinPE: of every storage-class INF in the folder). Warns on a hibernated Windows. Same target rules as boot repair. Not automatic after restore yet.
- Pure exact clone: no sysprep, no rename, no identity changes. Activation is the user's responsibility.
- Pre-restore warning if the image's Windows build may not run on the target hardware (e.g. Windows 11 on OptiPlex 7020, Haswell, no TPM 2.0).

### Safety
- Boot stick and image drive shown greyed out / locked, not selectable.
- Disks show model, size, serial. No typed-serial confirmation.
- Confirmation = summary screen of what will be overwritten + explicit click.
- Full integrity pre-check of the image before touching the target.
- Never wipe automatically. Restore log written to the image drive.

### Apply a Windows image (.wim / .esd) (added 2026-12-11, owner request)
- Second write path besides `.cimg` restore: erase a whole disk, create a UEFI/GPT layout (EFI system 260 MiB FAT32, MSR 16 MiB, Windows NTFS rest, 1 MiB aligned), `dism /Apply-Image` the chosen index, then `bcdboot <W>\Windows /s <S> /f UEFI` (only if the image has `Windows\System32\config\SYSTEM`). v1: UEFI/GPT only, `.swm` refused, no driver injection yet.
- Same gate as restore: `check_target` (image file's disk and system disks protected; desktop = VHD only; WinPE = physical allowed with typed disk number), fresh re-check must match the confirmed one, then `DiskTarget::open` (lock, dismount, identity on the write handle). The partition table is written through that handle (IOCTL_DISK_CREATE_DISK + SET_DRIVE_LAYOUT_EX), never `diskpart clean`.
- The ESP is created as basic data (so it can get a temporary letter for format + bcdboot) and retyped to ESP at the end.
- Firmware boot menu: on the desktop and for virtual disks bcdboot runs with `/nofirmwaresync` (host NVRAM never changes; verified by comparing `bcdedit /enum firmware`). In WinPE onto a physical disk it adds the Windows Boot Manager entry, like Windows Setup.
- Boot file family: off-target (desktop, VHD) bcdboot runs `/offline` so it installs the image's 2011-signed boot manager instead of choosing by the host's Secure Boot DB; onto the machine's own disk in WinPE bcdboot chooses for that machine.

## 6. Secure Boot strategy

1. Same-mode restore copies the EFI partition byte-for-byte. Boot binaries are never edited, patched or re-signed.
2. When boot files must be rebuilt, use `bcdboot` from the restored Windows' own signed files, and write the fallback `\EFI\BOOT\BOOTX64.EFI` from the same source. Firmware NVRAM entries live in the motherboard, not on disk.
3. Verify Authenticode signatures and hashes of boot files after restore.
4. Pre-restore check (UEFI-booted WinPE): read the target firmware Secure Boot `db`/`dbx`, compare with the signer of the image's `bootmgfw.efi` (2011 vs 2023 CA), warn but do not block.
5. GPT->MBR conversion drops Secure Boot; warn before converting.
6. Rescue ISO uses an unmodified Microsoft-signed boot manager; test with Secure Boot on (Gen2 VM, real machines). Possibly ship a 2023-CA-signed variant.

## 7. Out of scope for v1

Incremental/differential images, scheduling/retention, a mount driver (browsing is done by restoring into a VHDX attached read-only: `cimg export-vhdx --browse`, GUI "Browse image...", added 2026-12-13 under the owner's "match Macrium" request), Linux rescue fallback, encryption, x86/32-bit WinPE or 32-bit app.

Unlocked 2026-12-13 by the owner (Macrium-parity round): **shrink on restore** (restoring onto a disk too small for the source layout by shrinking NTFS). Still out: incremental/differential, scheduling/retention, partition selection.

## 8. Test hardware and facts

- Dev PC: i5-8500, 6 cores, 15.8 GB RAM, one 238 GB NVMe (GPT/UEFI): EFI 0.2 GB, MSR, C: 237 GB (149 GB used), Recovery 0.9 GB. Windows 11 build 26300. Hyper-V present.
- Targets: Lenovo M920s (8th gen, UEFI), Dell OptiPlex 7020 (Haswell; Win11 unsupported). Both in UEFI/GPT mode.
- Reference material: `docs/v8.0.6353_reflect_setup_free_x64.exe`, `docs/MacriumRescue.iso`. Rufus 4.15 is in the user's Downloads.
- Toolchain (installed 2026-12-11 with user approval): Rust stable 1.100.1 (x86_64-pc-windows-msvc), Visual Studio 2022 Build Tools 17.14 (MSVC 14.44, Windows SDK 10.0.26100). Static CRT confirmed: test binary has no vcruntime/ucrt/msvcp imports.
- Workspace: `Cargo.toml` at repo root, `crates/imgcore` (library: format, engine) and `crates/cimg` (CLI). `.cargo/config.toml` forces `+crt-static`.
- Not installed yet: Windows ADK 10.1.26100.x + WinPE add-on (winget's package is 10.1.28000.x; see section 9), Hyper-V VM setup.

## 9. Fact-checks and open decisions

Resolved (see `docs/research/01-adk-and-secure-boot.md`):
- ADK: use the Windows 11 ADK 10.1.26100.x + WinPE add-on, x64 only. `MakeWinPEMedia /bootex` (ADK 10.1.26100.2454 or later) builds 2023-signed media; the default is 2011-signed. The builder emits both variants. x86 WinPE exists only in the Windows 10 2004 add-on, so it is out (matches the x64-only decision).

Decided 2026-12-11 (user):
- **Rescue source: multiple.** ADK WinPE stays the default, and the builder also accepts other, newer bootable Windows images as a source (the build PC's local WinRE, and any compatible newer Windows boot image the user supplies). Source and its boot-manager signer are reported in the build summary. Exact list of supported sources is refined at ISO-builder time.
- **Offline driver injection approved:** `dism /Add-Driver` at ISO build time for per-machine profiles, in addition to `drvload` from the stick's `drivers\` folder.
- **Rust install approved** (winget). Visual Studio Build Tools and the ADK still need a separate go-ahead each.

Still open:
- Whether moving the recovery partition requires WinRE re-registration (test in a VM).
- Real-hardware behavior of the 2023-signed media on the OptiPlex 7020 firmware.

## 9b. Research-driven refinements (2026-12-11)

**Signed off by the user 2026-12-11 (extends confirmed scope):**
- Rescue drivers: offline `dism /Add-Driver` at ISO build time for per-machine hardware profiles, in addition to `drvload` from the stick's `drivers\` folder. (Macrium uses offline DISM and no drvload.)
- Rescue source: ADK WinPE (default) plus other newer bootable Windows sources such as local WinRE. See section 9.

**Implementation details (no sign-off needed):**
- Rescue shell launched through `winpeshl.ini`.
- ISO built with `oscdimg` from the user's installed ADK; ADK bits are not redistributed.
- Used-cluster map: `FSCTL_GET_VOLUME_BITMAP` on the VSS snapshot; `FSCTL_GET_RETRIEVAL_POINTERS` for pagefile/hiberfil/swapfile extents.

**Hypothesis to test, not a result:** Macrium's best compression looks deflate-class (zlib linked, no other codec strings), so our zstd/LZMA2 + dedup may compress better. The codec benchmark decides.

**Possible later candidate:** auto-harvest the build PC's Wi-Fi/USB/storage drivers by PCI ID into the media (Macrium does this).

**Outstanding for "similar to Macrium":** static analysis covered architecture, engine and builder only. The UI and workflow model still needs a runtime pass (install Reflect in a Hyper-V VM, document screens and flows). Schedule it before the GUI phase; it does not block engine work.

## 10. Reverse-engineering policy (Macrium Reflect)

Clean-room. Document behavior and architecture only. Static analysis first (installer and rescue ISO) with REA; runtime tracing only inside a VM. Do not copy decompiled code, do not read/write `.mrimg`, do not touch licensing. Personal/internal tool.

**Changed 2026-12-12 by owner decision:** reading `.mrimg` is now allowed, for interoperability (import into `.cimg`). Method: black-box analysis of `.mrimg` files made here from scratch VHDXs with known content (Macrium backups only, never a Macrium restore or clone on the dev PC), plus REA static hints (imports, strings). Still forbidden: copying decompiled code into the repo, licensing, debugger/Frida on Macrium outside a VM. Findings go to `docs/research/05-mrimg-format.md` first (each field marked observed/inferred); the importer is written from that spec, refuses unknown versions/flags/codecs and encrypted images, and never writes a disk (`cimg import-mrimg <in> <out.cimg>`). Writing `.mrimg` stays out of scope.

**Changed 2026-12-14 by owner decision:** writing `.mrimg` is now allowed ("Back up disk..." can save an image Macrium Reflect opens). Same clean-room method and limits as above: the writer is built from `docs/research/05-mrimg-format.md` (section "Writing"), checked by rebuilding Reflect's own metadata byte for byte and by Reflect's own `MRVerify.exe` (read-only) on the output. Still: no Macrium restore/clone on the dev PC, no decompiled code in the repo, no licensing.

## 10b. Status (2026-12-11)

Done: `docs/FORMAT.md` v1.0 spec; `imgcore` (writer with parallel zstd packs + CDC dedup + zero-run detection, reader, 3-level verify, uncached verify, salvage, pack-ordered restore, `AlignedSink` sector-aligned write combiner); `wincore` (disks, volumes, NTFS bitmap, VSS, planner, restore target with safety checks and volume locking); `cimg` CLI incl. `backup` and `restore-disk`; 17 passing tests. Full VSS backup of a live system disk verified (147 GiB -> 61.8 GiB). Raw-disk restore verified on VHDs: byte-identical to the file-restore reference, chkdsk clean; refusals verified for physical disks, the system disk, 4Kn targets and volumes that cannot be locked.
WIM apply (2026-12-11): `cimg wim-info` / `wim-apply`, GUI "Apply Windows image...", verified on a scratch VHDX with the ADK winpe.wim (17,276 files present with identical sizes, hash sample identical, chkdsk clean on both volumes, BCD loader on the Windows partition, host firmware entries unchanged). Owner test: `docs/WIM-TEST.md`.
Macrium images: native import since 2026-12-13 (`cimg import-mrimg`, `imgcore::mrimg`, spec `docs/research/05-mrimg-format.md`); the VHDX route (`docs/MACRIUM-IMPORT.md`) remains the fallback for unsupported images.
Macrium images written (2026-12-14): "Back up disk..." / `cimg backup <disk#> <out.mrimg> [--mr-compression none|medium|high]` write a Reflect 8 full image (intelligent copy, VSS as for `.cimg`; `imgcore::mrimg_write`, `wincore::mrout`), then our own MD5 decode check. Reflect's MRVerify accepts them (GPT and MBR scratch disks, all three levels). Refused: non-512 sectors, MBR logical partitions. Owner test (Reflect restore + boot): `docs/MRIMG-WRITE-TEST.md`.
Added 2026-12-13 under the owner's "match or surpass Macrium" request (comparison: `docs/research/06-macrium-comparison.md`): disk-to-disk clone (`cimg clone`, GUI "Clone disk...", same restore gates, source != target; was out of scope in section 7), browse an image via a read-only VHDX (`cimg export-vhdx --browse`, GUI "Browse image..."), boot repair (`cimg boot-repair`, GUI "Repair boot...", bcdboot onto the ESP), read-back verification after every restore and clone (on by default), backups leave out VSS shadow-storage files.
Delta write (2026-12-13, `imgcore::DeltaDevice` between `AlignedSink` and the disk): restore, `.mrimg` restore and clone read each range from the target before writing and write only the 64 KiB granules that differ (a granule that cannot be read is written). On by default when the target's current partition table equals the one being written (same disk again, re-sync of a clone), off otherwise (reading first only costs time on a disk that differs); `--delta`/`--no-delta`; never on a freshly created virtual disk. The full read-back still runs. Saves target writes, not time on fast disks.

Shrink on restore (2026-12-13, owner-unlocked, `wincore::shrink`): a target smaller than the image's layout gets the largest (or a chosen) NTFS partition shrunk by Windows (`diskpart shrink`) in a temporary dynamic VHDX in a local NTFS work folder (picked automatically: the image's folder, else the local volume with most free space, never the target or a network folder); then that VHDX, attached read-only, is cloned onto the target with the partitions after the shrunk one moved left (`SourceLayout::plan_with` allows a negative move; `shrink_room` gives the length that fits). The target is untouched until the shrink is read back from the partition table. Refused: non-NTFS partition (BitLocker included), MBR with an extended partition, data + margin (5%, min 1 GiB) over the new length, `.mrimg` (import first). Known: on MBR, moving the recovery partition breaks the WinRE BCD entry (as `--grow` does).

Second Macrium-parity round (2026-12-13, queue in `06-macrium-comparison.md`): network folders (`wincore::net`, GUI "Network folder...", `cimg net-map`; images on SMB shares for backup and restore, WinPE included); this PC's storage/network drivers auto-added to the rescue media (`wincore::harvest`, DESIGN 9b candidate, on by default); boot compatibility checks in the rescue environment (image boot mode vs this PC's firmware before writing; restored Windows vs this PC's storage controllers after writing; `cimg boot-check`); boot repair for MBR / legacy BIOS disks (bcdboot /f BIOS + bootsect /nt60 + active flag).
Improvement batch 1 (2026-12-13, owner: "apply the recommended first batch" of `docs/research/07-feature-improvements.md`):
- Backup: destination checks before anything starts (FAT32 refused, free space vs. used data, warning when the image goes onto the disk being backed up); META records boot mode and the Windows on each partition (product, version, build, edition, computer name, read from the offline SOFTWARE/SYSTEM hives by `wincore::regf`, a read-only hive parser); `<image>.backup.log`.
- Image list (`wincore::images`, GUI picker for verify/restore/browse): images on all drives, newest first, with date, source disk and Windows. Target summary shows each current partition's letter, file system, label, used space and Windows.
- Restore pipelined: a reader thread, up to 4 decode workers (decompress + BLAKE3), writes in order on the caller's thread.
- Read-back without a second pass: every write's BLAKE3 (128 bits per <= 1 MiB) is recorded while writing through the masked remap (each target byte written once), then the disk is read back and the hashes compared (`imgcore::HashLog`, `verify_written`). No second decode of the image, no second read of a clone source. Ranges delta write just read and found identical (and did not write) are not read again.
- Resume: the restore log names the target (vendor, model, serial, size) on STARTED/FINISHED lines; restoring the same image onto a disk whose last restore never finished switches delta on (summary says so).
- Network drops: image files are opened through `imgcore::retry::RetryFile` (transient error -> wait 2..30 s, about 2 minutes in all, reopen, seek, repeat; logged).
- Drivers kept on the rescue stick (`wincore::savedrivers`, `<stick>\drivers\saved\<computer>`, loaded by the rescue environment at start, used by New hardware): in the rescue environment a restore/clone first saves the packages the Windows on the target has for this PC's storage and network controllers (non-Microsoft, matched by vendor device IDs); "Save drivers to stick" / `cimg save-drivers` does the same from the running Windows (desktop) or from a chosen disk. A restore/clone that ends with boot warnings offers to open New hardware.
Owner test steps: `docs/BATCH1-TEST.md`.
Improvement batch 2 (2026-12-13, the "next tier" of `07-feature-improvements.md`):
- Rescue USB update (U1): an existing Image Rescue stick gets new rescue files only; Images partition and `drivers\` kept, nothing repartitioned.
- Rescue USB from this PC's WinRE when the ADK is missing (I1, DESIGN 9 "multiple sources"): Winre.wim copied read-only, WinRE registration never changed; USB only (an ISO needs oscdimg).
- Shrink for clone and for direct `.mrimg` restore (S1); MBR clone-shrink refused (signature twin of the temporary copy).
- MBR partitions moved by grow/shrink (P1): boot entries, drive letters and the WinRE location are rewritten to the new offsets (GPT needs nothing: GUIDs).
- Secure Boot check (P2, section 6.3/6.4): the boot manager's signing CA vs this PC's db, its Authenticode hash and certificates vs dbx; warn only, after restore/clone/boot repair in the rescue environment.
- BitLocker in the rescue environment (L1 + I3): unlock with the 48-digit recovery key (never stored or logged), then the decrypted volume is backed up (stored decrypted, as from Windows). Media carry WinPE-WMI + WinPE-SecureStartup.
Owner test steps: `docs/BATCH2-TEST.md`.

UI overhaul (2026-12-21, owner: "overhaul the UI/UX"): sidebar with a page per task (Back up, Restore, Images, Repair, Rescue media, Tools, Activity) instead of 17 equal buttons; disks as cards with a partition map (`wincore::diskview`: letter, label, used space, Windows); a grey card says why a disk cannot be written to; progress, result and log on the Activity page instead of message boxes; questions name the action on the button (`ask.rs`), red when data is lost. Still plain Win32: real controls (keyboard, screen readers) with GDI painting of our own (`theme.rs`), so it looks the same in Windows PE, where there is no theme service and Segoe UI exists in italics only (`w::font` then takes Tahoma). Light colors only; dark mode not done. The restore gates, summaries and the typed disk number are unchanged. `.mrimg` files can be verified in the GUI. Owner steps: `docs/UI-TEST.md`.

UI names and grouping (2026-12-21, owner: "a little more literal with the labelling, and more intuitive"): sidebar in groups, Backups (Back up a disk, Restore a backup, Backup files), Disks (Clone a disk, Fix Windows startup, Install Windows), Tools (Rescue USB stick, Other tools), then Progress and log. Clone and Install Windows (.wim) got their own pages. Rules: buttons say what they do ("Check for damage", "Rebuild boot files...", "Add drivers for this PC..."); the user's file is a "backup", not an "image"; steps are numbered where there are several; the line beside the main button says what comes next or why it is grey (`hint` in the GUI's `main.rs`). Names and page texts: `PAGES`, `notice`, `disk_heads`. A backup whose files changed while being read (no snapshot) now ends as "Done, with warnings".

UI layout (2026-12-23, owner: "too cluttered and polluted ... organize the UI/UX flow in such way that the elements visual organization infer it's purpose"): every page has the same three zones: title with the side actions as plain links at its right end; what to choose; a grey bar at the bottom with the hint at the left and the main button at the right (dialogs and questions have the same bar, with the warning, the typed disk number and the buttons in it). Two disk lists instead of one: `ID_LIST` for the disk that is read (blue), `ID_TARGETS` for the disk that is written (red heading and selection where it is erased). Clone shows them side by side, so the target list in its dialog is gone. A disk to overwrite is never preselected, and a choice is dropped on another page (`TARGET_PAGE`). Disks that cannot be used are small grey cards with the reason; the serial number appears only where two disks have the same model and size. Explanations sit inside the button they belong to (`Role::Tile`), the "While Windows is running" limit in one strip, compression notes in the list itself. "View files inside" and "Convert to .cimg" share one place, depending on the file. The "From" and "Onto" lines of the restore and clone confirmations are read from the disk just then, not from the list. The USB dialog starts with the stick and shows only the rows that apply. Safety checks, refusals and the typed disk number are unchanged. Demo build: `IR_DEMO=dlg-<name>` shows a dialog with scratch virtual disks, `IR_TYPED=1` the disk number field.


Safety batch (2026-12-21, from `docs/future-improvements/`; disk and VSS tests on virtual disks passed, results in `docs/SAFETY-BATCH-TEST.md`; its part B on real hardware is open):
- An image is written as `<name>.partial`, verified, then renamed: an older image of that name survives a failed, cancelled or bad backup.
- Similar chunks share a pack (2026-12-22, `imgcore::group`; no format change, older versions read it). Unique chunks wait in a window of up to 256 MiB; a chunk joins the waiting chunk it shares at least 2 of 12 content hashes with. Grouping never costs a compression thread: with little free memory it is off (`plan_memory`).
  - Measured on samples of a real Windows disk (1-2 GiB, level 17 with 64 MiB packs = 100): grouped 64 MiB 98.9-99.8 (levels 3-17), ungrouped 4 MiB level 18 101.9, grouped 4 MiB level 18 99.9-100.2. So preset max is now level 18 with 4 MiB packs, as the owner had approved on that condition: same size, 1.7 times faster, random reads 8 ms instead of 137 ms. A restore to a hard disk seeks more often (353 instead of 90 jumps in 2 GiB).
  - Cutting chunks at 4 KiB borders (P3) found fewer repeats (1.8 % more unique data) and was not built.
- Failing disks (2026-12-22, replaces "stop and offer to go on without the bad sectors"; owner decisions in `failing-disks-research.md`; `imgcore::damaged`, `imgcore::ntfsmap`, `wincore::damage`):
  - A healthy disk is read in order as before. After the first bad sector, backup and clone read the file tables, then everything healthy (jumping over damage), and the damaged places last: first from their edges, then block by block (4 KiB, or the disk's physical sector). `.mrimg` needs disk order, so there damaged places are tried where they come.
  - When only damaged places are left, the window asks "Finish now / Keep trying"; without an answer they are tried for 2 hours (`cimg backup --damaged-minutes N`). "Stop..." offers to finish too.
  - What stays unreadable is zeros in the copy. The files it damages are looked up in the finished copy, never on the failing disk (NTFS only; other file systems: size and partition). Shown in the result ("Completed with unreadable areas"), log, `.cimg` metadata (`unreadable`, `damage`) and before a restore.
  - Tables that disks keep twice are repaired in the copy when one of the two is unreadable (`imgcore::spare`): partition table (GPT), boot sector of NTFS, FAT32 and exFAT, first four records of the NTFS file table. A spare is used only when it is valid by itself and fits what can still be read and the partitions Windows sees. An MBR has no spare: its partition list is rebuilt from what Windows read earlier (no logical partitions). Startup code in sector 0 is never rebuilt. What was repaired is in the result, the log and `.cimg` metadata (`repaired`).
  - Planning, clone and shrink read the tables the same way. When Windows sees no partitions because sector 0 is bad, the partitions come from the GPT (BitLocker ones are then copied encrypted); without any table the whole disk is copied.
  - A disk that goes away is waited for and found again by model, serial, size and partitions; the job goes on by itself. A deleted snapshot ends the job, unless only damaged places were left: then what is saved is kept.
  - An image on the failing disk itself is refused at the first bad sector. Before a backup or clone the disk's own report (NVMe health log, ATA SMART) is shown; "not reported" is never called healthy.
- VSS: programs (writers) that failed are named in the result; the writers are told when the backup is complete.
- VSS retries (2026-12-22, `vss::take_snapshots`): a failure that may pass (timeouts, provider errors, a writer that was not ready) gets one more try after 30 s, with a countdown and Cancel. If it still fails and the writers may be the cause, the snapshot is taken without them; the copy is then "crash-consistent", said in the result, the log, the `.cimg` metadata (`consistency`, `writers_failed`) and before a restore. A `.mrimg` has no place for it: only its log says so. Other causes stop with cause and action. NTFS is never read live after a failed snapshot, except where Windows says that a volume cannot have one at all; the result then warns.
- FAT, exFAT and ReFS are read from the snapshot where Windows can take one. Windows refuses it for FAT/exFAT on virtual disks and Storage Spaces (tested); it worked for the FAT32 EFI partition of an internal disk. Otherwise they are read live as before, with a check for changes (FAT, exFAT) or a warning (ReFS). ReFS is stored whole. A failed FAT snapshot never costs the NTFS one.
- Before a backup: warns if the snapshot service is off or there is too little room for the snapshot.
- Dynamic disks and Storage Spaces are refused for backup and clone.
- Restore and clone write the partition table last, so an interrupted target shows as empty.
- Images with a damaged header, footer or index can still be restored.
- FAT16, FAT32 and exFAT: only used clusters are stored (`.cimg` and clone; not `.mrimg`). Any doubt about the tables means the partition is stored whole; a warning if it changed while being read.
- Data that hardly compresses gets packs of its own (2026-12-22, `group`, `codec::Probe`; no format change, older versions read it). A chunk that a level 1 try makes less than 2 % smaller is "dense"; groups with only dense chunks go into separate packs, compressed at level 1. Only from level 13 on (presets max and ultra).
  - Measured at preset max on samples of a real Windows disk (384-800 MiB, in memory, old and new alternating): 21-34 % less time and 22-26 % less CPU time, images 0-0.17 % larger, same peak memory. At a limit of 3 % images grew by 0.15-0.3 % for little more speed. At levels 3 and 9 there was no clear gain, so it is off there. How much it saves depends on how many photos, videos and archives the disk holds.
  - A restore to a hard disk seeks more often: 203 instead of 123 jumps in a sample of 416 MiB.
- Several reads at once (2026-12-22, `BlockSource::readers`, `damaged::read_ranges`; backup to `.cimg` and clone, not `.mrimg`): 8 on NVMe and virtual disks that report no seek time, results used in disk order. All others read one at a time (`disk::reads_at_once`), because nothing was measured on them.
  - With less than 1 GiB of memory free it is one at a time as well.
  - An error ends the reads at once; the first bad sector starts the rescue order with one read at a time. After a disk that dropped out is back, several reads go on. Any other error: that block is read again alone, and the rest one by one.
  - Measured on this NVMe disk: 1.3-1.5 times faster where files lie in large pieces, 1.6-1.9 times in fragmented areas (pieces up to 256 KiB); the same through a snapshot; about 45 MiB more memory. **A whole backup got hardly faster** (Fast preset, 2.3 GiB: 11.6 s instead of 12.3 s, within the noise): compression is the limit there, not reading.
  - Not known: SATA, USB, hard disks. `cimg read-speed <disk#>` compares 1, 2 and 8 reads on any disk (only reads).
- Speed: parallel verify, read-ahead, parallel `.mrimg` reading; worker count follows free RAM. The Fast preset is level 3 with long matching.
- Clones write `ImageRescue-clone.log`.

Whole-code review (2026-12-22). Same image format; what changed in behaviour:
- Backup: the packs between reader and file are limited (`mem::Gate`, `pack_room`: what the workers need plus 1/8 of the free memory, at most 2 GiB). Before, a destination slower than the source let them pile up in memory without limit.
- Macrium images: the MD5 of the metadata is checked on opening. A damaged index entry could pass for free space before, and the restore then left that block out without an error. Our own images of partitions over 3.5 TiB (blocks over 1 MiB) can be read back. Password tags with attributes are recognized. Impossible sizes are refused.
- `cimg`: an unknown option, or one without its value, is an error (`--updat` erased a stick that was to be updated). Input and output may not be the same file. `--shrink` refuses options it does not use. `salvage` fails when nothing can be restored.
- Import: refuses a missing folder, FAT32 and the source file itself.
- Boot repair: the letter Windows gives the EFI partition is removed after a failure too. MBR moves: a partition that cannot be opened is reported.
- Rescue ISO: a failed save of the WinPE image is discarded, so no mounted image stays behind; a partial ISO is deleted. "Add drivers for this PC" only takes a `drivers` folder from Image Rescue media, not `C:\Drivers`.
- Programs and DLLs of Windows are started by their full path (this program runs elevated); their output is read in the console's code page.
- Growing on an MBR disk stops at 2^32 sectors.
- Window: a check can be stopped; the log is not cut off at 30,000 characters; the backup chooser uses the list that is already known; dialogs follow a monitor with another scale.
Tested on throwaway virtual disks: backup, restore and clone in both formats, grow, export, USB write and update, boot repair on GPT and MBR. Not tested: BitLocker unlock on a 4Kn disk, a damaged ISO build, the rescue environment.

Session log (2026-12-22, owner request; `wincore::trace`, `wincore::sysinfo`): one text file per run, for finding out afterwards what worked.
- Place: `ImageRescue-logs\` on the rescue stick in the rescue environment (no stick: beside the backup in use; never on X:, which is lost), next to the program in Windows (not writable: `%ProgramData%\ImageRescue-logs`, then `%TEMP%`). `<date>-<time>-<win|pe>-<computer or model>.log`; `cimg` uses one file a day. A stick update keeps the folder; before a stick is erased its logs are copied to `from-stick\`.
- Line: `MM-DD hh:mm:ss.mmm Jn tag text`, `Jn` = job number. Written and flushed at once by its own thread; the file is not kept open (locks, pulling the stick). When the drive goes away the log goes on in memory and is written completely to the next place. No `end` line = the session was cut off.
- Computer: `pc bios cpu fw os tz svc boot power ctrl` (controllers with driver) `dev` (devices with a problem code) `disk part vol free net share smart bitlk winre`. Complete at the start, later only changes (`+` new, `~` changed, `-` gone), looked at before and after every job and when the disks are read again. During a job only disk numbers and drive letters are counted (`plug`).
- Jobs: `start stage prog` (once a minute) `gap` (15 s without progress) `damage msg log vss target cmd` (helper programs with exit code) `retry result event` (disk, NTFS, VSS, power... events of Windows during the job).
- Window: `click choose dialog` (what it showed when a button was pressed) `ask box`. `PANIC` and `CRASH` with place.
- Never in it: what is typed into a field, passwords, recovery keys. It does hold serial numbers, the computer name, IP addresses and paths.
- Tested in Windows (backup, restore, refusal, window, forced crash). Not tested in the rescue environment; every DLL needed is on the existing media.

Whole-project review (2026-12-30, findings and tests: `docs/review-2026-12-30/README.md`), behaviour that changed:
- A disk whose partitions are unknown (no table, Linux LVM/LUKS on the whole disk) is stored whole, with a warning. Free space of FAT is left out only in partitions of a FAT type.
- An unlocked BitLocker partition must hold NTFS; ReFS, exFAT and FAT inside are refused with that reason. BitLocker To Go is recognized.
- Stop during the read-back of a restore or clone: the disk is written completely, so growing and the boot entries are still done. The job ends as stopped and no FINISHED line is written.
- A source without partitions in its table is restored onto another disk size whole, or refused.
- Restoring a `.mrimg` clears the first 64 KiB of `hiberfil.sys`, as a `.cimg` backup does. A moved MBR partition gets its new start in its boot sector.
- The temporary VHDX of a shrink is attached only while the program runs; the next shrink deletes leftovers in the same work folder.
- In the rescue environment a rescue stick is never erased (an update of its rescue files stays possible), and drivers are loaded only from rescue media.
- Read retries after a dropout stop when another connected disk looks exactly like the lost one.
- `cimg`: Ctrl+C stops at a safe point; options and arguments without effect are errors; `boot-check` fails when it could not check.
  Exit codes (owner, 2026-12-30): 0 done, 1 error or stopped, 2 done with something to look at (`backup` with unreadable areas; `boot-check` and `secboot-check` that found a problem). `bitmap` was removed; `vhd-create` stays for tests.
- Owner, 2026-12-30: an unlocked BitLocker partition with FAT, exFAT or ReFS stays refused, also when only another partition of that disk matters.
- Question windows follow a monitor with another scale. `cimg` prints the warnings of a finished clone or shrink, as the window does.

Second review (2026-12-30, the files the first one left out; fixes S1 to S7):
- A Macrium backup of a disk with a partition over 28 TiB is refused before it starts (`.cimg` has no such limit): our own reader could not open it.
- A partition table with impossible sector numbers is refused. A partition that ends after its disk, or overlaps the one that grows or shrinks, is refused on a target of another size.
- A volume that does not say on which disk it lies stops every job that overwrites a disk, with the volume's name. CD drives, RAM disks, empty card readers and volumes that have just gone are left out as before.
- Restore: the memory for the read-back is reserved before anything is written; if there is not enough, the job ends there. About 60 bytes per stored chunk, 1.5 to 1.8 GB for 4 TB in use (calculated; `imgcore/tests/memory.rs` guards the figure).
- Damaged or crafted registry files, `.cimg` pack heads and `.mrimg` offsets end in an error on opening.

Third pass (2026-12-30, S10, S14, S17 to S22, S24 to S27, S31):
- Partition lists that may not show everything (overlapping entries, areas without a type, Linux extended containers 0x85, a broken chain, an unreadable list): the whole disk is copied, with a warning. Macrium backups of such a disk are refused, and so is another target size where an area without a type would be lost.
- The image that is written is the one that was confirmed: if the file was replaced since, the job ends before writing (restore, Macrium restore, shrink).
- A backup whose destination dropped out while it was written is always checked afterwards, also when the check was switched off.
- The result says what is missing: drivers or BitLocker support not on the rescue media (one faulty driver package no longer costs the others), a start check that could not be made (also: BitLocker-locked partition), damage recorded in the backup when it is checked or its files are viewed. `cimg` ends with exit code 2 for `verify`, `export-vhdx`, `clone` and `--shrink` then.
- Registry lists and hives that cannot be read, or not unloaded, are errors. Hives left loaded by an ended run are unloaded at the next one.
- Volumes: a device that has just gone (errors 433, 1617) does not stop a job; other errors are asked again twice within two seconds. When the disks in use cannot all be found, the window shows the others as "Cannot be checked whether it is in use". A rescue stick is not written when the disk of its drivers folder is unknown.
- `tools/make-kit.ps1` refuses programs built from other or uncommitted-and-gone changes and ISOs older than the program; logs in a kit folder stay.

Fourth pass (2026-12-30, S8, S9, S11-S13, S15, S16, S23, S28-S30, S32-S35):

- Read-back: a bad sector between written ranges, itself never written, no longer fails a good restore. A short answer from a network share is not taken for the end of the image.
- "Rebuild boot files": an EFI partition that an interrupted run left with the type of a data partition is found again (FAT, holds the Windows boot manager, is no rescue stick). More than one candidate, or one that cannot be opened: refused with the reason. Partitions that could not be looked into (locked with BitLocker) are named in the confirmation. A type that cannot be set back is always reported.
- Messages: warning when the disk of the destination cannot be found out; a WIM image whose size cannot be read is refused; `cimg` refuses contradicting or repeated options.
- Damaged or made-up files: impossible sizes, dates and file table positions give an error or no value, not a crash or wrong numbers.
- Windows' partition list is read and written through one aligned buffer (`wincore/drive_layout.rs`).
- Rescue stick: a disk that Windows holds offline is brought online before the last check. Its volumes may then be new; the disk and its partitions must still be the confirmed ones.
- Clone of an MBR disk with an unlocked BitLocker To Go partition that moves: its start sector is taken from the decrypted copy.
- An unfinished virtual disk that cannot be deleted is named. The rescue ISO is written as `<name>.partial`, the old one stays until the new one is complete.
- While a job runs in the window, Windows asks before a restart, shutdown or sign-out; this ends with the job. Not for `cimg`: Windows allows it only to programs with a visible window.

## 11. Build order

Image engine -> restore engine -> ISO builder -> GUI. Implementation must run from an elevated session.
