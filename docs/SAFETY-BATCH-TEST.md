# Safety batch (2026-12-21): tests that need administrator rights

Part A was run on 2026-12-21 in an elevated session: A1-A10 passed, A11 was not run (see results).
Part B is open.

## A. Claude, in an elevated session, on throwaway VHDX files only

Use `tools/vdisk.ps1` (it checks that the target is its own VHDX file). Otherwise get the disk number
with `(Get-VHD path).DiskNumber` right before every write. Never use
`--allow-physical`.

| # | Test | Pass when |
|---|---|---|
| A1 | `cargo test --release` for the whole workspace | all pass, including `regf` and the gui |
| A2 | NTFS VHDX: backup, restore onto a second VHDX | same files (hashes), `chkdsk` clean |
| A3 | Same with FAT32 and exFAT partitions formatted by Windows | same files, `chkdsk` clean, far less stored than the partition size |
| A4 | Write to the FAT32 partition while it is backed up | warning "was changed while it was being read" |
| A5 | Backup over an existing image; cancel it, then let one finish | cancelled: old image still verifies; no `.partial` left when cancelled while writing (cancelled during the check: the unchecked image is kept as `.partial`, and the message says so). Finished: replaced |
| A6 | Cancel a restore half way | target shows no partitions; a second restore finishes and verifies |
| A7 | `vssadmin list writers` during a backup, and the backup log | no false writer warnings; VSS indices and states right |
| A8 | Small shadow storage, overwrite a lot during a backup | stops with "Windows deleted the snapshot", also when bad sectors are skipped |
| A9 | Clone VHDX to VHDX | `ImageRescue-clone.log` beside the program, target boots or mounts |
| A10 | Dynamic disk and Storage Spaces pool made of VHDX files | both refused, with the right reason |
| A11 | Size test on a real NTFS disk (read only): `max` with 64 MiB packs against level 18 with 4 MiB packs | decides A1/A2 of `future-improvements/format-v2-research.md`; the defaults stay as they are until then |

### Results of part A (2026-12-21)

- A2, A3, A9: 536 files on NTFS, FAT32 and exFAT, same hashes and dates after restore and clone,
  `chkdsk` clean. Stored: 300 MiB of a 1.46 GiB FAT32, 325 MiB of a 1.46 GiB exFAT. Clone log written.
- A4: warning given. A5: old image byte-identical after both cancels, replaced after a finished one.
- A6: cancelled at 55 % on a blank disk: no partitions; the second restore gave the same files.
- A7: 10 writers, all "no error", no warning in the log.
- A8: stops with "Windows deleted the snapshot", with and without `--skip-bad-sectors`, nothing left
  behind. If Windows drops the snapshot after the partition was read, the image is good (files compared).
- A10: a real pool member is refused. Windows does not convert a file-backed virtual disk to dynamic,
  so detection was tested with the partition types (GPT LDM data, MBR 0x42): refused. A real dynamic
  disk was not tested. The virtual disk *on top of* a pool is accepted by `plan`; only an empty one
  was tried, no backup of it was made.
- A11: run 2026-12-22 on samples of a real Windows disk, after similar chunks were grouped: same size
  (99.9-100.2 %), so `max` now uses 4 MiB packs at level 18. Numbers: DESIGN 10b.
- Seen on the way: `.mrimg` output is refused for GPT disks whose first partition starts inside the
  first 63 sectors. Windows does that on data disks it initializes itself (reserved partition at
  sector 34). Known limit of the writer; `.cimg` works.

## A2. Snapshot retries, on virtual disks (2026-12-22)

- Forced timeout (`vss::TEST_FAIL`): countdown, then a snapshot without the running programs. Backup,
  `.mrimg` and clone carry the crash-consistent warning; restored files identical, `chkdsk` clean.
- Forced "not enough room", and a really full NTFS volume: stops and says why. The question before the
  backup already warned.
- Cancel at several moments, in the countdown too: back within about 1 second, nothing left behind, the next snapshot works.
- FAT32 and exFAT on virtual disks and on a Storage Space: Windows refuses (0x8004231F), read live.
  FAT32 EFI partition of the internal Windows disk (only read): snapshot taken, same bytes as the disk.
- ReFS (55 GB Dev Drive) backed up while being written to, restored: 51 files identical.
- Not tested: a program that really fails (only forced), exFAT from a snapshot, USB drives.

## B. Owner, on the test machine

1. Back up a disk to an image name that already exists. The question says the old image is replaced
   only after the new one is verified.
2. Restore onto the spare disk and start it.
3. If there is an old disk with bad sectors: back it up (as the source only), to another disk. The program
   saves the healthy areas first, then asks "Finish now / Keep trying". The result says "Completed with
   unreadable areas" and names the damaged files. Do it once with a USB disk and unplug it for 10 seconds
   in the middle: from the rescue stick the backup must go on by itself; in Windows it may end with
   "Windows deleted the snapshot".
4. If there is an internal disk with an exFAT or FAT32 data partition: back it up while copying files
   onto that partition. The log (`<image>.backup.log`) shows `[snapshot]` behind the partition, and there
   is no "was changed while it was being read". Do the same with a USB drive and note what its log says.
