# Findings

Reviewed at `b582d45`. The patch of finding `N1` is the file in `patches/` whose name contains `-N1-`; its
diff is the exact change and is not repeated here. Line numbers would go stale: search for the function names in the diff.

**Sure** = "yes": the fault follows from the code or was reproduced. "likely": the mechanism is in the code, but
the effect in practice was never seen.
**Tested** = what covers the fix. "unit": a test in the patch. `V..`: test of VHD-TESTS.md that is still to
be run. "owner": part C of OPEN-WORK.md. "read": only compiled and read, no test covers it.

## Severity high: data loss, or a job that reports success wrongly

| ID | Problem | Sure | Tested |
|---|---|---|---|
| R1 | An image of a disk with no entries in its partition table, restored onto a disk of another size, wrote nothing and reported success. Now copied whole onto a larger disk, or refused. | yes | unit, V3 |
| N1 | A readable disk on which Windows lists no partitions (wiped table, LUKS, LVM, ext4 without a table) was backed up as its first and last MiB, without a warning. Now stored whole, with a warning. The patch also holds N2 (medium): the first table sector of an extended partition could be missing, and with it all logical partitions. | yes | unit, V2, V4 |
| B1 | "Add drivers for this PC" did not know the drivers Windows itself has for RAID and IDE controllers (`iaStorAVC`, `intelide`, `atapi`), so they were not set to start at boot: INACCESSIBLE_BOOT_DEVICE after a move to such a PC. | yes | unit, V13, owner |
| W1 | Every compressed pack waiting to be written kept its worst-case buffer (about 64 MiB), while the memory plan counted only the bytes used. | yes | unit |

## Severity medium

| ID | Problem | Sure | Tested |
|---|---|---|---|
| W2 | Wrong chunk lengths in the INDEX record were not noticed by verify. Now compared with the pack tables. | yes | unit |
| W3 | The table of known chunks (128 bytes per chunk) was missing in the memory plan. | likely | read |
| W4 | Progress stood still over zero areas while backing up. | yes | unit |
| R2 | A damaged META record stopped a restore after the target had been wiped. | yes | unit |
| R3 | Restoring a Reflect image kept the old hibernation header; Windows may resume an outdated session. Now the first 64 KiB of `hiberfil.sys` are zeroed. | likely | partly unit, V5 |
| R4 | A moved MBR partition kept its old start in its boot sector (0x1C). | yes, boot effect not seen | unit, V6 |
| R5 | Progress stood still while zeros were written. | yes | unit |
| R6 | `cimg salvage` called images restorable that were not. | yes | read |
| N3 | BitLocker To Go was taken for FAT32. An unlocked BitLocker partition with ReFS, exFAT or FAT inside was treated as if locked. Now recognized; without NTFS inside refused with the reason. **Changes behaviour: owner question Q1.** | likely | unit, V14 |
| N4 | An old FAT boot sector under another system (Linux RAID) decided what is stored. Free space of FAT is now left out only in partitions of a FAT type. | likely | unit |
| N5 | Before a restore, damaged files whose names were not kept were left out of the count. | yes | read |
| T1 | In the rescue environment the running rescue stick could be erased. | yes | unit, owner |
| T2 | Installing Windows onto an offline disk failed after the disk was erased. | yes | V7 |
| T3 | A relative image path protected the disk of Windows instead of the disk the image is on. | likely | V8 |
| T4 | A second program instance deleted rescue media the first one was still building or writing. | yes | V16 |
| T5 | After a dropout, reading could go on from another disk that looks exactly the same. | yes, rare | unit |
| T6 | In the rescue environment a backup on a network PC with the same volume serial number was refused. | yes | owner |
| T7 | The USB window froze for about 10 s when a disk without volumes was chosen. | yes | V15 |
| J1 | "The target disk is now incomplete" was said when nothing had been written. | yes | unit, V9 |
| J2 | Stopping the read-back skipped growing and the boot entries, and hid unreadable areas. | yes | V10 |
| J3 | A killed shrink left its temporary virtual disk attached and on the drive. | yes; attaching without the permanent flag is new on every Windows | V11 |
| J4 | The confirmation of a shrink did not show what is on the target, nor the boot-mode and disk-health warnings. | yes | V11 |
| B2 | A boot check that could not be made was reported as "no problem found". | yes | V12 |
| B3 | Ctrl+C killed `cimg` in the middle of a write, without cleaning up. | yes | V10 |
| B4 | `cimg restore-disk --yes` verified for hours before it showed that the target is refused. | yes | V1 |
| B5 | `cimg usb-write` ignored options that work only with `--build`, and `--no-data` with `--update`. | yes | unit |
| B6 | The rescue environment loaded drivers from a `drivers` folder on any drive. DESIGN.md says only rescue media. | yes | unit |
| B8 | A kit could carry the name of a commit its programs were not built from. | yes | V17 |
| G1 | A "Stop the restore?" question left open could stop the next job. | yes | V15 |
| G2 | The USB window offered the disks of the last reload. | yes | V15 |
| G3 | The chosen disk was used by number; after a swap the number can belong to another disk. | yes | V15 |
| G4 | The window froze while a network folder, a recovery key, a `.wim` or the drives were read. | yes | V15 |
| G5 | Esc in the log or result box closed the program. | likely | V15 |
| G6 | Enter in a fresh confirmation started the write (virtual disks: no number is typed). | likely | V15 |
| G7 | Questions and dialogs opened on the main monitor instead of the program's. | yes | owner |
| G8 | Two file fields accepted typing and ignored it. | yes | V15 |

## Severity low

| ID | Problem | Sure | Tested |
|---|---|---|---|
| W5 | A lost destination was waited for twice (about 2 minutes each). | yes | read |
| W6 | Cancel was not seen while waiting packs were written. | yes | read |
| W7 | Free memory ignored the commit limit. | likely | read |
| W8 | Many small extents cost one 1 MiB buffer each. | yes | existing tests |
| W9 | FORMAT.md and comments did not match the code. | yes | - |
| R7 | Password tags with attributes in `.mrimg` files were not recognized. | yes | unit |
| R8 | `.mrimg` files with a recorded path of 255 characters or more could not be read. | yes | unit |
| R9 | `cimg restore` refused damaged images that `restore-disk` accepts. | yes | read |
| R10 | Wrong wording about partitions missing in a `.mrimg`. | yes | - |
| N6 | Planning time grew with the square of the fragments of the page file. | measured | unit |
| T8 | Disk identity was checked on one handle and written through another. | yes | V7, V12 |
| T9 | Boot repair gave up its safety net before the last step. | yes | V12 |
| T10 | The media summary named the expected signer, not the one found. | likely | V16 |
| J5 | After an MBR shrink the target could stay offline. | likely | owner |
| J6 | `--password=x` was written to the session log. | yes | unit |
| J7 | The log said the unfinished image was deleted also when it was not. | yes | unit |
| J8 | A clone made without a snapshot ended without a warning. | yes | V9 |
| J9 | `--shrink` ran also where the partitions fit as they are. | yes | V11 |
| J10 | In the rescue environment the session log could settle on the RAM disk. | yes | owner |
| J11 | The shrink step did not say that Stop waits for it. | yes | - |
| B9 | Filter drivers of a driver package were set to start at boot too. | yes | unit |
| B10 | `cimg` ignored extra arguments and some options without effect. | yes | unit |
| B11 | `secboot-check` and `bitlocker-unlock` hid read errors. | yes | V12 |
| B12 | Of a boot manager with two signatures only the first was judged. | yes | unit |
| B13 | Registry changes that were not saved were reported as done. | yes | read |
| B14 | A damaged registry hive could keep the reader busy for minutes. | likely | existing tests |
| G9 | A `.mrimg` backup lost its percentage after the first bad sector. | yes | read |
| G10 | A new search lost the chosen backup. The patch also holds G11: a folder connected during a search was missed. | yes | V15 |
| G12 | "Replace it?" was asked for virtual disks, which are never replaced. | yes | V15 |
| G13 | A clone did not ask for the BitLocker recovery key. | yes | V14 |
| G14 | A refused restore still asked for a disk number. | yes | V15 |
| G15 | List columns did not follow a change of the monitor's scale. | yes | owner |
| G16 | Explorer and cmd were started without a full path, by a program that runs as administrator. | yes | V15 |
| G17 | Leftovers in the GUI. "Same size as a backup" now takes `.mrimg` too. | yes | V15 |

## No fault, but patched

| ID | Change |
|---|---|
| X1 | The registry hive test skips without administrator rights and removes what it makes. |
| X2 | `cargo test` with an optimized test profile (overflow checks stay on): the slowest test program went from 67 s to 18-27 s. `target\` grows by about 1 GB. |
| P3 | Three struct fields nobody reads are gone. |
| D1 | DESIGN.md 10b describes the changed behaviour. |

## Patches that needed more (tests on virtual disks, 2026-12-30)

| ID | What was missing | Commit |
|---|---|---|
| R1 | A disk without any table (first sector not signed) was still refused on a larger disk: only a signed, empty table was covered. A GPT that lost its first sector stays refused. | a766768 |
| J3 | Every shrink stopped before step 3: the temporary disk was detached by its path while the program held the file open. Nothing had been written to the target. | 96695ba |
| J8 | The window showed the warnings of a finished clone, `cimg` did not. | 4f6a80c |

## What the review did not find or could not judge

- No route by which a disk other than the confirmed one is written, apart from the cases above (G3, T3, T5, T8).
- Memory of a restore at several TB: estimated 1.8 GB for 4 TB in use, not measured.
