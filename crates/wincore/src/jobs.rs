//! Backup / verify / restore jobs shared by the CLI and the GUI. All safety sequencing lives
//! here so both front ends get exactly the same checks:
//! restore = (optional full verify) -> fresh target check + plan, must equal what the user
//! confirmed -> lock + identity re-check on the write handle -> write -> flush/update -> unlock
//! -> optional grow (identity re-checked again) -> log next to the image.

use crate::analyze::{meta_json, plan_disk, CompositeSource, PlanOptions};
use crate::damage::{Health, PartDamage};
use crate::disk::{query_disk, DiskInfo};
use crate::target::{check_target, extend_partition, CheckOptions, DiskTarget, TargetCheck};
use imgcore::format::{Extent, ExtentKind};
use imgcore::layout::{guid_bytes, LayoutPlan, Region, RemapSink, SourceLayout};
use imgcore::{
    create_image, verify_written, AlignedSink, BlockSink, DeltaDevice, BlockSource, Compression, CreateOptions, Damage, HashLog, Image, ReadBackStats, RestoreOptions,
    TableLast, WriteRec,
    VerifyLevel,
};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

pub type JobResult<T> = Result<T, String>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Plan,
    Backup,
    Verify,
    Restore,
    Grow,
    Rescue,
    Apply,
    Usb,
}

impl Stage {
    pub fn label(self) -> &'static str {
        match self {
            Stage::Plan => "planning",
            Stage::Backup => "backup",
            Stage::Verify => "verify",
            Stage::Restore => "restore",
            Stage::Grow => "grow",
            Stage::Rescue => "rescue ISO",
            Stage::Apply => "apply",
            Stage::Usb => "rescue USB",
        }
    }
}

/// Front-end callbacks. Called from the job thread.
pub trait JobUi: Sync {
    fn progress(&self, stage: Stage, done: u64, total: u64);
    fn message(&self, text: &str);
    /// Set to true to cancel; polled during backup reads and restore writes.
    fn cancel_flag(&self) -> Arc<AtomicBool>;
    fn cancelled(&self) -> bool {
        self.cancel_flag().load(Ordering::Relaxed)
    }
    /// The disk being read has bad sectors or does not answer: called about twice a second.
    /// `damage` takes the user's decision (`finish`, `no_limit`) once the healthy areas are saved.
    fn damage(&self, _status: &imgcore::DamageStatus, _damage: &Arc<Damage>) {}
}

fn s<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

pub(crate) const CANCELLED: &str = "cancelled by the user";

// ---------------------------------------------------------------- backup

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preset {
    Fast,
    Balanced,
    Max,
    Ultra,
}

impl Preset {
    /// In the order of the lists in the window.
    pub const ALL: [Preset; 4] = [Preset::Fast, Preset::Balanced, Preset::Max, Preset::Ultra];

    pub fn parse(s: &str) -> Option<Preset> {
        Some(match s {
            "fast" => Preset::Fast,
            "balanced" => Preset::Balanced,
            "max" => Preset::Max,
            "ultra" => Preset::Ultra,
            _ => return None,
        })
    }
    fn compression(self) -> Compression {
        match self {
            Preset::Fast => Compression::quick(),
            Preset::Balanced => Compression::balanced(),
            Preset::Max => Compression::max(),
            Preset::Ultra => Compression::ultra(),
        }
    }
}

pub struct BackupOptions {
    pub preset: Preset,
    pub snapshot: bool,
    pub verify: bool,
    /// Macrium image (`out` ends in `.mrimg`): 0 none, 1 medium, 2 high (Reflect's levels).
    pub mr_compression: u8,
    /// Bad sectors: longest time spent on them after everything healthy is saved.
    pub damaged_limit: std::time::Duration,
}

/// An image being written: `<name>.partial` until it is complete and checked, so an existing
/// image of that name survives until the new one can replace it.
struct Partial {
    tmp: PathBuf,
    out: PathBuf,
}

pub(crate) fn partial_path(out: &Path) -> PathBuf {
    let mut n = out.as_os_str().to_owned();
    n.push(".partial");
    PathBuf::from(n)
}

impl Partial {
    fn new(out: &Path) -> Partial {
        Partial { tmp: partial_path(out), out: out.to_path_buf() }
    }
    /// Deletes the unfinished image; says what became of it.
    fn discard(&self) -> String {
        match std::fs::remove_file(&self.tmp) {
            Ok(()) => "the unfinished image was deleted".into(),
            Err(e) if e.raw_os_error() == Some(2) => "there was no unfinished image to delete".into(),
            Err(e) => format!("the unfinished image {} could not be deleted: {e}", self.tmp.display()),
        }
    }
    /// Puts the finished image in place (replacing an older one in one step).
    fn finish(&self) -> JobResult<()> {
        // Virus scanners like to hold a new file open for a moment.
        for wait in [1, 2, 4, 8, 0] {
            match std::fs::rename(&self.tmp, &self.out) {
                Ok(()) => return Ok(()),
                Err(_) if wait > 0 => std::thread::sleep(std::time::Duration::from_secs(wait)),
                Err(e) => return Err(format!("the image is complete, but could not be renamed to {}: {e}. It is kept as {}", self.out.display(), self.tmp.display())),
            }
        }
        unreachable!()
    }
    /// The new image did not pass (or finish) its check: it is kept under its temporary name.
    fn unverified(&self, why: &str) -> String {
        format!(
            "{why}. The new image is not trusted and was left as {}{}",
            self.tmp.display(),
            if self.out.exists() { "; the older image is unchanged" } else { "" }
        )
    }
}

/// True when `out` asks for a Macrium Reflect image (`.mrimg`) instead of `.cimg`.
pub fn is_mrimg(out: &Path) -> bool {
    out.extension().is_some_and(|e| e.eq_ignore_ascii_case("mrimg"))
}

/// Random-looking 8-byte image id and backup UUID (time, process, disk, path hashed).
fn mr_ids(disk: &DiskInfo, out: &Path) -> ([u8; 8], String) {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let mut seed = t.to_le_bytes().to_vec();
    seed.extend_from_slice(&std::process::id().to_le_bytes());
    seed.extend_from_slice(disk.serial.as_bytes());
    seed.extend_from_slice(out.to_string_lossy().as_bytes());
    let mut b = imgcore::mrimg::md5(&seed).to_vec();
    seed.push(1);
    b.extend_from_slice(&imgcore::mrimg::md5(&seed));
    let mut id = [0u8; 8];
    id.copy_from_slice(&b[..8]);
    let mut u = [0u8; 16];
    u.copy_from_slice(&b[8..24]);
    u[6] = (u[6] & 0x0f) | 0x40;
    u[8] = (u[8] & 0x3f) | 0x80;
    let x: String = u.iter().map(|v| format!("{v:02x}")).collect();
    (id, format!("{}-{}-{}-{}-{}", &x[0..8], &x[8..12], &x[12..16], &x[16..20], &x[20..32]))
}

pub struct BackupReport {
    pub data_bytes: u64,
    pub file_bytes: u64,
    pub seconds: f64,
    pub verified: bool,
    pub plan_lines: Vec<String>,
    /// Unreadable ranges of the source disk (offset, length), stored as zeros.
    pub unreadable: Vec<(u64, u64)>,
    /// Which files that damages, in words.
    pub damage: Vec<String>,
}

/// Part of every result about a copy with holes in it (`unreadable_line`).
pub const UNREADABLE: &str = "of the disk could not be read and are zeros in the copy";

/// "3 areas (12.00 KiB) of the disk could not be read ...", None when all was read.
pub fn unreadable_line(bad: &[(u64, u64)]) -> Option<String> {
    if bad.is_empty() {
        return None;
    }
    let at: Vec<String> = bad.iter().take(5).map(|b| b.0.to_string()).collect();
    Some(format!(
        "{} area(s), {} in all, {UNREADABLE} (at byte {}{})",
        bad.len(),
        fmt_bytes(bad.iter().map(|b| b.1).sum()),
        at.join(", "),
        if bad.len() > 5 { ", ..." } else { "" }
    ))
}

struct CancelSource<S: BlockSource> {
    inner: S,
    cancel: Arc<AtomicBool>,
}

impl<S: BlockSource> BlockSource for CancelSource<S> {
    fn size(&self) -> u64 {
        self.inner.size()
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, CANCELLED));
        }
        self.inner.read_at(offset, buf)
    }
    fn reopen(&mut self) -> io::Result<()> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, CANCELLED));
        }
        self.inner.reopen()
    }
    fn readers(&self) -> Vec<Box<dyn BlockSource>> {
        let mine = |inner| Box::new(CancelSource { inner, cancel: self.cancel.clone() }) as Box<dyn BlockSource>;
        self.inner.readers().into_iter().map(mine).collect()
    }
}

/// How disk `info` is read when it has bad sectors. `same_disk`: the copy is written to that
/// disk too, which ends the job then.
fn damage_settings(info: &DiskInfo, plan: &mut crate::analyze::Plan, limit: std::time::Duration, same_disk: bool) -> Arc<Damage> {
    let mut d = Damage::new(crate::disk::physical_sector(info), limit);
    // The tables come first: without them the files are hard to find.
    d.first = vec![(0, 1 << 20), (info.size.saturating_sub(1 << 20), 1 << 20)];
    for p in &info.partitions {
        d.first.push((p.offset, p.len.min(1 << 20)));
        let mut read = |o: u64, b: &mut [u8]| Ok(plan.source.read_at(p.offset + o, b)?);
        for (o, l) in imgcore::ntfsmap::table_ranges(&mut read).unwrap_or_default() {
            if o + l <= p.len {
                d.first.push((p.offset + o, l));
            }
        }
    }
    d.known = Some(crate::disk::known(info));
    let n = info.number;
    d.on_damage = Some(Box::new(move |e| {
        if same_disk {
            return Err(io::Error::other(format!("disk {n} has unreadable sectors and may be failing: save the image on another disk ({e})")));
        }
        Ok(())
    }));
    Arc::new(d)
}

fn part_list(info: &DiskInfo) -> Vec<(u32, u64, u64)> {
    info.partitions.iter().map(|p| (p.number, p.offset, p.len)).collect()
}

/// Logs what could not be read and which files that damages; returns the lines for the result.
fn report_damage(damage: &Damage, lost: &[(u64, u64)], found: &[PartDamage], ui: &dyn JobUi, log: &mut Log) -> Vec<String> {
    let mended = crate::damage::mended_line(damage);
    if let Some(l) = &mended {
        ui.message(l);
        log.line(l);
    }
    let Some(l) = unreadable_line(lost) else { return mended.into_iter().collect() };
    ui.message(&format!("WARNING: {l}"));
    log.line(&format!("WARNING: {l}"));
    log.line(&format!("unreadable ranges (offset, length): {lost:?}"));
    for l in crate::damage::lines(found, usize::MAX) {
        log.line(&l);
    }
    let v = crate::damage::lines(found, 10);
    for l in &v {
        ui.message(l);
    }
    mended.into_iter().chain(v).collect()
}

/// Destination checks before a backup reads a byte (also shown on the confirmation screen).
pub struct BackupCheck {
    /// The backup cannot work there (nothing is started).
    pub refusals: Vec<String>,
    /// Worth knowing first (space may run out, image on the disk being backed up, ...).
    pub warnings: Vec<String>,
    /// Used bytes of the disk's volumes (an upper bound for the data the image stores).
    pub used: u64,
    /// Free bytes where the image goes (None = unknown).
    pub free: Option<u64>,
    /// What the disk says about its own condition.
    pub health: Health,
}

/// Size the image needs is about used/2 (measured 2.4x-3x on Windows disks; dedup and
/// zero runs only help). Below that much free space the backup may stop part way.
const EXPECTED_RATIO: u64 = 2;

/// The folder of the new image `out`, and why no image can be saved there: it must exist and take
/// files over 4 GiB (DESIGN 5: FAT32 refused up front).
fn image_folder(out: &Path) -> (PathBuf, Option<String>) {
    let dir = match out.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    if !dir.is_dir() {
        let why = format!("the folder {} does not exist", dir.display());
        return (dir, Some(why));
    }
    let fat = crate::shrink::fs_of(&dir).filter(|fs| fs.to_ascii_uppercase().starts_with("FAT"));
    let why = fat.map(|fs| {
        format!("{} is on a {fs} drive, which cannot hold files larger than 4 GiB; save the image on an NTFS or exFAT drive", dir.display())
    });
    (dir, why)
}

/// The plan warning `w` says that files in the copy may be worse than on the disk.
pub fn spoils_files(w: &str) -> bool {
    w.contains("may be damaged") || w.contains("crash-consistent")
}

/// Checks where `out` would be written for a backup of disk `disk` (read-only, quick): its folder,
/// enough free space for the expected image, and whether it sits on the disk being backed up.
/// `mr_compression` is used for `.mrimg` only: level 0 stores the data uncompressed, so the image
/// needs as much space as the data in use. `snapshot`: also say why a snapshot may not work.
pub fn check_backup_for(disk: u32, out: &Path, mr_compression: u8, snapshot: bool) -> BackupCheck {
    let mut c = BackupCheck { refusals: Vec::new(), warnings: Vec::new(), used: 0, free: None, health: Health::Unknown };
    let (dir, why) = image_folder(out);
    c.refusals.extend(why);
    if !dir.is_dir() {
        return c;
    }
    // Used space of the disk's volumes; partitions without a volume (MSR, unknown) count whole.
    if let Ok(info) = query_disk(disk) {
        c.refusals.extend(crate::analyze::unsupported_layout(&info));
        c.health = crate::damage::health(&info);
        c.warnings.extend(health_warning(&info, &c.health));
        if is_mrimg(out) {
            c.refusals.extend(crate::mrout::refusals(&info));
        }
        let vols: Vec<_> = crate::volume::list_volumes().into_iter().filter(|v| v.disk == disk).collect();
        for p in &info.partitions {
            match vols.iter().find(|v| v.offset == p.offset) {
                Some(v) => c.used += crate::volume::used(&v.guid_path).unwrap_or(p.len),
                None => c.used += p.len,
            }
        }
        // Stored whole (`analyze::outline`).
        if (info.partitions.is_empty() && info.style != crate::disk::Style::Gpt) || crate::analyze::table_doubt(&info).is_ok_and(|d| d.is_some()) {
            c.used = info.size;
        }
    }
    if snapshot {
        c.warnings.extend(snapshot_problems(disk));
    }
    // The leftover of an earlier, interrupted backup of this name is overwritten.
    let leftover = std::fs::metadata(partial_path(out)).map(|m| m.len()).unwrap_or(0);
    c.free = crate::shrink::free_bytes(&dir).map(|f| f + leftover);
    if let Some(free) = c.free {
        let need = if is_mrimg(out) && mr_compression == 0 { c.used } else { c.used / EXPECTED_RATIO };
        if free < need {
            c.warnings.push(format!(
                "only {} free on the destination; the image is expected to need about {} ({} in use on disk {disk}); the backup may stop when the drive is full",
                fmt_bytes(free),
                fmt_bytes(need),
                fmt_bytes(c.used)
            ));
        }
    }
    c.warnings.extend(same_disk_warning(crate::target::disks_of_path(&dir), disk));
    c
}

/// The image would lie on the disk being backed up, or that could not be found out.
fn same_disk_warning(image_on: io::Result<Vec<u32>>, disk: u32) -> Option<String> {
    let harm = "it cannot be used to restore over that disk, and a failing disk takes the backup with it";
    match image_on {
        Ok(ds) => ds.contains(&disk).then(|| format!("the image is saved on disk {disk}, the disk being backed up: {harm}")),
        Err(e) => Some(format!("on which disk the image is saved could not be determined ({e}). If it is disk {disk}, the disk being backed up, {harm}")),
    }
}

pub(crate) fn health_warning(info: &DiskInfo, h: &Health) -> Option<String> {
    let Health::Problems(p) = h else { return None };
    Some(format!(
        "disk {} reports problems and may be failing: {}. Use it as little as possible until it is copied, and do not repair it (chkdsk) before{}",
        info.number,
        p.join("; "),
        if crate::pe::is_winpe() { "" } else { ". It is safest to do this from the rescue stick, with Windows not running from it" }
    ))
}

/// Reasons a snapshot of disk `disk` will probably fail (`vss::preflight` for its NTFS volumes).
fn snapshot_problems(disk: u32) -> Vec<String> {
    let Ok(info) = query_disk(disk) else { return Vec::new() };
    let mut volumes = Vec::new();
    for v in crate::volume::list_volumes().into_iter().filter(|v| v.disk == disk) {
        if crate::shrink::fs_of(Path::new(&v.guid_path)).as_deref() == Some("NTFS") {
            let n = info.partitions.iter().find(|p| p.offset == v.offset).map(|p| p.number).unwrap_or(0);
            volumes.push((v.guid_path, format!("partition {n}"), v.len));
        }
    }
    if volumes.is_empty() { Vec::new() } else { crate::vss::preflight(volumes) }
}

/// `<image>.backup.log`, appended (kept even when the image is deleted after a failure).
fn backup_log(out: &Path) -> Log {
    Log::open_suffix(out, "backup")
}

/// Images physical disk `disk` into `out` (through VSS snapshots), then verifies it.
pub fn backup(disk: u32, out: &Path, opts: &BackupOptions, ui: &dyn JobUi) -> JobResult<BackupReport> {
    let info = crate::disk::query_source(disk).map_err(|e| format!("cannot open disk {disk}: {e}"))?;
    let mut check = check_backup_for(disk, out, opts.mr_compression, opts.snapshot);
    if is_mrimg(out)
        && opts.mr_compression > 2 {
            check.refusals.push(format!("unknown Macrium compression level {}", opts.mr_compression));
        }
    if !check.refusals.is_empty() {
        return Err(format!("{}; nothing was started", check.refusals.join("; ")));
    }
    let mut log = backup_log(out);
    log.line(&format!(
        "backup disk {disk} ({} {} serial '{}', {} B) -> {}, preset {:?}, {}, verify {}",
        info.vendor,
        info.model,
        info.serial,
        info.size,
        out.display(),
        opts.preset,
        if opts.snapshot { "VSS snapshot" } else { "live read" },
        opts.verify
    ));
    log.line(&format!("disk health: {}", check.health.text()));
    for w in &check.warnings {
        ui.message(&format!("warning: {w}"));
        log.line(&format!("warning: {w}"));
    }
    ui.progress(Stage::Plan, 0, 1);
    ui.message(&format!(
        "planning disk {disk} ({})...",
        if opts.snapshot { "VSS snapshot" } else { "live read" }
    ));
    let mut plan = plan_disk(&info, &PlanOptions { snapshot: opts.snapshot, fat_used: !is_mrimg(out), ..Default::default() }, ui).map_err(|e| {
        log.line(&format!("FAILED: planning: {e}"));
        e.to_string()
    })?;
    for l in &plan.snapshot_steps {
        log.line(l);
    }
    if is_mrimg(out) && plan.consistency == "crash" {
        plan.warnings.push("a Macrium image has no place to say this (files as after a power cut): keep the .backup.log file next to it".into());
    }
    let mut plan_lines = Vec::new();
    for p in &plan.notes {
        plan_lines.push(format!(
            "partition {} {} {}: stored {}, excluded {}{}",
            p.number,
            p.fs,
            fmt_bytes(p.len),
            fmt_bytes(p.stored_bytes),
            fmt_bytes(p.excluded_bytes),
            if p.snapshotted { " [snapshot]" } else { "" }
        ));
    }
    for (part, w) in &plan.windows {
        plan_lines.push(format!("partition {part}: {}", w.describe()));
    }
    for w in &plan.warnings {
        plan_lines.push(format!("warning: {w}"));
    }
    for l in &plan_lines {
        ui.message(l);
        log.line(l);
    }
    let dir = out.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let same_disk = crate::target::disks_of_path(dir).is_ok_and(|ds| ds.contains(&disk));
    let damage = damage_settings(&info, &mut plan, opts.damaged_limit, same_disk);
    if is_mrimg(out) {
        return backup_mrimg(&info, plan, out, opts, damage, ui, &mut log, plan_lines);
    }
    let mut o = CreateOptions {
        sector_size: info.sector_size,
        compression: opts.preset.compression(),
        pack_bytes: opts.preset.compression().pack_bytes(),
        cancel: Some(ui.cancel_flag()),
        ..CreateOptions::default()
    };
    let boot_mode = crate::disk::open_tables(&info).ok().and_then(|mut raw| {
        SourceLayout::parse(info.sector_size as u64, info.size, &mut |o, l| {
            let mut b = vec![0u8; l];
            raw.read_at(o, &mut b)?;
            Ok(b)
        })
        .ok()
        .and_then(|l| l.boot_mode())
    });
    o.meta_json = meta_json(&info, &plan, &o.tool, unix_now(), boot_mode);
    let extents = std::mem::take(&mut plan.extents);
    let source = CancelSource { inner: std::mem::replace(&mut plan.source, CompositeSource::empty()), cancel: ui.cancel_flag() };
    let part = Partial::new(out);
    // Bad sectors are known only at the end, so the metadata comes last. Which files they damage
    // is looked up in the image, not on the failing disk.
    let found: Arc<Mutex<Vec<PartDamage>>> = Arc::default();
    let (d, f, base, parts, cancel) = (damage.clone(), found.clone(), o.meta_json.clone(), part_list(&info), ui.cancel_flag());
    o.meta_at_end = Some(Arc::new(move |image| {
        let with = |more: String| format!("{}{}{more}}}", base.trim_end().strip_suffix('}').unwrap_or(&base), crate::damage::mended_json(&d));
        let Some(image) = image else { return with(String::new()) };
        let lost = d.lost();
        let at = |n: u32| parts.iter().find(|p| p.0 == n).map_or(0, |p| p.1);
        let v = crate::damage::find(&parts, &lost, &mut |n, o, b| image.read(at(n) + o, b), &|| cancel.load(Ordering::Relaxed));
        let meta = with(crate::damage::to_json(&lost, &v));
        *f.lock().unwrap() = v;
        meta
    }));
    o.damage = Some(damage.clone());
    let t0 = std::time::Instant::now();
    let (r, said) = crate::damage::watched(&damage, ui, || {
        create_image(Box::new(source), extents, &part.tmp, &o, &mut |d, t| ui.progress(Stage::Backup, d, t))
    });
    for l in said {
        log.line(&l);
    }
    // Deletes the VSS snapshots.
    for w in plan.finish(r.is_ok()) {
        let l = format!("warning: {w}");
        ui.message(&l);
        log.line(&l);
        plan_lines.push(l);
    }
    let summary = match r {
        Ok(v) => v,
        Err(e) => {
            let left = part.discard();
            let why = if ui.cancelled() { CANCELLED.into() } else { format!("backup failed: {e}") };
            log.line(&format!("FAILED: {why} ({left}{})", if out.exists() { "; the older image of that name is unchanged" } else { "" }));
            return Err(why);
        }
    };
    let seconds = t0.elapsed().as_secs_f64();
    let line = format!(
        "image {}: {} data -> {} ({:.2}x) in {}",
        out.display(),
        fmt_bytes(summary.data_bytes),
        fmt_bytes(summary.file_bytes),
        summary.data_bytes as f64 / summary.file_bytes.max(1) as f64,
        fmt_dur(seconds)
    );
    ui.message(&line);
    log.line(&format!("OK: {line}"));
    let unreadable = damage.lost();
    let damage = report_damage(&damage, &unreadable, &found.lock().unwrap(), ui, &mut log);
    let check = checks_file(opts.verify, summary.reopened, ui);
    if check {
        if let Err(e) = verify(&part.tmp, ui) {
            let e = part.unverified(&e);
            log.line(&format!("FAILED: {e}"));
            return Err(e);
        }
        log.line("verify passed (full, read back uncached)");
    }
    part.finish().inspect_err(|e| log.line(&format!("FAILED: {e}")))?;
    Ok(BackupReport {
        data_bytes: summary.data_bytes,
        file_bytes: summary.file_bytes,
        seconds,
        verified: check,
        plan_lines,
        unreadable,
        damage,
    })
}

#[allow(clippy::too_many_arguments)]
/// Second half of `backup` for a Macrium Reflect image: descriptors, write, check.
fn backup_mrimg(
    info: &DiskInfo,
    mut plan: crate::analyze::Plan,
    out: &Path,
    opts: &BackupOptions,
    damage: Arc<Damage>,
    ui: &dyn JobUi,
    log: &mut Log,
    mut plan_lines: Vec<String>,
) -> JobResult<BackupReport> {
    use imgcore::mrimg_write::{write_mrimg, MrWriteOptions};
    let fail = |log: &mut Log, why: String| {
        log.line(&format!("FAILED: {why}"));
        why
    };
    let extents = std::mem::take(&mut plan.extents);
    let source = CancelSource { inner: std::mem::replace(&mut plan.source, CompositeSource::empty()), cancel: ui.cancel_flag() };
    let mut source = imgcore::BadSectorSource::new(source, damage.clone());
    let part = Partial::new(out);
    let (described, said) = crate::damage::watched(&damage, ui, || {
        let mut lead = vec![0u8; 1024];
        source.read_at(0, &mut lead).map_err(|e| format!("cannot read the start of disk {}: {e}", info.number))?;
        let disk = crate::mrout::mr_disk(info, &lead).map_err(|e| format!("disk {}: {e}", info.number))?;
        let vols = crate::volume::list_volumes();
        let parts = crate::mrout::mr_partitions(info, &mut source, &extents, &vols).map_err(|e| format!("cannot describe the partitions: {e}"))?;
        Ok((disk, parts))
    });
    for l in said {
        log.line(&l);
    }
    let (disk, parts) = described.map_err(|e: String| fail(log, e))?;
    let (image_id, uuid) = mr_ids(info, out);
    let full = std::path::absolute(out).unwrap_or_else(|_| out.to_path_buf());
    let name = out.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let name = name.strip_suffix("-00-00").unwrap_or(&name).to_string();
    let level = ["none", "medium", "high"][opts.mr_compression.min(2) as usize];
    let id_hex: String = image_id.iter().map(|b| format!("{b:02X}")).collect();
    ui.message(&format!("writing Macrium Reflect image {id_hex} (compression {level})..."));
    log.line(&format!("Macrium Reflect image, id {id_hex}, compression {level}, {} partitions", parts.len()));
    let mo = MrWriteOptions {
        compression: opts.mr_compression,
        image_id,
        unix_time: unix_now() as u32,
        name,
        uuid,
        recorded_path: full.to_string_lossy().to_string(),
        threads: std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4),
        damage: Some(damage.clone()),
        cancel: Some(ui.cancel_flag()),
    };
    let t0 = std::time::Instant::now();
    let (r, said) = crate::damage::watched(&damage, ui, || {
        write_mrimg(&mut source, &extents, &disk, &parts, &part.tmp, &mo, &mut |d, t| ui.progress(Stage::Backup, d, t))
    });
    for l in said {
        log.line(&l);
    }
    drop(source);
    // Deletes the VSS snapshots.
    for w in plan.finish(r.is_ok()) {
        let l = format!("warning: {w}");
        ui.message(&l);
        log.line(&l);
        plan_lines.push(l);
    }
    let summary = match r {
        Ok(v) => v,
        Err(e) => {
            let left = part.discard();
            let why = if ui.cancelled() { CANCELLED.into() } else { format!("backup failed: {e}") };
            log.line(&format!("FAILED: {why} ({left}{})", if out.exists() { "; the older image of that name is unchanged" } else { "" }));
            return Err(why);
        }
    };
    let seconds = t0.elapsed().as_secs_f64();
    let line = format!(
        "image {}: {} data -> {} ({:.2}x) in {}",
        out.display(),
        fmt_bytes(summary.data_bytes),
        fmt_bytes(summary.file_bytes),
        summary.data_bytes as f64 / summary.file_bytes.max(1) as f64,
        fmt_dur(seconds)
    );
    ui.message(&line);
    log.line(&format!("OK: {line}"));
    let unreadable = damage.lost();
    let mut found = Vec::new();
    if !unreadable.is_empty() {
        // This image type has no place for it: only the log and the result say it.
        ui.message("finding out which files are damaged...");
        let parts = part_list(info);
        let at = |n: u32| parts.iter().find(|p| p.0 == n).map_or(0, |p| p.1);
        match imgcore::mrimg::MrImage::open(&part.tmp).and_then(|i| i.source()) {
            Ok(mut src) => found = crate::damage::find(&parts, &unreadable, &mut |n, o, b| Ok(src.read_at(at(n) + o, b)?), &|| ui.cancelled()),
            Err(e) => log.line(&format!("which files are damaged could not be looked up: {e}")),
        }
    }
    let damage = report_damage(&damage, &unreadable, &found, ui, log);
    let check = checks_file(opts.verify, summary.reopened, ui);
    if check {
        let checked = imgcore::mrimg::MrImage::open(&part.tmp)
            .map_err(|e| format!("VERIFY FAILED: the written image does not open: {e}"))
            .and_then(|img| verify_mrimg(&img, ui).map_err(|e| format!("VERIFY FAILED: {e}")));
        if let Err(e) = checked {
            let e = part.unverified(&e);
            log.line(&format!("FAILED: {e}"));
            return Err(e);
        }
        log.line("verify passed (every block decoded and MD5-checked)");
    }
    part.finish().inspect_err(|e| log.line(&format!("FAILED: {e}")))?;
    Ok(BackupReport {
        data_bytes: summary.data_bytes,
        file_bytes: summary.file_bytes,
        seconds,
        verified: check,
        plan_lines,
        unreadable,
        damage,
    })
}

/// Is the new image file checked? Against the wish of the user when the destination dropped out while
/// it was written: something may be missing in it then.
fn checks_file(wanted: bool, reopened: bool, ui: &dyn JobUi) -> bool {
    if reopened && !wanted {
        ui.message("warning: the connection to the destination was lost for a moment, so the image is checked although the check was switched off");
    }
    wanted || reopened
}

const OTHER_IMAGE: &str = "the image file was replaced by another one since it was confirmed; nothing was written";

/// Full uncached verify of an image file.
pub fn verify(image: &Path, ui: &dyn JobUi) -> JobResult<()> {
    let img = Image::open(image).map_err(|e| format!("cannot open image: {e}"))?;
    ui.message("verifying the image (full, read back uncached)...");
    let r = img
        .verify_until(VerifyLevel::Full, true, &|| ui.cancelled(), &mut |d, t| ui.progress(Stage::Verify, d, t))
        .map_err(|e| if ui.cancelled() { "the verification was cancelled".to_string() } else { format!("VERIFY FAILED: {e}") })?;
    ui.message(&format!(
        "verify passed: {} packs, {} chunk hashes checked",
        r.packs, r.chunks_hashed
    ));
    Ok(())
}

// ---------------------------------------------------------------- Macrium import

/// Human summary of a Macrium image (read-only).
pub fn mrimg_summary(img: &imgcore::mrimg::MrImage) -> Vec<String> {
    let mut v = vec![
        format!(
            "Macrium Reflect image {} (Reflect {}), compression {}",
            img.image_id,
            img.reflect,
            ["none", "medium", "high"][img.compression as usize]
        ),
        format!(
            "Source disk: {} , {} ({}), {} of data in the image",
            img.disk_model,
            fmt_bytes(img.disk_size),
            if img.gpt { "GPT" } else { "MBR" },
            fmt_bytes(img.stored_bytes())
        ),
    ];
    for p in &img.parts {
        v.push(format!(
            "  partition {}: {} at {}, {} blocks of {} KiB stored{}",
            p.number,
            fmt_bytes(p.len),
            fmt_bytes(p.offset),
            p.stored_blocks(),
            p.block / 1024,
            if p.heap != 0 { format!(" + {} system area", fmt_bytes(p.heap)) } else { String::new() }
        ));
    }
    for n in &img.notes {
        v.push(format!("note: {n}"));
    }
    v
}

/// Both paths name one existing file.
pub fn same_file(a: &Path, b: &Path) -> bool {
    matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

/// Converts a Macrium Reflect image into a `.cimg` (every block MD5-checked on the way), then
/// verifies the result. The source file is only read.
pub fn import_mrimg(input: &Path, out: &Path, preset: Preset, verify_after: bool, ui: &dyn JobUi) -> JobResult<BackupReport> {
    ui.progress(Stage::Plan, 0, 1);
    let img = imgcore::mrimg::MrImage::open(input).map_err(|e| format!("cannot read {}: {e}", input.display()))?;
    // Putting the finished file in place would replace the image that was read.
    if same_file(input, out) {
        return Err(format!("{} is the Macrium image itself; choose another name for the new image", out.display()));
    }
    let (dir, why) = image_folder(out);
    if let Some(why) = why {
        return Err(format!("{why}; nothing was started"));
    }
    let plan_lines = mrimg_summary(&img);
    for l in &plan_lines {
        ui.message(l);
    }
    if let Some(free) = crate::shrink::free_bytes(&dir).filter(|f| *f < img.stored_bytes()) {
        ui.message(&format!("warning: only {} free on the destination; up to {} may be needed", fmt_bytes(free), fmt_bytes(img.stored_bytes())));
    }
    let mut o = CreateOptions { sector_size: 512, compression: preset.compression(), pack_bytes: preset.compression().pack_bytes(), cancel: Some(ui.cancel_flag()), ..CreateOptions::default() };
    o.meta_json = format!(
        "{{\"schema\":1,\"tool\":{},\"created_unix\":{},\"imported_from\":{{\"format\":\"mrimg\",\"file\":{},\"image_id\":{},\"reflect\":{}}},\"source_disk\":{{\"model\":{},\"size\":{},\"sector_size\":512,\"style\":{}}}}}",
        crate::analyze::jstr(&o.tool),
        unix_now(),
        crate::analyze::jstr(&input.display().to_string()),
        crate::analyze::jstr(&img.image_id),
        crate::analyze::jstr(&img.reflect),
        crate::analyze::jstr(&img.disk_model),
        img.disk_size,
        crate::analyze::jstr(if img.gpt { "Gpt" } else { "Mbr" })
    );
    let source = img.source().map_err(s)?;
    let part = Partial::new(out);
    let t0 = std::time::Instant::now();
    let r = create_image(
        Box::new(CancelSource { inner: source, cancel: ui.cancel_flag() }),
        img.extents(),
        &part.tmp,
        &o,
        &mut |d, t| ui.progress(Stage::Backup, d, t),
    );
    let summary = match r {
        Ok(v) => v,
        Err(e) => {
            ui.message(&part.discard());
            return Err(if ui.cancelled() { CANCELLED.into() } else { format!("import failed: {e}") });
        }
    };
    let seconds = t0.elapsed().as_secs_f64();
    ui.message(&format!(
        "image {}: {} data -> {} ({:.2}x) in {}",
        out.display(),
        fmt_bytes(summary.data_bytes),
        fmt_bytes(summary.file_bytes),
        summary.data_bytes as f64 / summary.file_bytes.max(1) as f64,
        fmt_dur(seconds)
    ));
    let check = checks_file(verify_after, summary.reopened, ui);
    if check {
        verify(&part.tmp, ui).map_err(|e| part.unverified(&e))?;
    }
    part.finish()?;
    Ok(BackupReport { data_bytes: summary.data_bytes, file_bytes: summary.file_bytes, seconds, verified: check, plan_lines, unreadable: Vec::new(), damage: Vec::new() })
}

// ---------------------------------------------------------------- clone (disk to disk)

/// What the user confirms for a clone: source disk, target check and layout.
pub struct ClonePrep {
    pub source: DiskInfo,
    pub check: TargetCheck,
    pub plan: Option<LayoutPlan>,
    pub grow: Option<u32>,
    pub allow_physical: bool,
    /// Rescue environment: boot mode of the image vs this PC.
    pub compat: Vec<String>,
    /// Delta write: read the target first, write only what differs (see `delta_default`).
    pub delta: bool,
}

impl ClonePrep {
    pub fn refused(&self) -> bool {
        !self.check.refusals.is_empty() || self.plan.is_none()
    }

    pub fn summary(&self) -> Vec<String> {
        let s = &self.source;
        target_summary(
            &self.check,
            self.plan.as_ref(),
            format!(
                "Source: disk {} - {} {} [{}], {} ({} B sectors), {:?} with {} partitions (only read)",
                s.number,
                s.vendor,
                s.model,
                s.bus_name(),
                fmt_bytes(s.size),
                s.sector_size,
                s.style,
                s.partitions.len()
            ),
            &self.compat,
            self.delta,
        )
    }
}

/// Read-only preparation of a clone of disk `src` onto disk `dst`: the same target gates as a
/// restore (protected disks, desktop = virtual disks only, layout must fit), plus: the source
/// can never be the target. The source layout is read from the live disk.
pub fn prepare_clone(src: u32, dst: u32, grow: Option<u32>, allow_physical: bool) -> JobResult<ClonePrep> {
    let source = crate::disk::query_source(src).map_err(|e| format!("cannot open source disk {src}: {e}"))?;
    let mut raw = crate::disk::open_tables(&source).map_err(|e| format!("cannot read source disk {src}: {e}"))?;
    // The program's own location is protected like an image file would be.
    let exe = std::env::current_exe().map_err(s)?;
    let mut plan = None;
    let mut check = check_target(
        dst,
        &exe,
        source.sector_size,
        &mut |size| {
            let p = plan_layout(
                source.sector_size,
                source.size,
                &mut |o, l| {
                    let mut b = vec![0u8; l];
                    raw.read_at(o, &mut b)?;
                    Ok(b)
                },
                size,
                grow,
            )?;
            let notes = p.notes.clone();
            plan = Some(p);
            Ok(notes)
        },
        &CheckOptions { allow_physical },
    )
    .map_err(|e| format!("cannot check disk {dst}: {e}"))?;
    if src == dst {
        check.refusals.push("the source and the target are the same disk".into());
    }
    check.refusals.extend(crate::analyze::unsupported_layout(&source));
    let mut compat = boot_compat(source.sector_size as u64, source.size, &mut |o, l| {
        let mut b = vec![0u8; l];
        raw.read_at(o, &mut b)?;
        Ok(b)
    });
    compat.extend(health_warning(&source, &crate::damage::health(&source)).map(|w| format!("WARNING: {w}")));
    let delta = delta_default(&check.disk, plan.as_ref());
    Ok(ClonePrep { source, check, plan, grow, allow_physical, compat, delta })
}

pub(crate) const NO_SNAPSHOT: &str = "the source was copied without a snapshot while Windows was running: files that changed meanwhile may be damaged in the copy";

/// Clones a confirmed `prep`: re-checks right before writing, plans the source like a backup
/// (VSS snapshots when `snapshot`, used clusters only) and streams it through
/// the layout remap onto the target. No image file is involved.
pub fn clone_disk(prep: &ClonePrep, snapshot: bool, zero_unallocated: bool, readback: bool, ui: &dyn JobUi) -> JobResult<RestoreOutcome> {
    if prep.refused() {
        return Err("the clone was refused; nothing was written".into());
    }
    let fresh = prepare_clone(prep.source.number, prep.check.disk.number, prep.grow, prep.allow_physical)?;
    if fresh.refused() {
        return Err(format!("the target is now refused: {}; nothing was written", fresh.check.refusals.join("; ")));
    }
    let (a, b) = (fresh.plan.as_ref().unwrap(), prep.plan.as_ref().unwrap());
    if fresh.source != prep.source
        || fresh.check.disk != prep.check.disk
        || fresh.check.volumes != prep.check.volumes
        || a.target_parts != b.target_parts
        || a.target_size != b.target_size
    {
        return Err("the source or target disk changed since it was confirmed; nothing was written".into());
    }
    ui.progress(Stage::Plan, 0, 1);
    ui.message(&format!(
        "planning source disk {} ({})...",
        fresh.source.number,
        if snapshot { "VSS snapshot" } else { "live read" }
    ));
    let mut sp = plan_disk(&fresh.source, &PlanOptions { snapshot, ..Default::default() }, ui).map_err(s)?;
    for w in &sp.warnings {
        ui.message(&format!("warning: {w}"));
    }
    let mut copy_warnings: Vec<String> = sp.warnings.iter().filter(|w| w.contains("power cut") || spoils_files(w)).cloned().collect();
    if !snapshot && !crate::pe::is_winpe() {
        copy_warnings.push(NO_SNAPSHOT.into());
    }
    let extents = std::mem::take(&mut sp.extents);
    let damage = damage_settings(&fresh.source, &mut sp, crate::damage::LIMIT, false);
    let mut source = CancelSource { inner: std::mem::replace(&mut sp.source, CompositeSource::empty()), cancel: ui.cancel_flag() };
    // The layout was planned from the disk itself, where an unlocked BitLocker partition is
    // encrypted. What is copied is decrypted, and so must its moved boot sector be.
    let mut a = a.clone();
    a.move_boot_sectors(fresh.source.sector_size as u64, &mut |o, l| {
        let mut b = vec![0u8; l];
        source.read_at(o, &mut b)?;
        Ok(b)
    });
    let a = &a;
    let d: &DiskInfo = &fresh.check.disk;
    let n = d.number;
    let mut log = Log::open_file(&clone_log_path());
    log.line(&format!("clone {} -> {}, grow {:?}, {}, zero-unallocated {zero_unallocated}, read-back {readback}", target_key(&fresh.source), target_key(d), prep.grow, if snapshot { "VSS snapshot" } else { "live read" }));
    for w in &sp.warnings {
        log.line(&format!("warning: {w}"));
    }
    for l in &sp.snapshot_steps {
        log.line(l);
    }
    keep_target_drivers(d, Some(&mut log), ui);
    let dev = open_target(&fresh.check, &mut log)?;
    log.started(d);
    ui.message(&format!("writing to disk {n}..."));
    let t0 = std::time::Instant::now();
    // The read-back checks hashes recorded while writing: the source is read once.
    let (r, said) = crate::damage::watched(&damage, ui, || stream_to_target(dev, d, a, &extents, &mut source, Some(&damage), zero_unallocated, readback, prep.delta, ui));
    for l in said {
        log.line(&l);
    }
    // Deletes the VSS snapshots.
    for w in sp.finish(r.is_ok()) {
        let l = format!("WARNING: {w}");
        ui.message(&l);
        log.line(&l);
        copy_warnings.push(w);
    }
    let (data, zeros, rb, delta) = r.map_err(|e| {
        log.line(&format!("FAILED: {e} (the target disk is now incomplete)"));
        format!("{e}. The target disk is now incomplete and must be cloned or restored again.")
    })?;
    let seconds = t0.elapsed().as_secs_f64();
    let msg = format!("cloned {} data + {} zeros to disk {n} in {}", fmt_bytes(data), fmt_bytes(zeros), fmt_dur(seconds));
    log.line(&format!("OK: {msg}"));
    if let Some(d) = delta {
        log.line(&delta_result(d));
    }
    ui.message(&msg);
    let checked = readback_verdict(rb, n, ui);
    if let Ok(c) = &checked {
        if let Some(c) = c {
            log.line(&format!("read-back OK: {c} bytes identical"));
        }
        log.finished(d);
    }
    let lost = damage.lost();
    if lost.is_empty() {
        copy_warnings.extend(report_damage(&damage, &lost, &[], ui, &mut log));
    } else {
        ui.message("finding out which files are damaged...");
        let mut found = Vec::new();
        match crate::disk::RawDisk::open_disk(n) {
            Ok(mut copy) => {
                let at = |p: u32| a.target_parts.iter().find(|t| t.0 == p).map_or(0, |t| t.1);
                found = crate::damage::find(&part_list(&fresh.source), &lost, &mut |p, o, b| Ok(copy.read_at(at(p) + o, b)?), &|| ui.cancelled());
            }
            Err(e) => log.line(&format!("which files are damaged could not be looked up: {e}")),
        }
        let names = report_damage(&damage, &lost, &found, ui, &mut log);
        copy_warnings.extend(unreadable_line(&lost).map(|l| format!("{l}.\n{}", names.join("\n"))));
    }
    let compared = match checked {
        Ok(c) => c,
        Err(e) => {
            let mut e = if ui.cancelled() { finish_unchecked(e, d, a, prep.grow, "clone", &mut log, ui) } else { e };
            if let Some(l) = unreadable_line(&lost) {
                e.push_str(&format!("\nWARNING: {l}"));
            }
            log.line(&format!("FAILED: {e}"));
            return Err(e);
        }
    };
    let grow_line = prep.grow.map(|g| grow_after(d, a, g, "clone", &mut log, ui));
    let bootrefs = remap_boot_refs(n, a, ui);
    Ok(RestoreOutcome { data_bytes: data, zero_bytes: zeros, seconds, grow: grow_line, readback: compared, bootrefs, boot: post_boot_check(n, ui), secure_boot: post_secure_boot(n, ui), delta, copy_warnings })
}

/// Extends partition `number` over the free space behind it after a finished `what` ("restore",
/// "clone"); returns the line for the report.
fn grow_after(d: &DiskInfo, plan: &LayoutPlan, number: u32, what: &str, log: &mut Log, ui: &dyn JobUi) -> String {
    ui.progress(Stage::Grow, 0, 1);
    let off = plan.target_parts.iter().find(|t| t.0 == number).map_or(0, |t| t.1);
    let line = extend_partition(d, off).unwrap_or_else(|x| format!("{what} is complete, but grow was skipped: {x}"));
    log.line(&format!("grow: {line}"));
    ui.message(&line);
    ui.progress(Stage::Grow, 1, 1);
    line
}

/// The user stopped the read-back: the disk is written completely, so what follows a write is still done.
fn finish_unchecked(e: String, d: &DiskInfo, plan: &LayoutPlan, grow: Option<u32>, what: &str, log: &mut Log, ui: &dyn JobUi) -> String {
    let grow = grow.map(|g| format!("Grow: {}", grow_after(d, plan, g, what, log, ui)));
    let refs = remap_boot_refs(d.number, plan, ui).map(|b| format!("Boot entries: {b}"));
    [Some(e), grow, refs].into_iter().flatten().collect::<Vec<_>>().join("\n")
}

/// Feeds `extents` read from `source` into `sink` (then `finish`): Data copied, Zero as zeros,
/// Unallocated skipped unless `zero_unallocated`. Returns (data, zero) bytes.
#[allow(clippy::too_many_arguments)]
fn feed_extents(
    extents: &[Extent],
    source: &mut dyn BlockSource,
    damage: Option<&Damage>,
    zero_unallocated: bool,
    sink: &mut dyn BlockSink,
    stage: Stage,
    total: u64,
    ui: &dyn JobUi,
) -> Result<(u64, u64), io::Error> {
    let (mut data, mut zeros) = (0u64, 0u64);
    let empty = vec![0u8; 4 << 20];
    let write_zeros = |sink: &mut dyn BlockSink, zeros: &mut u64, data: u64, at: u64, len: u64| -> io::Result<()> {
        let mut done = 0;
        while done < len {
            let k = (len - done).min(empty.len() as u64);
            sink.write_at(at + done, &empty[..k as usize])?;
            done += k;
            *zeros += k;
            ui.progress(stage, data + *zeros, total);
        }
        Ok(())
    };
    let ranges: Vec<(u64, u64)> = extents.iter().filter(|e| e.kind == ExtentKind::Data).map(|e| (e.offset, e.len)).collect();
    let mut gaps = extents.iter().filter(|e| e.kind == ExtentKind::Zero || (e.kind == ExtentKind::Unallocated && zero_unallocated)).peekable();
    // In disk order; only a damaged source sends data out of order.
    imgcore::damaged::read_ranges(source, &ranges, 4 << 20, damage, &mut |at, b| {
        while let Some(g) = gaps.next_if(|g| g.offset < at) {
            write_zeros(sink, &mut zeros, data, g.offset, g.len)?;
        }
        sink.write_at(at, b)?;
        data += b.len() as u64;
        ui.progress(stage, data + zeros, total);
        Ok(())
    })?;
    for g in gaps {
        write_zeros(sink, &mut zeros, data, g.offset, g.len)?;
    }
    for (at, len) in damage.map(Damage::lost).unwrap_or_default() {
        write_zeros(sink, &mut zeros, data, at, len)?;
    }
    sink.finish()?;
    Ok((data, zeros))
}

/// Outcome of a read-back pass: `None` = not asked for, `Ok(stats)`, `Err(reason)`.
type ReadBack = Option<Result<ReadBackStats, String>>;

fn readback_error(e: io::Error, ui: &dyn JobUi) -> String {
    if ui.cancelled() {
        "the read-back check was cancelled: the disk was written completely, but not checked".into()
    } else {
        e.to_string()
    }
}

/// Turns a read-back outcome into the job result: a difference fails the job (grow skipped).
fn readback_verdict(rb: ReadBack, n: u32, ui: &dyn JobUi) -> JobResult<Option<u64>> {
    match rb {
        None => Ok(None),
        Some(Ok(c)) => {
            let mut t = format!("read back {} from disk {n}: identical to what was written", fmt_bytes(c.compared));
            if c.skipped > 0 {
                t.push_str(&format!(" ({} more not read again: delta write had just read it and found it identical)", fmt_bytes(c.skipped)));
            }
            ui.message(&t);
            Ok(Some(c.compared + c.skipped))
        }
        Some(Err(e)) if ui.cancelled() => Err(e),
        Some(Err(e)) => Err(format!(
            "READ-BACK FAILED: {e}. Disk {n} does not hold what was written to it: the disk, its cable or USB adapter may be faulty. Do not use it; write it again or use another disk."
        )),
    }
}

/// Locks and opens the checked target. When this fails nothing has been written.
fn open_target(check: &TargetCheck, log: &mut Log) -> JobResult<DiskTarget> {
    DiskTarget::open(check).map_err(|e| {
        let e = e.to_string();
        let why = format!("{}; nothing was written", e.strip_suffix("; nothing was written").unwrap_or(&e));
        log.line(&format!("FAILED: {why}"));
        why
    })
}

/// Error of a job that only wrote onto a temporary virtual disk, without the sentence about the target.
pub(crate) fn virtual_target_error(e: String) -> String {
    match e.find(". The target disk is now incomplete") {
        Some(i) => e[..i].to_string(),
        None => e,
    }
}

/// Takes the opened target (`open_target`), writes `extents` read from
/// `source` through the layout remap `plan` and, if `readback`, reads every written byte back
/// from the disk and compares, before Windows re-reads the new layout (nothing can mount or
/// change the new volumes in between). Returns (data, zero bytes, read-back outcome).
fn stream_to_target(
    mut dev: DiskTarget,
    disk: &DiskInfo,
    plan: &LayoutPlan,
    extents: &[Extent],
    source: &mut dyn BlockSource,
    damage: Option<&Damage>,
    zero_unallocated: bool,
    readback: bool,
    delta: bool,
    ui: &dyn JobUi,
) -> JobResult<(u64, u64, ReadBack, Option<DeltaStats>)> {
    let total: u64 = extents.iter().filter(|e| e.kind != ExtentKind::Unallocated || zero_unallocated).map(|e| e.len).sum();
    // Windows re-reads the layout once, when the target is closed (complete, or aborted).
    dev.defer_layout_update();
    let (sector, size) = (disk.sector_size as usize, disk.size);
    let mut aligned = AlignedSink::new(DeltaDevice::new(dev, delta), 8 << 20);
    let (data, zeros, recs) = {
        let mut last = TableLast::new(&mut aligned, sector, size);
        let mut cancel = CancelSink { inner: &mut last, ui };
        let mut log = if readback { HashLog::new(&mut cancel) } else { HashLog::passthrough(&mut cancel) };
        let (data, zeros) = {
            // Read-back: every target byte written once (overrides not written twice), so
            // each write's hash describes the final content.
            let mut sink = if readback { RemapSink::readback(&mut log, plan) } else { RemapSink::new(&mut log, plan) };
            feed_extents(extents, source, damage, zero_unallocated, &mut sink, Stage::Restore, total, ui)
                .map_err(|e| if ui.cancelled() { CANCELLED.to_string() } else { e.to_string() })?
        };
        (data, zeros, log.recs)
    };
    let (rb, ds) = after_write(aligned.into_device(), recs, readback, ui);
    Ok((data, zeros, rb, ds))
}

/// After the write pass: reports delta, then (if asked) reads back every recorded write from
/// the disk and checks its hash, before Windows re-reads the new layout (nothing can mount or
/// change the new volumes in between); ranges delta write just read and found identical (and
/// never wrote) are not read again. Closes the target.
fn after_write(mut dd: DeltaDevice<DiskTarget>, recs: Vec<WriteRec>, readback: bool, ui: &dyn JobUi) -> (ReadBack, Option<DeltaStats>) {
    let ds = delta_stats(&dd);
    if let Some(d) = ds {
        ui.message(&delta_result(d));
    }
    if !readback {
        dd.into_inner().close();
        return (None, ds);
    }
    ui.message("reading the written data back from the disk and comparing...");
    let delta_on = dd.enabled();
    dd.equal.normalize();
    dd.wrote.normalize();
    let (eq, wr) = (std::mem::take(&mut dd.equal), std::mem::take(&mut dd.wrote));
    let mut dev = dd.into_inner();
    let r = verify_written(
        &mut dev,
        recs,
        delta_on.then_some(&eq),
        delta_on.then_some(&wr),
        8 << 20,
        &mut |d, t| ui.progress(Stage::Verify, d, t),
        &|| ui.cancelled(),
    );
    dev.close();
    (Some(r.map_err(|e| readback_error(e, ui))), ds)
}

// ---------------------------------------------------------------- Macrium image straight to a disk

/// What the user confirms for restoring a Macrium `.mrimg` directly onto a disk (no `.cimg`).
pub struct MrRestorePrep {
    pub path: PathBuf,
    pub image: imgcore::mrimg::MrImage,
    pub check: TargetCheck,
    pub plan: Option<LayoutPlan>,
    pub grow: Option<u32>,
    pub allow_physical: bool,
    /// Rescue environment: boot mode of the image vs this PC.
    pub compat: Vec<String>,
    /// Delta write: read the target first, write only what differs (see `delta_default`).
    pub delta: bool,
}

impl MrRestorePrep {
    pub fn refused(&self) -> bool {
        !self.check.refusals.is_empty() || self.plan.is_none()
    }

    pub fn summary(&self) -> Vec<String> {
        let i = &self.image;
        target_summary(
            &self.check,
            self.plan.as_ref(),
            format!(
                "Macrium image: {} (Reflect {}, {} disk {}, {} data, 512 B sectors)",
                self.path.display(),
                i.reflect,
                if i.gpt { "GPT" } else { "MBR" },
                fmt_bytes(i.disk_size),
                fmt_bytes(i.stored_bytes())
            ),
            &self.compat,
            self.delta,
        )
    }
}

fn mr_reader(src: &mut imgcore::mrimg::MrimgSource) -> impl FnMut(u64, usize) -> imgcore::error::Result<Vec<u8>> + '_ {
    move |o, l| {
        let mut b = vec![0u8; l];
        src.read_at(o, &mut b)?;
        Ok(b)
    }
}

/// Partitions of a Macrium image.
pub fn mrimg_partitions(path: &Path) -> JobResult<Vec<(u32, u64, u64, bool)>> {
    let img = imgcore::mrimg::MrImage::open(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let mut src = img.source().map_err(s)?;
    let mut read = mr_reader(&mut src);
    partition_rows(512, img.disk_size, &mut read)
}

/// Read-only: opens the Macrium image, checks disk `disk` (same gates as a restore) and plans
/// the layout. Nothing is written.
pub fn prepare_mrimg_restore(path: &Path, disk: u32, grow: Option<u32>, allow_physical: bool) -> JobResult<MrRestorePrep> {
    let img = imgcore::mrimg::MrImage::open(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let mut src = img.source().map_err(s)?;
    let mut plan = None;
    let check = check_target(
        disk,
        path,
        512,
        &mut |size| {
            let p = plan_layout(512, img.disk_size, &mut mr_reader(&mut src), size, grow)?;
            let notes = p.notes.clone();
            plan = Some(p);
            Ok(notes)
        },
        &CheckOptions { allow_physical },
    )
    .map_err(|e| format!("cannot check disk {disk}: {e}"))?;
    let compat = boot_compat(512, img.disk_size, &mut mr_reader(&mut src));
    drop(src);
    let mut check = check;
    if plan.is_none() && check.disk.size < img.disk_size {
        check.refusals.push(
            "this disk is smaller than the Macrium image's disk: convert it first with \"Import Macrium image...\", then restore the .cimg (that restore can shrink a partition to fit)".into(),
        );
    }
    let (delta, compat) = resume_check(path, &check.disk, delta_default(&check.disk, plan.as_ref()), compat);
    Ok(MrRestorePrep { path: path.to_path_buf(), image: img, check, plan, grow, allow_physical, compat, delta })
}

/// Decodes every stored block of a Macrium image and checks its MD5 (nothing is written).
pub fn verify_mrimg(img: &imgcore::mrimg::MrImage, ui: &dyn JobUi) -> JobResult<()> {
    let ext: Vec<Extent> = img.extents().into_iter().filter(|e| e.kind == ExtentKind::Data).collect();
    let total: u64 = ext.iter().map(|e| e.len).sum();
    ui.message(&format!("checking the Macrium image ({} of data, every block MD5-checked)...", fmt_bytes(total)));
    let mut src = img.source().map_err(s)?;
    let mut buf = vec![0u8; 4 << 20];
    let mut done = 0u64;
    for e in &ext {
        let mut at = e.offset;
        while at < e.offset + e.len {
            if ui.cancelled() {
                return Err(CANCELLED.into());
            }
            let k = ((e.offset + e.len - at) as usize).min(buf.len());
            src.read_at(at, &mut buf[..k]).map_err(|e| format!("the Macrium image is damaged: {e}"))?;
            at += k as u64;
            done += k as u64;
            ui.progress(Stage::Verify, done, total);
        }
    }
    ui.message("Macrium image OK: every block decoded and MD5-checked");
    Ok(())
}

/// Restores a confirmed Macrium image straight onto the target: optional full check first,
/// fresh re-check and re-plan (must equal what was confirmed), then the image's blocks are
/// decoded (MD5-checked) and streamed through the layout remap. Grow afterwards if asked.
pub fn restore_mrimg(prep: &MrRestorePrep, verify_first: bool, zero_unallocated: bool, readback: bool, ui: &dyn JobUi) -> JobResult<RestoreOutcome> {
    if prep.refused() {
        return Err("the target was refused; nothing was written".into());
    }
    if verify_first {
        verify_mrimg(&prep.image, ui).map_err(|e| format!("{e}; nothing was written"))?;
    }
    let fresh = prepare_mrimg_restore(&prep.path, prep.check.disk.number, prep.grow, prep.allow_physical)?;
    if fresh.refused() {
        return Err(format!("the target is now refused: {}; nothing was written", fresh.check.refusals.join("; ")));
    }
    let (a, b) = (fresh.plan.as_ref().unwrap(), prep.plan.as_ref().unwrap());
    if fresh.check.disk != prep.check.disk || fresh.check.volumes != prep.check.volumes || a.target_parts != b.target_parts || a.target_size != b.target_size {
        return Err("the target disk changed since it was confirmed; nothing was written".into());
    }
    if fresh.image.identity() != prep.image.identity() {
        return Err(OTHER_IMAGE.into());
    }
    let d: &DiskInfo = &fresh.check.disk;
    let n = d.number;
    let mut log = Log::open(&prep.path);
    log.line(&format!(
        "restore (Macrium) {} -> disk {} ({} {} serial '{}', {} B, bus {}), grow {:?}, verify {}, zero-unallocated {}, read-back {}",
        prep.path.display(), n, d.vendor, d.model, d.serial, d.size, d.bus_name(), prep.grow, verify_first, zero_unallocated, readback
    ));
    let extents = fresh.image.extents();
    let mut source = CancelSource { inner: fresh.image.source().map_err(s)?, cancel: ui.cancel_flag() };
    keep_target_drivers(d, Some(&mut log), ui);
    let dev = open_target(&fresh.check, &mut log)?;
    log.started(d);
    ui.message(&format!("writing to disk {n}..."));
    let t0 = std::time::Instant::now();
    let (data, zeros, rb, delta) = match stream_to_target(dev, d, a, &extents, &mut source, None, zero_unallocated, readback, prep.delta, ui) {
        Ok(r) => r,
        Err(e) => {
            log.line(&format!("FAILED: {e} (the target disk is now inconsistent)"));
            return Err(format!("{e}. The target disk is now incomplete and must be restored again."));
        }
    };
    let seconds = t0.elapsed().as_secs_f64();
    let msg = format!("restored {} data + {} zeros to disk {n} in {}", fmt_bytes(data), fmt_bytes(zeros), fmt_dur(seconds));
    log.line(&format!("OK: {msg}"));
    if let Some(d) = delta {
        log.line(&delta_result(d));
    }
    ui.message(&msg);
    let compared = match readback_verdict(rb, n, ui) {
        Ok(c) => c,
        Err(e) => {
            let e = if ui.cancelled() { finish_unchecked(e, d, a, prep.grow, "restore", &mut log, ui) } else { e };
            log.line(&format!("FAILED: {e}"));
            return Err(e);
        }
    };
    if let Some(c) = compared {
        log.line(&format!("read-back OK: {c} bytes identical"));
    }
    log.finished(d);
    let grow_line = prep.grow.map(|g| grow_after(d, a, g, "restore", &mut log, ui));
    let bootrefs = remap_boot_refs(n, a, ui);
    Ok(RestoreOutcome { data_bytes: data, zero_bytes: zeros, seconds, grow: grow_line, readback: compared, bootrefs, boot: post_boot_check(n, ui), secure_boot: post_secure_boot(n, ui), delta, copy_warnings: Vec::new() })
}

// ---------------------------------------------------------------- browse / export to VHDX

pub struct ExportReport {
    pub disk: u32,
    /// Drive letters of the volumes, when attached read-only for browsing.
    pub letters: Vec<char>,
    pub outcome: RestoreOutcome,
    /// What is known to be missing in the image.
    pub damage: Vec<String>,
}

/// Restores a confirmed `prep` onto a virtual disk just created (reads as zeros: Zero extents
/// are skipped), no read-back. Used for temporary copies.
pub(crate) fn restore_into_new_vhd(prep: &RestorePrep, ui: &dyn JobUi) -> JobResult<RestoreOutcome> {
    restore_impl(prep, true, false, true, false, ui)
}

/// Detaches and deletes the unfinished virtual disk `out`; says so when it is still there.
fn discard_vhd(out: &Path) -> Option<String> {
    let detached = crate::vhd::detach(out);
    let e = std::fs::remove_file(out).err().filter(|e| e.kind() != io::ErrorKind::NotFound)?;
    let how = match detached {
        Err(d) if d.kind() != io::ErrorKind::NotFound => format!("detached ({d})"),
        _ => format!("deleted ({e})"),
    };
    Some(format!("The unfinished virtual disk {} could not be {how}. Delete the file yourself (detach it in Disk Management first, or restart the PC).", out.display()))
}

/// Restores an image into a new dynamic VHDX (only the image's data is written to the file),
/// the same gated path as a restore onto a test virtual disk. With `browse`, the VHDX is then
/// re-attached read-only so the volumes can be opened in Explorer; otherwise it is left
/// detached (e.g. to boot it in Hyper-V). The only thing written is the new `.vhdx` file.
pub fn export_vhdx(image: &Path, out: &Path, browse: bool, ui: &dyn JobUi) -> JobResult<ExportReport> {
    if out.exists() {
        return Err(format!("{} already exists; choose a new file name", out.display()));
    }
    let (img, mut damage) = open_image(image)?;
    damage.extend(recorded_damage(&img));
    for d in &damage {
        ui.message(&format!("WARNING: {d}"));
    }
    let (size, sector) = (img.header.disk_size, img.header.sector_size);
    drop(img);
    ui.message(&format!("creating {} ({} virtual disk, grows with the data written)", out.display(), fmt_bytes(size)));
    let disk = crate::vhd::create_and_attach(out, size, sector).map_err(|e| format!("cannot create {}: {e}", out.display()))?;
    let cleanup = |why: String| -> String { [Some(why), discard_vhd(out)].into_iter().flatten().collect::<Vec<_>>().join("\n") };
    let prep = prepare_restore(image, disk, None, false).map_err(&cleanup)?;
    if prep.refused() {
        return Err(cleanup(format!("the new virtual disk was refused: {}", prep.check.refusals.join("; "))));
    }
    // The VHDX was created above and reads as zeros: Zero extents need not be written.
    let outcome = restore_impl(&prep, true, false, true, false, ui).map_err(|e| cleanup(virtual_target_error(e)))?;
    crate::vhd::detach(out).map_err(|e| format!("restored, but could not detach {}: {e}", out.display()))?;
    let mut letters = Vec::new();
    let mut disk = disk;
    if browse {
        disk = crate::vhd::attach_read_only(out).map_err(|e| format!("restored into {}, but attaching it read-only failed: {e}", out.display()))?;
        // Windows mounts the volumes a moment after the attach.
        for _ in 0..40 {
            letters = crate::volume::list_volumes()
                .iter()
                .filter(|v| v.disk == disk)
                .filter_map(|v| crate::wim::existing_letter(&v.guid_path))
                .collect();
            if !letters.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        letters.sort_unstable();
        ui.message(&format!(
            "attached read-only as disk {disk}; volumes: {}",
            if letters.is_empty() { "none with a drive letter".to_string() } else { letters.iter().map(|c| format!("{c}:")).collect::<Vec<_>>().join(" ") }
        ));
    }
    Ok(ExportReport { disk, letters, outcome, damage })
}

// ---------------------------------------------------------------- restore

/// What the user confirms: target identity, volumes that get dismounted, resulting layout.
pub struct RestorePrep {
    pub image_path: PathBuf,
    pub image: Image,
    pub check: TargetCheck,
    pub plan: Option<LayoutPlan>,
    pub grow: Option<u32>,
    pub allow_physical: bool,
    /// Rescue environment: boot mode of the image vs this PC.
    pub compat: Vec<String>,
    /// Delta write: read the target first, write only what differs (see `delta_default`).
    pub delta: bool,
}

impl RestorePrep {
    pub fn refused(&self) -> bool {
        !self.check.refusals.is_empty() || self.plan.is_none()
    }

    /// Human-readable summary (the confirmation screen / dry run).
    pub fn summary(&self) -> Vec<String> {
        target_summary(
            &self.check,
            self.plan.as_ref(),
            {
                let e = crate::images::describe(&self.image_path);
                let mut l = format!(
                    "Image: {} ({} disk, {} data, {} B sectors), taken {}",
                    self.image_path.display(),
                    fmt_bytes(self.image.header.disk_size),
                    fmt_bytes(self.image.footer.used_bytes),
                    self.image.header.sector_size,
                    crate::images::fmt_time(e.taken_unix)
                );
                if !e.windows.is_empty() {
                    l.push_str(&format!(", holds {}", e.windows));
                }
                if !e.note.is_empty() {
                    l.push_str(&format!(". {}", e.note));
                }
                l
            },
            &self.compat,
            self.delta,
        )
    }
}

/// Rescue environment: does the image boot the way this PC started (UEFI vs legacy BIOS)?
fn boot_compat(sector: u64, disk_size: u64, read: &mut dyn FnMut(u64, usize) -> imgcore::error::Result<Vec<u8>>) -> Vec<String> {
    if !crate::pe::is_winpe() {
        return Vec::new();
    }
    let Ok(src) = SourceLayout::parse(sector, disk_size, &mut |o, l| read(o, l)) else { return Vec::new() };
    boot_mode_lines(&src)
}

/// Rescue environment: how the source starts, against how this PC started.
pub(crate) fn boot_mode_lines(src: &SourceLayout) -> Vec<String> {
    if !crate::pe::is_winpe() {
        return Vec::new();
    }
    let (Some(img), Some(pc)) = (src.boot_mode(), crate::pe::firmware_mode()) else { return Vec::new() };
    vec![match (img, pc) {
        (a, b) if a == b => format!("Boot mode: the image starts in {a} mode, as this PC did: OK"),
        ("UEFI", _) => "WARNING: the image is a UEFI system (it has an EFI partition), but this PC started the rescue USB in legacy BIOS (CSM) mode. \
                        After restoring, set this PC's firmware to UEFI boot, or Windows will not start."
            .into(),
        _ => "WARNING: the image is a legacy BIOS system (MBR, no EFI partition), but this PC started the rescue USB in UEFI mode. \
              After restoring, enable legacy (CSM) boot in this PC's firmware, or Windows will not start."
            .into(),
    }]
}

/// Delta write pays off when the target already holds (an older state of) the same disk: its
/// partition table equals the one being written. On any other disk nearly everything differs
/// and reading first would only add time.
pub fn delta_default(disk: &DiskInfo, plan: Option<&LayoutPlan>) -> bool {
    let Some(p) = plan else { return false };
    let mut now: Vec<(u64, u64)> = disk.partitions.iter().map(|q| (q.offset, q.len)).collect();
    let mut then: Vec<(u64, u64)> = p.target_parts.iter().map(|t| (t.1, t.2)).collect();
    now.sort_unstable();
    then.sort_unstable();
    !now.is_empty() && now == then
}

fn delta_line(delta: bool, same_layout: bool) -> String {
    match (delta, same_layout) {
        (true, true) => "Delta: the disk already has this partition layout, so it is read first and only the parts that differ are written".into(),
        (true, false) => "Delta: on (chosen): the disk is read first and only the parts that differ are written".into(),
        (false, true) => "Delta: off (chosen): every block is written".into(),
        (false, false) => "Delta: off (every block is written)".into(),
    }
}

/// What a partition of a disk holds now, for the confirmation screen (the main guard against
/// choosing the wrong disk): ": E: NTFS 'Data', 120 GiB used, holds Windows 11 Pro ..., computer X".
/// Empty when the partition has no volume. Read-only.
pub fn volume_detail(vols: &[crate::volume::Volume], disk: u32, offset: u64) -> String {
    use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationW;
    let Some(vol) = vols.iter().find(|v| v.disk == disk && v.offset == offset) else { return String::new() };
    let w = crate::handle::wide(&vol.guid_path);
    let mut label = [0u16; 64];
    let mut fs = [0u16; 32];
    let ok = unsafe {
        GetVolumeInformationW(w.as_ptr(), label.as_mut_ptr(), label.len() as u32, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), fs.as_mut_ptr(), fs.len() as u32)
    };
    let z = |b: &[u16]| String::from_utf16_lossy(&b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())]);
    let mut parts: Vec<String> = Vec::new();
    if let Some(l) = crate::wim::existing_letter(&vol.guid_path) {
        parts.push(format!("{l}:"));
    }
    if ok == 0 {
        parts.push("no readable file system".into());
        return format!(": {}", parts.join(" "));
    }
    let (label, fs) = (z(&label), z(&fs));
    parts.push(if label.is_empty() { fs } else { format!("{fs} '{label}'") });
    let mut line = parts.join(" ");
    if let Some(used) = crate::volume::used(&vol.guid_path) {
        line.push_str(&format!(", {} used", fmt_bytes(used)));
    }
    if let Some(win) = crate::wininfo::read(&vol.guid_path) {
        line.push_str(&format!(", holds {}", win.describe()));
    }
    format!(": {line}")
}

/// What is on disk `d` now, one line per partition.
pub(crate) fn current_lines(d: &DiskInfo) -> Vec<String> {
    let vols = crate::volume::list_volumes();
    let line = |p: &crate::disk::Partition| format!("  now: partition {} at {} size {} {}{}", p.number, p.offset, fmt_bytes(p.len), p.name, volume_detail(&vols, d.number, p.offset));
    d.partitions.iter().map(line).collect()
}

/// Confirmation-screen lines shared by restore and clone: target disk, what gets dismounted,
/// the source line, layout notes, resulting partitions, refusals.
fn target_summary(check: &TargetCheck, plan: Option<&LayoutPlan>, source_line: String, compat: &[String], delta: bool) -> Vec<String> {
    let d = &check.disk;
    let mut v = vec![format!(
        "Target: disk {} - {} {} [{}], serial '{}', {} ({} B sectors), currently {}",
        d.number,
        d.vendor,
        d.model,
        d.bus_name(),
        d.serial,
        fmt_bytes(d.size),
        d.sector_size,
        d.contents()
    )];
    v.extend(current_lines(d));
    for vol in &check.volumes {
        v.push(format!("  volume {vol} will be locked and dismounted"));
    }
    v.push(source_line);
    for w in &check.warnings {
        v.push(format!("Layout: {w}"));
    }
    if let Some(p) = plan {
        for (num, off, len) in &p.target_parts {
            v.push(format!("  afterwards: partition {num} at {off} size {}", fmt_bytes(*len)));
        }
    }
    v.extend(compat.iter().cloned());
    if check.refusals.is_empty() {
        v.push(delta_line(delta, delta_default(&check.disk, plan)));
        if crate::pe::is_winpe() && !crate::savedrivers::stick_roots().is_empty() {
            let w: Vec<String> = crate::savedrivers::windows_on_disk(d.number).into_iter().map(|w| w.1).collect();
            if !w.is_empty() {
                v.push(format!(
                    "Drivers: before writing, the drivers the Windows now on this disk ({}) has for this PC's storage and network \
                     controllers are saved to the rescue stick (drivers\\saved), so \"Add drivers for this PC\" can add them afterwards",
                    w.join(", ")
                ));
            }
        }
    }
    for r in &check.refusals {
        v.push(format!("REFUSED: {r}"));
    }
    v
}

/// Layout plan for restoring `img` onto `target_size` bytes.
pub fn plan_for(img: &Image, target_size: u64, grow: Option<u32>) -> JobResult<LayoutPlan> {
    plan_layout(img.header.sector_size, img.header.disk_size, &mut |o, l| img.read_disk_range(o, l), target_size, grow)
}

/// Layout plan for copying a disk of `disk_size` (read through `read`) onto `target_size` bytes.
fn plan_layout(
    sector: u32,
    disk_size: u64,
    read: &mut dyn FnMut(u64, usize) -> imgcore::error::Result<Vec<u8>>,
    target_size: u64,
    grow: Option<u32>,
) -> JobResult<LayoutPlan> {
    if target_size == disk_size && grow.is_none() {
        // Exact copy; the partitions are listed when the table can be read (any layout,
        // even one the planner would not move, is copied as it is).
        let target_parts = SourceLayout::parse(sector as u64, disk_size, &mut |o, l| read(o, l))
            .map(|l| l.parts.iter().map(|p| (p.number, p.offset, p.len)).collect())
            .unwrap_or_default();
        return Ok(LayoutPlan {
            target_size,
            regions: vec![Region { src: 0, len: target_size, dst: 0 }],
            overrides: Vec::new(),
            target_parts,
            notes: vec!["same size as the source disk: exact copy".into()],
            mbr_moves: None,
        });
    }
    let src = SourceLayout::parse(sector as u64, disk_size, &mut |o, l| read(o, l)).map_err(s)?;
    if let Some(g) = grow {
        let p = src.parts.iter().find(|p| p.number == g).ok_or_else(|| format!("no partition {g} in the source"))?;
        let boot = read(p.offset, 512).map_err(s)?;
        if &boot[3..11] != b"NTFS    " {
            return Err(format!("partition {g} is not NTFS; only NTFS can be grown"));
        }
    }
    let mut plan = src.plan_with(target_size, grow).map_err(s)?;
    plan.move_boot_sectors(sector as u64, &mut *read);
    let recovery = guid_bytes("DE94BBA4-06D1-4D40-A16A-BFD50179D6AC");
    if src
        .parts
        .iter()
        .any(|p| p.type_raw == recovery && plan.target_parts.iter().any(|t| t.0 == p.number && t.1 != p.offset))
    {
        plan.notes.push("the recovery (WinRE) partition moves (GPT: WinRE keeps working, it is found by partition GUID)".into());
    }
    if plan.mbr_moves.is_some() {
        plan.notes.push("partitions move on an MBR disk: Windows' boot entries, drive letters and WinRE location are updated after writing".into());
    }
    Ok(plan)
}

/// `(number, offset, len, is_ntfs)` of the partitions read through `read`, for a grow choice.
fn partition_rows(sector: u32, size: u64, read: &mut dyn FnMut(u64, usize) -> imgcore::error::Result<Vec<u8>>) -> JobResult<Vec<(u32, u64, u64, bool)>> {
    let src = SourceLayout::parse(sector as u64, size, &mut |o, l| read(o, l)).map_err(s)?;
    // 4096 bytes: also a whole sector of a 4Kn disk.
    let mut ntfs = |o| read(o, 4096).map(|b| &b[3..11] == b"NTFS    ").unwrap_or(false);
    Ok(src.parts.iter().map(|p| (p.number, p.offset, p.len, ntfs(p.offset))).collect())
}

/// Partitions of a live disk (read-only), for the clone dialog.
pub fn disk_partitions(n: u32) -> JobResult<Vec<(u32, u64, u64, bool)>> {
    let d = query_disk(n).map_err(s)?;
    let mut raw = crate::disk::RawDisk::open_disk(n).map_err(s)?;
    partition_rows(d.sector_size, d.size, &mut |o, l| {
        let mut b = vec![0u8; l];
        raw.read_at(o, &mut b)?;
        Ok(b)
    })
}

/// Partitions of an image.
pub fn image_partitions(img: &Image) -> JobResult<Vec<(u32, u64, u64, bool)>> {
    partition_rows(img.header.sector_size, img.header.disk_size, &mut |o, l| img.read_disk_range(o, l))
}

/// Read-only: checks disk `disk` as a target and plans the layout. Nothing is written.
pub fn prepare_restore(image: &Path, disk: u32, grow: Option<u32>, allow_physical: bool) -> JobResult<RestorePrep> {
    let (mut img, damage) = open_image(image)?;
    let mut plan = None;
    let check = check_target(
        disk,
        image,
        img.header.sector_size,
        &mut |size| {
            let p = plan_for(&img, size, grow)?;
            let notes = p.notes.clone();
            plan = Some(p);
            Ok(notes)
        },
        &CheckOptions { allow_physical },
    )
    .map_err(|e| format!("cannot check disk {disk}: {e}"))?;
    let compat = boot_compat(img.header.sector_size as u64, img.header.disk_size, &mut |o, l| img.read_disk_range(o, l));
    let (delta, mut compat) = resume_check(image, &check.disk, delta_default(&check.disk, plan.as_ref()), compat);
    if !damage.is_empty() {
        compat.push(format!(
            "WARNING: {}. The disk's data can still be restored, but the check before the restore fails on this image: switch it off to restore anyway (every piece of data is still checked while it is written).",
            damage.join("; ")
        ));
    }
    for (i, l) in recorded_damage(&img).into_iter().enumerate() {
        compat.push(if i == 0 { format!("WARNING: {l}") } else { l });
    }
    if let Some(l) = img.meta_json().ok().and_then(|m| imgcore::json::Value::parse(&m)).and_then(|m| crate::damage::mended_from(&m)) {
        compat.push(format!("When this image was made, tables that could not be read were repaired from a spare: {l}."));
    }
    // Not needed for writing, and this image stays open beside the one that is restored.
    img.release_maps();
    Ok(RestorePrep { image_path: image.to_path_buf(), image: img, check, plan, grow, allow_physical, compat, delta })
}

/// Opens an image for a restore, also when its header, footer or index is damaged (then with
/// notes saying what).
pub fn open_image(image: &Path) -> JobResult<(Image, Vec<String>)> {
    Image::open_or_recover(image).map_err(|e| format!("cannot open image: {e}"))
}

/// Ranges of the source disk that could not be read when the image was made, and what they held.
fn damage_of(img: &Image) -> (Vec<(u64, u64)>, Vec<PartDamage>) {
    use imgcore::json::Value;
    let Some(meta) = img.meta_json().ok().and_then(|m| Value::parse(&m)) else { return Default::default() };
    let list = meta.get("unreadable").map(|l| l.arr()).unwrap_or(&[]);
    (list.iter().filter_map(|r| Some((r.arr().first()?.u64()?, r.arr().get(1)?.u64()?))).collect(), crate::damage::from_meta(&meta))
}

/// What could not be read when the image was made, one line each; empty = everything was read.
pub fn recorded_damage(img: &Image) -> Vec<String> {
    let (lost, found) = damage_of(img);
    let Some(l) = unreadable_line(&lost) else { return Vec::new() };
    let mut v = vec![format!("when this image was made, {l}.")];
    v.extend(crate::damage::lines(&found, 5));
    v
}

struct CancelSink<'a> {
    inner: &'a mut dyn BlockSink,
    ui: &'a dyn JobUi,
}

impl BlockSink for CancelSink<'_> {
    fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        if self.ui.cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, CANCELLED));
        }
        self.inner.write_at(offset, data)
    }
    fn finish(&mut self) -> io::Result<()> {
        self.inner.finish()
    }
}

/// MBR target whose partitions moved: points Windows' boot entries, drive letters and WinRE
/// location at the new offsets (`bootfix`). None when nothing moved (or GPT).
pub(crate) fn remap_boot_refs(n: u32, plan: &LayoutPlan, ui: &dyn JobUi) -> Option<String> {
    let (sig, moves) = plan.mbr_moves.as_ref()?;
    Some(match crate::bootfix::remap_mbr_refs(n, *sig, moves, &plan.target_parts, ui) {
        Ok(l) if l.is_empty() => "partitions moved; no Windows boot entries or WinRE settings on the disk refer to them".into(),
        Ok(l) => l.join("; "),
        Err(e) if e.starts_with("partly: ") => {
            ui.message(&format!("warning: {e}"));
            format!("WARNING: not all references to the moved partitions were updated: {}", &e[8..])
        }
        Err(e) => {
            ui.message(&format!("warning: {e}"));
            format!("WARNING: the moved partitions' boot entries were not updated: {e}")
        }
    })
}

/// Rescue environment: is the boot manager just written to disk `n` trusted by this PC's
/// Secure Boot (warn only)? Returns the warnings; OK lines are only logged. Kept apart from
/// `boot` (drivers): "Add drivers for this PC" cannot fix these.
fn post_secure_boot(n: u32, ui: &dyn JobUi) -> Vec<String> {
    if !crate::pe::is_winpe() {
        return Vec::new();
    }
    let mut v = Vec::new();
    for l in crate::secboot::check_disk(n) {
        match l.strip_prefix("WARNING: ") {
            Some(w) => {
                ui.message(&l);
                v.push(w.to_string());
            }
            None => ui.message(&l),
        }
    }
    v
}

/// Rescue environment: checks that the Windows just written to disk `n` can start on this PC.
pub(crate) fn post_boot_check(n: u32, ui: &dyn JobUi) -> crate::redeploy::BootCheck {
    if !crate::pe::is_winpe() {
        return Default::default();
    }
    ui.message("checking that the restored Windows can start on this PC...");
    let c = crate::redeploy::BootCheck::from(crate::redeploy::boot_check(n, true));
    for l in &c.problems {
        ui.message(&format!("warning: {l}"));
    }
    if let Some(e) = &c.unchecked {
        ui.message(&format!("warning: not checked whether Windows can start on this PC: {e}"));
    }
    c
}

pub struct RestoreOutcome {
    pub data_bytes: u64,
    pub zero_bytes: u64,
    pub seconds: f64,
    /// Result line of the grow step, if one was requested.
    pub grow: Option<String>,
    /// Bytes read back from the disk and found identical (None = no read-back).
    pub readback: Option<u64>,
    /// MBR disk whose partitions moved: what was done to Windows' references to them
    /// (starts with "WARNING" when they could not be updated).
    pub bootrefs: Option<String>,
    /// Rescue environment: reasons the restored Windows may not start on this PC (drivers;
    /// "Add drivers for this PC" fixes these).
    pub boot: crate::redeploy::BootCheck,
    /// Rescue environment: Secure Boot warnings about the written boot manager.
    pub secure_boot: Vec<String>,
    /// Delta write outcome; None = every block written.
    pub delta: Option<DeltaStats>,
    /// Clone: what may be wrong with the files because the source was in use.
    pub copy_warnings: Vec<String>,
}

impl RestoreOutcome {
    /// Everything the result must warn about: files in use during a clone, and whether the
    /// restored Windows starts on this PC.
    pub fn warnings(&self) -> Vec<String> {
        let unchecked = self.boot.unchecked.iter().map(|e| format!("it could not be checked whether the Windows on that disk starts on this PC: {e}"));
        self.copy_warnings.iter().chain(&self.boot.problems).cloned().chain(unchecked).chain(self.secure_boot.iter().cloned()).collect()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct DeltaStats {
    pub compared: u64,
    pub written: u64,
    /// Comparing stopped early: most of the disk differed.
    pub stopped: bool,
}

/// Result line for a delta write.
pub fn delta_result(d: DeltaStats) -> String {
    let mut t = format!(
        "delta: {} compared, {} differed and was written, {} already identical on the disk",
        fmt_bytes(d.compared),
        fmt_bytes(d.written),
        fmt_bytes(d.compared.saturating_sub(d.written))
    );
    if d.stopped {
        t.push_str("; then delta switched itself off (most of the disk differed) and the rest was written plainly");
    }
    t
}

fn delta_stats<D: imgcore::SectorDevice>(d: &DeltaDevice<D>) -> Option<DeltaStats> {
    d.enabled().then_some(DeltaStats { compared: d.compared, written: d.written, stopped: d.stopped })
}

/// Restores a confirmed `prep`. Re-checks and re-plans right before writing and refuses if
/// anything differs from what was confirmed.
pub fn restore_to_disk(prep: &RestorePrep, verify_first: bool, zero_unallocated: bool, readback: bool, ui: &dyn JobUi) -> JobResult<RestoreOutcome> {
    restore_impl(prep, verify_first, zero_unallocated, false, readback, ui)
}

fn restore_impl(prep: &RestorePrep, verify_first: bool, zero_unallocated: bool, target_is_zeroed: bool, readback: bool, ui: &dyn JobUi) -> JobResult<RestoreOutcome> {
    if prep.refused() {
        return Err("the target was refused; nothing was written".into());
    }
    if verify_first {
        verify(&prep.image_path, ui)?;
    }
    // Fresh check right before writing (the user may have waited on the confirmation screen).
    let fresh = prepare_restore(&prep.image_path, prep.check.disk.number, prep.grow, prep.allow_physical)?;
    if fresh.refused() {
        return Err(format!("the target is now refused: {}; nothing was written", fresh.check.refusals.join("; ")));
    }
    let (a, b) = (fresh.plan.as_ref().unwrap(), prep.plan.as_ref().unwrap());
    if fresh.check.disk != prep.check.disk || fresh.check.volumes != prep.check.volumes || a.target_parts != b.target_parts || a.target_size != b.target_size {
        return Err("the target disk changed since it was confirmed; nothing was written".into());
    }
    if fresh.image.identity() != prep.image.identity() {
        return Err(OTHER_IMAGE.into());
    }
    let d: &DiskInfo = &fresh.check.disk;
    let n = d.number;
    let mut log = Log::open(&prep.image_path);
    log.line(&format!(
        "restore {} -> disk {} ({} {} serial '{}', {} B, bus {}), grow {:?}, verify {}, zero-unallocated {}, read-back {}",
        prep.image_path.display(), n, d.vendor, d.model, d.serial, d.size, d.bus_name(), prep.grow, verify_first, zero_unallocated, readback
    ));
    let t0 = std::time::Instant::now();
    let ropts = RestoreOptions { zero_unallocated, target_is_zeroed };
    // Before anything is written: running out of memory later would leave the disk incomplete.
    let room = if readback {
        let writes = fresh.image.write_count(&ropts).map_err(|e| format!("cannot read the image: {e}; nothing was written"))?;
        // The few table sectors and the pieces they cut out come on top.
        HashLog::room(writes.saturating_add(1024))
            .map_err(|_| "not enough memory for the check after writing; close other programs or switch that check off. Nothing was written")
            .inspect_err(|e| log.line(&format!("FAILED: {e}")))?
    } else {
        Vec::new()
    };
    keep_target_drivers(d, Some(&mut log), ui);
    let mut dev = open_target(&fresh.check, &mut log)?;
    dev.defer_layout_update();
    log.started(d);
    ui.message(&format!("writing to disk {n}..."));
    let r = (|| -> JobResult<(imgcore::RestoreReport, ReadBack, Option<DeltaStats>)> {
        // A freshly created virtual disk holds only zeros: nothing to compare there.
        let mut aligned = AlignedSink::new(DeltaDevice::new(dev, prep.delta && !target_is_zeroed), 8 << 20);
        let (r, recs) = {
            let mut last = TableLast::new(&mut aligned, d.sector_size as usize, d.size);
            let mut cancel = CancelSink { inner: &mut last, ui };
            let mut log = if readback { HashLog::with_room(&mut cancel, room) } else { HashLog::passthrough(&mut cancel) };
            let r = {
                let mut sink = if readback { RemapSink::readback(&mut log, a) } else { RemapSink::new(&mut log, a) };
                fresh
                    .image
                    .restore(&mut sink, &ropts, &mut |dn, t| ui.progress(Stage::Restore, dn, t))
                    .map_err(|e| if ui.cancelled() { CANCELLED.to_string() } else { e.to_string() })?
            };
            (r, log.recs)
        };
        // No second decode of the image: the read-back checks the hashes recorded above.
        let (rb, ds) = after_write(aligned.into_device(), recs, readback, ui);
        Ok((r, rb, ds))
    })();
    let (r, rb, delta) = match r {
        Ok(r) => r,
        Err(e) => {
            log.line(&format!("FAILED: {e} (the target disk is now inconsistent)"));
            return Err(format!("{e}. The target disk is now incomplete and must be restored again."));
        }
    };
    let seconds = t0.elapsed().as_secs_f64();
    let msg = format!(
        "restored {} data + {} zeros to disk {n} in {}",
        fmt_bytes(r.data_bytes),
        fmt_bytes(r.zero_bytes),
        fmt_dur(seconds)
    );
    log.line(&format!("OK: {msg}"));
    if let Some(d) = delta {
        log.line(&delta_result(d));
    }
    ui.message(&msg);
    let compared = match readback_verdict(rb, n, ui) {
        Ok(c) => c,
        Err(e) => {
            let e = if ui.cancelled() { finish_unchecked(e, d, a, prep.grow, "restore", &mut log, ui) } else { e };
            log.line(&format!("FAILED: {e}"));
            return Err(e);
        }
    };
    if let Some(c) = compared {
        log.line(&format!("read-back OK: {c} bytes identical"));
    }
    log.finished(d);
    let grow_line = prep.grow.map(|g| grow_after(d, a, g, "restore", &mut log, ui));
    let bootrefs = remap_boot_refs(n, a, ui);
    Ok(RestoreOutcome { data_bytes: r.data_bytes, zero_bytes: r.zero_bytes, seconds, grow: grow_line, readback: compared, bootrefs, boot: post_boot_check(n, ui), secure_boot: post_secure_boot(n, ui), delta, copy_warnings: Vec::new() })
}

/// `<image>.restore.log`, appended. Logging failures never stop a restore.
struct Log(Option<std::fs::File>);

/// `ImageRescue-clone.log` (a clone has no image file to keep its log beside): on the rescue
/// stick in the rescue environment, else next to the program.
fn clone_log_path() -> PathBuf {
    let stick = if crate::pe::is_winpe() { crate::savedrivers::stick_roots().into_iter().next() } else { None };
    stick
        .or_else(|| std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)))
        .unwrap_or_default()
        .join("ImageRescue-clone.log")
}

impl Log {
    fn open(image: &Path) -> Log {
        Log::open_suffix(image, "restore")
    }
    fn open_suffix(image: &Path, what: &str) -> Log {
        Log::open_file(&PathBuf::from(format!("{}.{what}.log", image.display())))
    }
    fn open_file(p: &Path) -> Log {
        crate::trace::near(p);
        let f = std::fs::OpenOptions::new().create(true).append(true).open(p);
        crate::trace::line("file", &format!("job log {} {}", p.display(), f.as_ref().err().map_or("ok".into(), |e| format!("NOT WRITTEN: {e}"))));
        let mut log = Log(f.ok());
        let place = if crate::pe::is_winpe() { "the rescue environment (WinPE)" } else { "Windows" };
        log.line(&format!("Image Rescue {} running in {place}", env!("CARGO_PKG_VERSION")));
        log
    }
    /// Marks that writing to `d` begins; a restore that never reaches `finished` (power
    /// loss, crash, cancel, error, read-back mismatch) is found by `unfinished_restore`.
    fn started(&mut self, d: &DiskInfo) {
        self.line(&format!("{RESUME_STARTED}{}", target_key(d)));
    }
    fn finished(&mut self, d: &DiskInfo) {
        self.line(&format!("{RESUME_FINISHED}{}", target_key(d)));
    }
    fn line(&mut self, text: &str) {
        use std::io::Write;
        crate::trace::line("log", text);
        if let Some(f) = &mut self.0 {
            let _ = writeln!(f, "[{}] {text}", unix_now());
        }
    }
}

/// Rescue environment: before disk `d` is overwritten, the drivers its Windows has for this PC's
/// storage and network controllers are saved to the rescue stick (`drivers\saved\<computer>`):
/// an image taken on other hardware may lack them, and "Add drivers for this PC" adds them from there.
/// Never stops the job.
fn keep_target_drivers(d: &DiskInfo, mut log: Option<&mut Log>, ui: &dyn JobUi) {
    if !crate::pe::is_winpe() || crate::savedrivers::stick_roots().is_empty() {
        return;
    }
    if crate::savedrivers::windows_on_disk(d.number).is_empty() {
        return;
    }
    ui.message(&format!("saving the drivers the Windows now on disk {} has for this PC to the rescue stick...", d.number));
    let lines = match crate::savedrivers::save_from_disk(d.number, None) {
        Ok(rs) => rs.iter().flat_map(|r| r.lines()).collect::<Vec<_>>(),
        Err(e) => vec![format!("note: the drivers on disk {} were not saved: {e}", d.number)],
    };
    for l in lines {
        ui.message(&l);
        if let Some(log) = log.as_deref_mut() {
            log.line(&l);
        }
    }
}

const RESUME_STARTED: &str = "STARTED writing to ";
const RESUME_FINISHED: &str = "FINISHED writing to ";

/// A disk as the restore log names it: stays the same when disk numbers change after a reboot.
fn target_key(d: &DiskInfo) -> String {
    format!("{} {} serial '{}' {} B", d.vendor.trim(), d.model.trim(), d.serial.trim(), d.size)
}

/// The restore log next to `image` says the last restore of it onto this disk started and
/// never finished: returns when it started (unix seconds).
pub fn unfinished_restore(image: &Path, d: &DiskInfo) -> Option<u64> {
    let text = std::fs::read_to_string(format!("{}.restore.log", image.display())).ok()?;
    unfinished_in(&text, &target_key(d))
}

fn unfinished_in(log: &str, key: &str) -> Option<u64> {
    let mut open = None;
    for l in log.lines() {
        let Some((t, rest)) = l.strip_prefix('[').and_then(|l| l.split_once("] ")) else { continue };
        if rest.strip_prefix(RESUME_STARTED) == Some(key) {
            open = t.parse().ok();
        } else if rest.strip_prefix(RESUME_FINISHED) == Some(key) {
            open = None;
        }
    }
    open
}

/// Resume: after an unfinished restore of the same image onto the same disk, delta write is
/// switched on, so running the restore again writes only what is still missing or different
/// (an interrupted restore is finished in about the time it takes to read the disk).
fn resume_check(image: &Path, d: &DiskInfo, delta: bool, mut lines: Vec<String>) -> (bool, Vec<String>) {
    match unfinished_restore(image, d) {
        Some(t) => {
            lines.push(format!(
                "Resume: the restore of this image onto this disk started {} did not finish. Delta write is on, so only what is still missing or different is written.",
                crate::images::fmt_time(t)
            ));
            (true, lines)
        }
        None => (delta, lines),
    }
}

// ---------------------------------------------------------------- helpers

pub fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|t| t.as_secs()).unwrap_or(0)
}

pub fn fmt_bytes(n: u64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < units.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    format!("{v:.2} {}", units[u])
}

pub fn fmt_dur(secs: f64) -> String {
    let s = secs as u64;
    format!("{:02}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
}

#[cfg(test)]
mod resume_tests {
    use super::*;

    #[test]
    fn the_old_image_stays_until_the_new_one_is_finished() {
        let dir = std::env::temp_dir().join(format!("ir-partial-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("a.cimg");
        std::fs::write(&out, b"old").unwrap();
        let p = Partial::new(&out);
        std::fs::write(&p.tmp, b"new").unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"old");
        assert_eq!(p.discard(), "the unfinished image was deleted");
        assert!(!p.tmp.exists() && out.exists());
        assert_eq!(p.discard(), "there was no unfinished image to delete");
        use std::os::windows::fs::OpenOptionsExt;
        let held = std::fs::OpenOptions::new().write(true).create(true).truncate(false).share_mode(0).open(&p.tmp).unwrap();
        assert!(p.discard().contains("could not be deleted"));
        drop(held);
        std::fs::write(&p.tmp, b"new").unwrap();
        p.finish().unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"new");
        assert!(!p.tmp.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_temporary_copy_is_not_called_the_target() {
        let e = "write failed: x. The target disk is now incomplete; restore again".to_string();
        assert_eq!(virtual_target_error(e), "write failed: x");
        assert_eq!(virtual_target_error("cannot open".into()), "cannot open");
    }

    #[test]
    fn log_says_where_it_ran_and_stamps_each_line() {
        let image = std::env::temp_dir().join(format!("ir-log-test-{}.cimg", std::process::id()));
        let path = PathBuf::from(format!("{}.restore.log", image.display()));
        let _ = std::fs::remove_file(&path);
        let mut log = Log::open(&image);
        std::thread::sleep(std::time::Duration::from_millis(1100));
        log.line("later");
        drop(log);
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        let stamp = |l: &str| l[1..l.find(']').unwrap()].parse::<u64>().unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("running in Windows"), "{text}");
        assert!(stamp(lines[1]) > stamp(lines[0]), "{text}");
    }

    #[test]
    fn unfinished_restore_is_found_per_disk() {
        let a = "Msft Virtual Disk serial '' 3221225472 B";
        let b = "ACME SSD serial 'X1' 500107862016 B";
        let log = format!(
            "[100] restore ...\n[100] {RESUME_STARTED}{a}\n[100] OK: restored\n[100] {RESUME_FINISHED}{a}\n\
             [200] {RESUME_STARTED}{b}\n[300] restore ...\n[300] {RESUME_STARTED}{a}\n[300] FAILED: cancelled\n"
        );
        assert_eq!(unfinished_in(&log, a), Some(300));
        assert_eq!(unfinished_in(&log, b), Some(200));
        let done = format!("{log}[400] {RESUME_STARTED}{a}\n[400] {RESUME_FINISHED}{a}\n");
        assert_eq!(unfinished_in(&done, a), None);
        assert_eq!(unfinished_in("", a), None);
    }
}

#[cfg(test)]
mod result_tests {
    use super::*;

    #[test]
    fn an_unfinished_virtual_disk_that_stays_is_named() {
        use std::os::windows::fs::OpenOptionsExt;
        let p = std::env::temp_dir().join(format!("ir-discard-{}.vhdx", std::process::id()));
        std::fs::write(&p, b"x").unwrap();
        let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(&p).unwrap();
        let t = discard_vhd(&p).unwrap();
        assert!(t.contains(&p.display().to_string()), "{t}");
        drop(held);
        assert_eq!(discard_vhd(&p), None);
        assert!(!p.exists());
        assert_eq!(discard_vhd(&p), None, "nothing there");
    }

    #[test]
    fn an_unknown_disk_of_the_destination_is_a_warning() {
        assert_eq!(same_disk_warning(Ok(vec![1]), 0), None);
        assert_eq!(same_disk_warning(Ok(Vec::new()), 0), None, "a network folder");
        assert!(same_disk_warning(Ok(vec![1, 0]), 0).unwrap().contains("the disk being backed up"));
        let w = same_disk_warning(Err(io::Error::from_raw_os_error(1117)), 0).unwrap();
        assert!(w.contains("could not be determined") && w.contains("1117") && w.contains("disk 0"), "{w}");
    }

    #[test]
    fn a_skipped_start_check_is_in_the_result() {
        let mut o = RestoreOutcome {
            data_bytes: 0,
            zero_bytes: 0,
            seconds: 0.0,
            grow: None,
            readback: None,
            bootrefs: None,
            boot: Default::default(),
            secure_boot: vec!["old boot manager".into()],
            delta: None,
            copy_warnings: Vec::new(),
        };
        assert_eq!(o.warnings(), ["old boot manager"]);

        o.boot = crate::redeploy::BootCheck::from(Err("cannot load the registry".into()));
        assert!(o.warnings()[0].contains("could not be checked") && o.warnings()[0].contains("cannot load the registry"));
        assert!(o.boot.problems.is_empty(), "drivers are only offered for a problem that was found");

        o.boot = crate::redeploy::BootCheck::from(Ok(None));
        assert_eq!(o.warnings(), ["old boot manager"], "a disk without Windows is no warning");
    }
}
