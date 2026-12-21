# New in this kit: Clone disk, Browse image, Repair boot, Create rescue USB (run by the owner on the test machine)

The interface changed on 2026-12-21: `UI-TEST.md` says where each button is now.

## A. Browse an image (safe: writes only a new file)

1. Double-click `ImageRescue.exe` (desktop Windows), accept the administrator prompt.
2. **Browse image...**, pick a `.cimg` (e.g. `D:\sys.cimg` or one imported from Macrium).
3. Save the virtual disk as e.g. `D:\browse.vhdx` (needs about the image's data size free).
4. OK. When it finishes, Explorer opens the image's volumes (read-only). Copy a file out.
5. **Detach test virtual disk...**, pick `D:\browse.vhdx`, then delete that file.

Report: did Explorer open, could you copy a file, how long did it take.

## B. Clone a disk onto a spare disk (rescue USB)

Needs: the rescue USB, the source disk (e.g. the PC's own disk) and a **spare** disk at least
as large as the used part of the source layout. Everything on the spare disk is overwritten.

1. Boot the Image Rescue rescue USB (as in `BOOT-TEST.md`).
2. Select the **source** disk in the list, click **Clone disk...**.
3. In the dialog pick the **target** disk from the list at the top. Check the summary:
   Source = the disk to copy, Target = the spare disk (model, size, serial).
   Optional: "Afterwards, grow this partition" = C: if the spare disk is larger.
4. Type the target disk number, click **Clone and overwrite disk N**. Wait for the result.
5. Shut down, remove the USB and the source disk, boot from the cloned disk.

Report: time taken, whether the clone boots, `reagentc /info` in the booted clone, and the log pane text.

## C. Repair boot (rescue USB, on a disk you can afford to lose, e.g. the clone from B)

1. Boot the rescue USB. Select the cloned (or restored) disk, click **Repair boot...**.
2. The dialog names the Windows partition and the EFI system partition it found. Type the disk
   number, click **Rebuild boot files on disk N**.
3. Shut down, boot from that disk.

Report: does it boot, and is there a new "Windows Boot Manager" entry in the firmware boot menu
(there should be one for that disk).

## D. Create rescue USB (replaces Rufus; on the desktop, a stick you can erase)

1. Plug in a USB stick (8 GB or more is fine; everything on it is erased). In `ImageRescue.exe`
   click **Create rescue USB...**. "Rescue media": on a PC with the Windows ADK + WinPE add-on
   it says **Build it now from the Windows ADK** (no ISO needed; a few minutes more). If that
   PC has no ADK, only "Copy it from a rescue ISO file" is offered, with the ISO next
   to the program already filled in. Either is fine; the stick is the same.
2. Pick the stick in the list. Check the summary: model and size are the stick, "now:" lists
   what is on it. Leave "Use the rest of the stick for an NTFS partition Images" ticked.
3. Type the stick's disk number, click **Erase disk N and write** (about a minute on USB 3).
4. Boot a PC from it (UEFI, Secure Boot on). Optional: an old BIOS-only PC or CSM mode.
5. In the rescue environment, back up a disk to the stick's Images partition.

Report: write time, whether it boots (UEFI / BIOS), and whether the Images partition shows up
in the rescue environment.
