# Tests on virtual disks

Elevated PowerShell, repo root, after `cargo build --release`. `tools\vdisk.ps1` creates, partitions,
restores and clones, and proves before each change that the target is its own VHDX file. It stops when a disk
is attached that is neither virtual nor one of the two internal models named in the script. On another PC,
tell the owner which model it stopped at and let them confirm it is an internal disk before you add it.

Its files are in `%LOCALAPPDATA%\Temp\image-rescue-vdisk`. For what it cannot do (disks without a table, offline
disks), create the VHDX yourself in a folder of its own and use the disk object, never a typed number:
`$d = Get-Disk -Number (Get-VHD $path).DiskNumber`, then check `$d.BusType -eq 'File Backed Virtual'` and `$d.Location -eq $path`.

Keep disks at 1 to 4 GB with a few hundred MB of files, delete each group's files before the next, and
write the result into the last column. "Compare files" = SHA-256 of every file on both sides, and `chkdsk` without errors.

| # | Covers | Do | Passes when | Result |
|---|---|---|---|---|
| V1 | regression, B4 | GPT disk with NTFS, FAT32 and exFAT. Back up to `.cimg` and to `.mrimg` (needs a first partition at sector 63 or later, see SAFETY-BATCH-TEST A). Restore both onto a second VHDX, clone onto a third, repeat one restore with `--grow 1` onto a larger one. | Files equal every time. The target is shown before the image is verified. A second restore writes only what differs. | |
| V2 | N1 | `cimg vhd-create <path> 268435456`, then `cimg plan <n>`. Repeat with an empty GPT disk of the same size. | First: "the whole disk is copied", data = 256 MiB. Second: about 2 MiB of data. | |
| V3 | R1 | Back up the first disk of V2 to `.cimg`; `restore-disk` onto a blank VHDX of 512 MiB, then onto one of 128 MiB. | Larger: written and read back (first 256 MiB equal). Smaller: refused, nothing written. | |
| V4 | N2 | MBR disk of 4 GB made with a `diskpart` script that starts with `select vdisk file="<path>"`: one primary partition, 500 MB free, an extended partition with three logical ones, 300 MB apart. Back up, restore onto a blank VHDX of equal size. | All logical partitions are back, files equal. | |
| V5 | R3 | NTFS volume (no drive with Windows on it) with a 1 MiB file `hiberfil.sys` in its root filled with 0x5A, back up to `.mrimg`, restore. | The first 64 KiB of the restored file are zero, the rest is 0x5A. All other files equal. | |
| V6 | R4 | MBR disk with two NTFS partitions of 500 MB. `restore-disk --grow 1` onto a disk 1 GB larger. | The u32 at 0x1C of partition 2's first sector = its offset / 512. Both volumes mount, `chkdsk` clean. | |
| V7 | T2, T8 | Blank VHDX, 20 GB dynamic. `Set-Disk -InputObject $d -IsOffline $true`. `cimg wim-apply <wim> 1 <n> --yes` with the ADK's `winpe.wim`. Keep this disk for V12 and V13. | Ends without error, disk online, Windows folder and boot files there. | |
| V8 | T3 | Mount a scratch volume in the folder `mnt` of the current folder, put an image there. `cimg restore-disk mnt\a.cimg <number of that same disk>`, **without** `--yes`. | "REFUSED: disk n holds the image file". | |
| V9 | J1, J8 | a) Keep a file open for writing on a volume of the target and restore onto it with `--yes`. b) `cimg clone <a> <b> --yes --no-vss`. | a) If the volume cannot be locked: "nothing was written", no STARTED line in the `.restore.log`, old files intact. b) The result has the "without a snapshot" warning. | |
| V10 | J2, B3 | a) `cimg backup`, one Ctrl+C while it writes. b) `restore-disk --grow 1 --yes`, Ctrl+C during the read-back. c) The same for a clone whose source has made-up bad sectors (`analyze::TEST_BAD`, `TEST_BAD_ON`). From a script, use a small Rust program outside the repo whose `JobUi` sets the cancel flag at the first `Stage::Verify` progress. | a) Stops within seconds, no `.partial` left. b) The error text has a "Grow:" line, the volume is grown, files equal, no FINISHED line. c) The text has "WARNING:" with the unreadable areas. | |
| V11 | J3, J4, J9 | Image of a 4 GB disk with 500 MB of files, 2.5 GB target. a) `--shrink auto` without `--yes`. b) With `--yes`; kill that `cimg` by its process ID during step 1. c) Repeat to the end. d) `--shrink auto` onto a target where the partitions fit. | a) "now: partition" lines. b) The temporary disk disappears. c) The leftover `ImageRescue-shrink-*.vhdx` is gone, files equal, result says "deleted". d) Refused with "fit on disk". If b) or the read-only attach of step 3 fails, revert J3 alone and report it. | |
| V12 | B2, B11, T8, T9 | `cimg boot-check 99`, `secboot-check --disk 99`, `bitlocker-unlock 99`. `cimg boot-check` and `boot-repair --yes` on the disk of V7. | The first three: error, exit code 1. Repair: finishes, and the EFI partition has its type `C12A7328-...` again. | |
| V13 | B1 | `cimg prepare-hw <n>` on the disk of V7, first without `--yes`. Then with a folder of one inbox-class driver. | Each controller has a driver line; services are the controller's own, `storahci` and `stornvme`. With `--yes`: `Start` = 0 and no `StartOverride` in the offline hive. | |
| V14 | N3, G13 | NTFS volume on a VHDX encrypted with BitLocker (password protector), locked: open the clone in the GUI. Then unlocked: back up. If Windows allows it there, the same with FAT32 inside. | Locked: the recovery key is asked for. Unlocked NTFS: backed up decrypted. FAT32: refused, "is an unlocked BitLocker drive with FAT32 on it". | |
| V15 | GUI | `ImageRescue.exe` elevated, with a VHDX as target. Go through: chosen disk detached and another attached before "Restore" (G3); USB window after plugging or attaching (G2) and with a blank disk (T7); Esc in the log (G5); Enter in a fresh restore confirmation (G6); stop question left open until the job ends, then a new job (G1); network folder with a server that does not exist (G4); "View files inside" onto an existing name (G12); list after "Search again" (G10); a refused target (G14); "Same size as a backup" with a `.mrimg` (G17); typing in the file fields (G8). | The behaviour in FINDINGS.md. In G6, Enter leaves the dialog without writing. The window never says "not responding". | |
| V16 | T4, T10 | Ask the owner first (about 2 GB). `cimg rescue-iso` twice, the second started while the first builds. | The second ends with "another Image Rescue program is building"; the first finishes, and its summary names the signer. | |
| V17 | B8 | After any new commit, `tools\make-kit.ps1` without a build. | Refuses: "was not built from". | |

The rescue environment can be tested in a Hyper-V VM on scratch VHDX files, booted from the ISO of V16
(allowed by the owner 2026-12-13): T1, T6, B6, J5, J10. What you do not test there goes to the owner in part C of OPEN-WORK.md.
