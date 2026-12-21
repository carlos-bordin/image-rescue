# The new interface: where things are, and what to check

For the test machine. The older test sheets still apply: the actions and their confirmations are
the same, only their place changed. Restore only onto a **spare** disk.

## Where each button went

| Before | Now |
|--------|-----|
| Disk list (table) | Disk cards on Back up, Restore and Repair. Grey = cannot be written to; the last line says why |
| Compression | Back up page, next to Format (.cimg or Macrium .mrimg) |
| Back up disk... / Clone disk... | Back up page |
| Restore image to disk... / Apply Windows image... | Restore page: 1. choose the image, 2. choose the disk |
| Verify image... / Browse image... / Import Macrium image... | Images page: choose the image in the list, then Verify / Browse files... / Convert to .cimg... |
| Repair boot... / New hardware... | Repair page |
| Create rescue USB... / Create rescue ISO... / Save drivers to stick | Rescue media page (rescue environment: Save drivers is on the Repair page) |
| Network folder... / test virtual disks / Command prompt | Tools page |
| Progress, Cancel, log pane, result box | Activity page: progress, Stop..., result text, log. The sidebar shows the percentage on every page |

Keyboard: Tab moves, Space presses, arrows choose a disk, F5 reads the disks again.

## Checks

1. Desktop: the disk cards match Disk Management (letters, labels, sizes, used space).
2. Back up a disk. The Activity page opens; look at another page meanwhile: the sidebar shows the
   percentage. At the end the result is green on the Activity page (no message box).
3. Start a backup and press "Stop...": the question has the buttons "Stop the backup" and "Keep
   running". Stop it: the page says "Stopped" and the unfinished file is gone.
4. Images page: the list, Verify (now also for .mrimg), and "Restore...", which opens the Restore page
   with that image.
5. Rescue USB (update the stick from this kit first): the program opens on the Restore page and
   everything is readable and inside the screen. Restore onto the spare disk: typing the disk
   number is still required.
6. A screen with 125% or 150% scaling, if there is one: nothing is cut off.
