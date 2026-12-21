# Safety batch (2026-12-21): tests that need administrator rights

Nothing below has been run yet: the session that wrote the code had no administrator rights. Only
the tests on ordinary files passed.

## A. Claude, in an elevated session, on throwaway VHDX files only

Get the disk number with `(Get-VHD path).DiskNumber` right before every write. Never use
`--allow-physical`.

| # | Test | Pass when |
|---|---|---|
| A1 | `cargo test --release` for the whole workspace | all pass, including `regf` and the gui |
| A2 | NTFS VHDX: backup, restore onto a second VHDX | same files (hashes), `chkdsk` clean |
| A3 | Same with FAT32 and exFAT partitions formatted by Windows | same files, `chkdsk` clean, far less stored than the partition size |
| A4 | Write to the FAT32 partition while it is backed up | warning "was changed while it was being read" |
| A5 | Backup over an existing image; cancel it, then let one finish | cancelled: old image still verifies, no `.partial` left. Finished: replaced |
| A6 | Cancel a restore half way | target shows no partitions; a second restore finishes and verifies |
| A7 | `vssadmin list writers` during a backup, and the backup log | no false writer warnings; VSS indices and states right |
| A8 | Small shadow storage, overwrite a lot during a backup | stops with "Windows deleted the snapshot", also with `--skip-bad-sectors` |
| A9 | Clone VHDX to VHDX | `ImageRescue-clone.log` beside the program, target boots or mounts |
| A10 | Dynamic disk and Storage Spaces pool made of VHDX files | both refused, with the right reason |
| A11 | Size test on a real NTFS disk (read only): `max` with 64 MiB packs against level 18 with 4 MiB packs | decides A1/A2 of `future-improvements/format-v2-research.md`; the defaults stay as they are until then |

## B. Owner, on the test machine

Wait for the kit made after part A has passed.

1. Back up a disk to an image name that already exists. The question says the old image is replaced
   only after the new one is verified.
2. Restore onto the spare disk and start it.
3. If there is an old disk with bad sectors: back it up (as the source only). The program offers
   "Go on without the unreadable sectors?", and the result lists what was lost.
