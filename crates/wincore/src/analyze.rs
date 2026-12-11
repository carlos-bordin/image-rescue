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
}

impl Default for PlanOptions {
    fn default() -> Self {
        PlanOptions {
            snapshot: true,
            gap_data_max: 16 << 20,
            hiber_zero_bytes: 64 << 10,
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
    /// Keep alive until the image is written; dropping deletes the snapshots.
    pub snapshot: Option<SnapshotSet>,
}

// ---------------------------------------------------------------- composite source

struct Range {
    start: u64,
    len: u64,
    backend: usize,
    base: u64, // backend offset = disk offset - base
}

pub struct CompositeSource {
    size: u64,
    ranges: Vec<Range>,
    backends: Vec<RawDisk>,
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
                io::Error::new(
                    e.kind(),
                    format!("read of {n} bytes at disk offset {at} (backend {b}, local {}): {e}", at - base),
                )
            })?;
            at += n as u64;
            done += n;
        }
        Ok(())
    }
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

pub fn plan_disk(disk: &DiskInfo, opts: &PlanOptions) -> io::Result<Plan> {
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
        if name == "BitLocker" {
            // The snapshot gives plaintext, the raw disk ciphertext: a mixed image would verify but be wrong.
            return Err(io::Error::other(format!(
                "partition {} is BitLocker-encrypted; decrypt it (manage-bde -off) before imaging",
                p.number
            )));
        }
        fs.push(name);
    }

    // Map partitions to volumes and snapshot the NTFS ones.
    let volumes: Vec<_> = list_volumes().into_iter().filter(|v| v.disk == disk.number).collect();
    let vol_of = |p: &crate::disk::Partition| volumes.iter().find(|v| v.offset == p.offset && v.len == p.len);
    let mut snap_devices: Vec<Option<String>> = vec![None; disk.partitions.len()];
    let mut snapshot: Option<SnapshotSet> = None;
    if opts.snapshot {
        let wanted: Vec<String> = disk
            .partitions
            .iter()
            .zip(&fs)
            .filter(|(_, f)| **f == "NTFS")
            .filter_map(|(p, _)| vol_of(p).map(|v| v.guid_path.clone()))
            .collect();
        if !wanted.is_empty() {
            let (set, skipped) = SnapshotSet::create(&wanted)?;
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
    let mut backends: Vec<RawDisk> = vec![physical];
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
        if fs[i] == "NTFS" {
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
                    if snap {
                        // The volume device ends at total_sectors; the NTFS backup boot sector
                        // beyond it is not readable through the snapshot, so it comes from the disk.
                        let vol_bytes = (vol_bytes / sector as u64 * sector as u64).min(p.len);
                        let rd = RawDisk::open_path(&vol_path, vol_bytes, sector)?;
                        backends.push(rd);
                        ranges.push(Range {
                            start: p.offset,
                            len: vol_bytes,
                            backend: backends.len() - 1,
                            base: p.offset,
                        });
                        if vol_bytes < p.len {
                            ranges.push(Range {
                                start: p.offset + vol_bytes,
                                len: p.len - vol_bytes,
                                backend: 0,
                                base: 0,
                            });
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
        snapshot,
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
    coalesce(&mut v);
    // The snapshot device is only readable up to the last whole cluster (verified on a real volume).
    Ok((v, excluded, cluster_area))
}

// ---------------------------------------------------------------- metadata

fn jstr(s: &str) -> String {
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

pub fn meta_json(disk: &DiskInfo, plan: &Plan, tool: &str, unix_time: u64) -> String {
    let mut s = String::from("{\"schema\":1");
    s += &format!(",\"tool\":{}", jstr(tool));
    s += &format!(",\"created_unix\":{unix_time}");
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
