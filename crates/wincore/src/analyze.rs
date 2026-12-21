//! Turns a physical disk into (a) an extent plan and (b) a composite source that reads
//! NTFS volumes from a VSS snapshot and everything else raw.

use crate::disk::{DiskInfo, RawDisk};
use crate::handle::{self, GENERIC_READ};
use crate::ntfs;
use crate::vss::SnapshotSet;
use crate::volume::list_volumes;
use imgcore::{BlockSource, Extent, ExtentKind};
use std::io;

#[derive(Clone, Debug)]
pub struct PlanOptions {
    /// Read NTFS volumes from a VSS snapshot (recommended on a running system).
    pub snapshot: bool,
    /// Gaps between partitions larger than this keep only their first and last MiB.
    pub gap_data_max: u64,
    /// hiberfil.sys resume-header bytes stored as Zero.
    pub hiber_zero_bytes: u64,
    /// Store only the used clusters of FAT16, FAT32 and exFAT partitions.
    pub fat_used: bool,
}

impl Default for PlanOptions {
    fn default() -> Self {
        PlanOptions {
            snapshot: true,
            gap_data_max: 16 << 20,
            hiber_zero_bytes: 64 << 10,
            fat_used: true,
        }
    }
}

#[derive(Clone, Debug)]
pub struct PartitionNote {
    pub number: u32,
    pub offset: u64,
    pub len: u64,
    pub fs: String,
    pub snapshotted: bool,
    pub stored_bytes: u64,
    pub excluded_bytes: u64,
}

pub struct Plan {
    pub extents: Vec<Extent>,
    pub source: CompositeSource,
    pub notes: Vec<PartitionNote>,
    pub warnings: Vec<String>,
    /// Windows installations found on the disk's NTFS partitions (partition number, facts).
    pub windows: Vec<(u32, crate::wininfo::WindowsInfo)>,
    /// Keep alive until the image is written; dropping deletes the snapshots.
    pub snapshot: Option<SnapshotSet>,
    disk: u32,
    /// FAT/exFAT tables as planned: partition, disk offset, length, MD5.
    tables: Vec<(u32, u64, usize, [u8; 16])>,
}

impl Plan {
    /// Call when the disk has been read. Deletes the snapshots, and returns warnings about FAT
    /// and exFAT partitions that changed meanwhile (they are read live, without a snapshot).
    pub fn finish(mut self, ok: bool) -> Vec<String> {
        if let Some(s) = &mut self.snapshot {
            s.succeeded = ok;
        }
        if !ok || self.tables.is_empty() {
            return Vec::new();
        }
        let mut changed: Vec<u32> = Vec::new();
        match RawDisk::open_disk(self.disk) {
            Ok(mut raw) => {
                for (part, off, len, md5) in &self.tables {
                    let mut b = vec![0u8; *len];
                    let same = raw.read_at(*off, &mut b).is_ok() && imgcore::mrimg::md5(&b) == *md5;
                    if !same && !changed.contains(part) {
                        changed.push(*part);
                    }
                }
            }
            Err(e) => return vec![format!("could not check whether FAT partitions changed while they were read: {e}")],
        }
        changed
            .iter()
            .map(|p| {
                format!("partition {p} (FAT/exFAT, read without a snapshot) was changed while it was being read: files written during that time may be damaged in the copy. Close the programs that use it and do it again")
            })
            .collect()
    }
}

// ---------------------------------------------------------------- composite source

struct Range {
    start: u64,
    len: u64,
    backend: usize,
    base: u64, // backend offset = disk offset - base
}

/// Where a range of the disk image comes from.
enum Backend {
    Disk(RawDisk),
    /// A VSS snapshot device.
    Snapshot(RawDisk),
    /// Synthesized bytes: zeros except the given patches (offset, bytes), backend-local.
    Mem(Vec<(u64, Vec<u8>)>),
}

impl Backend {
    /// After a read error: why nothing can be read any more, or None when only that place failed.
    /// Checked at the start, middle and end, since any one of them can be damaged itself.
    fn gone(&mut self) -> Option<&'static str> {
        let (d, why) = match self {
            Backend::Disk(d) => (d, "the disk does not answer any more (disconnected or failed)"),
            Backend::Snapshot(d) => (
                d,
                "Windows deleted the snapshot or the disk does not answer any more. Snapshots are deleted when their storage space runs out: free some space on that drive, close programs that write a lot, and try again",
            ),
            Backend::Mem(_) => return None,
        };
        all_fail(d).then_some(why)
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        match self {
            Backend::Disk(d) | Backend::Snapshot(d) => d.read_at(offset, buf),
            Backend::Mem(patches) => {
                buf.fill(0);
                let end = offset + buf.len() as u64;
                for (po, pb) in patches.iter() {
                    let pe = po + pb.len() as u64;
                    let (s, e) = (offset.max(*po), end.min(pe));
                    if s < e {
                        buf[(s - offset) as usize..(e - offset) as usize].copy_from_slice(&pb[(s - po) as usize..(e - po) as usize]);
                    }
                }
                Ok(())
            }
        }
    }
}

/// True when the first, middle and last block of `s` all fail to read.
fn all_fail(s: &mut dyn BlockSource) -> bool {
    const N: u64 = 4096;
    let last = s.size().saturating_sub(N) / N * N;
    let mut b = vec![0u8; N.min(s.size()) as usize];
    [0, last / 2 / N * N, last].iter().all(|&at| s.read_at(at, &mut b).is_err())
}

pub struct CompositeSource {
    size: u64,
    ranges: Vec<Range>,
    backends: Vec<Backend>,
}

impl CompositeSource {
    /// A placeholder with no backends (used after the real source has been moved out).
    pub fn empty() -> CompositeSource {
        CompositeSource { size: 0, ranges: Vec::new(), backends: Vec::new() }
    }
}

impl BlockSource for CompositeSource {
    fn size(&self) -> u64 {
        self.size
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let mut at = offset;
        let mut done = 0usize;
        while done < buf.len() {
            let i = match self.ranges.binary_search_by(|r| {
                if at < r.start {
                    std::cmp::Ordering::Greater
                } else if at >= r.start + r.len {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Equal
                }
            }) {
                Ok(i) => i,
                Err(_) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "read outside the disk")),
            };
            let r = &self.ranges[i];
            let n = ((r.start + r.len - at) as usize).min(buf.len() - done);
            let (b, base) = (r.backend, r.base);
            self.backends[b].read_at(at - base, &mut buf[done..done + n]).map_err(|e| {
                let text = format!("read of {n} bytes at disk offset {at} (backend {b}, local {}): {e}", at - base);
                // The error code is lost in the text; "bad sector" must stay recognizable.
                // A vanished disk or snapshot is not a bad sector: nothing after it can be read.
                if let Some(why) = self.backends[b].gone() {
                    io::Error::new(e.kind(), format!("{why} ({text})"))
                } else if imgcore::is_bad_sector(&e) {
                    io::Error::new(e.kind(), imgcore::BadSector(text))
                } else {
                    io::Error::new(e.kind(), text)
                }
            })?;
            at += n as u64;
            done += n;
        }
        Ok(())
    }
}

/// Tail of a BitLocker partition past the snapshot's readable end (`vol_bytes`), as plain
/// NTFS would have it: zeros, plus the NTFS backup boot sector (a copy of sector 0 of the
/// decrypted volume) at sector `TotalSectors`, if that falls inside the tail.
fn bitlocker_tail(vol: &mut RawDisk, vol_bytes: u64, part_len: u64, sector: u32) -> io::Result<Backend> {
    let mut boot = vec![0u8; sector as usize];
    vol.read_at(0, &mut boot)?;
    if &boot[3..11] != b"NTFS    " {
        return Err(io::Error::other("BitLocker volume: the decrypted volume is not NTFS"));
    }
    let bps = u16::from_le_bytes([boot[0x0B], boot[0x0C]]) as u64;
    let total = u64::from_le_bytes(boot[0x28..0x30].try_into().unwrap());
    let backup_at = total * bps; // volume-relative
    let mut patches = Vec::new();
    if bps == sector as u64 && backup_at >= vol_bytes && backup_at + bps <= part_len {
        patches.push((backup_at - vol_bytes, boot));
    }
    Ok(Backend::Mem(patches))
}

// ---------------------------------------------------------------- extent list helpers

/// Replaces the region `[off, off+len)` of the sorted extent list with `new` (which must cover it).
fn splice(v: &mut Vec<Extent>, off: u64, len: u64, new: Vec<Extent>) {
    let end = off + len;
    let mut out = Vec::with_capacity(v.len() + new.len() + 2);
    let mut inserted = false;
    for e in v.drain(..) {
        if e.end() <= off {
            out.push(e);
        } else if e.offset >= end {
            if !inserted {
                out.extend(new.iter().copied());
                inserted = true;
            }
            out.push(e);
        } else {
            if e.offset < off {
                out.push(Extent::new(e.offset, off - e.offset, e.kind));
            }
            if !inserted {
                out.extend(new.iter().copied());
                inserted = true;
            }
            if e.end() > end {
                out.push(Extent::new(end, e.end() - end, e.kind));
            }
        }
    }
    if !inserted {
        out.extend(new);
    }
    *v = out;
}

fn paint(v: &mut Vec<Extent>, off: u64, len: u64, kind: ExtentKind) {
    if len > 0 {
        splice(v, off, len, vec![Extent::new(off, len, kind)]);
    }
}

fn coalesce(v: &mut Vec<Extent>) {
    let mut out: Vec<Extent> = Vec::with_capacity(v.len());
    for e in v.drain(..) {
        if e.len == 0 {
            continue;
        }
        if let Some(l) = out.last_mut() {
            if l.kind == e.kind && l.end() == e.offset {
                l.len += e.len;
                continue;
            }
        }
        out.push(e);
    }
    *v = out;
}

// ---------------------------------------------------------------- planning

fn detect_fs(boot: &[u8]) -> &'static str {
    if boot.len() >= 90 {
        if &boot[3..11] == b"NTFS    " {
            return "NTFS";
        }
        if &boot[3..11] == b"-FVE-FS-" {
            return "BitLocker";
        }
        if &boot[3..11] == b"EXFAT   " {
            return "exFAT";
        }
        if &boot[82..90] == b"FAT32   " {
            return "FAT32";
        }
        if &boot[54..62] == b"FAT16   " || &boot[54..62] == b"FAT12   " {
            return "FAT";
        }
    }
    "unknown"
}

/// Why this disk cannot be imaged or cloned (DESIGN 3): its partitions are pieces of volumes
/// that Windows puts together from several places.
pub fn unsupported_layout(disk: &DiskInfo) -> Option<String> {
    for p in &disk.partitions {
        let what = match p.type_guid.to_ascii_uppercase().as_str() {
            "5808C8AA-7E8F-42E0-85D2-E1E90434CFB3" | "AF9B60A0-1431-4F62-BC68-3311714A69AD" => "a dynamic disk",
            "E75CAF8F-F680-4CEE-AFA3-B001E56EFC2D" => "part of a Storage Spaces pool",
            _ if p.mbr_type == 0x42 => "a dynamic disk",
            _ => continue,
        };
        return Some(format!(
            "disk {} is {what} (partition {}): its volumes may span several disks, so a copy of this disk alone could not be used",
            disk.number, p.number
        ));
    }
    None
}

/// Splits the partition at `start` into raw-disk ranges and `frozen` tables kept in memory.
fn frozen_ranges(start: u64, len: u64, frozen: Vec<(u64, Vec<u8>)>, ranges: &mut Vec<Range>, backends: &mut Vec<Backend>) {
    let mut at = 0u64;
    for (off, bytes) in frozen {
        if off > at {
            ranges.push(Range { start: start + at, len: off - at, backend: 0, base: 0 });
        }
        let n = bytes.len() as u64;
        backends.push(Backend::Mem(vec![(0, bytes)]));
        ranges.push(Range { start: start + off, len: n, backend: backends.len() - 1, base: start + off });
        at = off + n;
    }
    if len > at {
        ranges.push(Range { start: start + at, len: len - at, backend: 0, base: 0 });
    }
}

pub fn plan_disk(disk: &DiskInfo, opts: &PlanOptions) -> io::Result<Plan> {
    if let Some(why) = unsupported_layout(disk) {
        return Err(io::Error::other(why));
    }
    // Lets the planner list `System Volume Information` (VSS storage files are left out).
    ntfs::enable_backup_privilege();
    let mut warnings = Vec::new();
    let mut physical = RawDisk::open_disk(disk.number)?;
    let sector = disk.sector_size;

    // Detect filesystems from boot sectors.
    let mut fs: Vec<&'static str> = Vec::new();
    for p in &disk.partitions {
        let mut b = vec![0u8; 512.max(sector as usize)];
        let n = b.len().min(p.len as usize);
        let name = match physical.read_at(p.offset, &mut b[..n]) {
            Ok(()) => detect_fs(&b),
            Err(_) => "unknown",
        };
        fs.push(name);
    }

    // Map partitions to volumes and snapshot the NTFS ones.
    let volumes: Vec<_> = list_volumes().into_iter().filter(|v| v.disk == disk.number).collect();
    let vol_of = |p: &crate::disk::Partition| volumes.iter().find(|v| v.offset == p.offset && v.len == p.len);
    // A BitLocker volume must be unlocked: then its volume device shows plain NTFS.
    for (p, f) in disk.partitions.iter().zip(&fs) {
        if *f != "BitLocker" {
            continue;
        }
        let unlocked = vol_of(p).is_some_and(|v| {
            let path = v.guid_path.trim_end_matches('\\');
            let mut b = vec![0u8; sector as usize];
            RawDisk::open_path(path, sector as u64, sector)
                .and_then(|mut d| d.read_at(0, &mut b))
                .is_ok_and(|_| &b[3..11] == b"NTFS    ")
        });
        if !unlocked {
            return Err(io::Error::other(if crate::pe::is_winpe() {
                format!("partition {} is BitLocker-encrypted and locked. Unlock it with its recovery key first (\"Back up disk...\" asks for it)", p.number)
            } else {
                format!(
                    "partition {} is BitLocker-encrypted and locked. Unlock it in Windows (double-click the drive in File Explorer and enter its password or recovery key), then try again",
                    p.number
                )
            }));
        }
    }
    let mut snap_devices: Vec<Option<String>> = vec![None; disk.partitions.len()];
    let mut snapshot: Option<SnapshotSet> = None;
    if opts.snapshot {
        let wanted: Vec<String> = disk
            .partitions
            .iter()
            .zip(&fs)
            .filter(|(_, f)| **f == "NTFS" || **f == "BitLocker")
            .filter_map(|(p, _)| vol_of(p).map(|v| v.guid_path.clone()))
            .collect();
        if !wanted.is_empty() {
            let (set, skipped) = SnapshotSet::create(&wanted)?;
            if !set.failed_writers.is_empty() {
                warnings.push(format!(
                    "some programs did not prepare their files for the snapshot; their data is as it would be after a power cut: {}",
                    set.failed_writers.join("; ")
                ));
            }
            for s in skipped {
                warnings.push(format!("VSS could not snapshot {s}; it is read live"));
            }
            for (vol, dev) in set.devices() {
                for (i, p) in disk.partitions.iter().enumerate() {
                    if vol_of(p).map(|v| v.guid_path == vol).unwrap_or(false) {
                        snap_devices[i] = Some(dev.clone());
                    }
                }
            }
            snapshot = Some(set);
        }
    } else {
        warnings.push("snapshots are off: the live system is read without VSS and may be inconsistent".into());
    }

    // Start from "everything is Data", then thin out big gaps and free NTFS space.
    let mut extents = vec![Extent::new(0, disk.size, ExtentKind::Data)];
    let mut edges: Vec<(u64, u64)> = vec![(0, 0)];
    for p in &disk.partitions {
        edges.push((p.offset, p.offset + p.len));
    }
    edges.push((disk.size, disk.size));
    for w in edges.windows(2) {
        let (a, b) = (w[0].1, w[1].0);
        if b > a && b - a > opts.gap_data_max {
            paint(&mut extents, a + (1 << 20), b - a - (2 << 20), ExtentKind::Unallocated);
        }
    }

    let mut notes = Vec::new();
    let mut tables = Vec::new();
    let mut windows = Vec::new();
    let mut backends: Vec<Backend> = vec![Backend::Disk(physical)];
    let mut ranges: Vec<Range> = Vec::new();
    let mut at = 0u64;
    for (i, p) in disk.partitions.iter().enumerate() {
        if p.offset > at {
            ranges.push(Range { start: at, len: p.offset - at, backend: 0, base: 0 });
        }
        let mut note = PartitionNote {
            number: p.number,
            offset: p.offset,
            len: p.len,
            fs: fs[i].to_string(),
            snapshotted: false,
            stored_bytes: p.len,
            excluded_bytes: 0,
        };
        let bitlocker = fs[i] == "BitLocker";
        if bitlocker && snap_devices[i].is_none() && (opts.snapshot || vol_of(p).is_none()) {
            // Every byte must come from the decrypted view; the raw disk has only ciphertext.
            // Without snapshots (rescue environment) that is the unlocked live volume.
            return Err(io::Error::other(format!(
                "partition {} is BitLocker-encrypted and could not be {}; unlock the drive and try again",
                p.number,
                if opts.snapshot { "snapshotted" } else { "opened as an unlocked volume" }
            )));
        }
        if fs[i] == "NTFS" || bitlocker {
            // Volume handle: snapshot device when we have one, else the live volume.
            let (vol_path, snap) = match &snap_devices[i] {
                Some(d) => (d.clone(), true),
                None => match vol_of(p) {
                    Some(v) => (v.guid_path.trim_end_matches('\\').to_string(), false),
                    None => {
                        warnings.push(format!("partition {} is NTFS but has no mounted volume; stored whole", p.number));
                        ranges.push(Range { start: p.offset, len: p.len, backend: 0, base: 0 });
                        at = p.offset + p.len;
                        notes.push(note);
                        continue;
                    }
                },
            };
            if let Some(w) = crate::wininfo::read(&vol_path) {
                windows.push((p.number, w));
            }
            match ntfs_extents(&vol_path, p.len, opts) {
                Ok((local, excluded, vol_bytes)) => {
                    let new: Vec<Extent> = local
                        .iter()
                        .map(|e| Extent::new(p.offset + e.offset, e.len, e.kind))
                        .collect();
                    note.stored_bytes = local
                        .iter()
                        .filter(|e| e.kind == ExtentKind::Data)
                        .map(|e| e.len)
                        .sum();
                    note.excluded_bytes = excluded;
                    splice(&mut extents, p.offset, p.len, new);
                    note.snapshotted = snap;
                    // BitLocker without a snapshot: the unlocked live volume is read the same way.
                    if snap || bitlocker {
                        // The volume device ends at total_sectors; the NTFS backup boot sector
                        // beyond it is not readable through the snapshot, so it comes from the disk.
                        let vol_bytes = (vol_bytes / sector as u64 * sector as u64).min(p.len);
                        let mut rd = RawDisk::open_path(&vol_path, vol_bytes, sector)?;
                        let tail_backend = if bitlocker && vol_bytes < p.len {
                            Some(bitlocker_tail(&mut rd, vol_bytes, p.len, sector)?)
                        } else {
                            None
                        };
                        backends.push(if snap { Backend::Snapshot(rd) } else { Backend::Disk(rd) });
                        ranges.push(Range {
                            start: p.offset,
                            len: vol_bytes,
                            backend: backends.len() - 1,
                            base: p.offset,
                        });
                        if vol_bytes < p.len {
                            // NTFS: the raw disk tail. BitLocker: a rebuilt tail (the raw one is ciphertext).
                            let (backend, base) = match tail_backend {
                                Some(t) => {
                                    backends.push(t);
                                    (backends.len() - 1, p.offset + vol_bytes)
                                }
                                None => (0, 0),
                            };
                            ranges.push(Range { start: p.offset + vol_bytes, len: p.len - vol_bytes, backend, base });
                        }
                        if bitlocker {
                            note.fs = "BitLocker (stored decrypted)".into();
                            // A snapshot-less read of a mounted volume: nothing else may write
                            // to it meanwhile (true in the rescue environment).
                            warnings.push(format!(
                                "partition {} is BitLocker-encrypted: it is stored DECRYPTED, so keep the image file safe. After a restore BitLocker is off on that partition; turn it on again in Windows.",
                                p.number
                            ));
                        }
                    } else {
                        ranges.push(Range { start: p.offset, len: p.len, backend: 0, base: 0 });
                    }
                }
                Err(e) => {
                    warnings.push(format!(
                        "partition {}: NTFS bitmap unavailable ({e}); stored whole",
                        p.number
                    ));
                    ranges.push(Range { start: p.offset, len: p.len, backend: 0, base: 0 });
                }
            }
        } else if opts.fat_used && matches!(fs[i], "FAT32" | "FAT" | "exFAT") {
            let map = match &mut backends[0] {
                Backend::Disk(raw) => imgcore::fatmap::used_extents(p.len, &mut |o, b| raw.read_at(p.offset + o, b)),
                _ => None,
            };
            match map {
                Some(Ok(m)) => {
                    note.fs = m.fs.to_string();
                    if m.dirty {
                        warnings.push(format!("partition {}: {} was not closed properly (or is being written); its allocation table is used as it is", p.number, m.fs));
                    }
                    tables.extend(m.frozen.iter().map(|(o, b)| (p.number, p.offset + o, b.len(), imgcore::mrimg::md5(b))));
                    note.stored_bytes = m.extents.iter().filter(|e| e.kind == ExtentKind::Data).map(|e| e.len).sum();
                    splice(&mut extents, p.offset, p.len, m.extents.iter().map(|e| Extent::new(p.offset + e.offset, e.len, e.kind)).collect());
                    frozen_ranges(p.offset, p.len, m.frozen, &mut ranges, &mut backends);
                }
                other => {
                    if let Some(Err(e)) = other {
                        warnings.push(format!("partition {}: {} tables not used ({e}); stored whole", p.number, fs[i]));
                    }
                    ranges.push(Range { start: p.offset, len: p.len, backend: 0, base: 0 });
                }
            }
        } else {
            ranges.push(Range { start: p.offset, len: p.len, backend: 0, base: 0 });
        }
        at = p.offset + p.len;
        notes.push(note);
    }
    if at < disk.size {
        ranges.push(Range { start: at, len: disk.size - at, backend: 0, base: 0 });
    }
    coalesce(&mut extents);

    Ok(Plan {
        extents,
        source: CompositeSource { size: disk.size, ranges, backends },
        notes,
        warnings,
        windows,
        snapshot,
        disk: disk.number,
        tables,
    })
}

/// Volume-relative extents for an NTFS volume (or snapshot) at `path`, plus the number of bytes
/// excluded as pagefile/swapfile/hiberfil bodies.
fn ntfs_extents(path: &str, part_len: u64, opts: &PlanOptions) -> io::Result<(Vec<Extent>, u64, u64)> {
    let h = handle::open(path, GENERIC_READ, 0)?;
    let nd = ntfs::volume_data(&h)?;
    let bpc = nd.bytes_per_cluster as u64;
    let runs = ntfs::used_cluster_runs(&h, nd.total_clusters)?;

    let mut v: Vec<Extent> = Vec::with_capacity(runs.len() * 2 + 2);
    let mut at = 0u64;
    for (lcn, n) in &runs {
        let (s, l) = (lcn * bpc, n * bpc);
        if s > at {
            v.push(Extent::new(at, s - at, ExtentKind::Unallocated));
        }
        v.push(Extent::new(s, l, ExtentKind::Data));
        at = s + l;
    }
    let cluster_area = nd.total_clusters * bpc;
    if at < cluster_area {
        v.push(Extent::new(at, cluster_area - at, ExtentKind::Unallocated));
    }
    // Tail past the last whole cluster holds the backup boot sector: always stored.
    if part_len > cluster_area {
        v.push(Extent::new(cluster_area, part_len - cluster_area, ExtentKind::Data));
    }
    coalesce(&mut v);

    let mut excluded = 0u64;
    let root = if path.starts_with("\\\\?\\Volume") || path.starts_with("\\\\?\\GLOBALROOT") {
        path.to_string()
    } else {
        path.to_string()
    };
    for (name, is_hiber) in [("pagefile.sys", false), ("swapfile.sys", false), ("hiberfil.sys", true)] {
        let file = format!("{root}\\{name}");
        let Ok(fr) = ntfs::file_extents(&file) else { continue };
        for (lcn, n) in &fr {
            paint(&mut v, lcn * bpc, n * bpc, ExtentKind::Unallocated);
            excluded += n * bpc;
        }
        if is_hiber {
            if let Some((lcn, n)) = fr.first() {
                let head = opts.hiber_zero_bytes.min(n * bpc);
                paint(&mut v, lcn * bpc, head, ExtentKind::Zero);
                excluded -= head;
            }
        }
    }
    // Clusters chkdsk marked as bad: NTFS counts them as used, but nothing is stored there and
    // reading them would fail.
    if let Ok(bad) = ntfs::file_extents(&format!("{root}\\$BadClus:$Bad")) {
        for (lcn, n) in bad {
            paint(&mut v, lcn * bpc, n * bpc, ExtentKind::Unallocated);
        }
    }
    // VSS shadow-copy storage ("diff area") files, `System Volume Information\{guid}{3808876b-...}`:
    // the snapshot taken for this backup allocates them on the volume itself (15 GiB on a 300 GB
    // test volume holding 400 MiB of files), and older restore points live there too. Their
    // content is useless on another disk. Like Macrium, leave them out; their first MiB is
    // stored as zeros so a restored volume has an invalid store that VSS discards instead of
    // reading leftover bytes.
    const DIFF_AREA: &str = "{3808876b-c176-4e48-b7ae-04046e6cc752}";
    let svi = format!("{root}\\System Volume Information");
    if let Ok(names) = ntfs::list_dir(&svi) {
        // Store files are `{guid}{3808876b-...}`; the bare `{3808876b-...}` catalog is kept.
        for name in names.iter().filter(|n| n.len() > DIFF_AREA.len() && n.to_ascii_lowercase().ends_with(DIFF_AREA)) {
            let Ok(fr) = ntfs::file_extents(&format!("{svi}\\{name}")) else { continue };
            let mut head = 1u64 << 20;
            for (lcn, n) in &fr {
                let (s, l) = (lcn * bpc, n * bpc);
                let z = head.min(l);
                paint(&mut v, s, z, ExtentKind::Zero);
                if l > z {
                    paint(&mut v, s + z, l - z, ExtentKind::Unallocated);
                    excluded += l - z;
                }
                head -= z;
            }
        }
    }
    coalesce(&mut v);
    // The snapshot device is only readable up to the last whole cluster (verified on a real volume).
    Ok((v, excluded, cluster_area))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::{Partition, Style};

    fn disk(guid: &str, mbr: u8) -> DiskInfo {
        DiskInfo {
            number: 7,
            size: 1 << 30,
            sector_size: 512,
            style: if mbr == 0 { Style::Gpt } else { Style::Mbr },
            vendor: String::new(),
            model: String::new(),
            serial: String::new(),
            bus_type: 0,
            removable: false,
            partitions: vec![Partition { number: 1, offset: 1 << 20, len: 1 << 20, type_guid: guid.into(), mbr_type: mbr, name: String::new() }],
        }
    }

    #[test]
    fn dynamic_disks_and_pools_are_refused() {
        assert!(unsupported_layout(&disk("AF9B60A0-1431-4F62-BC68-3311714A69AD", 0)).unwrap().contains("dynamic"));
        assert!(unsupported_layout(&disk("E75CAF8F-F680-4CEE-AFA3-B001E56EFC2D", 0)).unwrap().contains("Storage Spaces"));
        assert!(unsupported_layout(&disk("", 0x42)).is_some());
        assert!(unsupported_layout(&disk("EBD0A0A2-B9E5-4433-87C0-68B6B72699C7", 0)).is_none());
        assert!(unsupported_layout(&disk("", 7)).is_none());
    }

    struct Flaky(Vec<u64>);
    impl BlockSource for Flaky {
        fn size(&self) -> u64 {
            1 << 20
        }
        fn read_at(&mut self, at: u64, _: &mut [u8]) -> io::Result<()> {
            if self.0.contains(&at) { Err(io::Error::from_raw_os_error(23)) } else { Ok(()) }
        }
    }

    #[test]
    fn a_vanished_source_is_told_apart_from_a_bad_sector() {
        let (mid, last) = (127 * 4096, 255 * 4096);
        assert!(all_fail(&mut Flaky(vec![0, mid, last])));
        assert!(!all_fail(&mut Flaky(vec![0, mid])));
        assert!(!all_fail(&mut Flaky(vec![])));
    }

    #[test]
    fn frozen_tables_replace_the_disk_there() {
        let (mut ranges, mut backends) = (Vec::new(), vec![Backend::Mem(vec![(0, vec![1u8; 1000])])]);
        frozen_ranges(100, 500, vec![(50, vec![2u8; 20]), (200, vec![3u8; 10])], &mut ranges, &mut backends);
        ranges.insert(0, Range { start: 0, len: 100, backend: 0, base: 0 });
        let mut s = CompositeSource { size: 600, ranges, backends };
        let mut b = vec![0u8; 600];
        s.read_at(0, &mut b).unwrap();
        for (i, v) in b.iter().enumerate() {
            assert_eq!(*v, match i { 150..=169 => 2, 300..=309 => 3, _ => 1 }, "{i}");
        }
    }
}

// ---------------------------------------------------------------- metadata

pub(crate) fn jstr(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// Image metadata. Schema 1 fields plus (2026-12-13, additive): `boot_mode` ("UEFI"/"BIOS"),
/// `windows` (installations found: partition, product, version, build, edition, computer).
pub fn meta_json(disk: &DiskInfo, plan: &Plan, tool: &str, unix_time: u64, boot_mode: Option<&str>) -> String {
    let mut s = String::from("{\"schema\":1");
    s += &format!(",\"tool\":{}", jstr(tool));
    s += &format!(",\"created_unix\":{unix_time}");
    if let Some(b) = boot_mode {
        s += &format!(",\"boot_mode\":{}", jstr(b));
    }
    s += ",\"windows\":[";
    for (i, (part, w)) in plan.windows.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s += &format!(
            "{{\"partition\":{part},\"product\":{},\"version\":{},\"build\":{},\"edition\":{},\"computer\":{}}}",
            jstr(&w.product),
            jstr(&w.version),
            jstr(&w.build),
            jstr(&w.edition),
            jstr(&w.computer)
        );
    }
    s.push(']');
    s += &format!(
        ",\"source_disk\":{{\"model\":{},\"vendor\":{},\"serial\":{},\"bus\":{},\"size\":{},\"sector_size\":{},\"style\":{}}}",
        jstr(&disk.model),
        jstr(&disk.vendor),
        jstr(&disk.serial),
        jstr(disk.bus_name()),
        disk.size,
        disk.sector_size,
        jstr(&format!("{:?}", disk.style))
    );
    s += ",\"partitions\":[";
    for (i, n) in plan.notes.iter().enumerate() {
        let p = &disk.partitions[i];
        if i > 0 {
            s.push(',');
        }
        s += &format!(
            "{{\"number\":{},\"offset\":{},\"len\":{},\"fs\":{},\"type_guid\":{},\"mbr_type\":{},\"name\":{},\"snapshotted\":{},\"stored_bytes\":{},\"excluded_bytes\":{}}}",
            n.number,
            n.offset,
            n.len,
            jstr(&n.fs),
            jstr(&p.type_guid),
            p.mbr_type,
            jstr(&p.name),
            n.snapshotted,
            n.stored_bytes,
            n.excluded_bytes
        );
    }
    s += "],\"warnings\":[";
    for (i, w) in plan.warnings.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s += &jstr(w);
    }
    s += "]}";
    s
}
