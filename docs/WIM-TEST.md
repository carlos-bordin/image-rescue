# Windows image (.wim / .esd) test (run by the owner on the test machine)

The interface changed on 2026-12-21: `UI-TEST.md` says where each button is now.

Goal: apply a Windows image file onto a disk and boot it. Image Rescue erases the disk, creates
the UEFI layout (EFI system 260 MiB FAT32, MSR 16 MiB, Windows NTFS for the rest), applies the
chosen edition with DISM and installs the boot files with bcdboot. UEFI/GPT only for now.

Works with `install.wim` / `install.esd` from Windows setup media (`sources\` folder of the ISO)
and with your own captures (`dism /Capture-Image`). Split images (`.swm`) are refused. Macrium Reflect
images (`.mrimg`) are not Windows images and are refused: restore those with Macrium's own rescue media.

## A. Into a virtual disk, from the running Windows (safe, no physical disk touched)

1. Double-click `ImageRescue.exe`, accept the administrator prompt.
2. **New test virtual disk...**: file `D:\wim.vhdx`, size **64** GiB, sector size 512.
   **Create and attach**. The new "Msft Virtual Disk" row is selected.
3. Click **Apply Windows image...**, **Choose...**, pick the `.wim` / `.esd`.
   Pick the edition in the list (for setup media, e.g. "Windows 11 Pro").
   Check the summary: the target line must say `Msft Virtual Disk [FileBackedVirtual]`.
   Click **Erase disk N and apply**. Wait for "Applied ... boot files installed (UEFI)".
4. **Detach test virtual disk...**, pick `D:\wim.vhdx`.
5. Hyper-V Manager: New, Virtual Machine `wim-boot`, **Generation 2**, 4096 MB, use existing
   disk `D:\wim.vhdx`. Settings: Secure Boot on (template Microsoft Windows), tick Enable
   Trusted Platform Module, 2 processors. Connect, Start.

Expected: setup media images go to "Getting devices ready" and then the first-run setup (OOBE);
your own captures boot to whatever state they were captured in.

## B. Onto a real disk, from the rescue USB

Needs the rescue ISO from this kit written to the stick ("Create rescue USB...", see CLONE-BROWSE-TEST.md D, or Rufus).

1. Boot the stick. Put the `.wim` on the USB drive that holds your images.
2. Select the spare target disk, **Apply Windows image...**, choose the file and edition.
3. Read the summary, **type the disk number**, click **Erase disk N and apply**.
4. Here bcdboot also adds a "Windows Boot Manager" entry for the new disk to the PC's boot menu
   (like Windows Setup does). Restart and boot it (F12 on the Dell).

## Report back

- Which file (setup media `install.wim`/`.esd` or your own capture) and which edition.
- How long the apply took (shown in the result), and whether it booted (A, B or both).
- A copy of the log pane (select all, copy).

## Cleanup

Hyper-V Manager: turn off and delete `wim-boot`, then delete `D:\wim.vhdx`.
