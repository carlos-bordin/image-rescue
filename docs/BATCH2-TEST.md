# Test steps: improvement batch 2 (stick update, shrink for clone, MBR WinRE, Secure Boot check, BitLocker, WinRE-based stick)

The interface changed on 2026-12-21: `UI-TEST.md` says where each button is now.

For the test machine (not the dev PC). Everything is GUI clicks in `ImageRescue.exe` from this kit,
on the desktop or in the rescue environment (rescue USB made with "Create rescue USB..."). Write
only to a **spare** disk and a stick you can erase. Each step says what to look for; note anything
different (a photo of the screen is enough).

## A. Update an existing rescue stick (desktop)

1. Plug in a rescue stick made earlier with Image Rescue (it should hold an image on its Images
   partition and, if you have one, a `drivers` folder on its boot partition).
2. "Create rescue USB...", choose the stick. Expect the box "Existing Image Rescue stick: keep its
   Images partition and drivers, replace only the rescue files" ticked by itself, the summary
   "Update: the rescue files on the boot partition ... are replaced; its drivers folder ... is
   kept", "kept as it is: <letter> "Images"", "Nothing is repartitioned or formatted", and the
   button "Update disk N".
3. Run it. Expect "Rescue USB updated on disk N ... The drivers folder was kept. Not touched:
   ... "Images"". The image on the stick is still there and verifies ("Verify image..."); the
   stick boots (UEFI with Secure Boot on, and legacy BIOS if the PC has it).
4. Choose a USB stick that is **not** an Image Rescue stick: the box stays unticked and greyed out.

## B. WinRE-based rescue stick (desktop, a PC **without** the Windows ADK)

1. On a PC where the Windows ADK is not installed: "Create rescue USB...". Expect the first media
   choice "Build it now from this PC's Windows Recovery Environment (the Windows ADK is not
   installed)".
2. Write a stick with it (fresh or update). Expect in the log "building from this PC's Windows
   Recovery Environment, \\?\GLOBALROOT\...\Winre.wim" and a summary line "Windows Recovery
   Environment 10.0.xxxxx". The build takes about a minute.
3. Afterwards, in an administrator command prompt: `reagentc /info` still shows "Enabled" with the
   same location as before, and Disk Management shows no new drive letter on the recovery
   partition.
4. Boot the stick (Secure Boot on): Image Rescue starts as with the ADK-built stick. Repeat on a
   legacy BIOS PC if you have one.

## C. Shrink for clone (desktop or rescue environment)

1. Select a GPT disk with Windows (e.g. a spare disk restored earlier), "Clone disk...", choose a
   target **smaller** than the source but larger than its used space.
2. Expect in the summary "REFUSED: layout ..." and "Disk N is smaller than the source's layout:
   "Shrink and clone..." ...", the button "Shrink and clone...", and below "Too small as it is:
   shrinking is offered".
3. Click it: the "Clone onto a smaller disk" screen shows the shrink plan (partition, data, new
   size, temporary copy folder). Run it. Expect "Clone finished ... Partition N was shrunk from X
   to Y in a temporary copy (deleted), then copied onto disk N" and "Read back ... identical".
4. The clone boots (with the source disk unplugged). In Windows: `reagentc /info` shows Enabled.
5. With an **MBR** source disk, the shrink screen says "REFUSED: disk N is an MBR disk: cloning it
   onto a smaller disk is not supported yet". (Restoring an MBR image onto a smaller disk works.)

## D. MBR disks: Recovery partition moved (rescue environment, legacy BIOS PC or MBR image)

1. Restore an image of an **MBR** Windows disk (legacy BIOS install with a Recovery partition after
   C:) onto a **larger** spare disk, with "Afterwards, grow this partition" = C:.
2. Expect in the result "Boot entries: BCD on partition 1: N device reference(s) updated;
   Windows on partition 2: ... drive letter mapping(s) updated; Windows on partition 2: WinRE
   location updated".
3. The disk boots. In Windows: `reagentc /info` shows "Enabled", and "Settings > System >
   Recovery > Advanced startup > Restart now" reaches the blue recovery screen.

## E. Secure Boot check of the boot files (rescue environment, UEFI PC)

1. Boot the rescue USB on a UEFI PC, restore a UEFI image onto the spare disk (or "Repair boot"
   on it).
2. Expect in the log a line like "Secure Boot: \EFI\Microsoft\Boot\bootmgfw.efi is signed by
   "Microsoft Windows Production PCA 2011", which this PC's firmware trusts: OK" (one for
   `\EFI\Boot\bootx64.efi` too).
3. If the PC trusts only the 2023 certificate, or the image's boot manager is revoked, expect a
   WARNING line saying so in the result box. It never stops the restore.
4. Optional, desktop, administrator prompt in the kit folder: `cimg secboot-check
   C:\Windows\Boot\EFI\bootmgfw.efi` prints this PC's db/dbx summary and "OK".

## F. BitLocker: back up from the rescue USB with the recovery key

Needs a PC (or spare disk) with BitLocker on, and its 48-digit recovery key
(aka.ms/myrecoverykey).

1. Boot the rescue USB (built from this kit or the WinRE-based one), select the BitLocker disk,
   "Back up disk...". Expect the window "Unlock BitLocker drive" with a masked key field.
2. Type a wrong key. Expect "The drive was not unlocked: wrong recovery key ..." and the field
   emptied; the key itself never appears.
3. Type the right key (dashes optional). The save dialog follows; save to the stick's Images
   partition. Expect the warning "partition N is BitLocker-encrypted: it is stored DECRYPTED",
   then backup and verify OK.
4. Check that neither the image's `.backup.log` nor the screen log contain the key.
5. Restore that image onto the spare disk: it boots, and BitLocker is off on it (turn it on again
   in Windows if wanted).
