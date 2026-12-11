# Research 03 - Macrium engine and rescue-media builder (static behavior hints)

Date: 2026-12-11. Clean-room: observations about what the shipped binaries reference. No decompilation, nothing executed, no `.mrimg` analysis. Method: REA `inspect_pe_imports`; keyword and constant scans of the extracted binaries (`ReflectBin.exe`, `RMBuilder.exe`) from the MSI cabinets. String and constant hits are hints, not proof of runtime behavior; absence of a string does not prove absence of a feature.

## A. Imaging engine (`ReflectBin.exe`, 70 MB, x64)

Observed:
- **Compression**: zlib 1.2.11 (deflate) is statically linked. Image options in the backup-definition XML: `compression level: 0 none, 1 medium, 2 high` (only three levels). No LZ4, zstd, LZMA or bzip2 markers found. Hint: Macrium's best level is deflate-class. Our max preset (CDC dedup + zstd/LZMA2, large window) should compress clearly better.
- **Free-space handling**: the engine issues `FSCTL_GET_VOLUME_BITMAP` (NTFS free-cluster bitmap), plus `FSCTL_GET_RETRIEVAL_POINTERS` and `FSCTL_SET_SPARSE`. The XML has an "Intelligent sector copy (full disk images only)" switch and sparse ranges (`<start sparse="Y">`). Confirms the design: image only used clusters.
- **Exclusions**: hard-coded `pagefile.sys`, `hiberfil.sys`, `swapfile.sys` handling. Matches our design (skip contents, clear hiberfil resume state on restore).
- **Dedup**: a `CImageFileDedup` class and a "Deduplication" option exist, so Macrium has some dedup. Details unknown.
- **Integrity/crypto**: AES via its own `AESDll.dll`; OpenSSL (SHA-256, BLAKE2) statically linked, also libcurl 7.69 and an SSH library (network targets, updates). `WINTRUST` imported for signature checks.
- **Disk layout APIs on restore**: `IOCTL_DISK_GET_DRIVE_LAYOUT_EX`, `IOCTL_DISK_CREATE_DISK`, `IOCTL_DISK_UPDATE_PROPERTIES`, `IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS`, `IOCTL_DISK_GET_LENGTH_INFO`, `IOCTL_STORAGE_QUERY_PROPERTY` (immediate constants present); plus lock and dismount volume (`FSCTL_LOCK_VOLUME`, `FSCTL_UNLOCK_VOLUME`, `FSCTL_DISMOUNT_VOLUME`). We need the same family of calls.
- **File naming**: temp suffixes `.mrimg.tmp`, `.mrbak.tmp`, `.mrex.tmp`; max destination file size is a setting (splitting). We never split (design decision).
- **CBT**: a Changed Block Tracking driver and bit-compare code. Out of scope for v1.
- **UI**: native Win32 with its own theme DLL (`ReflectTheme.dll`), GDI+, UxTheme; MFC-style dialogs; WebView2 for some panels. Consistent with our plain-Win32 GUI plan.
- **Filter manager**: `FLTLIB.DLL` import (talks to the Image Guardian minifilter). Out of scope.

Not established: block size, chunk/compression container layout, how dedup works, how VSS is invoked (VSS client calls are probably through the separate VSS helper binaries), whether the 2 `GET_VOLUME_BITMAP` hits are on the live-volume path or the offline path.

## B. Rescue builder (`RMBuilder.exe`, 32 MB, x64)

Observed:
- **Sources**: builds from the machine's `WinRE.wim` (default) or from WAIK/ADK components shipped in `WAIKFiles.cab` (PE 3, 4, 5, 10 flavors, both x86 and x64 internally). Extracts Microsoft tools from that cab per an embedded XML: `oscdimg`, `etfsboot.com`, `efisys*.bin`, `bcdboot`, `bcdedit`, `bootsect`, `dism`, WinPE optional-component cabs (fonts, legacy setup, etc.).
- **Driver injection**: offline with **DISM** `/Image:<mount> /Add-Driver /Driver:<path> /ForceUnsigned`, using `wimgapi` (`WIMMountImage`, `WIMUnmountImage`, `WIMApplyImage`, `WIMCaptureImage`) for mounting. No `drvload` string. It enumerates the host's PCI devices (`VEN_xxxx&DEV_xxxx`, class code matching, registry `...\RescuePE\Devices\VEN_%x&DEV_%x.PCI`) and copies matching host driver packages into `Drivers\<class>\VEN_..._DEV_...` on the media.
- **Shell in WinPE**: removes any existing `Winpeshl.ini` and writes its own, so the Macrium restore UI starts as the PE shell.
- **ISO**: `oscdimg` produces the ISO (BIOS `etfsboot.com`, UEFI `efisys*.bin`); a burn library is used for discs. The installer's resources also contain the pieces to write USB boot sectors itself (MBR code, FAT32 and NTFS boot sectors), i.e. direct USB creation.
- **Secure Boot / BitLocker messaging**: strings warn when Secure Boot is disabled and BitLocker auto-unlock cannot work ("Secure Boot has been disabled. Either Secure Boot must be re-enabled, or BitLocker..."). No `PCA 2023` or `UEFI CA` strings were found: the shipped v8.0.6353 builder predates the 2023 certificate transition.
- Warnings about initializing disks as MBR with diskpart exist for some paths.

## C. Implications for our design

1. **Compression**: hypothesis, not a result. zlib is present and no other codec string was found, but strings can be stripped or built differently, so Macrium's real best level is unproven. Whether we beat Macrium "High" is what our own benchmark must show: zstd (long window, level 19-22) vs LZMA2 on this PC's real data.
2. **Used-cluster map**: `FSCTL_GET_VOLUME_BITMAP` on the VSS snapshot volume is the correct primitive; use `FSCTL_GET_RETRIEVAL_POINTERS` to locate and skip pagefile/hiberfil/swapfile extents.
3. **Rescue drivers**: use **both** methods: offline DISM `/Add-Driver` at ISO build time (reliable, what the market leader does) for per-machine profiles, and `drvload` from a `drivers\` folder at boot for last-minute additions. Update DESIGN.md section 4.
4. **Shell**: replace the WinPE shell via `winpeshl.ini` so our restore tool launches automatically.
5. **ISO build**: use `oscdimg` from the user-installed ADK (we do not redistribute ADK bits). Macrium bundles them under its own license; we will not.
6. **WinRE vs ADK WinPE** (open decision, see DESIGN.md section 9): Macrium defaults to WinRE.
7. **Per-machine hardware profile**: match builder-PC devices by PCI ID and copy host drivers (Wi-Fi, USB/Thunderbolt) into the media. This is a useful v1.5 candidate; v1 keeps the manual `drivers\` folder plus optional profile.

## D. Still unknown (needs elevated or runtime work)

- boot.wim contents (how WinRE is customized): needs an elevated DISM mount or a WIM extractor; may be done later in a VM.
- Real restore-time UX, wording and flow of Macrium's rescue UI: needs runtime observation in a VM (planned: install in a Hyper-V VM, screenshot flows, no tracing of licensing).
