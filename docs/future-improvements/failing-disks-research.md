# Reading failing disks: research findings and recommended design

Date: 2026-12-21. Handoff for the implementer; stands on its own. Covers F2 in `macrium-parity-and-beyond.md` and replaces its section 3.4 advice.
**State:** research only, no project code changed. Code facts are from commit `568673c`. Labels: *(code)* read in our code, *(tested)* run in a throwaway prototype, *(simulated)* a model, not a real disk.

## 1. Conclusions

1. **Never retry smaller at the spot that failed.** Read all healthy areas first and return to the bad ones last. In the simulated case of five damaged areas, 99 % of the good data was safe after 25 failed reads instead of 5,000-19,000.
2. **No format change is needed.** Late-read data can be stored in later packs, because STREAM restores the order. The unmodified v1 reader verified and restored such an image correctly *(tested)*.
3. **Do not split a failed block in halves.** It causes about twice to 4.5 times as many failed reads as going straight to 4 KiB.
4. **A vanished disk is not a bad sector.** It must pause the job, never fill the rest with zeros.
5. **Clusters NTFS already marked bad probably break our backups today.** Skip them (section 5).
6. An image with holes passes every hash check, so the result must be shown as **"completed with unreadable areas"**, never as a plain success.

## 2. Tasks, in order

| # | Task | Where | Size |
|---|---|---|---|
| D1 | Classify read errors where the Windows code still exists. `CompositeSource` rewraps errors as text, which drops `raw_os_error()` *(code)* | `disk.rs` `RawDisk::read_at`, `analyze.rs` | S |
| D2 | Leave `$BadClus:$Bad` clusters out | `analyze.rs` `ntfs_extents` | S |
| D3 | Fault-injecting `BlockSource` for tests: bad ranges, delay, flaky sectors, disk vanishes | `imgcore` tests | S |
| D4 | Rescue read order (section 4) as its own module with a map of areas | new, `imgcore` | M |
| D5 | Deferred areas in the `.cimg` writer | `source.rs`, `writer.rs` | M |
| D6 | Clone: same reader. Easier, the target accepts writes in any order | `jobs.rs` `feed_extents`, `stream_to_target` | S |
| D7 | Record holes in META and log, map them to file names, show the result | `jobs.rs`, GUI | M |
| D8 | Disk health check before the job | `wincore` | M |
| D9 | `.mrimg` output: zero-fill, list holes in the log only (the format has no known field for them) | `mrimg_write.rs` | S |

D1-D3 are useful alone and safe to do now. D5 touches the same code as the read-ahead work (C1) and resume, so coordinate them.

## 3. How Windows reports it

Microsoft's published class-driver sample (`classpnp`; the shipped driver may differ):

- **Medium error (bad sector):** not retried by Windows. The whole request fails with `STATUS_DEVICE_DATA_ERROR`. The waiting time is the drive's own retrying.
- **Hardware error:** not retried by default either.
- **Timeout:** retried, with its own counter. Microsoft documents the disk timeout as typically 60 s, so one read can block for minutes.
- Desktop drives often have no limit on their own retry time (SCT ERC off or missing); NAS drives commonly use 7 s.

| Code | Meaning | Action |
|---|---|---|
| 23 `ERROR_CRC`, 27 `ERROR_SECTOR_NOT_FOUND`, 483 `ERROR_DEVICE_HARDWARE_ERROR` | Bad area | Mark, go on |
| 121 `ERROR_SEM_TIMEOUT`, 1117 `ERROR_IO_DEVICE` | Bad area or sick disk | Mark, then re-read sector 0. If that fails too, treat as vanished |
| 21 `ERROR_NOT_READY`, 55, 433, 1167 | Disk gone | **Pause:** "reconnect the disk". Check model, serial and size again, then go on |
| Anything else | Unknown | Stop with the error, as now |

The code mapping is from general Windows knowledge; confirm it during the D3/real-disk tests. A blocked read cannot be cancelled reliably, so keep source reads on their own thread and show "waiting for the disk (45 s)".

## 4. Read order

Based on GNU ddrescue, whose manual warns that switching to small reads at an error "is a bad idea" because it wears the drive where it is weakest.

1. **Copy forward** in 1 MiB blocks. On failure mark the block, skip ahead, and double the skip at each further failure (1 MiB up to 1 GiB). Reset it after a good read.
2. **Copy backward** over the skipped parts; leave each at its first failure.
3. **Trim:** in failed blocks beside good data, read 4 KiB at a time from the good edge until the first failure.
4. **Sweep** what is still untried, 1 MiB at a time.
5. **Scrape** the rest, 4 KiB at a time.
6. **Retry** bad sectors: 0 passes by default, more on request.

Then fill what is missing with zeros and record it.

- **Order of value:** partition tables, boot sectors and `$MFT` first, then used data. If `$Bitmap` cannot be read, read everything, free space last.
- **After step 2, ask:** "99.8 % saved. Reading the rest may take 4 hours and stress the disk. [Finish now] [Continue]". Unattended: continue for at most 2 hours, then finish.
- Also skip *slow* areas in step 1 (for example under 1 MB/s), which often precede failures.
- Use the physical sector size for steps 3-6 (512 bytes on old disks). `RawDisk` is already unbuffered *(code)*.
- Use this order only after the first read error. A healthy disk keeps today's fast path.
- SSDs fail differently (fast errors, no seeking, or a sudden vanish). The same order works, but the benefit is smaller.

**Simulation:** 100 GiB of used data, 150 MB/s, 10 ms per seek, 3 s per failed read *(assumed; real drives vary widely)*.

| Damage | Method | Total | Failed reads | 99 % of good data safe after | Saved if the disk dies at 100 failures |
|---|---|---|---|---|---|
| 20 single sectors | Halving | 0.3 h | 180 | 180 failures | 65 % |
| | 1 MiB, then 4 KiB on the spot | 0.2 h | 40 | 40 | 100 % |
| | **Good areas first** | 0.2 h | 40 | **20** | 100 % |
| 5 areas of 20 MiB, 20 % bad | Halving | 16.2 h | 19,082 | 16.2 h | 3 % |
| | On the spot | 4.5 h | 5,189 | 4.5 h | 3 % |
| | **Good areas first** | 4.5 h | 5,189 | **0.2 h, 25 failures** | **99.9 %** |
| Weak head, 410 MiB lost | Halving | 176 h | 209,838 | 176 h | 34 % |
| | On the spot | 88 h | 105,411 | 88 h | 34 % |
| | **Good areas first** | 88 h | 105,411 | **0.3 h, 164 failures** | 36 % |

A weak head still needs 100+ failures before the skip gets past it, and scraping it is hopeless: hence the question after step 2 and the time limit. A larger first skip is worth testing.

## 5. Before the job

- **`$BadClus`:** chkdsk records bad clusters there and they count as used, so we would read them and fail. This follows from our code and NTFS design; it is not reproduced. Get the runs with `file_extents("...\\$BadClus:$Bad")` and mark them Unallocated. The path needs a test with admin rights. The restored volume keeps the marks; Microsoft recommends `chkdsk /b` after imaging to a new disk, so suggest it.
- **Health:** NVMe SMART log through `IOCTL_STORAGE_QUERY_PROPERTY`; otherwise WMI `MSFT_StorageReliabilityCounter` (uncorrected read errors). Many USB adapters report nothing: say "unknown", never "healthy".
- **A deleted snapshot is not a bad disk.** On any read error from a snapshot device, first check that the snapshot still exists (task S3 in `snapshots-and-used-space-research.md`).
- **Prefer the rescue stick for a failing disk.** A VSS snapshot writes to the source and copies old blocks before they change; volsnap event 14 (snapshot aborted by an I/O failure) is a known sign of a bad disk. If the snapshot fails or vanishes for this reason, offer "restart from the rescue stick".
- **Never run chkdsk or any repair on the source.** Image first, repair the copy.
- Mounting a volume can write to it even in WinPE. Setting the disk read-only first is worth testing, not yet confirmed.
- The destination must be another disk; today "image on source disk" is only a warning, make it a refusal here (decided, section 10).

## 6. Storing it in `.cimg`

Prototype: two areas read last, one 8 KiB range lost, everything else in order. Using the v1 code at `568673c`: full verify passed, restore was identical apart from the zeroed range, and `read_disk_range` across the hole was right *(tested)*.

- End the current chunk at the edge of an area, then start a new chunker run on the other side. FastCDC must never run across a hole.
- Keep one reference list per segment and join them in disk order at the end. Today `refs` is one growing list, and `SharedExtents` is built strictly in order *(code)*; both need this change.
- Lost ranges become `Zero` extents plus `"unreadable": [{"offset":..,"len":..,"files":[..]}]` in META. A restore then writes zeros there instead of leaving old data on the target.
- META is written first today, before the holes are known. The v1 reader accepts it anywhere (it only checks the footer offset) *(code, not tested)*, so write it after the packs in rescue mode.
- v2: add an `Unreadable` extent kind so tools cannot miss it.
- **Resume fits well:** save the area map every minute; good chunks are already in the packs. A disk that vanished can continue after a power cycle. With a fresh read, only untried areas need the source: do *not* re-read good areas from a dying disk, unlike the normal resume in `format-v2-research.md` section 7. That needs the segment lists saved too (a CHECKPOINT record), and is valid only offline, without a snapshot.

## 7. Which files are damaged

- `FSCTL_LOOKUP_STREAM_FROM_CLUSTER` (Windows 7+) names the file at given clusters, but Microsoft calls it very resource-intensive and advises enumerating the MFT for many lookups.
- **Do it on the finished image, not the dying disk:** walk the MFT once, compare data runs with the holes.
- Report by importance: partition table, NTFS metadata, Windows system files and registry, then user files. Example: "2 files damaged: `Users\...\film.mp4` (8 KiB)". Clusters without a file: "free or system area".
- Show it again before a restore, and suggest `chkdsk /f` plus `sfc /scannow` afterwards when system files are hit.

## 8. Better than Macrium

Macrium fails by default; with "ignore bad sectors" it continues and can log each bad cluster. Its documentation mentions no read order, file names, resume for this case or health check. All of these would be ours, and the default is a clear question instead of a failed job.

## 9. Testing without risking a disk

| Level | How | Who |
|---|---|---|
| Logic | D3 wrapper around `MemSource`/`FileSource`; compare with the known truth | Agent, any time |
| Windows error path | Linux VM with `dm-error`/`dm-flakey` exported over iSCSI to a Windows VM, to see real error codes. Not tried | Agent, VMs only |
| Real disk | An old failing disk as **source only**, from the rescue stick, image to another disk | **Owner**, other machine |

Acceptance: no good sector missing; every bad range listed exactly; vanish at 50 % then reconnect gives the same image; result never says plain "OK"; healthy-disk speed unchanged.

## 10. Decided by the owner on 2026-12-21

1. **First bad sector:** switch to the rescue order and continue without asking. Ask only after step 2, when the healthy areas are saved.
2. **Nobody answers:** keep trying the bad areas for at most 2 hours, then finish as "completed with unreadable areas".
3. **Image on the failing disk itself:** refused.

## 11. Sources and reproduction

[ddrescue manual](https://www.gnu.org/software/ddrescue/manual/ddrescue_manual.html), [classpnp sample](https://github.com/microsoft/Windows-driver-samples/tree/main/storage/class/classpnp/src), [Storport registry / 60 s timeout](https://learn.microsoft.com/en-us/windows-hardware/drivers/storage/registry-entries-for-storport-miniport-drivers), [cluster-to-file lookup](https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ni-winioctl-fsctl_lookup_stream_from_cluster), [chkdsk /b](https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/chkdsk), [NVMe health](https://learn.microsoft.com/en-us/windows/win32/fileio/working-with-nvme-devices), [reliability counters](https://learn.microsoft.com/en-us/windows-hardware/drivers/storage/msft-storagereliabilitycounter), [volsnap 14](https://support.quest.com/kb/132285/volsnap-14-event-with-failed-appassure-backups), [error recovery control](https://en.wikipedia.org/wiki/Error_recovery_control).

Prototypes: `prototypes/failing-disks/sim.rs` (section 4) and `prototypes/failing-disks/holes`.
