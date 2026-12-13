# Owner test: Macrium-parity features (2026-12-13)

Everything here was tested on scratch virtual disks and Hyper-V VMs on the dev PC. These steps
need your hardware. Do them in any order; report the exact message of anything that fails.

## A. Network folder (backups on a NAS or another PC)

1. Boot a PC from the rescue USB (an Ethernet cable connected).
2. Click **Network folder...**, enter `\\<your NAS or PC>\<share>`, the user name and the
   password, then **Connect**. Expected: "Connected ... as Z:".
3. **Back up disk...**: save the image to `Z:\`. Then **Verify image...** on it.
4. Optional: **Restore image to disk...** from `Z:\` onto a spare disk.

If step 2 says "server not reachable" in the rescue environment, the stick has no driver for
that PC's network adapter: rebuild the stick ON that PC (item B), then try again.

## B. Rescue USB with this PC's drivers

1. On the PC that will be backed up (desktop Windows, ADK installed): **Create rescue USB...**,
   "Build it now", leave **Add this PC's storage and network drivers** ticked, write a stick.
   The log lists "this PC's drivers added: ..." (or "Windows PE already has all of them").
2. Boot that PC from the stick: all internal disks are listed, and item A works there.

## C. Boot repair on an MBR / legacy BIOS disk (only if you have such a machine or disk)

1. Rescue USB -> select the MBR system disk -> **Repair boot...** (dry run shows "MBR disk
   (legacy BIOS boot)"), type the disk number, confirm.
2. Restart from that disk in legacy/CSM mode. Expected: Windows starts.

## D. Warnings in the rescue environment

- Restoring a UEFI image while the PC started the stick in legacy (CSM) mode, or the reverse,
  shows a WARNING line in the confirmation screen.
- After a restore or clone, if the restored Windows lacks a working driver for this PC's
  storage controller, the result box says so and points to **New hardware...**.

## E. Still pending from before

- The fixed rescue USB writer (your SMI stick, kit 8165099 or newer) was never confirmed: write a
  stick once and report the result.
