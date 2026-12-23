# The new interface: where things are, and what to check

For the test machine. The older test sheets still apply: the actions and their confirmations are
the same, only their place changed. Restore only onto a **spare** disk.

## Where each button went

The older test sheets use the names on the left.

| Older name | Now |
|--------|-----|
| Disk list (table) | Disk cards. Small and grey = cannot be used there; the second line says why |
| Refresh | "Reload disks", top right (or F5) |
| Compression / Format | Back up a disk, "Save as" |
| Back up disk... | Back up a disk |
| Clone disk... | Clone a disk: "Copy from" at the left, "Copy onto" at the right |
| Restore image to disk... | Restore a backup: "Backup", then "Disk to overwrite", "Restore onto disk N..." |
| Apply Windows image... | Install Windows (own page) |
| Images page: Verify / Browse files... / Convert to .cimg... | Backup files: "Check for damage" / "View files inside..." / "Convert to .cimg..." |
| Import Macrium image... | Backup files: "Convert to .cimg..." |
| Repair boot... | Fix Windows startup: "Rebuild boot files..." |
| New hardware... | Fix Windows startup: "Add drivers for this PC..." |
| Rescue media page: Create rescue USB... / Create rescue ISO... | Rescue USB stick: "Create or update rescue USB..." / "Create rescue ISO file..." |
| Save drivers to stick | "Copy drivers to rescue USB..." on Rescue USB stick (started from the stick: on Fix Windows startup) |
| Network folder... | "Network folder..." top right on Back up a disk and Backup files; "Connect network folder..." on Other tools |
| New / Detach test virtual disk... | Other tools: "Create a virtual disk..." / "Detach a virtual disk..." |
| Command prompt | Other tools (only when started from the rescue stick) |
| Activity page, progress, Cancel, log, result | Progress and log, at the bottom of the sidebar, with the percentage on every page |

Every page is built the same way: side actions top right (blue text), what to choose in the middle,
and a grey bar at the bottom with what can be done. The line in the bar says what comes next, or why
the button is grey. Blue marks the disk that is read, red the disk that will be overwritten.

Keyboard: Tab moves, Space presses, arrows choose a disk, F5 reads the disks again.

## Checks

1. Desktop: the disk cards match Disk Management (letters, labels, sizes, used space).
2. Back up a disk. The "Progress and log" page opens; look at another page meanwhile: the sidebar shows the
   percentage. At the end the result is green on that page (no message box).
3. Start a backup and press "Stop...": the question has the buttons "Stop the backup" and "Keep
   running". Stop it: the page says "Stopped" and the unfinished file is gone.
4. Backup files: the list, "Check for damage" (also for .mrimg), and "Restore...", which opens
   "Restore a backup" with that file.
5. Rescue USB (update the stick from this kit first): the program opens on "Restore a backup" and
   everything is readable and inside the screen. Restore onto the spare disk: typing the disk
   number is still required.
6. A screen with 125% or 150% scaling, if there is one: nothing is cut off.
7. Clone a disk: the disk chosen at the left turns grey at the right. The confirmation names both
   disks at the top ("From", "Onto"); they are the ones you chose.
8. Choose a disk on "Restore a backup", then open "Install Windows": no disk is chosen there.
9. Go through the sidebar once without a test sheet: does every name say what you expect to find
   there? Write down the ones that do not.
