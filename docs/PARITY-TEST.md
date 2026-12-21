# Owner test: Macrium-parity features (2026-12-13)

The interface changed on 2026-12-21: `UI-TEST.md` says where each button is now.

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

## E. Restore onto a smaller disk (shrink on restore)

Needs a spare disk SMALLER than the disk the image was made of, but larger than the data on it
(e.g. image of a 1 TB disk with 200 GB used, restored onto a 500 GB SSD). Everything on the
spare disk is erased.

1. Boot the rescue USB (real disks can only be written there) -> select the smaller disk -> **Restore image to disk...** -> choose
   the `.cimg`. Instead of a refusal, the window "Restore onto a smaller disk" appears: it names
   the partition to shrink, its data, the new size and the work folder for the temporary copy
   (needs about the image's data size free on a local NTFS disk other than the target).
2. Type the disk number, **Shrink and restore**. Steps: temporary copy, Windows shrinks the
   partition (this can take long on a big disk), copy onto the target, read-back.
3. Start the PC from that disk: Windows starts, files are there, `chkdsk C:` is clean.
4. Report the time each step took and the final message.

For a `.mrimg`, run **Import Macrium image...** first, then restore the `.cimg`.

## F. Delta restore (write only what changed)

Best on a slow disk (USB hard disk) that you can erase.

1. On the desktop, back up that disk to an image on another disk.
2. Use the disk a little (copy some files onto it, delete some).
3. Boot the rescue USB, **Restore image to disk...** with that image onto that disk. The
   confirmation shows "Delta: the disk already has this partition layout..." and the box
   **Write only what differs** is ticked. The result says how much was compared and how
   little was written. Note the time.
4. Restore again, this time untick **Write only what differs**, and compare the time.
   Expected: delta is faster on a slow (USB hard) disk; on a fast SSD about the same.

## G. Still pending from before

- The fixed rescue USB writer (your SMI stick, kit 8165099 or newer) was never confirmed: write a
  stick once and report the result.
