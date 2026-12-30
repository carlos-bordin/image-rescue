# Open work

## A. To do (step 5 of README.md)

1. **B7, medium, likely: one bad driver package may stop "Add drivers for this PC" before the registry step.**
   `prepare_for_hardware` in `crates/wincore/src/redeploy.rs` returns when DISM fails, and then no storage
   driver is set to start at boot. Settle it first: on the disk of test V7, use a drivers folder with one good
   package and one for ARM64 only. If the job ends with "adding the drivers failed": on `Err` report
   `WARNING: not every driver from <folder> was added: <error>` and go on with the registry. If it goes on
   by itself, write that here and change nothing.
   **Settled 2026-12-30, nothing changed:** the job goes on by itself. Tried on the disk of V7 (WinPE 10.0.26100)
   with a good package (`amdgpio2`) plus an ARM64 one from the ADK's ARM64 WinPE (`usbstor.inf`), then plus a
   hand-made unsigned INF with an `NTarm64` section only: DISM added all of them ("2 of 2") and the registry step
   ran (`storahci` 3 -> 0). A service that the package does not install is reported as "not in that Windows
   (skipped)". Not tried: a package that makes DISM itself fail; then the job still stops before the registry.
2. **N5 and T4 have no unit test.** N5: `damage::lines` with one `Kind::Windows` hit and `more: 5` contains
   "5 more damaged". T4: a second `rescue::build_lock()` fails while the first is held.
   **Done 2026-12-30** (43c5721).
3. **Question windows ignore a change of the monitor's scale, low.** `crates/gui/src/ask.rs` has no
   `WM_DPICHANGED` arm; `dialogs.rs` has one to follow. The children need rescaling by new/old scale, so keep
   the old scale in the window (`cbWndExtra`).
   **Done 2026-12-30** (fd8fcd3 and the commit after 3351074): texts are also measured again, since lines break
   elsewhere at another scale. Tested with a sent `WM_DPICHANGED` (100 -> 150 -> 100 %), not with two real monitors (C6).
4. **`tools/make-kit.ps1` copies its documents with 11 equal lines.** One array and one `Copy-Item` in a loop.
   **Done 2026-12-30** (3351074).

Left as they are, on purpose: the clippy style warnings (complex types, 8 to 10 arguments in `jobs.rs`, the size
of `Prep` in `dialogs.rs`, a test module in the middle of `jobs.rs`), and the same few lines for the typed disk number in six dialogs.
Changing them moves a lot of tested code for no change in behaviour.

## B. Questions for the owner (step 6)

- **Q1** N3: unlocked BitLocker partitions with FAT, exFAT or ReFS inside are now refused, also when only another
   partition of that disk matters. Keep it like that?
   **Owner, 2026-12-30:** keep it refused.
- **Q2** `cimg bitmap` and `cimg vhd-create` are left from development; the GUI and the other commands do not use them
   (tests V2 and V3 use `vhd-create`). Remove, or keep?
   **Owner, 2026-12-30:** `bitmap` removed, `vhd-create` kept.
- **Q3** A backup with unreadable areas, and `boot-check` / `secboot-check` with warnings, end with exit code 0. A script
   cannot tell. Give them a code of their own, for example 2?
   **Owner, 2026-12-30:** yes, exit code 2. Checked with the real program for `boot-check` and `secboot-check`; for `backup` only the unit test (no disk with real read errors here).
- **Q4** `dist\` has 15 kits (11 GB) and `target\alt` 203 MB. HANDOVER.md says the newest kit replaces the older ones, but
   its ISOs are only in older kits. Which may be deleted? Show the list; delete only what they name.
   **Owner, 2026-12-30:** keep `2628caa` and `8d14efa`; the other 13 kits and `target\alt` go once the new kit with fresh ISOs is made.
- **Q5** Four leftovers of older test runs with nothing but test values: registry keys
   `HKCU\Software\ImageRescueRegfTest` + 13980, 17340, 19244, 19852, and the folders `%TEMP%\regf-test-` + the same numbers. Delete them?
   **Owner, 2026-12-30:** delete them.
- **Q6** Should `docs/future-improvements/` and the skill files (`.agents/`, `.claude/`, `skills-lock.json`) be committed?
   **Owner, 2026-12-30:** `docs/future-improvements/` yes, the skill files no.

## C. Tests for the owner, on their other machine

Real disks, rescue sticks and starting restored systems. Hand over the steps with the kit and wait.

1. Rescue stick started: its own disk is refused in "Rescue USB stick" (T1). The session log is on the stick, not on X: (J10).
2. Restore onto a PC whose storage controller is in RAID mode (Intel RST/VMD), then "Add drivers for this PC", then start Windows (B1).
3. Restore of a Reflect `.mrimg` of a PC with Fast Startup on, then start Windows (R3).
4. Old BIOS/MBR Windows, restored with a grown partition in front of it, then started (R4). The same with a shrink onto a smaller disk (J5).
5. Backup to a shared folder of a PC that was restored from the same image, from the rescue environment (T6).
6. Two monitors with different scales: questions open on the right one (G7), list columns fit (G15).
7. The open owner tests named in HANDOVER.md still stand.
