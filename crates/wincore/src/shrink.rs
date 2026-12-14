//! Restore onto a disk smaller than the image's layout ("shrink on restore", owner-unlocked
//! 2026-12-13, DESIGN 7).
//!
//! NTFS data is spread over the whole volume, so shrinking means moving files. That is left to
//! Windows (the same relocation `diskpart shrink` / Disk Management use, also in WinPE):
//! 1. the image is restored into a temporary dynamic VHDX in a work folder (verified restore
//!    path, as "Browse image");
//! 2. the chosen NTFS partition is shrunk there with `diskpart shrink`, and its new length is
//!    read back from the partition table;
//! 3. the VHDX, attached read-only, is cloned onto the target: the partitions after the shrunk
//!    one move left (layout compaction), then the shrunk partition grows into what is left;
//! 4. the VHDX is deleted.
//!
//! The target is not touched before step 3, and only after the shrink was verified.

use crate::disk::query_disk;
use crate::handle::wide;
use crate::jobs::{fmt_bytes, prepare_clone, JobResult, JobUi, RestoreOutcome};
use crate::target::{check_target, CheckOptions, TargetCheck};
use imgcore::format::ExtentKind;
use imgcore::layout::SourceLayout;
use imgcore::Image;
use std::path::{Path, PathBuf};

const MIB: u64 = 1 << 20;

pub struct ShrinkPrep {
    pub image: PathBuf,
    pub work: PathBuf,
    pub check: TargetCheck,
    pub allow_physical: bool,
    /// Partition (table slot) of the image that is shrunk.
    pub part: u32,
    pub part_offset: u64,
    pub part_len: u64,
    /// Data stored for that partition in the image.
    pub part_used: u64,
    /// Largest length it may keep on the target.
    pub new_len: u64,
    /// Space the temporary VHDX may take in the work folder.
    pub work_need: u64,
    pub problems: Vec<String>,
}

impl ShrinkPrep {
    pub fn refused(&self) -> bool {
        !self.check.refusals.is_empty() || !self.problems.is_empty()
    }

    pub fn summary(&self) -> Vec<String> {
        let d = &self.check.disk;
        let mut v = vec![format!(
            "Target: disk {} - {} {} [{}], serial '{}', {} (smaller than the image's layout)",
            d.number,
            d.vendor,
            d.model,
            d.bus_name(),
            d.serial,
            fmt_bytes(d.size)
        )];
        for vol in &self.check.volumes {
            v.push(format!("  volume {vol} will be locked and dismounted"));
        }
        v.push(format!("Image: {}", self.image.display()));
        v.push(format!(
            "Shrink: partition {} ({} with {} of data) is shrunk to at most {} by Windows (it moves the files), in a temporary copy",
            self.part,
            fmt_bytes(self.part_len),
            fmt_bytes(self.part_used),
            fmt_bytes(self.new_len)
        ));
        v.push(format!(
            "Temporary copy: a virtual disk in {} (needs up to {} free there; deleted afterwards)",
            self.work.display(),
            fmt_bytes(self.work_need)
        ));
        v.push("Then the copy is cloned onto the target: the partitions after it move left, the shrunk partition grows into the rest of the disk.".into());
        for w in &self.check.warnings {
            v.push(format!("note: {w}"));
        }
        for p in &self.problems {
            v.push(format!("REFUSED: {p}"));
        }
        for r in &self.check.refusals {
            v.push(format!("REFUSED: {r}"));
        }
        v
    }
}

/// UNC path or a mapped network drive.
fn is_network(p: &Path) -> bool {
    let t = p.to_string_lossy();
    if t.starts_with("\\\\") && !t.starts_with("\\\\?\\") {
        return true;
    }
    let root: String = t.chars().take(2).chain("\\".chars()).collect();
    root.as_bytes().get(1) == Some(&b':') && unsafe { windows_sys::Win32::Storage::FileSystem::GetDriveTypeW(wide(&root).as_ptr()) } == 4
}

/// File system of the volume holding `dir` ("NTFS", "FAT32", ...).
pub(crate) fn fs_of(dir: &Path) -> Option<String> {
    use windows_sys::Win32::Storage::FileSystem::{GetVolumeInformationW, GetVolumePathNameW};
    let mut root = [0u16; 512];
    if unsafe { GetVolumePathNameW(wide(&dir.to_string_lossy()).as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0 {
        return None;
    }
    let mut fs = [0u16; 64];
    let ok = unsafe {
        GetVolumeInformationW(root.as_ptr(), std::ptr::null_mut(), 0, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), fs.as_mut_ptr(), fs.len() as u32)
    };
    (ok != 0).then(|| String::from_utf16_lossy(&fs[..fs.iter().position(|&c| c == 0).unwrap_or(0)]))
}

/// A virtual disk file larger than 4 GiB needs NTFS or ReFS.
fn fs_ok(dir: &Path) -> bool {
    fs_of(dir).is_some_and(|f| f.eq_ignore_ascii_case("NTFS") || f.eq_ignore_ascii_case("ReFS"))
}

pub(crate) fn free_bytes(dir: &Path) -> Option<u64> {
    let mut free = 0u64;
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(wide(&dir.to_string_lossy()).as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut())
    };
    (ok != 0).then_some(free)
}

/// True when the image's layout does not fit on disk `disk` as it is (a normal restore is
/// refused) but the disk is not empty-handed either: shrink on restore is the way.
pub fn needs_shrink(image: &Path, disk: u32) -> bool {
    let Ok(img) = Image::open(image) else { return false };
    let Ok(d) = query_disk(disk) else { return false };
    if d.size >= img.header.disk_size {
        return false;
    }
    let (size, sector) = (img.header.disk_size, img.header.sector_size);
    match SourceLayout::parse(sector as u64, size, &mut |o, l| img.read_disk_range(o, l)) {
        Ok(l) => l.plan(d.size).is_err(),
        Err(_) => false,
    }
}

/// A folder for the temporary copy: the image's own folder if it qualifies, else the root of
/// the local volume (not on `disk`) with the most free space. None if no volume has `need`.
pub fn pick_work_dir(image: &Path, disk: u32, need: u64) -> Option<PathBuf> {
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
    let ok = |p: &Path| {
        !is_network(p)
            && p.is_dir()
            && fs_ok(p)
            && matches!(crate::target::disks_of_path(p), Ok(d) if !d.is_empty() && !d.contains(&disk))
            && free_bytes(p).is_some_and(|f| f >= need)
    };
    if let Some(dir) = image.parent().filter(|p| ok(p)) {
        return Some(dir.to_path_buf());
    }
    let mask = unsafe { GetLogicalDrives() };
    (0..26u8)
        .filter(|i| mask & (1 << i) != 0)
        .map(|i| PathBuf::from(format!("{}:\\", (b'A' + i) as char)))
        .filter(|p| matches!(unsafe { GetDriveTypeW(wide(&p.to_string_lossy()).as_ptr()) }, 2 | 3))
        .filter(|p| ok(p))
        .max_by_key(|p| free_bytes(p).unwrap_or(0))
}

/// Read-only: checks target disk `disk`, picks the partition to shrink (`part`, or the largest
/// NTFS one), checks that its data fits and that `work` (None = picked here) can hold the
/// temporary copy.
pub fn prepare_shrink_restore(image: &Path, disk: u32, part: Option<u32>, work: Option<&Path>, allow_physical: bool) -> JobResult<ShrinkPrep> {
    let img = Image::open(image).map_err(|e| format!("cannot open image: {e}"))?;
    let (size, sector) = (img.header.disk_size, img.header.sector_size);
    let layout = SourceLayout::parse(sector as u64, size, &mut |o, l| img.read_disk_range(o, l)).map_err(|e| e.to_string())?;
    let ntfs = |off: u64| img.read_disk_range(off, 512).map(|b| &b[3..11] == b"NTFS    ").unwrap_or(false);
    let mut problems = Vec::new();
    let p = match part {
        Some(n) => layout.parts.iter().find(|p| p.number == n).ok_or_else(|| format!("the image has no partition {n}"))?,
        None => layout
            .parts
            .iter()
            .filter(|p| ntfs(p.offset))
            .max_by_key(|p| p.len)
            .ok_or("the image has no NTFS partition to shrink")?,
    };
    if layout.scheme == imgcore::layout::Scheme::Mbr && layout.parts.iter().any(|q| matches!(q.type_raw[0], 0x05 | 0x0F | 0x85)) {
        problems.push("the image's disk has an extended partition (logical drives); shrink on restore supports primary partitions only".into());
    }
    if !ntfs(p.offset) {
        problems.push(format!("partition {} is not NTFS; only NTFS partitions can be shrunk", p.number));
    }
    let map = img.diskmap().map_err(|e| e.to_string())?;
    let (pa, pb) = (p.offset, p.offset + p.len);
    let part_used: u64 = map
        .iter()
        .filter(|e| e.kind == ExtentKind::Data)
        .map(|e| (e.offset + e.len).min(pb).saturating_sub(e.offset.max(pa)))
        .sum();
    let all_data: u64 = map.iter().filter(|e| e.kind == ExtentKind::Data).map(|e| e.len).sum();
    let check = check_target(disk, image, sector, &mut |_| Ok(Vec::new()), &CheckOptions { allow_physical })
        .map_err(|e| format!("cannot check disk {disk}: {e}"))?;
    let target = check.disk.size;
    if target >= size {
        problems.push(format!("disk {disk} is not smaller than the image's disk; restore it normally"));
    }
    let new_len = match layout.shrink_room(target, p.number) {
        Ok(r) => r.min(p.len),
        Err(e) => {
            problems.push(e.to_string());
            0
        }
    };
    // Windows cannot pack a volume completely (MFT, logs, immovable files): keep a margin.
    let margin = (part_used / 20).max(1 << 30);
    if new_len > 0 && part_used + margin > new_len {
        problems.push(format!(
            "partition {} holds {} of data; on disk {disk} it can have at most {} (a margin of {} is needed): the target is too small",
            p.number,
            fmt_bytes(part_used),
            fmt_bytes(new_len),
            fmt_bytes(margin)
        ));
    }
    // A dynamic VHDX keeps the blocks that moved files left behind: data past the new end
    // is stored twice.
    let cut_start = pa + new_len.min(p.len);
    let moved: u64 = map
        .iter()
        .filter(|e| e.kind == ExtentKind::Data)
        .map(|e| (e.offset + e.len).min(pb).saturating_sub(e.offset.max(cut_start)))
        .sum();
    let work_need = all_data + moved + all_data / 10 + (1 << 30);
    let work = match work {
        Some(w) => w.to_path_buf(),
        None => match pick_work_dir(image, disk, work_need) {
            Some(w) => w,
            None => {
                problems.push(format!("no local disk other than disk {disk} has {} free for the temporary copy", fmt_bytes(work_need)));
                PathBuf::new()
            }
        },
    };
    let work = work.as_path();
    if work.as_os_str().is_empty() {
    } else if is_network(work) {
        problems.push("the work folder must be on a local disk (a virtual disk cannot be attached from a network folder)".into());
    } else if !work.is_dir() {
        problems.push(format!("work folder {} does not exist", work.display()));
    } else if !fs_ok(work) {
        problems.push(format!(
            "the work folder is on a {} volume; the temporary virtual disk needs NTFS (files over 4 GiB)",
            fs_of(work).unwrap_or_else(|| "unknown".into())
        ));
    } else {
        match crate::target::disks_of_path(work) {
            Ok(d) if d.is_empty() => problems.push("the work folder must be on a local disk (a virtual disk cannot be attached from a network folder)".into()),
            Ok(d) if d.contains(&disk) => problems.push(format!("the work folder is on disk {disk}, the target")),
            Ok(_) => {}
            Err(e) => problems.push(format!("cannot locate the work folder's disk: {e}")),
        }
        match free_bytes(work) {
            Some(f) if f < work_need => problems.push(format!("the work folder has {} free; the temporary copy needs up to {}", fmt_bytes(f), fmt_bytes(work_need))),
            None => problems.push("cannot read the free space of the work folder".into()),
            _ => {}
        }
    }
    Ok(ShrinkPrep {
        image: image.to_path_buf(),
        work: work.to_path_buf(),
        check,
        allow_physical,
        part: p.number,
        part_offset: p.offset,
        part_len: p.len,
        part_used,
        new_len,
        work_need,
        problems,
    })
}

/// Passes messages on, minus the live-read warning: the clone source is a read-only copy.
struct CopyUi<'a>(&'a dyn JobUi);

impl JobUi for CopyUi<'_> {
    fn progress(&self, stage: crate::jobs::Stage, done: u64, total: u64) {
        self.0.progress(stage, done, total)
    }
    fn message(&self, text: &str) {
        if !text.contains("snapshots are off") && !text.starts_with("planning source disk") && !text.contains("already uses all free space") {
            self.0.message(text)
        }
    }
    fn cancel_flag(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        self.0.cancel_flag()
    }
}

/// Detaches and deletes the temporary VHDX however the job ends.
struct TempVhd(PathBuf);

impl Drop for TempVhd {
    fn drop(&mut self) {
        let _ = crate::vhd::detach(&self.0);
        let _ = std::fs::remove_file(&self.0);
    }
}

pub fn restore_shrink(prep: &ShrinkPrep, readback: bool, ui: &dyn JobUi) -> JobResult<(RestoreOutcome, String)> {
    let n = prep.check.disk.number;
    let fresh = prepare_shrink_restore(&prep.image, n, Some(prep.part), Some(&prep.work), prep.allow_physical)?;
    if fresh.refused() {
        return Err(format!("refused:\n{}", fresh.summary().join("\n")));
    }
    if fresh.check.disk != prep.check.disk || fresh.new_len != prep.new_len {
        return Err(format!("disk {n} changed since you confirmed; nothing was written"));
    }
    let started = std::time::Instant::now();
    let img = Image::open(&prep.image).map_err(|e| format!("cannot open image: {e}"))?;
    let (size, sector) = (img.header.disk_size, img.header.sector_size);
    drop(img);

    // 1. Temporary copy.
    let vhd = prep.work.join(format!("ImageRescue-shrink-{}-{}.vhdx", std::process::id(), crate::jobs::unix_now()));
    ui.message(&format!("step 1 of 3: restoring the image into a temporary virtual disk {}...", vhd.display()));
    let vn = crate::vhd::create_and_attach(&vhd, size, sector).map_err(|e| format!("cannot create {}: {e}", vhd.display()))?;
    let guard = TempVhd(vhd.clone());
    let rp = crate::jobs::prepare_restore(&prep.image, vn, None, false)?;
    if rp.refused() {
        return Err(format!("the temporary virtual disk was refused: {}", rp.check.refusals.join("; ")));
    }
    crate::jobs::restore_into_new_vhd(&rp, ui)?;

    if ui.cancelled() {
        return Err("cancelled by the user; the target was not touched".into());
    }
    // 2. Shrink it there.
    let cut = prep.part_len - prep.new_len;
    let cut_mib = cut.div_ceil(MIB);
    ui.message(&format!("step 2 of 3: shrinking partition {} by {} (Windows moves the files; this can take a while)...", prep.part, fmt_bytes(cut_mib * MIB)));
    let vol = crate::target::volume_at(vn, prep.part_offset).ok_or("the partition to shrink did not appear as a volume")?;
    let letter = crate::wim::TempLetter::mount(&vol)?;
    let script = prep.work.join(format!("ImageRescue-shrink-{}.txt", std::process::id()));
    std::fs::write(&script, format!("select volume {}\r\nshrink desired={cut_mib} minimum={cut_mib}\r\n", letter.drive().trim_end_matches(':')))
        .map_err(|e| format!("cannot write {}: {e}", script.display()))?;
    let out = crate::quiet(&mut std::process::Command::new("diskpart.exe")).arg("/s").arg(&script).output();
    let _ = std::fs::remove_file(&script);
    drop(letter);
    let out = out.map_err(|e| format!("cannot run diskpart: {e}"))?;
    let now = query_disk(vn).map_err(|e| format!("cannot re-read the temporary virtual disk: {e}"))?;
    let len = now.partitions.iter().find(|p| p.offset == prep.part_offset).map(|p| p.len).unwrap_or(u64::MAX);
    if !out.status.success() || len > prep.new_len {
        let text = String::from_utf8_lossy(&out.stdout);
        let tail: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        return Err(format!(
            "Windows could not shrink partition {} to {} (it is {} now; files that cannot be moved, e.g. a large MFT, may be in the way). The target was not touched.\ndiskpart: {}",
            prep.part,
            fmt_bytes(prep.new_len),
            fmt_bytes(len.min(prep.part_len)),
            tail[tail.len().saturating_sub(3)..].join(" | ")
        ));
    }
    ui.message(&format!("partition {} is now {}", prep.part, fmt_bytes(len)));
    crate::vhd::detach(&vhd).map_err(|e| format!("cannot detach {}: {e}", vhd.display()))?;
    let vn = crate::vhd::attach_read_only(&vhd).map_err(|e| format!("cannot attach {} read-only: {e}", vhd.display()))?;

    if ui.cancelled() {
        return Err("cancelled by the user; the target was not touched".into());
    }
    // 3. Clone onto the target.
    ui.message(&format!("step 3 of 3: copying onto disk {n}..."));
    let cp = prepare_clone(vn, n, Some(prep.part), prep.allow_physical)?;
    if cp.refused() {
        return Err(format!("disk {n} was refused for the copy: {}", cp.summary().join("; ")));
    }
    if cp.check.disk != prep.check.disk {
        return Err(format!("disk {n} changed since you confirmed; nothing was written"));
    }
    let mut outcome = crate::jobs::clone_disk(&cp, false, false, readback, &CopyUi(ui))?;
    outcome.seconds = started.elapsed().as_secs_f64();
    if outcome.grow.as_deref().is_some_and(|g| g.contains("already uses all free space")) {
        outcome.grow = None;
    }
    drop(guard);
    let msg = format!("partition {} was shrunk from {} to {} in a temporary copy (deleted), then copied onto disk {n}", prep.part, fmt_bytes(prep.part_len), fmt_bytes(len));
    Ok((outcome, msg))
}
