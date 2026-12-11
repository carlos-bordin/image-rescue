# Boot test (run by the owner on the test machine)

Goal: image a live Windows system disk, restore it into a VHDX, boot that VHDX in a Hyper-V Gen2 VM.
Nothing here writes to a physical disk: the only write target is a VHDX, and `restore-disk`
refuses non-virtual disks unless `--allow-physical` is given (do not give it).

Getting the program there: copy `target\release\cimg.exe` (one file, no install, no runtime) to the test machine, e.g. on a USB stick, into a folder like `C:\cimg`. It is a command-line program: double-clicking it does nothing useful. Open Start, type PowerShell, right-click "Run as administrator", then `cd C:\cimg` and run `.\cimg.exe disks` as a first check. If Windows blocks it (copied from a download/network share): `Unblock-File .\cimg.exe`.

Use a `cimg.exe` built from commit `<see the commit that last changed this file>` or later.

Needs: elevated PowerShell, Hyper-V enabled, free space of about used-data (image, ~0.4x) plus
used-data again (VHDX). Copy `target\release\cimg.exe` (static, no runtime needed).

1. BitLocker must be off: `manage-bde -status C:` shows "Fully Decrypted" (the backup refuses otherwise).
2. `.\cimg.exe disks`: note the system disk number `S` and its sector size; exact size in bytes: `(Get-Disk S).Size`.
3. Backup (image on another drive if possible):
   `.\cimg.exe backup S D:\sys.cimg --preset balanced`. It ends with "verified: full check passed".
4. Target VHDX, same size or larger (New-VHD needs a multiple of 1 MiB: round the size up; a
   larger target is fine, the backup GPT is moved to the new end):
   ```
   New-VHD -Path D:\restore.vhdx -SizeBytes <size> -Dynamic -LogicalSectorSizeBytes <512|4096>
   Mount-VHD D:\restore.vhdx
   $n = (Get-VHD D:\restore.vhdx).DiskNumber
   ```
5. Dry run, read the summary: it must say `Msft Virtual Disk [FileBackedVirtual]`:
   `.\cimg.exe restore-disk D:\sys.cimg $n`
6. Restore: `.\cimg.exe restore-disk D:\sys.cimg $n --yes` (verifies the image first, then writes).
7. `Dismount-VHD D:\restore.vhdx` right away. Do not bring that disk online on the host
   (it carries the host disk's GPT GUID; Windows would rewrite it).
8. VM:
   ```
   New-VM -Name cimg-boot -Generation 2 -MemoryStartupBytes 4GB -VHDPath D:\restore.vhdx
   Set-VMFirmware cimg-boot -SecureBootTemplate MicrosoftWindows
   Set-VMKeyProtector cimg-boot -NewLocalKeyProtector; Enable-VMTPM cimg-boot
   Set-VMProcessor cimg-boot -Count 2
   Start-VM cimg-boot; vmconnect localhost cimg-boot
   ```

Report back: does it reach the login screen? Any boot repair / chkdsk on first boot?
`D:\sys.cimg.restore.log`, the outputs of steps 3 and 6, and the source disk layout from step 2.
Cleanup: `Remove-VM cimg-boot -Force`, delete `restore.vhdx` and `sys.cimg`.
