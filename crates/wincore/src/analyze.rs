//! Turns a physical disk into (a) an extent plan and (b) a composite source that reads
//! volumes from a VSS snapshot (where Windows can take one) and everything else raw.

use crate::disk::{DiskInfo, Partition, RawDisk, Style};
use crate::handle::{self, GENERIC_READ};
use crate::ntfs;
use crate::jobs::JobUi;
use crate::vss::SnapshotSet;
use crate::volume::list_volumes;
use imgcore::{BlockSource, Extent, ExtentKind};
use std::io;

#[derive(Clone, Debug)]
pub struct PlanOptions {
    /// Read volumes from a VSS snapshot (recommended on a running system).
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
            gap_data_max: GAP_DATA_MAX,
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
    /// "application": the running programs prepared their files; "crash": the snapshot was taken
    /// without them, files are as after a power cut; "live": (some of) the disk was read without a
    /// snapshot while Windows ran; "offline": read in the rescue environment.
    pub consistency: &'static str,
    /// Snapshots that did not work at first (for the log).
    pub snapshot_steps: Vec<String>,
    /// Programs that did not prepare their files although they were asked.
    pub writers_failed: Vec<String>,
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

#[derive(Clone)]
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
    Mem(std::sync::Arc<Vec<(u64, Vec<u8>)>>),
}

impl Backend {
    fn twin(&self) -> io::Result<Backend> {
        Ok(match self {
            Backend::Disk(d) => Backend::Disk(d.twin()?),
            Backend::Snapshot(d) => Backend::Snapshot(d.twin()?),
            Backend::Mem(p) => Backend::Mem(p.clone()),
        })
    }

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

/// Tests only: disk ranges (start, end) that cannot be read while a disk is copied.
#[doc(hidden)]
pub static TEST_BAD: std::sync::Mutex<Vec<(u64, u64)>> = std::sync::Mutex::new(Vec::new());
#[doc(hidden)]
pub static TEST_BAD_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(crate) fn test_bad(at: u64, n: usize) -> io::Result<()> {
    if TEST_BAD_ON.load(std::sync::atomic::Ordering::Relaxed) && TEST_BAD.lock().unwrap().iter().any(|r| r.0 < at + n as u64 && r.1 > at) {
        std::thread::sleep(std::time::Duration::from_millis(5));
        return Err(io::Error::from_raw_os_error(23));
    }
    Ok(())
}

pub struct CompositeSource {
    size: u64,
    ranges: Vec<Range>,
    backends: Vec<Backend>,
    /// Reads under way at once.
    reads: usize,
}

impl CompositeSource {
    /// A placeholder with no backends (used after the real source has been moved out).
    pub fn empty() -> CompositeSource {
        CompositeSource { size: 0, ranges: Vec::new(), backends: Vec::new(), reads: 1 }
    }

    /// Reads under way at once (`cimg read-speed` compares them); normally `disk::reads_at_once`.
    pub fn set_reads(&mut self, n: usize) {
        self.reads = n;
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
            self.backends[b].read_at(at - base, &mut buf[done..done + n]).and_then(|_| test_bad(at, n)).map_err(|e| {
                let text = format!("read of {n} bytes at disk offset {at} (backend {b}, local {}): {e}", at - base);
                // The error code is lost in the text; "bad sector" must stay recognizable.
                // A vanished disk or snapshot is not a bad sector: nothing after it can be read.
                // These codes are always about one place; asking would make a failing disk seek.
                let place = matches!(e.raw_os_error(), Some(23 | 27 | 483));
                if let Some(why) = if place { None } else { self.backends[b].gone() } {
                    io::Error::new(e.kind(), imgcore::SourceGone(format!("{why} ({text})")))
                } else if matches!(e.raw_os_error(), Some(21 | 55 | 433 | 1167)) {
                    // It dropped out and is back already: the read is repeated.
                    io::Error::new(e.kind(), imgcore::SourceGone(text))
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

    fn readers(&self) -> Vec<Box<dyn BlockSource>> {
        // Each one has buffers of its own: not when memory is short (Windows PE has no page file).
        if self.reads < 2 || imgcore::mem::available().is_some_and(|f| f < 1 << 30) {
            return Vec::new();
        }
        let one = |_| -> io::Result<Box<dyn BlockSource>> {
            let backends = self.backends.iter().map(Backend::twin).collect::<io::Result<_>>()?;
            Ok(Box::new(CompositeSource { size: self.size, ranges: self.ranges.clone(), backends, reads: 1 }))
        };
        // When one cannot be opened, this one reads alone.
        (0..self.reads).map(one).collect::<io::Result<_>>().unwrap_or_default()
    }

    /// The disk was connected again. A deleted snapshot never comes back: files read from a new
    /// one would not fit those already copied.
    fn reopen(&mut self) -> io::Result<()> {
        // The disk itself comes first in the list.
        for b in &mut self.backends {
            match b {
                Backend::Disk(d) => {
                    d.reopen()?;
                    if all_fail(d) {
                        return Err(io::ErrorKind::NotConnected.into());
                    }
                }
                Backend::Snapshot(d) => {
                    if d.reopen().is_err() || all_fail(d) {
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            "Windows deleted the snapshot, so the copy cannot go on. Snapshots are deleted when the disk is disconnected or when their storage space runs out: free some space on that drive, close programs that write a lot, and try again. If the disk is failing, use the rescue stick: it needs no snapshot",
                        ));
                    }
                }
                Backend::Mem(_) => {}
            }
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
    Ok(Backend::Mem(patches.into()))
}

// ---------------------------------------------------------------- extent list helpers

/// Replaces the region `[off, off+len)` of the sorted extent list with `new` (which must cover it).
fn splice(v: &mut Vec<Extent>, off: u64, len: u64, new: Vec<Extent>) {
    let end = off + len;
    let i = v.partition_point(|e| e.end() <= off);
    let j = v.partition_point(|e| e.offset < end).max(i);
    // What stays of the first and the last one it touches.
    let head = v[i..j].first().filter(|e| e.offset < off).map(|e| Extent::new(e.offset, off - e.offset, e.kind));
    let tail = v[i..j].last().filter(|e| e.end() > end).map(|e| Extent::new(end, e.end() - end, e.kind));
    v.splice(i..j, head.into_iter().chain(new).chain(tail));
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

/// `paint` for many places at once (not overlapping), in one pass.
fn paint_all(v: &mut Vec<Extent>, mut paints: Vec<Extent>) {
    paints.sort_unstable_by_key(|p| p.offset);
    let mut out = Vec::with_capacity(v.len() + 2 * paints.len());
    let mut paints = paints.into_iter().filter(|p| p.len > 0).peekable();
    for e in v.drain(..) {
        let mut at = e.offset;
        while let Some(p) = paints.next_if(|p| p.end() <= e.end()) {
            if p.end() <= at {
                continue;
            }
            if p.offset > at {
                out.push(Extent::new(at, p.offset - at, e.kind));
                at = p.offset;
            }
            out.push(Extent::new(at, p.end() - at, p.kind));
            at = p.end();
        }
        // One that goes on in the next extent.
        if let Some(p) = paints.peek().filter(|p| p.offset < e.end()) {
            if p.offset > at {
                out.push(Extent::new(at, p.offset - at, e.kind));
                at = p.offset;
            }
            if at < e.end() {
                out.push(Extent::new(at, e.end() - at, p.kind));
                at = e.end();
            }
        }
        if at < e.end() {
            out.push(Extent::new(at, e.end() - at, e.kind));
        }
    }
    *v = out;
}

// ---------------------------------------------------------------- planning

/// Bigger gaps than this between partitions are not stored whole.
const GAP_DATA_MAX: u64 = 16 << 20;

/// What the partition tables on an MBR disk itself say.
#[derive(Default)]
struct MbrTables {
    /// Where the tables of the logical partitions are: a chain of single sectors.
    chain: Vec<u64>,
    /// Start and end of every area with an entry, also those without a type.
    areas: Vec<(u64, u64)>,
    /// The chain leads out of the disk, in a circle or to a sector that is no table.
    broken: bool,
}

fn mbr_tables(size: u64, sector: u64, read: &mut dyn FnMut(u64, &mut [u8]) -> io::Result<()>) -> io::Result<MbrTables> {
    let mut t = MbrTables::default();
    let mut b = vec![0u8; sector as usize];
    // The entries in use of the table at `at`: type, first sector, sectors.
    let mut entries = |at: u64| -> io::Result<Option<Vec<(u8, u64, u64)>>> {
        read(at, &mut b)?;
        let le = |e: &[u8]| u32::from_le_bytes([e[0], e[1], e[2], e[3]]) as u64;
        let used = b[446..510].as_chunks::<16>().0.iter().map(|e| (e[4], le(&e[8..12]), le(&e[12..16]))).filter(|e| e.2 > 0);
        Ok((b[510..512] == [0x55, 0xAA]).then(|| used.collect()))
    };
    let mut starts = Vec::new();
    for (kind, first, n) in entries(0)?.unwrap_or_default() {
        match kind {
            // The entry that protects a GPT.
            0xEE => {}
            // Windows does not look into 0x85: it is an area like any other.
            0x05 | 0x0F => starts.push(first * sector),
            _ => t.areas.push((first * sector, (first + n) * sector)),
        }
    }
    for start in starts {
        let mut at = start;
        loop {
            if at == 0 || at + sector > size || t.chain.contains(&at) || t.chain.len() >= 256 {
                t.broken = true;
                break;
            }
            let Some(found) = entries(at)? else {
                t.broken = true;
                break;
            };
            t.chain.push(at);
            let mut next = None;
            for (kind, first, n) in found {
                if matches!(kind, 0x05 | 0x0F | 0x85) {
                    // Later links count from the start of the extended partition.
                    next = next.or(Some(start + first * sector));
                } else {
                    t.areas.push((at + first * sector, at + (first + n) * sector));
                }
            }
            match next {
                Some(n) => at = n,
                None => break,
            }
        }
    }
    Ok(t)
}

/// Which partitions share space with another one.
fn overlapping(parts: &[Partition]) -> Vec<bool> {
    let hit = |a: &Partition, b: &Partition| a.offset < b.offset.saturating_add(b.len) && b.offset < a.offset.saturating_add(a.len);
    (0..parts.len()).map(|i| (0..parts.len()).any(|j| i != j && hit(&parts[i], &parts[j]))).collect()
}

/// Why the partition list from Windows does not show everything the disk may hold; None = it does.
/// Linux live sticks have partitions inside each other, or an entry without a type for their files.
fn list_doubt(disk: &DiskInfo, t: &MbrTables) -> Option<&'static str> {
    if disk.partitions.is_empty() {
        return None; // stored whole already, or an empty GPT
    }
    if overlapping(&disk.partitions).contains(&true) {
        return Some("partitions of this disk overlap");
    }
    let within = |a: u64, b: u64| disk.partitions.iter().any(|p| p.offset <= a && b <= p.offset.saturating_add(p.len));
    // A file system without a partition table: sector 0 is its boot sector.
    if within(0, disk.size.saturating_sub(GAP_DATA_MAX)) {
        return None;
    }
    if t.broken {
        return Some("the list of logical partitions on this disk is damaged");
    }
    t.areas.iter().any(|&(a, b)| a < disk.size && !within(a, b.min(disk.size))).then_some("the partition table names an area that Windows does not show")
}

/// `list_doubt` of a disk, read from it.
pub(crate) fn table_doubt(disk: &DiskInfo) -> io::Result<Option<&'static str>> {
    let mut d = crate::disk::open_tables(disk)?;
    Ok(list_doubt(disk, &mbr_tables(disk.size, disk.sector_size as u64, &mut |o, b| d.read_at(o, b))?))
}

/// Everything is Data, except the inside of big gaps between partitions. `tables`: sectors in gaps
/// that must be kept; None = it is not known what is where.
fn outline(disk: &DiskInfo, gap_max: u64, tables: Option<&[u64]>) -> Vec<Extent> {
    let mut v = vec![Extent::new(0, disk.size, ExtentKind::Data)];
    // A GPT without entries is really empty; anything else may hold data Windows does not know.
    let unknown = disk.partitions.is_empty() && disk.style != Style::Gpt;
    let Some(tables) = tables.filter(|_| !unknown) else { return v };
    // `a`: end of everything so far; one partition can lie inside another.
    let mut a = 0u64;
    for (start, end) in disk.partitions.iter().map(|p| (p.offset, p.offset + p.len)).chain([(disk.size, disk.size)]) {
        if start > a && start - a > gap_max {
            paint(&mut v, a + (1 << 20), start - a - (2 << 20), ExtentKind::Unallocated);
        }
        a = a.max(end);
    }
    for &at in tables {
        paint(&mut v, at, disk.sector_size as u64, ExtentKind::Data);
    }
    v
}

/// Partition types that Windows and firmware use for FAT. Others are stored whole: an old FAT boot
/// sector can survive under something else (Linux RAID).
fn fat_type(p: &Partition) -> bool {
    match p.type_guid.to_ascii_uppercase().as_str() {
        "" => matches!(p.mbr_type, 0x01 | 0x04 | 0x06 | 0x07 | 0x0B | 0x0C | 0x0E | 0x11 | 0x14 | 0x16 | 0x17 | 0x1B | 0x1C | 0x1E | 0x27 | 0xEF),
        g => ["EBD0A0A2-B9E5-4433-87C0-68B6B72699C7", "C12A7328-F81F-11D2-BA4B-00A0C93EC93B", "DE94BBA4-06D1-4D40-A16A-BFD50179D6AC"].contains(&g),
    }
}

pub(crate) fn detect_fs(boot: &[u8]) -> &'static str {
    if boot.len() >= 90 {
        if &boot[3..11] == b"NTFS    " {
            return "NTFS";
        }
        if &boot[3..11] == b"-FVE-FS-" {
            return "BitLocker";
        }
        // BitLocker To Go: looks like FAT32 to old systems.
        const TO_GO: [u8; 16] = [0x3B, 0xD6, 0x67, 0x49, 0x29, 0x2E, 0xD8, 0x4A, 0x83, 0x99, 0xF6, 0xA3, 0x39, 0xE3, 0xD0, 0x01];
        if boot.get(424..440) == Some(&TO_GO[..]) {
            return "BitLocker";
        }
        if &boot[3..11] == b"EXFAT   " {
            return "exFAT";
        }
        if &boot[3..11] == b"ReFS\0\0\0\0" {
            return "ReFS";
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
        backends.push(Backend::Mem(vec![(0, bytes)].into()));
        ranges.push(Range { start: start + off, len: n, backend: backends.len() - 1, base: start + off });
        at = off + n;
    }
    if len > at {
        ranges.push(Range { start: start + at, len: len - at, backend: 0, base: 0 });
    }
}

/// Opens the snapshot of a whole partition; returns how far it can be read. Windows can leave out
/// what lies behind the file system, which then comes from the disk.
fn open_snapshot(path: &str, len: u64, sector: u32) -> io::Result<(RawDisk, u64)> {
    let mut d = RawDisk::open_path(path, len, sector)?;
    let n = snapshot_end(&mut d, sector as u64)?;
    Ok((d, n))
}

/// Length of the file system by its boot sector (NTFS: the whole clusters).
fn fs_len(b: &[u8]) -> Option<u64> {
    let u16_ = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]) as u64;
    let u32_ = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) as u64;
    let u64_ = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
    match detect_fs(b) {
        "NTFS" => {
            // Sectors per cluster; above 0x80 it is a negative power of two.
            let spc = if b[13] > 0x80 { 1u64.checked_shl(256 - b[13] as u32)? } else { b[13] as u64 };
            (u64_(0x28) / spc.max(1)).checked_mul(spc)?.checked_mul(u16_(11))
        }
        "exFAT" => u64_(72).checked_shl(b[108] as u32),
        "ReFS" => u64_(0x18).checked_mul(u32_(0x20)),
        "FAT32" | "FAT" => Some(if u16_(19) != 0 { u16_(19) } else { u32_(32) } * u16_(11)),
        _ => None,
    }
}

fn snapshot_end(d: &mut dyn BlockSource, sector: u64) -> io::Result<u64> {
    let size = d.size() / sector * sector;
    let mut boot = vec![0u8; sector as usize];
    d.read_at(0, &mut boot)?;
    let mut b = vec![0u8; sector as usize];
    if d.read_at(size - sector, &mut b).is_ok() {
        return Ok(size);
    }
    match fs_len(&boot).filter(|&n| n >= sector && n < size && n % sector == 0) {
        Some(n) if d.read_at(n - sector, &mut b).is_ok() => Ok(n),
        _ => Err(io::Error::other("its end cannot be read")),
    }
}

/// Says that a volume in use is read without a snapshot (jobs::spoils_files looks for "may be damaged").
fn live_warning(warnings: &mut Vec<String>, part: u32, fs: &str, why: &str) {
    warnings.push(format!("partition {part} ({fs}) is read without a snapshot ({why}): files that change during the copy may be damaged in it. Close the programs that use it"));
}

fn exposed_already(warnings: &[String], part: u32) -> bool {
    let start = format!("partition {part} (");
    warnings.iter().any(|w| w.starts_with(&start) && w.contains("may be damaged"))
}

pub fn plan_disk(disk: &DiskInfo, opts: &PlanOptions, ui: &dyn JobUi) -> io::Result<Plan> {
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
    let mut boot_tables = crate::disk::open_tables(disk)?;
    let mut no_boot = Vec::new();
    for p in &disk.partitions {
        let mut b = vec![0u8; 512.max(sector as usize)];
        let n = b.len().min(p.len as usize);
        let name = match boot_tables.read_at(p.offset, &mut b[..n]) {
            Ok(()) => detect_fs(&b),
            Err(_) => "unknown",
        };
        no_boot.push(name != "unknown" && physical.read_at(p.offset, &mut b[..n]).and_then(|_| test_bad(p.offset, n)).is_err());
        fs.push(name);
    }
    let table_lost = disk.partitions.is_empty() && {
        let mut b = vec![0u8; sector as usize];
        boot_tables.read_at(0, &mut b).is_err()
    };
    if table_lost {
        warnings.push("the partition table cannot be read, so it is not known what is where: the whole disk is copied".into());
    }

    // Map partitions to volumes and snapshot them.
    let volumes: Vec<_> = list_volumes().into_iter().filter(|v| v.disk == disk.number).collect();
    let vol_of = |p: &crate::disk::Partition| volumes.iter().find(|v| v.offset == p.offset && v.len == p.len);
    // Windows may not have opened a volume whose boot sector is bad: then it is copied whole.
    for (i, p) in disk.partitions.iter().enumerate() {
        let open = |v: &crate::volume::Volume| handle::open(v.guid_path.trim_end_matches('\\'), GENERIC_READ, 0).and_then(|h| ntfs::volume_data(&h)).is_ok();
        if no_boot[i] && !(fs[i] == "NTFS" && vol_of(p).is_some_and(open)) {
            warnings.push(format!("partition {} ({}): its boot sector cannot be read; stored whole", p.number, fs[i]));
            fs[i] = "unknown";
        }
    }
    // A BitLocker volume must be unlocked: then its volume device shows plain NTFS.
    let unseen = !disk.partitions.is_empty() && crate::disk::query_disk(disk.number).is_ok_and(|d| d.partitions.is_empty());
    for (p, f) in disk.partitions.iter().zip(&mut fs) {
        if *f != "BitLocker" {
            continue;
        }
        if unseen {
            warnings.push(format!("partition {} is BitLocker-encrypted, and Windows cannot open it because the start of the disk cannot be read: it is copied encrypted, as it is. Keep its recovery key", p.number));
            *f = "unknown";
            continue;
        }
        let seen = vol_of(p).and_then(|v| {
            let path = v.guid_path.trim_end_matches('\\');
            let mut b = vec![0u8; sector as usize];
            RawDisk::open_path(path, sector as u64, sector).and_then(|mut d| d.read_at(0, &mut b)).ok().map(|_| detect_fs(&b))
        });
        if let Some(inner @ ("ReFS" | "exFAT" | "FAT32" | "FAT")) = seen {
            return Err(io::Error::other(format!(
                "partition {} is an unlocked BitLocker drive with {inner} on it. Only NTFS can be copied from BitLocker drives: turn BitLocker off for it first",
                p.number
            )));
        }
        let unlocked = seen == Some("NTFS");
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
    let mut consistency = if crate::pe::is_winpe() { "offline" } else { "live" };
    let mut snapshot_steps = Vec::new();
    let mut writers_failed = Vec::new();
    // A volume that needs a snapshot has none.
    let mut exposed = false;
    // What two partitions share would be thinned out by the rules of one of them.
    let odd = overlapping(&disk.partitions);
    for (i, p) in disk.partitions.iter().enumerate().filter(|(i, _)| odd[*i]) {
        if matches!(fs[i], "NTFS" | "ReFS" | "BitLocker") && vol_of(p).is_some() {
            live_warning(&mut warnings, p.number, fs[i], "it overlaps another partition");
            exposed = true;
        }
        fs[i] = "unknown";
    }
    if opts.snapshot {
        let volumes_with = |kinds: &[&str]| -> Vec<String> {
            let of_kind = disk.partitions.iter().zip(&fs).filter(|(_, f)| kinds.contains(*f));
            of_kind.filter_map(|(p, _)| vol_of(p).map(|v| v.guid_path.clone())).collect()
        };
        // These were always read live where Windows cannot snapshot them.
        let may = volumes_with(&["FAT32", "FAT", "exFAT", "ReFS"]);
        let got = crate::vss::take_snapshots(&volumes_with(&["NTFS", "BitLocker"]), &may, ui)?;
        for (i, p) in disk.partitions.iter().enumerate() {
            if vol_of(p).is_some_and(|v| got.skipped.contains(&v.guid_path)) {
                if fs[i].starts_with("FAT") || fs[i] == "exFAT" {
                    warnings.push(format!("partition {} ({}): Windows cannot take a snapshot of it here; it is read live", p.number, fs[i]));
                } else {
                    live_warning(&mut warnings, p.number, fs[i], "Windows cannot take one of it");
                    exposed = true;
                }
            }
        }
        snapshot_steps = got.steps;
        if let Some(set) = got.set {
            consistency = if got.crash.is_some() { "crash" } else { "application" };
            if let Some(why) = got.crash {
                warnings.push(format!(
                    "this copy is crash-consistent: the snapshot had to be taken without the help of the running programs, so files are as after a power cut. Windows and ordinary files recover from that; databases may not. The reason: {why}"
                ));
            }
            if !set.failed_writers.is_empty() {
                warnings.push(format!(
                    "some programs did not prepare their files for the snapshot; their data is as it would be after a power cut: {}",
                    set.failed_writers.join("; ")
                ));
            }
            writers_failed = set.failed_writers.clone();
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
    let on_disk = if table_lost { Ok(MbrTables::default()) } else { mbr_tables(disk.size, sector as u64, &mut |o, b| boot_tables.read_at(o, b)) };
    let mut kept = None;
    match &on_disk {
        Ok(t) => match list_doubt(disk, t) {
            Some(why) => warnings.push(format!("{why}: the space between the partitions is copied too, so nothing is missing")),
            None if !table_lost => kept = Some(t.chain.as_slice()),
            None => {}
        },
        // A GPT has no logical partitions; its first sector says nothing about the others.
        Err(_) if disk.style == Style::Gpt => kept = Some(&[][..]),
        Err(e) => warnings.push(format!("the list of logical partitions cannot be read ({e}): the space between the partitions is copied too")),
    }
    if disk.partitions.is_empty() && disk.style != Style::Gpt && !table_lost {
        warnings.push("no partitions are known on this disk: the whole disk is copied".into());
    }
    let mut extents = outline(disk, opts.gap_data_max, kept);

    let mut notes = Vec::new();
    let mut tables = Vec::new();
    let mut windows = Vec::new();
    let mut backends: Vec<Backend> = vec![Backend::Disk(physical)];
    let mut ranges: Vec<Range> = Vec::new();
    let mut at = 0u64;
    for (i, p) in disk.partitions.iter().enumerate() {
        let end = p.offset + p.len;
        if odd[i] {
            // Straight from the disk, each place once.
            if end > at {
                ranges.push(Range { start: at, len: end - at, backend: 0, base: 0 });
                at = end;
            }
            notes.push(PartitionNote { number: p.number, offset: p.offset, len: p.len, fs: fs[i].to_string(), snapshotted: false, stored_bytes: p.len, excluded_bytes: 0 });
            continue;
        }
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
                // The disk itself has only ciphertext.
                Err(e) if bitlocker => return Err(io::Error::other(format!("partition {}: its used space cannot be read: {e}", p.number))),
                Err(e) => {
                    warnings.push(format!(
                        "partition {}: NTFS bitmap unavailable ({e}); stored whole",
                        p.number
                    ));
                    let mut end = 0;
                    if snap {
                        let (rd, n) = open_snapshot(&vol_path, p.len, sector).map_err(|e| io::Error::other(format!("partition {}: its snapshot cannot be used: {e}", p.number)))?;
                        end = n;
                        note.snapshotted = true;
                        backends.push(Backend::Snapshot(rd));
                        ranges.push(Range { start: p.offset, len: end, backend: backends.len() - 1, base: p.offset });
                    }
                    if end < p.len {
                        ranges.push(Range { start: p.offset + end, len: p.len - end, backend: 0, base: 0 });
                    }
                }
            }
        } else if matches!(fs[i], "FAT32" | "FAT" | "exFAT" | "ReFS") {
            let mut snap = snap_devices[i].as_ref().and_then(|d| match open_snapshot(d, p.len, sector) {
                Ok(s) => Some(s),
                Err(e) => {
                    live_warning(&mut warnings, p.number, fs[i], &format!("its snapshot cannot be used: {e}"));
                    exposed = true;
                    None
                }
            });
            let map = match (&mut snap, &mut backends[0]) {
                (Some((rd, end)), _) => {
                    let end = *end;
                    imgcore::fatmap::used_extents(p.len, &mut |o, b| {
                        if o + b.len() as u64 > end {
                            return Err(io::Error::other("the tables reach past the end of the snapshot"));
                        }
                        rd.read_at(o, b)
                    })
                }
                (None, Backend::Disk(raw)) => imgcore::fatmap::used_extents(p.len, &mut |o, b| raw.read_at(p.offset + o, b)),
                _ => None,
            };
            // Read live: used to see whether the volume changed meanwhile, and kept as they are now.
            let mut frozen = Vec::new();
            match map {
                Some(Ok(m)) => {
                    note.fs = m.fs.to_string();
                    if m.dirty {
                        warnings.push(format!("partition {}: {} was not closed properly (or is being written); its allocation table is used as it is", p.number, m.fs));
                    }
                    if snap.is_none() {
                        tables.extend(m.frozen.iter().map(|(o, b)| (p.number, p.offset + o, b.len(), imgcore::mrimg::md5(b))));
                        frozen = m.frozen;
                    }
                    if opts.fat_used && fat_type(p) {
                        note.stored_bytes = m.extents.iter().filter(|e| e.kind == ExtentKind::Data).map(|e| e.len).sum();
                        splice(&mut extents, p.offset, p.len, m.extents.iter().map(|e| Extent::new(p.offset + e.offset, e.len, e.kind)).collect());
                    }
                }
                other => {
                    if let (Some(Err(e)), true) = (&other, opts.fat_used) {
                        warnings.push(format!("partition {}: {} tables not used ({e}); stored whole", p.number, fs[i]));
                    }
                    // Without the tables nothing shows whether it changes while it is read.
                    if matches!(other, Some(Err(_))) && snap.is_none() && opts.snapshot && vol_of(p).is_some() && !exposed_already(&warnings, p.number) {
                        live_warning(&mut warnings, p.number, fs[i], "Windows cannot take one of it");
                        exposed = true;
                    }
                }
            }
            match snap {
                Some((rd, end)) => {
                    note.snapshotted = true;
                    backends.push(Backend::Snapshot(rd));
                    ranges.push(Range { start: p.offset, len: end, backend: backends.len() - 1, base: p.offset });
                    if end < p.len {
                        ranges.push(Range { start: p.offset + end, len: p.len - end, backend: 0, base: 0 });
                    }
                }
                None => frozen_ranges(p.offset, p.len, frozen, &mut ranges, &mut backends),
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
        source: CompositeSource { size: disk.size, ranges, backends, reads: crate::disk::reads_at_once(disk) },
        notes,
        warnings,
        windows,
        snapshot,
        consistency: if exposed { "live" } else { consistency },
        snapshot_steps,
        writers_failed,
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
    let mut paints: Vec<Extent> = Vec::new();
    for (name, is_hiber) in [("pagefile.sys", false), ("swapfile.sys", false), ("hiberfil.sys", true)] {
        let file = format!("{path}\\{name}");
        let Ok(fr) = ntfs::file_extents(&file) else { continue };
        for (i, (lcn, n)) in fr.iter().enumerate() {
            let (s, l) = (lcn * bpc, n * bpc);
            let head = if is_hiber && i == 0 { opts.hiber_zero_bytes.min(l) } else { 0 };
            paints.push(Extent::new(s, head, ExtentKind::Zero));
            paints.push(Extent::new(s + head, l - head, ExtentKind::Unallocated));
            excluded += l - head;
        }
    }
    // Clusters chkdsk marked as bad: NTFS counts them as used, but nothing is stored there and
    // reading them would fail.
    if let Ok(bad) = ntfs::file_extents(&format!("{path}\\$BadClus:$Bad")) {
        for (lcn, n) in bad {
            paints.push(Extent::new(lcn * bpc, n * bpc, ExtentKind::Unallocated));
        }
    }
    // VSS shadow-copy storage ("diff area") files, `System Volume Information\{guid}{3808876b-...}`:
    // the snapshot taken for this backup allocates them on the volume itself (15 GiB on a 300 GB
    // test volume holding 400 MiB of files), and older restore points live there too. Their
    // content is useless on another disk. Like Macrium, leave them out; their first MiB is
    // stored as zeros so a restored volume has an invalid store that VSS discards instead of
    // reading leftover bytes.
    const DIFF_AREA: &str = "{3808876b-c176-4e48-b7ae-04046e6cc752}";
    let svi = format!("{path}\\System Volume Information");
    if let Ok(names) = ntfs::list_dir(&svi) {
        // Store files are `{guid}{3808876b-...}`; the bare `{3808876b-...}` catalog is kept.
        for name in names.iter().filter(|n| n.len() > DIFF_AREA.len() && n.to_ascii_lowercase().ends_with(DIFF_AREA)) {
            let Ok(fr) = ntfs::file_extents(&format!("{svi}\\{name}")) else { continue };
            let mut head = 1u64 << 20;
            for (lcn, n) in &fr {
                let (s, l) = (lcn * bpc, n * bpc);
                let z = head.min(l);
                paints.push(Extent::new(s, z, ExtentKind::Zero));
                if l > z {
                    paints.push(Extent::new(s + z, l - z, ExtentKind::Unallocated));
                    excluded += l - z;
                }
                head -= z;
            }
        }
    }
    paint_all(&mut v, paints);
    coalesce(&mut v);
    // The snapshot device is only readable up to the last whole cluster (verified on a real volume).
    Ok((v, excluded, cluster_area))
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
/// 2026-12-22, additive: `consistency` ("application", "crash", "live" or "offline", see `Plan`) and
/// `writers_failed` (names, with the reason).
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
    let failed: Vec<String> = plan.writers_failed.iter().map(|w| jstr(w)).collect();
    s += &format!(",\"consistency\":{},\"writers_failed\":[{}]", jstr(plan.consistency), failed.join(","));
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

#[cfg(test)]
mod tests {
    use super::*;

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
            table_error: None,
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

    #[test]
    fn nothing_unknown_is_left_out() {
        const M: u64 = 1 << 20;
        let data = |v: &[Extent]| v.iter().filter(|e| e.kind == ExtentKind::Data).map(|e| e.len).sum::<u64>();
        let mut d = disk("", 7);
        assert_eq!(data(&outline(&d, 16 * M, None)), 1 << 30, "unreadable table");
        d.partitions.push(Partition { offset: 600 * M, number: 2, ..d.partitions[0].clone() });
        let v = outline(&d, 16 * M, Some(&[100 * M]));
        assert!(v.contains(&Extent::new(100 * M, 512, ExtentKind::Data)), "{v:?}");
        assert!(data(&v) < 8 * M);
        d.partitions.clear();
        d.style = Style::Raw;
        assert_eq!(outline(&d, 16 * M, Some(&[])), vec![Extent::new(0, 1 << 30, ExtentKind::Data)]);
        d.style = Style::Gpt;
        assert_eq!(data(&outline(&d, 16 * M, Some(&[]))), 2 * M);
    }

    /// (sector of the table, slot, type, first sector, sectors)
    fn tables(sectors: u64, entries: &[(usize, usize, u8, u32, u32)]) -> MbrTables {
        let mut b = vec![0u8; 4000 * 512];
        for &(sector, slot, kind, start, n) in entries {
            let t = &mut b[sector * 512..][..512];
            t[510..].copy_from_slice(&[0x55, 0xAA]);
            t[446 + slot * 16 + 4] = kind;
            t[446 + slot * 16 + 8..][..4].copy_from_slice(&start.to_le_bytes());
            t[446 + slot * 16 + 12..][..4].copy_from_slice(&n.to_le_bytes());
        }
        mbr_tables(sectors * 512, 512, &mut |o, x| {
            x.copy_from_slice(&b[o as usize..][..x.len()]);
            Ok(())
        })
        .unwrap()
    }

    #[test]
    fn chain_of_logical_partition_tables() {
        let t = tables(4000, &[(0, 1, 0x0F, 100, 3900), (100, 0, 7, 63, 1000), (100, 1, 5, 2000, 1900), (2100, 0, 7, 63, 1000)]);
        assert_eq!(t.chain, vec![100 * 512, 2100 * 512]);
        assert_eq!(t.areas, vec![(163 * 512, 1163 * 512), (2163 * 512, 3163 * 512)]);
        assert!(!t.broken);
        assert!(tables(4000, &[(0, 0, 5, 100, 50), (100, 1, 5, 0, 50)]).broken, "a circle");
        assert!(tables(4000, &[(0, 0, 5, 100, 50), (100, 1, 5, 5000, 50)]).broken, "outside the disk");
        assert!(tables(4000, &[(0, 0, 5, 100, 50)]).broken, "no table there");
    }

    /// A disk of 1 GiB with these partitions (type, first MiB, MiB), as Windows lists them.
    fn listed(parts: &[(u8, u64, u64)]) -> DiskInfo {
        let mut d = disk("", 7);
        d.partitions = parts.iter().zip(1..).map(|(&(t, a, n), i)| Partition { number: i, offset: a << 20, len: n << 20, type_guid: String::new(), mbr_type: t, name: String::new() }).collect();
        d
    }

    #[test]
    fn areas_windows_does_not_show_are_noticed() {
        const M: u32 = 2048;
        let doubt = |list: &[(u8, u64, u64)], table: &[(usize, usize, u8, u32, u32)]| list_doubt(&listed(list), &tables(1 << 21, table)).is_some();
        // Linux live sticks: a small EFI partition inside the area with the files.
        assert!(doubt(&[(0x17, 0, 600), (0xEF, 2, 4)], &[(0, 0, 0x17, 0, 600 * M), (0, 1, 0xEF, 2 * M, 4 * M)]));
        assert!(doubt(&[(0xEF, 2, 4)], &[(0, 0, 0, 0, 600 * M), (0, 1, 0xEF, 2 * M, 4 * M)]), "without a type");
        // A logical partition Windows does not list.
        assert!(doubt(&[(7, 0, 1)], &[(0, 0, 7, 0, M), (0, 1, 5, 2048, 900 * M), (2048, 0, 0x83, 63, 800 * M)]));
        // Ordinary disks.
        assert!(!doubt(&[(7, 1, 500), (7, 501, 500)], &[(0, 0, 7, M, 500 * M), (0, 1, 7, 501 * M, 500 * M)]));
        assert!(!doubt(&[(7, 1, 500)], &[(0, 0, 0xEE, 1, u32::MAX)]), "GPT");
        assert!(!doubt(&[(7, 1, 500)], &[(0, 0, 7, M, 500 * M), (0, 1, 0, 100 * M, M)]), "left over inside a partition");
        assert!(!doubt(&[(0x0C, 0, 1024)], &[(0, 0, 0x73, 1 << 20, 1 << 30), (0, 1, 5, 7, 7)]), "boot sector of a stick without a table");
        assert!(!doubt(&[(7, 2, 100)], &[(0, 0, 5, 2048, 900 * M), (2048, 0, 7, 2048, 100 * M)]));
    }

    /// Whatever lies inside a partition is never taken for a gap.
    #[test]
    fn no_place_in_a_partition_is_a_gap() {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut rnd = move |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        for _ in 0..5_000 {
            let mut parts: Vec<(u8, u64, u64)> = (0..rnd(5))
                .map(|_| {
                    let most = 24 + rnd(1000);
                    (0x83, rnd(1000), 1 + rnd(most))
                })
                .collect();
            parts.iter_mut().for_each(|p| p.2 = p.2.min(1024 - p.1));
            parts.sort_by_key(|p| p.1);
            for e in outline(&listed(&parts), 16 << 20, Some(&[])).iter().filter(|e| e.kind == ExtentKind::Unallocated) {
                assert!(parts.iter().all(|p| e.end() <= p.1 << 20 || e.offset >= (p.1 + p.2) << 20), "{parts:?} {e:?}");
            }
        }
    }

    #[test]
    fn bitlocker_to_go_is_not_fat32() {
        let mut b = vec![0u8; 512];
        b[82..90].copy_from_slice(b"FAT32   ");
        assert_eq!(detect_fs(&b), "FAT32");
        b[424..440].copy_from_slice(&[0x3B, 0xD6, 0x67, 0x49, 0x29, 0x2E, 0xD8, 0x4A, 0x83, 0x99, 0xF6, 0xA3, 0x39, 0xE3, 0xD0, 0x01]);
        assert_eq!(detect_fs(&b), "BitLocker");
    }

    #[test]
    fn fat_only_in_its_partition_types() {
        assert!(fat_type(&disk("ebd0a0a2-b9e5-4433-87c0-68b6b72699c7", 0).partitions[0]));
        assert!(fat_type(&disk("", 0x0C).partitions[0]));
        assert!(!fat_type(&disk("A19D880F-05FC-4D3B-A006-743F0F84911E", 0).partitions[0]));
        assert!(!fat_type(&disk("", 0xFD).partitions[0]));
    }

    #[test]
    fn paint_all_equals_painting_byte_by_byte() {
        let mut x = 88172645463325252u64;
        let mut rnd = move |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let kinds = [ExtentKind::Data, ExtentKind::Zero, ExtentKind::Unallocated];
        for _ in 0..20_000 {
            let (mut v, mut map) = (Vec::new(), Vec::new());
            for i in 0..1 + rnd(6) {
                let (l, k) = (1 + rnd(9), kinds[i as usize % 3]);
                v.push(Extent::new(map.len() as u64, l, k));
                map.extend(std::iter::repeat_n(k, l as usize));
            }
            let (mut p, mut at) = (Vec::new(), rnd(5));
            while at < map.len() as u64 {
                let (l, k) = (rnd(7).min(map.len() as u64 - at), kinds[rnd(3) as usize]);
                p.push(Extent::new(at, l, k));
                map[at as usize..(at + l) as usize].fill(k);
                at += l + rnd(4) + 1;
            }
            p.reverse();
            paint_all(&mut v, p);
            let got: Vec<ExtentKind> = v.iter().flat_map(|e| std::iter::repeat_n(e.kind, e.len as usize)).collect();
            assert_eq!(got, map);
        }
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

    /// A volume with this boot sector, readable up to `.2`.
    struct Cut(Vec<u8>, u64, u64);
    impl BlockSource for Cut {
        fn size(&self) -> u64 {
            self.1
        }
        fn read_at(&mut self, at: u64, b: &mut [u8]) -> io::Result<()> {
            if at + b.len() as u64 > self.2 {
                return Err(io::Error::from_raw_os_error(87));
            }
            if at == 0 {
                b.copy_from_slice(&self.0[..b.len()]);
            }
            Ok(())
        }
    }

    #[test]
    fn the_end_of_a_snapshot_is_the_end_of_its_file_system() {
        // The first bytes of a real 60 GB ReFS volume, whose snapshot ended at 64357400576.
        let mut refs = vec![0u8; 512];
        refs[3..7].copy_from_slice(b"ReFS");
        refs[0x18..0x20].copy_from_slice(&0x077E_0000u64.to_le_bytes());
        refs[0x20..0x24].copy_from_slice(&512u32.to_le_bytes());
        let (size, end) = (64_406_683_648, 64_357_400_576);
        assert_eq!(snapshot_end(&mut Cut(refs.clone(), size, end), 512).unwrap(), end);
        assert_eq!(snapshot_end(&mut Cut(refs.clone(), size, size), 512).unwrap(), size);
        // Cut off inside the file system: not used.
        assert!(snapshot_end(&mut Cut(refs, size, end - 4096), 512).is_err());

        let mut fat = vec![0u8; 512];
        fat[82..90].copy_from_slice(b"FAT32   ");
        fat[11..13].copy_from_slice(&512u16.to_le_bytes());
        fat[32..36].copy_from_slice(&1000u32.to_le_bytes());
        assert_eq!(fs_len(&fat), Some(512_000));
        let mut ntfs = vec![0u8; 512];
        ntfs[3..11].copy_from_slice(b"NTFS    ");
        ntfs[11..13].copy_from_slice(&512u16.to_le_bytes());
        ntfs[13] = 8;
        ntfs[0x28..0x30].copy_from_slice(&1007u64.to_le_bytes());
        assert_eq!(fs_len(&ntfs), Some(1000 * 512));
        ntfs[13] = 0xF8; // 2^8 sectors
        assert_eq!(fs_len(&ntfs), Some(768 * 512));
        let mut ex = vec![0u8; 512];
        ex[3..11].copy_from_slice(b"EXFAT   ");
        ex[72..80].copy_from_slice(&999u64.to_le_bytes());
        ex[108] = 9;
        assert_eq!(fs_len(&ex), Some(999 * 512));
    }

    #[test]
    fn several_readers_give_the_same_bytes() {
        let bytes: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let ranges = vec![Range { start: 0, len: 100_000, backend: 0, base: 0 }, Range { start: 100_000, len: 200_000, backend: 1, base: 100_000 }];
        let backends = vec![Backend::Mem(vec![(0, bytes[..100_000].to_vec())].into()), Backend::Mem(vec![(0, bytes[100_000..].to_vec())].into())];
        let mut s = CompositeSource { size: 300_000, ranges, backends, reads: 1 };
        assert!(s.readers().is_empty());
        s.set_reads(4);
        assert_eq!(s.readers().len(), 4);
        let mut got = Vec::new();
        imgcore::damaged::read_ranges(&mut s, &[(0, 300_000)], 4096, None, &mut |at, b| {
            assert_eq!(at, got.len() as u64);
            got.extend_from_slice(b);
            Ok(())
        })
        .unwrap();
        assert!(got == bytes);
    }

    #[test]
    fn frozen_tables_replace_the_disk_there() {
        let (mut ranges, mut backends) = (Vec::new(), vec![Backend::Mem(vec![(0, vec![1u8; 1000])].into())]);
        frozen_ranges(100, 500, vec![(50, vec![2u8; 20]), (200, vec![3u8; 10])], &mut ranges, &mut backends);
        ranges.insert(0, Range { start: 0, len: 100, backend: 0, base: 0 });
        let mut s = CompositeSource { size: 600, ranges, backends, reads: 1 };
        let mut b = vec![0u8; 600];
        s.read_at(0, &mut b).unwrap();
        for (i, v) in b.iter().enumerate() {
            assert_eq!(*v, match i { 150..=169 => 2, 300..=309 => 3, _ => 1 }, "{i}");
        }
    }
    #[test]
    fn splice_replaces_exactly_its_region() {
        use ExtentKind::*;
        let kinds = [Data, Zero, Unallocated];
        let (mut v, mut truth) = (vec![Extent::new(0, 64, Data)], [Data; 64]);
        let mut x = 12345u64;
        for _ in 0..500 {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let off = (x >> 33) % 63;
            let len = 1 + (x >> 45) % (64 - off);
            let k = kinds[(x >> 60) as usize % 3];
            paint(&mut v, off, len, k);
            truth[off as usize..(off + len) as usize].fill(k);
            let mut at = 0;
            for e in &v {
                assert_eq!(e.offset, at);
                assert!(e.len > 0 && truth[at as usize..e.end() as usize].iter().all(|t| *t == e.kind));
                at = e.end();
            }
            assert_eq!(at, 64);
        }
    }
}
