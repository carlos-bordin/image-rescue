# Bring a Macrium Reflect image (.mrimg) into Image Rescue (run by the owner on the test machine)

The interface changed on 2026-12-21: `UI-TEST.md` says where each button is now.

## A0. Restore the .mrimg straight onto a disk (newest, simplest)

No conversion: Image Rescue reads the Macrium image and writes it directly onto the target disk.

1. Copy the `.mrimg` to the USB drive with your images (or the rescue stick's "Images" partition).
2. Boot the Image Rescue rescue USB. Select the **target** disk, click **Restore image to disk...**.
3. In the file dialog pick the `.mrimg` (the list shows `.cimg` and `.mrimg` files).
4. Check the summary (Macrium image line, target disk, partitions afterwards). Optional: grow
   C: into the free space of a bigger disk. Leave "Check the whole image before writing" ticked
   (every Macrium block is decoded and MD5-checked first, so a damaged image is caught before
   the disk is touched). Type the disk number, click **Restore and overwrite disk N**.
5. Boot the restored disk. **First time: do it on a spare disk** (or into a VM via a test
   virtual disk on a desktop Windows); a Macrium image written this way has not been boot-tested.

Command prompt: `cimg restore-disk <file.mrimg> <disk#> [--grow N]` (dry run), then `--yes`.

## A. Direct import into a .cimg (keeps an Image Rescue copy)

Image Rescue reads Macrium Reflect 8 full images directly and converts them into a `.cimg`.
Macrium does not need to be installed. Nothing is written except the new `.cimg` file.

1. Double-click `ImageRescue.exe`, accept the administrator prompt.
2. Pick the compression on the right (Maximum is fine).
3. **Import Macrium image...**, choose the `.mrimg` (e.g. `E:\Micros\PAP\...-00-00.mrimg`).
   If it says the image cannot be imported (encrypted, incremental/differential, split into
   several files, ...), use route B below and send me the message.
4. Save as `D:\from-macrium.cimg` (any drive with enough free space; the dialog shows how much).
   Read the summary (disk model, size, partitions), click OK. Every Macrium block is checked
   against its MD5 on the way; the new image is verified at the end.
5. Restore the `.cimg` as in section 4 below. **First time: restore into a VM (section 4, second
   bullet) and check it boots before writing a real disk**; imported images have not been
   boot-tested yet.

From a command prompt the same is: `cimg mrimg-info <file.mrimg> --verify` (check only) and
`cimg import-mrimg <file.mrimg> D:\from-macrium.cimg`.

## B. Fallback: through a virtual disk (needs Macrium Reflect)

Macrium Reflect itself restores the image into a virtual disk (VHDX file); Image Rescue then
backs up that virtual disk into a `.cimg`, which it can restore onto any disk, including from
the rescue USB.

Needs: a running Windows with Macrium Reflect installed (the free v8 is fine), and free space on
`D:` (or any data drive) for the data in the image, twice: once in the VHDX, once in the `.cimg`
(compressed). No physical disk is written in steps 1-3.
## 1. Make an empty virtual disk

1. Double-click `ImageRescue.exe`, accept the administrator prompt.
2. **New test virtual disk...**: file `D:\mr.vhdx`, size **at least the size of the disk the
   Macrium image was taken from** (e.g. 238 for a 256 GB SSD; the file only grows with the data
   written, so a big number costs nothing). Sector size 512. **Create and attach**.
3. Note the disk number of the new "Msft Virtual Disk" row. Leave Image Rescue open.

## 2. Restore the Macrium image into it (in Macrium Reflect)

1. Start Macrium Reflect. **Restore** tab, browse to the `.mrimg`, select it, **Restore Image**.
2. As the destination disk pick **only the disk shown as "Msft Virtual Disk"** with the size you
   typed in step 1. Check its disk number matches the one from step 1. Any other disk there is a
   real disk and would be overwritten.
3. Copy all partitions of the image onto it (Macrium's "Copy selected partitions"), Next, Finish.
   Wait for "Restore completed".
   (If Macrium asks to restart or run the restore from its rescue environment, cancel: the
   destination disk is a virtual disk and must not need that. Report back if it insists.)

## 3. Back it up with Image Rescue

1. In Image Rescue click **Refresh**, select the "Msft Virtual Disk" row (now with partitions).
2. **Back up disk...**, save as `D:\from-macrium.cimg`. Wait for the verify to pass.
3. **Detach test virtual disk...**, pick `D:\mr.vhdx`. You can delete `D:\mr.vhdx` now.

## 4. Restore the .cimg

- Onto a real disk: copy `D:\from-macrium.cimg` to the USB drive with your images, boot the
  Image Rescue rescue USB, select the target disk, **Restore image to disk...**, pick the `.cimg`,
  pick C: under "grow this partition" if the disk is larger, type the disk number, restore (as in your earlier
  OptiPlex test).
- Or into a VM first: `BOOT-TEST.md` steps 3-6, with `D:\from-macrium.cimg` instead of `D:\sys.cimg`.

## Report back

- Which route (A or B). Size of the `.mrimg` and of the `.cimg`, how long the import took.
- Whether the restored disk boots.
- A copy of the Image Rescue log pane (select all, copy).
