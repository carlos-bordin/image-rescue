# Research 02 - Macrium Reflect v8.0.6353 (Free) - static analysis

Date: 2026-12-11. Policy: clean-room (see DESIGN.md section 10). Static only: nothing from Macrium was executed. Behavior and architecture are documented here; no Macrium code or file format is reused.

Targets: `docs/v8.0.6353_reflect_setup_free_x64.exe` (sha256 968897c1...8448), `docs/MacriumRescue.iso` (sha256 a7928dff...f901).
Tools: REA (`inspect_artifact`, `inspect_pe_overlay`, `inspect_pe_certificates`, `inspect_pe_imports`, `inspect_pe_resources`), Windows read-only ISO mount, PE resource extraction by `LoadLibraryEx(LOAD_LIBRARY_AS_DATAFILE)`, Windows Installer database opened read-only, WIM header parsed with Python.

## A. The installer

- x64 PE, 176 MB. Only 2.2 MB is code; 172 MB is `.rsrc`, which carries the payload. Authenticode signed by Paramount Software UK Ltd (GlobalSign EV). Imports 24 DLLs / 558 functions, all standard Win32 (msi, setupapi, wininet/winhttp, etc.). It is a bootstrapper around an MSI.
- Embedded resources: one 152 MB **MSI** (compound file), one 3 MB EXE (helper), 4 `PSMOUNTER` driver binaries (psmounterex.sys and psvolacc.sys, two builds each, v7.0.2090), 31 `DAT` blobs, 2 EULA RTFs.
- `DAT` blobs are **boot building blocks the builder writes itself**: two 440-byte MBR boot-code blocks, FAT32 and NTFS boot sectors (8 KB each), two 1.44 MB FAT boot images (efisys), `etfsboot`-style 4 KB loader, `boot.sdi`, two registry hives (`regf`, BCD templates), four EFI boot managers (1.6 MB and 1.3 MB, two flavors), old `WIMGAPI.DLL` x2 (Win7 SP1 and Win7 RTM builds), and an XML (`<downloads>`) describing downloadable PE component options (PE 3 WAIK, PE 4/5/10 builds of WADK).
- Take-away: Macrium writes bootable USBs **itself** (MBR code, partition boot sectors, BCD, bootmgr) and also supports building from WAIK/WADK (PE3 to PE10). It does not depend on Rufus.

## B. The MSI (product architecture)

Product: "Macrium Reflect Free Edition", manufacturer Paramount Software (UK) Ltd., 3 cabinets (`Reflect.cab`, `LibFiles.cab`, `WAIKFiles.cab`). 64 files. Components (by size):

| Component | Role (inferred from name, size, MSI tables; not from code) |
|---|---|
| `ReflectBin.exe` (70 MB) | main imaging/restore engine |
| `ReflectUI.exe`, `Reflect.exe`, `xReflect.exe` | UI and launchers (MFC dialog resources in installer; WebView2 present) |
| `MacriumService.exe` | Windows service "Macrium Service": scheduling and communication (auto start, own process) |
| `RMBuilder.exe` (32 MB) | **Rescue Media Builder** |
| `WAIKFiles15x64.exe` (196 MB) | bundled WAIK/ADK components so media can be built without a download |
| `MRVerify.exe` | image verification |
| `Consolidate.exe` | merge incrementals/differentials |
| `viBoot.exe` + `mrvdp.sys/.inf`, `mrvhdx.sys`, `mrvmdk.sys`, VBox/Hyper-V helpers | boot an image as a VM (feature "viBoot") |
| `mrcbttools.exe`, `mrcbtca.dll` | Changed Block Tracking driver install tooling (feature "CBT") |
| `MIGPopup.exe`, `mrigca.dll` | "Image Guardian" filter driver protecting backup files (feature "MIG") |
| `psmounterex.sys`, `PSVolAcc.sys` | kernel drivers: image mount and volume access |
| `VSSSvr.dll`, `vssfixx64.exe` | VSS integration and repair |
| `AESDll.dll` | encryption |
| `PrimoBurner64.dll` | optical burn (ISO) |
| `ReflectUpdater.exe`, `ReflectMonitor.exe`, `MacriumBackupMessage.exe`, `ToastNotify`, `OAuth2` | update, tray/monitor, notifications, account sign-in |
| `RShellEx.dll`, `RContextMenu.dll` | Explorer integration |

Features offered at install: Reflect (app), viBoot, CBT, Image Guardian, shortcuts. Custom actions are standard-installer plumbing: licensing, service and driver install, language setup, check "no mounted drives" before upgrading the virtual disk driver.

Relevance to v1 (see DESIGN.md):
- Confirms scope map: scheduling, incrementals, mounting, viBoot, CBT and Image Guardian are all separate, kernel-driver-backed products. All are v1 non-goals.
- A **Windows service** plus UI split is how Macrium does background work. v1 has no scheduling, so a single elevated process is enough.
- Verify and consolidate are separate executables, supporting our "verify is first-class" decision.

## C. The rescue ISO

- ISO 9660 + UDF hybrid ("Rescue" label), 533,754 sectors, El Torito present; **BIOS** (`Boot\etfsboot.com`, `bootmgr`) and **UEFI** (`efisys*.bin`, `EFI\Boot\bootx64.efi`) from one image. **x64 only.**
- One `sources\boot.wim` (906 MB, LZX, 1 image, 3.6 GB expanded, 24,742 files). WIM metadata: *"Microsoft Windows Recovery Environment (amd64)"*, build 10.0.22621.6197 (Windows 11 22H2 servicing). That is **WinRE**, not ADK WinPE.
- `RMBuilder.xml` (build manifest, v8.0.6353): `CustomWim=0` (uses the machine's own WinRE), `PEVersion=1`, options: BitLocker + auto-unlock, iSCSI, network profiles, Wi-Fi, LegacyEFI, LegacySMB, `PromptForISOToBoot`, `MultiBootUSB`, `TechniciansUSB`, `usbhostcopy`. Version file: `8.0.6353 2021/11/06`.
- **Per-machine drivers**: `Drivers\Wifi\VEN_8086_DEV_A0F0\...` and `Drivers\USB\VEN_8086_DEV_9A1B\...` (Intel Wi-Fi and Thunderbolt) copied from the building PC by PCI ID. This is exactly the "rebuild for specific hardware" model the user asked for.
- Boot files: `bootx64.efi` and `bootmgfw.efi` signed "Microsoft Windows" by **Windows Production PCA 2011**; no `Windows UEFI CA 2023` string. The root `bootmgfw.efi` has a different hash from the `EFI\` copy. `SecureBootRecovery.efi` also present. So this ISO is a 2011-signed boot chain, unmodified.

Relevance:
- Validates: x64-only rescue, BIOS+UEFI hybrid, Secure Boot via unmodified Microsoft binaries, per-machine drivers loaded from a media folder.
- **Deviates from our design**: Macrium builds from the machine's **WinRE** (no ADK download, large inbox driver and Wi-Fi/BitLocker support), and can also build from WAIK/WADK. See open decision in section E.
- The 2011-signed chain on a late-2025 build confirms the 2011/2023 transition issue is real for vendors too (design section 6 stays).

## D. Not yet examined

- Contents of `boot.wim` (needs an elevated DISM mount or a WIM extractor): how Macrium starts its restore UI inside WinRE, which files it adds, how drivers are loaded (drvload vs injected).
- `ReflectBin.exe` / `RMBuilder.exe` code: imaging APIs (VSS, volume bitmap IOCTLs), compression and image format behavior. Section F tracks this.
- The `.mrimg` format: deliberately **not** analyzed (clean-room policy).

## E. Open decision surfaced by the research

Macrium's choice of WinRE suggests offering **two rescue sources**: (1) local WinRE of the build machine (no ADK needed, smaller, ships with wide driver coverage, includes Wi-Fi/BitLocker support) and (2) ADK WinPE (cleaner, controllable, 2023-signed variant via `/bootex`). Needs the user's decision; recorded in the session, not yet in DESIGN.md.
