# Boot test (run by the owner on the test machine)

The interface changed on 2026-12-21: `UI-TEST.md` says where each button is now.

Goal: back up a live Windows system disk, restore it into a virtual disk (VHDX) and boot that
virtual disk in a Hyper-V virtual machine. Nothing here writes to a physical disk: the program
only allows restores onto virtual disks, and physical disks are shown as "backup only".

Use `ImageRescue.exe` built from commit `6ca01ad` or later.

## Before you start

- Windows 10/11 **Pro** (Hyper-V is not available on Home). Enable it once: Start, type
  "Turn Windows features on or off", tick **Hyper-V**, OK, restart.
- BitLocker: back up from the running Windows (where the drive is unlocked), not from the rescue USB.
  The image then holds the data DECRYPTED (keep it safe), and after a restore BitLocker is off on
  that partition: turn it on again in Windows afterwards. From the rescue USB, BitLocker volumes
  are refused.
- Free space on a second drive (call it D:) of about half the used space on C: for the image,
  plus the used space on C: again for the virtual disk.
- Copy `target\release\ImageRescue.exe` to the test machine (one file, no install), e.g. to
  `D:\ImageRescue\`. If Windows says it was downloaded from the internet: right-click it,
  Properties, tick **Unblock**, OK.

## Steps

1. Double-click `ImageRescue.exe` and accept the administrator prompt. The window lists the disks;
   the one holding Windows says "Protected: holds the running Windows...".
2. Select the Windows disk, leave Compression at **Maximum** (or pick **Balanced** to go faster),
   click **Back up disk...** and save as `D:\sys.cimg`. Confirm. Wait until it says
   "Backup finished and verified".
3. Click **New test virtual disk...**:
   - Virtual disk file: `D:\restore.vhdx` (type it, or use Browse...).
   - Click **Same size as an image...** and pick `D:\sys.cimg` (fills in the size and sector size).
     For the optional grow test below, then add 20 to "Size in GiB".
   - Click **Create and attach**. A new row appears: "Msft Virtual Disk ... FileBackedVirtual ...
     Virtual disk (VHD/VHDX): can be a restore target". It is selected automatically.
4. With that virtual disk selected, click **Restore image to disk...** and pick `D:\sys.cimg`.
   Read the confirmation screen: the target line must say `Msft Virtual Disk [FileBackedVirtual]`.
   Keep "Check the whole image before writing (recommended)" ticked and click **Restore and overwrite disk N**.
   Wait for "Restore finished".
5. Click **Detach test virtual disk...** and pick `D:\restore.vhdx` right away. Do not open the
   restored disk in Explorer or Disk Management before detaching.
6. Create the virtual machine (Start, type **Hyper-V Manager**):
   - Action, New, Virtual Machine. Name: `cimg-boot`.
   - **Generation 2**. Memory 4096 MB. Network: "Default Switch" (or none).
   - Connect Virtual Hard Disk: **Use an existing virtual hard disk**, `D:\restore.vhdx`. Finish.
   - Right-click `cimg-boot`, Settings:
     - Security: Secure Boot on, template **Microsoft Windows**; tick **Enable Trusted Platform Module**.
     - Processor: 2 virtual processors. OK.
   - Right-click `cimg-boot`, Connect, Start.

## Report back

- Does it reach the login screen? Any "Repairing disk errors" or boot repair on first boot?
- The log file `D:\sys.cimg.restore.log`, and a copy of the log pane (select all, copy) from
  steps 2 and 4.

## Optional: grow C:

Same as above, but in step 3 make the virtual disk at least 20 GB larger than the image, and in
step 4 choose the C: partition under "After restoring, grow this partition into the free space" (on a standard Windows 11 install it is
partition 3, the large NTFS one). The recovery partition moves to the end and C: is extended.
After the virtual machine boots, open Terminal (Admin) and run `reagentc /info`; report what it
says for "Windows RE status" (expected: Enabled).

## Cleanup

In Hyper-V Manager: turn off and delete `cimg-boot`. Then delete `D:\restore.vhdx` and `D:\sys.cimg`.
