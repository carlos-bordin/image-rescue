# CLAUDE.md

Read `HANDOVER.md` first; `docs/DESIGN.md` is the source of truth.

## Disk safety (owner rule, mandatory)

- You MUST be careful not to accidentally wipe any disk during development. This tool writes raw disks; one wrong disk number destroys data (this dev PC has a live Linux install on another disk).
- If the software needs testing by the owner (real hardware, physical disks, booting rescue media), prompt the owner first and wait. The owner runs those tests on another machine, not this one.
- Never pass `--allow-physical`, and never write to a physical disk, on this machine.
