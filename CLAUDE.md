# CLAUDE.md

Read `HANDOVER.md` first; `docs/DESIGN.md` is the source of truth.

## Disk safety (owner rule, mandatory)

- You MUST be careful not to accidentally wipe any disk during development. This tool writes raw disks; one wrong disk number destroys data (this dev PC has a live Linux install on another disk).
- If the software needs testing by the owner (real hardware, physical disks, booting rescue media), prompt the owner first and wait. The owner runs those tests on another machine, not this one.
- Never pass `--allow-physical`, and never write to a physical disk, on this machine.
- Throwaway VHD/VHDX files that Claude creates (scratchpad) are allowed as write targets on this machine; resolve their disk number with `(Get-VHD path).DiskNumber` right before each write.
- The system-image boot test is run by the owner on the other machine (`docs/BOOT-TEST.md`); hand them the steps, don't run it here.
- Disks are erased, partitioned, formatted or restored onto only through `tools/vdisk.ps1` (own throwaway VHDX files; refuses while any external drive is connected). `tools/disk_guard.py`, a hook in `.claude/settings.json`, blocks other ways. Never work around either, and never change them without the owner's approval.
