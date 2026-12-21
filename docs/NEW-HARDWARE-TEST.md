# Test: restore onto another PC ("New hardware...")

The interface changed on 2026-12-21: `UI-TEST.md` says where each button is now.

What it does: after a restore (or clone) onto the disk of a *different* PC, it makes that
Windows able to start there. It adds drivers from a folder (DISM, offline), and switches the
storage drivers (AHCI `storahci`, NVMe `stornvme`, plus those of this PC's controllers) to
start at boot, removing the `StartOverride` that otherwise keeps them off. Without it, a
Windows moved to a PC with a different storage controller usually stops with the blue screen
INACCESSIBLE_BOOT_DEVICE. Only the Windows partition of the chosen disk is changed.

Needs: the rescue USB from this kit, an image (or a disk) of PC **A**, and a PC **B** with a
different storage setup (for example A = SATA/AHCI, B = NVMe; or A = NVMe, B = Intel RST/VMD
"RAID" laptop). A disk on B that can be erased.

## A. Prepare

1. Optional, recommended for Intel laptops (VMD / RST): download PC B's storage driver (Intel
   RST/VMD "F6" driver: a folder with `.inf` files) and copy it into the `drivers` folder on
   the rescue stick. The rescue environment then also sees B's disk.

## B. Restore and prepare on PC B

1. Boot PC B from the rescue stick.
2. Restore A's image onto B's disk (Restore image to disk..., as usual). Keep "read back"
   ticked.
3. Select that disk in the list, click **New hardware...**.
4. Check the summary:
   - "Windows 10.0.x on partition N": the restored Windows was found.
   - "Storage controllers of this PC": each with "driver: ...". A line "NO DRIVER" means
     Windows will not start on that controller: add its driver to the stick's `drivers` folder,
     close and open the dialog again.
   - "Drivers folder": the stick's `drivers` folder if it holds drivers (or choose one).
   - The services that will start at boot.
5. Type the disk number, click **Prepare Windows on disk N**. The result lists each service
   (e.g. "storahci: Start 3 -> 0, StartOverride removed") and "drivers added: x of y".
6. Close Image Rescue (the PC restarts), boot from the disk.

Optional comparison: before step 3, try booting the restored disk once. If it shows
INACCESSIBLE_BOOT_DEVICE, go back to the stick and do steps 3-6: that is the case this fixes.

## Report

- A and B (storage controllers as listed in the summary), Windows version.
- The summary lines (a photo is fine) and the result message.
- Did Windows start on B? First start takes longer (it installs devices). If not: the stop
  code on the blue screen.
- If the PC does not find the disk at all (no boot entry): run **Repair boot...** on it (that
  is the boot files, not drivers), then try again.

Note: this tool does not change Windows activation; a Windows moved to another PC may ask
to be activated again.
