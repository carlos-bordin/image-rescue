//! Restore or clone onto a disk smaller than the source's layout ("shrink on restore",
//! owner-unlocked 2026-12-13, DESIGN 7; clone and direct `.mrimg` restore since batch 2).
//!
//! NTFS data is spread over the whole volume, so shrinking means moving files. That is left to
//! Windows (the same relocation `diskpart shrink` / Disk Management use, also in WinPE):
//! 1. the source (a `.cimg`, a Macrium `.mrimg` or a disk) is written into a temporary dynamic
//!    VHDX in a work folder (verified restore path / a normal clone);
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
use imgcore::layout::{Scheme, SourceLayout};
use imgcore::BlockSource;
use std::path::{Path, PathBuf};

const MIB: u64 = 1 << 20;

/// What is written onto the smaller disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShrinkSource {
    /// An Image Rescue image.
    Image(PathBuf),
    /// A Macrium Reflect image (restored directly).
    Mrimg(PathBuf),
    /// Another disk (clone).
    Disk(u32),
}

impl ShrinkSource {
    pub fn describe(&self) -> String {
        match self {
            ShrinkSource::Image(p) => format!("Image: {}", p.display()),
            ShrinkSource::Mrimg(p) => format!("Macrium image: {}", p.display()),
            ShrinkSource::Disk(n) => format!("Source: disk {n} (only read; through a VSS snapshot on a running Windows)"),
        }
    }
    fn file(&self) -> Option<&Path> {
        match self {
            ShrinkSource::Image(p) | ShrinkSource::Mrimg(p) => Some(p),
            ShrinkSource::Disk(_) => None,
        }
    }
    fn what(&self) -> &'static str {
        match self {
            ShrinkSource::Disk(_) => "source disk",
            _ => "image",
        }
    }
}

pub struct ShrinkPrep {
    pub source: ShrinkSource,
    pub work: PathBuf,
    pub check: TargetCheck,
    pub allow_physical: bool,
    /// Partition (table slot) of the source that is shrunk.
    pub part: u32,
    pub part_offset: u64,
    pub part_len: u64,
    /// Which image or disk was confirmed (`Facts::id`).
    pub source_id: String,
    /// Data in that partition (exact for images; used space of the volume for a disk).
    pub part_used: u64,
    /// Largest length it may keep on the target.
    pub new_len: u64,
    /// Space the temporary VHDX may take in the work folder.
    pub work_need: u64,
    pub problems: Vec<String>,
    /// Boot mode of the source vs this PC, and a failing source disk.
    pub compat: Vec<String>,
}

impl ShrinkPrep {
    pub fn refused(&self) -> bool {
        !self.check.refusals.is_empty() || !self.problems.is_empty()
    }

    pub fn summary(&self) -> Vec<String> {
        let d = &self.check.disk;
        let mut v = vec![format!(
            "Target: disk {} - {} {} [{}], serial '{}', {} (smaller than the {}'s layout)",
            d.number,
            d.vendor,
            d.model,
            d.bus_name(),
            d.serial,
            fmt_bytes(d.size),
            self.source.what()
        )];
        v.extend(crate::jobs::current_lines(d));
        for vol in &self.check.volumes {
            v.push(format!("  volume {vol} will be locked and dismounted"));
        }
        v.push(self.source.describe());
        if let ShrinkSource::Image(p) = &self.source {
            v.extend(Some(crate::images::describe(p).note).filter(|n| !n.is_empty()).map(|n| format!("Image: {n}")));
        }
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
            v.push(format!("Layout: {w}"));
        }
        v.extend(self.compat.iter().cloned());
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

/// What planning needs to know about a source.
struct Facts {
    /// Tells the source from another image of that name or another disk of that number.
    id: String,
    size: u64,
    sector: u32,
    layout: SourceLayout,
    /// Offsets of partitions holding NTFS.
    ntfs: Vec<u64>,
    /// Exact data ranges (images); None for a disk.
    data: Option<Vec<(u64, u64)>>,
    /// Used bytes per partition offset (a disk: from its volumes; partitions without a
    /// volume count whole).
    used: Vec<(u64, u64)>,
}

fn facts_from(size: u64, sector: u32, read: &mut dyn FnMut(u64, usize) -> imgcore::error::Result<Vec<u8>>) -> JobResult<(SourceLayout, Vec<u64>)> {
    let layout = SourceLayout::parse(sector as u64, size, read).map_err(|e| e.to_string())?;
    let ntfs = layout.parts.iter().filter(|p| read(p.offset, 512).map(|b| &b[3..11] == b"NTFS    ").unwrap_or(false)).map(|p| p.offset).collect();
    Ok((layout, ntfs))
}

fn disk_id(d: &crate::disk::DiskInfo) -> String {
    format!("{d:?}")
}

fn facts(src: &ShrinkSource) -> JobResult<Facts> {
    let by_ranges = |layout: &SourceLayout, data: &[(u64, u64)]| -> Vec<(u64, u64)> {
        layout.parts.iter().map(|p| (p.offset, data.iter().map(|&(a, b)| b.min(p.offset + p.len).saturating_sub(a.max(p.offset))).sum())).collect()
    };
    match src {
        ShrinkSource::Image(path) => {
            let img = crate::jobs::open_image(path)?.0;
            let (size, sector) = (img.header.disk_size, img.header.sector_size);
            let (layout, ntfs) = facts_from(size, sector, &mut |o, l| img.read_disk_range(o, l))?;
            let data: Vec<(u64, u64)> = img.diskmap().map_err(|e| e.to_string())?.iter().filter(|e| e.kind == ExtentKind::Data).map(|e| (e.offset, e.offset + e.len)).collect();
            let used = by_ranges(&layout, &data);
            Ok(Facts { id: img.identity(), size, sector, layout, ntfs, data: Some(data), used })
        }
        ShrinkSource::Mrimg(path) => {
            let img = imgcore::mrimg::MrImage::open(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
            let mut s = img.source().map_err(|e| e.to_string())?;
            let size = img.disk_size;
            let (layout, ntfs) = facts_from(size, 512, &mut |o, l| {
                let mut b = vec![0u8; l];
                s.read_at(o, &mut b)?;
                Ok(b)
            })?;
            let data: Vec<(u64, u64)> = img.extents().iter().filter(|e| e.kind == ExtentKind::Data).map(|e| (e.offset, e.offset + e.len)).collect();
            let used = by_ranges(&layout, &data);
            Ok(Facts { id: img.identity(), size, sector: 512, layout, ntfs, data: Some(data), used })
        }
        ShrinkSource::Disk(n) => {
            let d = crate::disk::query_source(*n).map_err(|e| format!("cannot open source disk {n}: {e}"))?;
            let mut raw = crate::disk::open_tables(&d).map_err(|e| format!("cannot read source disk {n}: {e}"))?;
            let (layout, ntfs) = facts_from(d.size, d.sector_size, &mut |o, l| {
                let mut b = vec![0u8; l];
                raw.read_at(o, &mut b)?;
                Ok(b)
            })?;
            let used = layout
                .parts
                .iter()
                .map(|p| (p.offset, crate::target::volume_at(*n, p.offset).and_then(|v| crate::volume::used(&format!("{}\\", v.trim_end_matches('\\')))).unwrap_or(p.len)))
                .collect();
            Ok(Facts { id: disk_id(&d), size: d.size, sector: d.sector_size, layout, ntfs, data: None, used })
        }
    }
}

/// True when the source's layout does not fit on disk `disk` as it is (a normal restore /
/// clone is refused) but a shrink might: shrink on restore is the way.
pub fn needs_shrink_src(src: &ShrinkSource, disk: u32) -> bool {
    let Ok(d) = query_disk(disk) else { return false };
    let Ok(f) = facts(src) else { return false };
    d.size < f.size && f.layout.plan(d.size).is_err()
}

pub fn needs_shrink(image: &Path, disk: u32) -> bool {
    needs_shrink_src(&ShrinkSource::Image(image.to_path_buf()), disk)
}

/// A folder for the temporary copy: `prefer` if it qualifies, else the root of the local
/// volume (on none of the `avoid` disks) with the most free space. None if none has `need`.
pub fn pick_work_dir(prefer: Option<&Path>, avoid: &[u32], need: u64) -> Option<PathBuf> {
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
    let ok = |p: &Path| {
        !is_network(p)
            && p.is_dir()
            && fs_ok(p)
            && matches!(crate::target::disks_of_path(p), Ok(d) if !d.is_empty() && !d.iter().any(|x| avoid.contains(x)))
            && free_bytes(p).is_some_and(|f| f >= need)
    };
    if let Some(dir) = prefer.filter(|p| ok(p)) {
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
pub fn prepare_shrink(src: &ShrinkSource, disk: u32, part: Option<u32>, work: Option<&Path>, allow_physical: bool) -> JobResult<ShrinkPrep> {
    let f = facts(src)?;
    let (size, sector, layout) = (f.size, f.sector, &f.layout);
    let mut problems = Vec::new();
    let p = match part {
        Some(n) => layout.parts.iter().find(|p| p.number == n).ok_or_else(|| format!("the {} has no partition {n}", src.what()))?,
        None => layout
            .parts
            .iter()
            .filter(|p| f.ntfs.contains(&p.offset))
            .max_by_key(|p| p.len)
            .ok_or_else(|| format!("the {} has no NTFS partition to shrink", src.what()))?,
    };
    if layout.scheme == Scheme::Mbr && layout.parts.iter().any(|q| matches!(q.type_raw[0], 0x05 | 0x0F | 0x85)) {
        problems.push(format!("the {} has an extended partition (logical drives); shrink supports primary partitions only", src.what()));
    }
    if let ShrinkSource::Disk(s) = src {
        if *s == disk {
            problems.push("the source and the target are the same disk".into());
        }
        // The temporary copy carries the source's MBR disk signature while the source is
        // online: Windows would take the copy offline or give it a new signature (which the
        // copy's boot entries do not know). GPT disks with twin GUIDs work.
        if layout.scheme == Scheme::Mbr {
            problems.push(format!(
                "disk {s} is an MBR disk: cloning it onto a smaller disk is not supported yet (the temporary copy would collide with the source's disk signature)"
            ));
        }
    }
    if !f.ntfs.contains(&p.offset) {
        problems.push(format!("partition {} is not NTFS; only NTFS partitions can be shrunk", p.number));
    }
    let (pa, pb) = (p.offset, p.offset + p.len);
    let part_used = f.used.iter().find(|u| u.0 == pa).map(|u| u.1).unwrap_or(p.len);
    let all_data: u64 = f.used.iter().map(|u| u.1).sum();
    // The program's own location is protected like an image file would be (clone).
    let protect = match src.file() {
        Some(p) => p.to_path_buf(),
        None => std::env::current_exe().map_err(|e| e.to_string())?,
    };
    let check = check_target(disk, &protect, sector, &mut |_| Ok(Vec::new()), &CheckOptions { allow_physical })
        .map_err(|e| format!("cannot check disk {disk}: {e}"))?;
    let target = check.disk.size;
    if target >= size {
        problems.push(format!("disk {disk} is not smaller than the {}'s disk; restore or clone normally", src.what()));
    } else if layout.plan(target).is_ok() {
        problems.push(format!("the partitions fit on disk {disk} as they are; restore or clone without shrinking"));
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
    // is stored twice (for a disk, where the data sits is unknown: assume all of it moves).
    let cut_start = pa + new_len.min(p.len);
    let moved: u64 = match &f.data {
        Some(d) => d.iter().map(|&(a, b)| b.min(pb).saturating_sub(a.max(cut_start))).sum(),
        None => part_used,
    };
    let work_need = all_data + moved + all_data / 10 + (1 << 30);
    let mut avoid = vec![disk];
    if let ShrinkSource::Disk(s) = src {
        avoid.push(*s);
    }
    let work = match work {
        Some(w) => w.to_path_buf(),
        None => match pick_work_dir(src.file().and_then(Path::parent), &avoid, work_need) {
            Some(w) => w,
            None => {
                problems.push(format!(
                    "no local disk other than {} has {} free for the temporary copy",
                    avoid.iter().map(|d| format!("disk {d}")).collect::<Vec<_>>().join(" and "),
                    fmt_bytes(work_need)
                ));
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
            Ok(d) if avoid.iter().skip(1).any(|s| d.contains(s)) => problems.push("the work folder is on the source disk".into()),
            Ok(_) => {}
            Err(e) => problems.push(format!("cannot locate the work folder's disk: {e}")),
        }
        match free_bytes(work) {
            Some(f) if f < work_need => problems.push(format!("the work folder has {} free; the temporary copy needs up to {}", fmt_bytes(f), fmt_bytes(work_need))),
            None => problems.push("cannot read the free space of the work folder".into()),
            _ => {}
        }
    }
    let mut compat = crate::jobs::boot_mode_lines(layout);
    if let ShrinkSource::Disk(s) = src {
        if let Ok(d) = crate::disk::query_source(*s) {
            compat.extend(crate::jobs::health_warning(&d, &crate::damage::health(&d)).map(|w| format!("WARNING: {w}")));
        }
    }
    Ok(ShrinkPrep {
        source: src.clone(),
        work: work.to_path_buf(),
        check,
        allow_physical,
        part: p.number,
        part_offset: p.offset,
        part_len: p.len,
        source_id: f.id,
        part_used,
        new_len,
        work_need,
        problems,
        compat,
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
    fn damage(&self, status: &imgcore::DamageStatus, damage: &std::sync::Arc<imgcore::Damage>) {
        self.0.damage(status, damage)
    }
}

/// Detaches and deletes the temporary VHDX however the job ends.
struct TempVhd {
    path: PathBuf,
    held: Option<crate::handle::Handle>,
}

impl Drop for TempVhd {
    fn drop(&mut self) {
        let _ = crate::vhd::detach(&self.path);
        self.held = None;
        for _ in 0..10 {
            if std::fs::remove_file(&self.path).is_ok() || !self.path.exists() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }
}

/// Temporary copies of runs that were killed. One in use is attached and cannot be deleted.
fn remove_leftovers(dir: &Path) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with("ImageRescue-shrink-") && name.ends_with(".vhdx") {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

pub fn restore_shrink(prep: &ShrinkPrep, readback: bool, ui: &dyn JobUi) -> JobResult<(RestoreOutcome, String)> {
    remove_leftovers(&prep.work);
    let n = prep.check.disk.number;
    let fresh = prepare_shrink(&prep.source, n, Some(prep.part), Some(&prep.work), prep.allow_physical)?;
    if fresh.refused() {
        return Err(format!("refused:\n{}", fresh.summary().join("\n")));
    }
    if fresh.check.disk != prep.check.disk || fresh.new_len != prep.new_len {
        return Err(format!("disk {n} changed since you confirmed; nothing was written"));
    }
    let other = || format!("the {} is not the one you confirmed any more; nothing was written", prep.source.what());
    let started = std::time::Instant::now();
    let f = facts(&prep.source)?;
    if f.id != prep.source_id {
        return Err(other());
    }
    let (size, sector) = (f.size, f.sector);

    // 1. Temporary copy.
    let vhd = prep.work.join(format!("ImageRescue-shrink-{}-{}.vhdx", std::process::id(), crate::jobs::unix_now()));
    ui.message(&format!(
        "step 1 of 3: {} into a temporary virtual disk {}...",
        match prep.source {
            ShrinkSource::Disk(s) => format!("copying disk {s}"),
            _ => "restoring the image".into(),
        },
        vhd.display()
    ));
    let (h, vn) = crate::vhd::create_and_attach_temp(&vhd, size, sector).map_err(|e| format!("cannot create {}: {e}", vhd.display()))?;
    let mut guard = TempVhd { path: vhd.clone(), held: Some(h) };
    // What went wrong while the disk in use was read (step 1).
    let mut copy_warnings = Vec::new();
    let refused = |r: &[String]| format!("the temporary virtual disk was refused: {}", r.join("; "));
    let step1 = |e: String| format!("{}; disk {n} was not touched", crate::jobs::virtual_target_error(e));
    match &prep.source {
        ShrinkSource::Image(img) => {
            let rp = crate::jobs::prepare_restore(img, vn, None, false)?;
            if rp.refused() {
                return Err(refused(&rp.check.refusals));
            }
            if rp.image.identity() != prep.source_id {
                return Err(other());
            }
            crate::jobs::restore_into_new_vhd(&rp, ui).map_err(step1)?;
        }
        ShrinkSource::Mrimg(img) => {
            let mut rp = crate::jobs::prepare_mrimg_restore(img, vn, None, false)?;
            if rp.refused() {
                return Err(refused(&rp.check.refusals));
            }
            if rp.image.identity() != prep.source_id {
                return Err(other());
            }
            // A new VHDX reads as zeros: nothing to compare. Blocks are MD5-checked as read.
            rp.delta = false;
            crate::jobs::restore_mrimg(&rp, false, false, false, &CopyUi(ui)).map_err(step1)?;
        }
        ShrinkSource::Disk(s) => {
            let mut cp = prepare_clone(*s, vn, None, false)?;
            if cp.refused() {
                return Err(refused(&cp.check.refusals));
            }
            if disk_id(&cp.source) != prep.source_id {
                return Err(other());
            }
            cp.delta = false;
            copy_warnings = crate::jobs::clone_disk(&cp, !crate::pe::is_winpe(), false, false, ui).map_err(step1)?.copy_warnings;
        }
    }

    if ui.cancelled() {
        return Err("cancelled by the user; the target was not touched".into());
    }
    // 2. Shrink it there.
    let cut = prep.part_len - prep.new_len;
    let cut_mib = cut.div_ceil(MIB);
    ui.message(&format!("step 2 of 3: shrinking partition {} by {} (Windows moves the files; this can take a while; Stop takes effect when it is done)...", prep.part, fmt_bytes(cut_mib * MIB)));
    let vol = crate::target::volume_at(vn, prep.part_offset).ok_or("the partition to shrink did not appear as a volume")?;
    let letter = crate::wim::TempLetter::mount(&vol)?;
    let script = prep.work.join(format!("ImageRescue-shrink-{}.txt", std::process::id()));
    std::fs::write(&script, format!("select volume {}\r\nshrink desired={cut_mib} minimum={cut_mib}\r\n", letter.drive().trim_end_matches(':')))
        .map_err(|e| format!("cannot write {}: {e}", script.display()))?;
    let out = crate::trace::output(crate::quiet(&mut std::process::Command::new(crate::system32("diskpart.exe"))).arg("/s").arg(&script));
    let _ = std::fs::remove_file(&script);
    drop(letter);
    let out = out.map_err(|e| format!("cannot run diskpart: {e}"))?;
    let now = query_disk(vn).map_err(|e| format!("cannot re-read the temporary virtual disk: {e}"))?;
    let len = now.partitions.iter().find(|p| p.offset == prep.part_offset).map(|p| p.len).unwrap_or(u64::MAX);
    if !out.status.success() || len > prep.new_len {
        let text = crate::console_text(&out.stdout);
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
    if let Some(h) = guard.held.take() {
        crate::vhd::detach_held(h).map_err(|e| format!("cannot detach {}: {e}", vhd.display()))?;
    }
    let (h, vn) = crate::vhd::attach_read_only_temp(&vhd).map_err(|e| format!("cannot attach {} read-only: {e}", vhd.display()))?;
    guard.held = Some(h);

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
    // Its source was the read-only copy.
    outcome.copy_warnings.retain(|w| w != crate::jobs::NO_SNAPSHOT);
    outcome.seconds = started.elapsed().as_secs_f64();
    outcome.copy_warnings.splice(0..0, copy_warnings);
    if outcome.grow.as_deref().is_some_and(|g| g.contains("already uses all free space")) {
        outcome.grow = None;
    }
    drop(guard);
    // MBR: while the temporary copy was attached the target had its disk signature twice, so
    // Windows kept it offline and the moved partitions' references could not be updated.
    // Only when nothing was done (a partial run must not run twice: offsets could chain).
    if f.layout.scheme == Scheme::Mbr {
        let _ = crate::target::clear_offline_readonly(n);
        if let Some(plan) = cp.plan.as_ref() {
            if outcome.bootrefs.as_deref().is_some_and(|b| b.contains("boot entries were not updated")) {
                outcome.bootrefs = crate::jobs::remap_boot_refs(n, plan, ui);
            }
            if outcome.grow.as_deref().is_some_and(|g| g.contains("grow was skipped")) {
                let off = plan.target_parts.iter().find(|t| t.0 == prep.part).map_or(0, |t| t.1);
                outcome.grow = Some(crate::target::extend_partition(&cp.check.disk, off).unwrap_or_else(|e| format!("grow was skipped: {e}")))
                    .filter(|g| !g.contains("already uses all free space"));
            }
        }
        outcome.boot = crate::jobs::post_boot_check(n, ui);
    }
    let msg = format!(
        "partition {} was shrunk from {} to {} in a temporary copy ({}), then copied onto disk {n}",
        prep.part,
        fmt_bytes(prep.part_len),
        fmt_bytes(len),
        if vhd.exists() { format!("NOT deleted, remove {}", vhd.display()) } else { "deleted".into() }
    );
    Ok((outcome, msg))
}
