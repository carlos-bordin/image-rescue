# Test steps: back up to a Macrium Reflect image (.mrimg)

For the test machine (not the dev PC), with Macrium Reflect 8 installed there (Free is enough).
Write only to a **spare** disk. Note anything different from what is expected (a photo of the
screen is enough).

What was checked on the dev PC already: Macrium's own `MRVerify.exe` accepts images written by
Image Rescue (GPT and MBR test disks up to 1.3 TB, compression none/medium/high), and the fields
Image Rescue writes match what Reflect writes for the same disk (except the block size on volumes
over about 1 TB, a value Reflect reads from the image). What has not been checked: Reflect
opening, browsing and restoring such an image, and Windows booting after that restore.

## A. Back up to .mrimg (desktop)

1. Start `ImageRescue.exe`, select the Windows system disk, click "Back up disk...".
2. In the save dialog choose the file type "Macrium Reflect images (*.mrimg)" and leave the
   suggested name as it is (it still shows `.cimg`). Save it on another disk (not the spare disk).
3. The confirmation should show the name ending in `.mrimg` and "Format: Macrium Reflect image
   (.mrimg). Compression: High" ("Medium" with the Fast preset). If it says `.cimg`, note it,
   cancel, and type a name ending in `.mrimg` instead. Run it. Expect "writing Macrium Reflect image <16 hex digits> (compression high)",
   then "checking the Macrium image ... every block MD5-checked" and "Macrium image OK". Note the
   time and the file size.
4. Optional, same disk: back up with Macrium Reflect itself (High, intelligent copy) and note its
   time and size for comparison.

## B. Reflect reads it

1. In Reflect: "Restore" tab, "Browse for an image or backup file to restore...", pick the file
   from A. Expect the disk with all its partitions, the right sizes and labels, and the backup
   date and time.
2. "Verify Image": expect "Verification completed successfully" (or similar).
3. "Browse Image" (mount): mount the Windows partition; open a few folders and files; unmount.

## C. Reflect restores it, and it boots

1. In Reflect (or Reflect's rescue media): restore the image from A onto the **spare** disk (all
   partitions, "Restore Image").
2. Boot the PC from the spare disk (unplug the original disk, or pick the spare disk in the boot
   menu). Expect Windows to start normally.
3. If the PC has an MBR/legacy BIOS disk with Windows, repeat A to C for it.

## D. Image Rescue still reads it

1. In `ImageRescue.exe`: "Verify image..." on the file from A: expect OK.
2. Optional: "Restore image to disk..." with the `.mrimg` onto the spare disk; it should boot too.
