//! Physical disks: enumeration, partition layout, raw block access.

use crate::handle::*;
use imgcore::BlockSource;
use std::io;
use windows_sys::Win32::System::Ioctl::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Mbr,
    Gpt,
    Raw,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Partition {
    pub number: u32,
    pub offset: u64,
    pub len: u64,
    /// GPT type GUID, or empty for MBR.
    pub type_guid: String,
    /// MBR partition type byte (0 for GPT).
    pub mbr_type: u8,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskInfo {
    pub number: u32,
    pub size: u64,
    pub sector_size: u32,
    pub style: Style,
    pub vendor: String,
    pub model: String,
    pub serial: String,
    pub bus_type: u32,
    pub removable: bool,
    pub partitions: Vec<Partition>,
    /// Why Windows could not list the partitions: `partitions` is then empty, the disk perhaps not.
    pub table_error: Option<String>,
}

impl DiskInfo {
    /// The same drive, whatever its partitions are now.
    pub(crate) fn same_device(&self, o: &DiskInfo) -> bool {
        self.size == o.size && self.sector_size == o.sector_size && self.bus_type == o.bus_type && self.model == o.model && self.serial == o.serial
    }

    /// What the disk holds, for a confirmation: "Gpt with 4 partitions".
    pub fn contents(&self) -> String {
        match (&self.table_error, self.partitions.len()) {
            (Some(e), _) => format!("NOT KNOWN: its partitions cannot be read ({e}), it may hold data"),
            (None, 0) => "empty (no partitions)".into(),
            (None, n) => format!("{:?} with {n} partitions", self.style),
        }
    }

    pub fn bus_name(&self) -> &'static str {
        match self.bus_type {
            1 => "SCSI",
            2 => "ATAPI",
            3 => "ATA",
            7 => "USB",
            8 => "RAID",
            11 => "SATA",
            12 => "SD",
            13 => "MMC",
            14 => "Virtual",
            15 => "FileBackedVirtual",
            17 => "NVMe",
            _ => "Other",
        }
    }
}

pub fn disk_path(n: u32) -> String {
    format!("\\\\.\\PhysicalDrive{n}")
}

fn guid_string(g: &windows_sys::core::GUID) -> String {
    format!(
        "{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        g.data1, g.data2, g.data3, g.data4[0], g.data4[1], g.data4[2], g.data4[3], g.data4[4],
        g.data4[5], g.data4[6], g.data4[7]
    )
}

fn cstr_at(b: &[u8], off: u32) -> String {
    if off == 0 || off as usize >= b.len() {
        return String::new();
    }
    let s = &b[off as usize..];
    let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    String::from_utf8_lossy(&s[..end]).trim().to_string()
}

fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

/// Opens `\\.\PhysicalDriveN` just to query it (no data access).
pub fn query_disk(n: u32) -> io::Result<DiskInfo> {
    // The IOCTLs below are defined with FILE_READ_ACCESS; no data is read.
    let h = open(&disk_path(n), GENERIC_READ, 0)?;
    query_handle(&h, n)
}

/// The disk as the source of a copy. Without sector 0 Windows sees no partitions, even when the GPT
/// itself is fine: then they come from there. This reads the disk, which can take long on a
/// failing one.
pub fn query_source(n: u32) -> io::Result<DiskInfo> {
    let mut d = query_disk(n)?;
    let s = d.sector_size as usize;
    if d.partitions.is_empty() && d.size > 0 && s >= 512 {
        let mut r = TableReader(RawDisk::open_disk(n)?);
        if r.read_at(0, &mut vec![0u8; s]).is_err_and(|e| imgcore::is_bad_sector(&e)) {
            if let Some(found) = imgcore::spare::gpt_parts(s as u64, d.size, &mut |o, b| r.read_at(o, b)) {
                d.style = Style::Gpt;
                d.table_error = None;
                d.partitions = found.into_iter().map(|(number, offset, len, ty, name)| Partition { number, offset, len, type_guid: guid_text(&ty), mbr_type: 0, name }).collect();
            }
        }
    }
    Ok(d)
}

/// Queries an already open disk handle (used to re-check identity on the write handle).
pub fn query_handle(h: &Handle, n: u32) -> io::Result<DiskInfo> {
    let mut len = [0u8; 8];
    ioctl(h, IOCTL_DISK_GET_LENGTH_INFO, &[], &mut len)?;
    let size = u64::from_le_bytes(len);

    let mut geo = vec![0u8; 256];
    ioctl(h, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, &[], &mut geo)?;
    let sector_size = u32le(&geo, 20);

    // Storage descriptor (vendor/model/serial/bus).
    let query = [0u8; 12]; // StorageDeviceProperty, PropertyStandardQuery, AdditionalParameters
    let mut desc = vec![0u8; 1024];
    let (mut vendor, mut model, mut serial, mut bus, mut removable) =
        (String::new(), String::new(), String::new(), 0u32, false);
    if ioctl(h, IOCTL_STORAGE_QUERY_PROPERTY, &query, &mut desc).is_ok() {
        vendor = cstr_at(&desc, u32le(&desc, 12));
        model = cstr_at(&desc, u32le(&desc, 16));
        serial = cstr_at(&desc, u32le(&desc, 24));
        bus = u32le(&desc, 28);
        removable = desc[10] != 0;
    }

    // Partition layout (grow the buffer until it fits).
    let mut style = Style::Raw;
    let mut partitions = Vec::new();
    let mut table_error = None;
    let mut cap = 16 * 1024;
    loop {
        let mut buf = vec![0u8; cap];
        match ioctl(h, IOCTL_DISK_GET_DRIVE_LAYOUT_EX, &[], &mut buf) {
            Ok(_) => {
                let li = unsafe { &*(buf.as_ptr() as *const DRIVE_LAYOUT_INFORMATION_EX) };
                style = match li.PartitionStyle as i32 {
                    x if x == PARTITION_STYLE_MBR => Style::Mbr,
                    x if x == PARTITION_STYLE_GPT => Style::Gpt,
                    _ => Style::Raw,
                };
                let first = li.PartitionEntry.as_ptr();
                for i in 0..li.PartitionCount as usize {
                    let p = unsafe { &*first.add(i) };
                    let (type_guid, mbr_type, name) = unsafe {
                        if style == Style::Gpt {
                            let g = &p.Anonymous.Gpt;
                            let name_end = g.Name.iter().position(|&c| c == 0).unwrap_or(g.Name.len());
                            (
                                guid_string(&g.PartitionType),
                                0u8,
                                String::from_utf16_lossy(&g.Name[..name_end]),
                            )
                        } else {
                            (String::new(), p.Anonymous.Mbr.PartitionType, String::new())
                        }
                    };
                    // Skip unused MBR slots and the zero-length entries.
                    if p.PartitionLength == 0 || (style == Style::Mbr && mbr_type == 0) {
                        continue;
                    }
                    // MBR extended containers hold logical partitions; not data themselves. Windows does
                    // not look into one of type 0x85 (Linux): that stays one partition.
                    if style == Style::Mbr && matches!(mbr_type, 0x05 | 0x0F) {
                        continue;
                    }
                    partitions.push(Partition {
                        number: p.PartitionNumber,
                        offset: p.StartingOffset as u64,
                        len: p.PartitionLength as u64,
                        type_guid,
                        mbr_type,
                        name,
                    });
                }
                break;
            }
            Err(e) if e.raw_os_error() == Some(122) /*INSUFFICIENT_BUFFER*/ || e.raw_os_error() == Some(ERROR_MORE_DATA as i32) => {
                cap *= 4;
                if cap > 16 << 20 {
                    return Err(e);
                }
            }
            // A disk without a table is no error: its style is RAW.
            Err(e) => {
                table_error = Some(e.to_string());
                break;
            }
        }
    }
    partitions.sort_by_key(|p| p.offset);
    Ok(DiskInfo {
        number: n,
        size,
        sector_size,
        style,
        vendor,
        model,
        serial,
        bus_type: bus,
        removable,
        partitions,
        table_error,
    })
}

/// GUID bytes as on disk -> text.
pub(crate) fn guid_text(b: &[u8; 16]) -> String {
    let h = |i: &[usize]| i.iter().map(|&i| format!("{:02X}", b[i])).collect::<String>();
    format!("{}-{}-{}-{}-{}", h(&[3, 2, 1, 0]), h(&[5, 4]), h(&[7, 6]), h(&[8, 9]), h(&[10, 11, 12, 13, 14, 15]))
}

/// Sector 0 of an MBR disk as Windows knows it, without the startup code; None when there are
/// logical partitions (their chain of tables is not known) or no table at all.
fn known_mbr(d: &DiskInfo) -> Option<Vec<u8>> {
    let h = open(&disk_path(d.number), GENERIC_READ, 0).ok()?;
    let mut buf = vec![0u8; 64 * 1024];
    ioctl(&h, IOCTL_DISK_GET_DRIVE_LAYOUT_EX, &[], &mut buf).ok()?;
    let li = unsafe { &*(buf.as_ptr() as *const DRIVE_LAYOUT_INFORMATION_EX) };
    if li.PartitionStyle as i32 != PARTITION_STYLE_MBR {
        return None;
    }
    let mut v = Vec::new();
    for i in 0..li.PartitionCount as usize {
        let p = unsafe { &*li.PartitionEntry.as_ptr().add(i) };
        let m = unsafe { &p.Anonymous.Mbr };
        if p.PartitionLength == 0 {
            continue;
        }
        // An area without a type (Linux live sticks) is not in our list of partitions. At sector 0: a stick without partitions, whose file system starts right there.
        if i > 3 || p.StartingOffset == 0 || matches!(m.PartitionType, 0 | 0x05 | 0x0F | 0x85) {
            return None;
        }
        let s = d.sector_size as u64;
        v.push((i, m.BootIndicator != 0, m.PartitionType, u32::try_from(p.StartingOffset as u64 / s).ok()?, u32::try_from(p.PartitionLength as u64 / s).ok()?));
    }
    let signature = unsafe { li.Anonymous.Mbr.Signature };
    (!v.is_empty()).then(|| imgcore::spare::mbr_sector(d.sector_size as u64, signature, &v))
}

/// What is known about the disk without its first sectors.
pub fn known(d: &DiskInfo) -> imgcore::spare::Known {
    imgcore::spare::Known {
        sector: d.sector_size as u64,
        parts: d.partitions.iter().map(|p| (p.number, p.offset, p.len)).collect(),
        mbr: if d.style == Style::Mbr { known_mbr(d) } else { None },
        is_mbr: d.style == Style::Mbr,
    }
}

/// Reads the tables of a disk; those in bad sectors come from their spare copies.
pub fn open_tables(d: &DiskInfo) -> io::Result<imgcore::spare::SpareSource<TableReader>> {
    Ok(imgcore::spare::SpareSource::new(TableReader(RawDisk::open_disk(d.number)?), known(d)))
}

pub struct TableReader(RawDisk);

impl BlockSource for TableReader {
    fn size(&self) -> u64 {
        self.0.size
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        crate::analyze::test_bad(offset, buf.len())?;
        self.0.read_at(offset, buf)
    }
}

/// Is `new` the disk that `old` was? Its number may differ after it was connected again.
fn same_disk(old: &DiskInfo, new: &DiskInfo) -> bool {
    let id = |d: &DiskInfo| (d.size, d.sector_size, d.vendor.clone(), d.model.clone(), d.serial.clone(), d.style);
    let at = |d: &DiskInfo| d.partitions.iter().map(|p| (p.offset, p.len)).collect::<Vec<_>>();
    id(old) == id(new) && at(old) == at(new)
}

/// Bytes the disk itself reads at once (its logical sector size when it does not say).
pub fn physical_sector(d: &DiskInfo) -> u32 {
    let ask = || -> io::Result<u32> {
        let h = open(&disk_path(d.number), GENERIC_READ, 0)?;
        let mut q = [0u8; 12];
        q[0] = 6; // StorageAccessAlignmentProperty
        let mut b = [0u8; 28];
        ioctl(&h, IOCTL_STORAGE_QUERY_PROPERTY, &q, &mut b)?;
        Ok(u32le(&b, 20))
    };
    ask().ok().filter(|n| n.is_power_of_two() && (d.sector_size..=4096).contains(n)).unwrap_or(d.sector_size)
}

/// Reads kept under way at once while the disk is copied. Only where it was measured to be faster:
/// NVMe disks (and virtual disks) that say they have no seek time. Others get one read at a time.
pub fn reads_at_once(d: &DiskInfo) -> usize {
    let no_seek = || -> io::Result<bool> {
        let h = open(&disk_path(d.number), GENERIC_READ, 0)?;
        let mut q = [0u8; 12];
        q[0] = 7; // StorageDeviceSeekPenaltyProperty
        let mut b = [0u8; 12];
        let n = ioctl(&h, IOCTL_STORAGE_QUERY_PROPERTY, &q, &mut b)?;
        Ok(n >= 9 && b[8] == 0)
    };
    if matches!(d.bus_type, 14 | 15 | 17) && no_seek().unwrap_or(false) { 8 } else { 1 }
}

/// Numbers of the disks there are; opens them without access and asks nothing.
pub fn numbers() -> Vec<u32> {
    (0..64).filter(|&n| open(&disk_path(n), 0, 0).is_ok()).collect()
}

pub fn list_disks() -> Vec<DiskInfo> {
    (0..64).filter_map(|n| query_disk(n).ok()).collect()
}

// ---------------------------------------------------------------- raw reads

/// Read-only unbuffered access to a physical disk (or any device/volume path).
pub struct RawDisk {
    h: Handle,
    size: u64,
    sector: u64,
    bounce: AlignedBuf,
    origin: Origin,
}

/// What to look for when the disk went away and comes back.
enum Origin {
    /// The bool: another connected disk looked the same when it was opened.
    Disk(DiskInfo, bool),
    /// Device path, and its first sector (a BitLocker volume may come back locked).
    Path(String, Option<Vec<u8>>),
}

fn has_twin(d: &DiskInfo, all: &[DiskInfo]) -> bool {
    all.iter().any(|o| o.number != d.number && same_disk(d, o))
}

const BOUNCE: usize = 4 << 20;

impl RawDisk {
    pub fn open_disk(n: u32) -> io::Result<RawDisk> {
        let info = query_disk(n)?;
        let h = open(&disk_path(n), GENERIC_READ, FLAG_NO_BUFFERING)?;
        let twin = has_twin(&info, &list_disks());
        Ok(RawDisk {
            h,
            size: info.size,
            sector: info.sector_size as u64,
            bounce: AlignedBuf::new(BOUNCE),
            origin: Origin::Disk(info, twin),
        })
    }

    /// Opens a volume or snapshot device path read-only with a known size and sector size.
    pub fn open_path(path: &str, size: u64, sector: u32) -> io::Result<RawDisk> {
        let h = open(path, GENERIC_READ, FLAG_NO_BUFFERING)?;
        let mut d = RawDisk {
            h,
            size,
            sector: sector as u64,
            bounce: AlignedBuf::new(BOUNCE),
            origin: Origin::Path(path.to_string(), None),
        };
        let mut first = vec![0u8; (sector as u64).min(size) as usize];
        if d.read_at(0, &mut first).is_ok() {
            d.origin = Origin::Path(path.to_string(), Some(first));
        }
        Ok(d)
    }
}

impl RawDisk {
    /// A second handle on the same disk or volume, to read at the same time. Its buffer is small.
    pub fn twin(&self) -> io::Result<RawDisk> {
        let other = || io::Error::other("it is another disk now");
        let mut d = match &self.origin {
            Origin::Disk(old, _) => {
                let d = RawDisk::open_disk(old.number)?;
                if !matches!(&d.origin, Origin::Disk(new, _) if same_disk(old, new)) {
                    return Err(other());
                }
                d
            }
            Origin::Path(path, first) => {
                let d = RawDisk::open_path(path, self.size, self.sector as u32)?;
                if !matches!(&d.origin, Origin::Path(_, now) if now == first) {
                    return Err(other());
                }
                d
            }
        };
        d.bounce = AlignedBuf::new(1 << 20);
        Ok(d)
    }
}

impl BlockSource for RawDisk {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let end = offset
            .checked_add(buf.len() as u64)
            .filter(|&e| e <= self.size)
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "read past end of disk"))?;
        let s = self.sector;
        let mut at = offset;
        let mut out = 0usize;
        while at < end {
            let a_start = at / s * s;
            let want = (end - a_start).min(self.bounce.as_slice().len() as u64).div_ceil(s) * s;
            let want = want.min(self.size - a_start); // disk size is a sector multiple
            let slice = &mut self.bounce.as_mut_slice()[..want as usize];
            let got = read_at(&self.h, a_start, slice)?;
            if got as u64 != want {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short read from disk"));
            }
            let skip = (at - a_start) as usize;
            let n = ((want as usize - skip) as u64).min(end - at) as usize;
            buf[out..out + n].copy_from_slice(&self.bounce.as_slice()[skip..skip + n]);
            out += n;
            at += n as u64;
        }
        Ok(())
    }

    /// Finds the same disk again, whatever its number is now.
    fn reopen(&mut self) -> io::Result<()> {
        let not_yet = || io::Error::from(io::ErrorKind::NotFound);
        match &self.origin {
            Origin::Disk(_, true) => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "the disk was disconnected, and another connected disk looks exactly like it, so it cannot be found again safely. Disconnect the other disk and start again",
                ));
            }
            Origin::Disk(old, false) => {
                let new = query_disk(old.number).ok().filter(|d| same_disk(old, d)).or_else(|| {
                    let mut all = list_disks().into_iter().filter(|d| same_disk(old, d));
                    // Two that look the same: not safe to choose.
                    all.next().filter(|_| all.next().is_none())
                });
                let new = new.ok_or_else(not_yet)?;
                self.h = open(&disk_path(new.number), GENERIC_READ, FLAG_NO_BUFFERING)?;
                self.origin = Origin::Disk(new, false);
            }
            Origin::Path(path, first) => {
                let (path, first) = (path.clone(), first.clone());
                self.h = open(&path, GENERIC_READ, FLAG_NO_BUFFERING)?;
                let mut now = vec![0u8; first.as_ref().map_or(0, |f| f.len())];
                self.read_at(0, &mut now)?;
                if first.is_some_and(|f| f != now) {
                    return Err(not_yet());
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod twin_tests {
    use super::*;

    #[test]
    fn look_alikes_are_known() {
        let d = |number: u32, serial: &str| DiskInfo {
            number,
            size: 1 << 30,
            sector_size: 512,
            style: Style::Gpt,
            vendor: "USB".into(),
            model: "Bridge".into(),
            serial: serial.into(),
            bus_type: 7,
            removable: false,
            partitions: Vec::new(),
            table_error: None,
        };
        assert!(!has_twin(&d(1, ""), &[d(1, "")]));
        assert!(has_twin(&d(1, ""), &[d(1, ""), d(2, "")]));
        assert!(!has_twin(&d(1, "A"), &[d(1, "A"), d(2, "B")]));
    }
}
