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
}

impl DiskInfo {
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

/// Queries an already open disk handle (used to re-check identity on the write handle).
pub fn query_handle(h: &Handle, n: u32) -> io::Result<DiskInfo> {
    let mut len = [0u8; 8];
    ioctl(&h, IOCTL_DISK_GET_LENGTH_INFO, &[], &mut len)?;
    let size = u64::from_le_bytes(len);

    let mut geo = vec![0u8; 256];
    ioctl(&h, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, &[], &mut geo)?;
    let sector_size = u32le(&geo, 20);

    // Storage descriptor (vendor/model/serial/bus).
    let query = [0u8; 12]; // StorageDeviceProperty, PropertyStandardQuery, AdditionalParameters
    let mut desc = vec![0u8; 1024];
    let (mut vendor, mut model, mut serial, mut bus, mut removable) =
        (String::new(), String::new(), String::new(), 0u32, false);
    if ioctl(&h, IOCTL_STORAGE_QUERY_PROPERTY, &query, &mut desc).is_ok() {
        vendor = cstr_at(&desc, u32le(&desc, 12));
        model = cstr_at(&desc, u32le(&desc, 16));
        serial = cstr_at(&desc, u32le(&desc, 24));
        bus = u32le(&desc, 28);
        removable = desc[10] != 0;
    }

    // Partition layout (grow the buffer until it fits).
    let mut style = Style::Raw;
    let mut partitions = Vec::new();
    let mut cap = 16 * 1024;
    loop {
        let mut buf = vec![0u8; cap];
        match ioctl(&h, IOCTL_DISK_GET_DRIVE_LAYOUT_EX, &[], &mut buf) {
            Ok(_) => {
                let li = unsafe { &*(buf.as_ptr() as *const DRIVE_LAYOUT_INFORMATION_EX) };
                style = match li.PartitionStyle as i32 {
                    x if x == PARTITION_STYLE_MBR as i32 => Style::Mbr,
                    x if x == PARTITION_STYLE_GPT as i32 => Style::Gpt,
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
                    // MBR extended containers (0x05, 0x0F) hold logical partitions; not data themselves.
                    if style == Style::Mbr && (mbr_type == 0x05 || mbr_type == 0x0F || mbr_type == 0x85) {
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
            Err(_) => break, // unpartitioned / raw disk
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
    })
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
}

const BOUNCE: usize = 4 << 20;

impl RawDisk {
    pub fn open_disk(n: u32) -> io::Result<RawDisk> {
        let info = query_disk(n)?;
        let h = open(&disk_path(n), GENERIC_READ, FLAG_NO_BUFFERING)?;
        Ok(RawDisk {
            h,
            size: info.size,
            sector: info.sector_size as u64,
            bounce: AlignedBuf::new(BOUNCE),
        })
    }

    /// Opens a volume or snapshot device path read-only with a known size and sector size.
    pub fn open_path(path: &str, size: u64, sector: u32) -> io::Result<RawDisk> {
        let h = open(path, GENERIC_READ, FLAG_NO_BUFFERING)?;
        Ok(RawDisk {
            h,
            size,
            sector: sector as u64,
            bounce: AlignedBuf::new(BOUNCE),
        })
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
            let want = ((end - a_start).min(BOUNCE as u64) + s - 1) / s * s;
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
}
