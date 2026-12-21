# Test steps: improvement batch 1 (backup checks, image list, faster restore, resume, network drops, drivers)

The interface changed on 2026-12-21: `UI-TEST.md` says where each button is now.

For the test machine (not the dev PC). Everything is GUI clicks in `ImageRescue.exe` from this kit,
on the desktop or in the rescue environment (rescue USB made from this kit's ISO with "Create
rescue USB..."). Restore only onto a **spare** disk. Each step says what to look for; note anything
different (a photo of the screen is enough).

## A. Backup destination checks and backup log (desktop)

1. Select the system disk, "Back up disk...", choose a folder on a **FAT32** USB stick.
   Expect: an error box "cannot hold files larger than 4 GiB ... nothing was started"; nothing written.
2. Again, choose a folder on **C:** (same disk as the one being backed up).
   Expect: the confirmation shows "In use on the disk: X. Free at the destination: Y." and a
   WARNING that the image is on the disk being backed up. Cancel.
3. Back up to the Images partition of the rescue stick (or an external disk).
   Expect: next to the image, `<image>.backup.log` with the start line, the partitions, a line
   "partition N: Windows 11 Pro ... (build ...), computer <name>", OK and the verify result.

## B. Image list instead of a file dialog

1. "Verify image...". Expect: a list of the images found on all drives (Taken, Image, Source
   disk, Windows, Size, Folder), newest first, the newest selected. Double-click one: it verifies.
2. "Restore image to disk..." and "Browse image..." show the same list. "Choose a file..."
   still opens the usual file dialog; "Search again" rescans (e.g. after plugging a drive in).
3. In the rescue environment the list includes images on the stick's Images partition and on a
   connected network folder.

## C. Restore: target summary, faster read-back, drivers saved first (rescue environment)

1. Boot the rescue USB on the PC with the spare disk. Select the spare disk (it should still hold
   an old Windows, e.g. from an earlier test), "Restore image to disk...", pick an image.
2. The confirmation lists each current partition with drive letter, file system, label, used
   space and "holds Windows ... computer <name>" where there is a Windows; the image line says
   when it was taken and which Windows it holds. Expect also a line "Drivers: before writing, the
   drivers the Windows now on this disk (<name>) has for this PC's storage and network
   controllers are saved to the rescue stick".
3. Run it with "Read the disk back afterwards" ticked. Note the total time.
   Expect in the log: "saving the drivers ..." lines (package names, or "no driver packages ...
   to save"), then the restore, then "read back X from disk N: identical to what was written".
   The read-back should now take about as long as reading the disk once (before: a second full
   decode of the image as well).
4. On the stick: `drivers\saved\<computer name>\` holds the saved packages (if any were found).
5. Restore the **same image onto the same disk again**. Expect "Delta: the disk already has
   this partition layout ..." in the summary; afterwards "read back ... (X more not read again:
   delta write had just read it and found it identical)" and a much shorter time.
6. The restored disk boots.

## D. Resume after an interruption (rescue environment)

1. Start a restore of a large image onto the spare disk; after it has written a while (progress
   10-50%), press Cancel (or switch the PC off).
2. Start the same restore again (same image, same disk; after a power-off, boot the rescue USB).
   Expect in the summary: "Resume: the restore of this image onto this disk started <time> did
   not finish. Delta write is on, ..." and the "Write only what differs" box ticked.
3. Let it finish. Expect "delta: X compared, Y differed and was written ..." with the part
   written before the interruption counted as identical; read-back identical; the disk boots.

## E. Network drop during backup or restore

1. Connect a network folder ("Network folder...") and back up to it (desktop or rescue
   environment).
2. While it runs, unplug the network cable for about 20 seconds, then plug it back in.
   Expect log lines "warning: writing <file>: ...; waiting N s and trying again (k of 8)" and then
   the backup continues and its verify passes. (After about 2 minutes without network it fails
   as before.)
3. Same for a restore from the network folder (unplug during the restore).

## F. "New hardware" offered after a restore (rescue environment)

1. Restore an image taken on **another** PC (other storage controller, e.g. Intel RST/VMD vs AHCI)
   onto the spare disk of this PC.
2. If the result shows a WARNING that the restored Windows may not start on this PC's storage
   controllers, it now asks: Open "New hardware" for disk N now? Click OK: the New hardware
   dialog opens for that disk, drivers folder = the stick's `drivers` folder (includes
   `drivers\saved\...` from step C). Run it, then boot the disk.

## G. Save this PC's drivers to the stick (desktop)

1. Plug in the rescue stick, click "Save drivers to stick" (Rescue media page), "Save drivers".
   Expect: "N driver package(s) for this PC in E:\drivers\saved\<computer name> ..." listing e.g.
   the network and storage drivers that are not Microsoft's (a PC that only uses Windows' own
   drivers gets "no driver packages ... to save"). A second click says "already saved".
2. Boot the stick on this PC. Expect in the log at start: "driver loaded: ...\drivers\saved\..."
   for those packages, and the PC's disks and network visible.
