//! Facts a Macrium Reflect image (`.mrimg`) records about the disk and each partition, collected
//! the way Reflect collects them (docs/research/05-mrimg-format.md, "Writing"): storage strings
//! and geometry of the disk, then per partition its table entry, volume name, drive letter,
//! label and file-system numbers (NTFS cluster counts, FAT layout).

use crate::disk::{disk_path, DiskInfo, Style};
use crate::handle::{ioctl, open, wide, GENERIC_READ};
use crate::volume::Volume;
use imgcore::format::{Extent, ExtentKind};
use imgcore::mrimg_write::{MrDisk, MrFs, MrPartition};
use imgcore::BlockSource;
use std::io;
use windows_sys::Win32::System::Ioctl::{IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, IOCTL_STORAGE_QUERY_PROPERTY};

fn u16le(b: &[u8], o: usize) -> u64 {
    u16::from_le_bytes([b[o], b[o + 1]]) as u64
}
fn u32le(b: &[u8], o: usize) -> u64 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) as u64
}

/// Descriptor string as the device reports it (Reflect keeps the padding).
fn raw_str(b: &[u8], off: u64) -> String {
    let off = off as usize;
    if off == 0 || off >= b.len() {
        return String::new();
    }
    let s = &b[off..];
    let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    String::from_utf8_lossy(&s[..end]).to_string()
}

/// Refusals for writing this disk as a Macrium image (empty = fine).
pub fn refusals(info: &DiskInfo) -> Vec<String> {
    let mut v = Vec::new();
    if info.sector_size != 512 {
        v.push(format!("disk {} has {}-byte sectors; Macrium images are written for 512-byte sectors only", info.number, info.sector_size));
    }
    if info.style == Style::Raw {
        v.push(format!("disk {} has no partition table", info.number));
    }
    if info.partitions.is_empty() {
        v.push(format!("disk {} has no partitions", info.number));
    }
    for p in info.partitions.iter().filter(|p| p.len > imgcore::mrimg_write::MAX_PARTITION) {
        v.push(format!(
            "partition {} of disk {} is larger than {} TiB, too large for a Macrium image: save it as .cimg",
            p.number,
            info.number,
            imgcore::mrimg_write::MAX_PARTITION >> 40
        ));
    }
    match crate::analyze::table_doubt(info) {
        Ok(None) => {}
        Ok(Some(why)) => v.push(format!("disk {}: {why}. A Macrium image holds only the partitions Windows shows: save it as .cimg", info.number)),
        Err(e) => v.push(format!("cannot read the partition table of disk {}: {e}", info.number)),
    }
    // Logical partitions (inside an MBR extended partition) are not written: every partition
    // must be one of the four primary entries in sector 0.
    if info.style == Style::Mbr {
        let mut s0 = vec![0u8; 512];
        let primary = |s0: &[u8], off: u64| (0..4).any(|i| s0[446 + 16 * i + 4] != 0 && u32le(s0, 446 + 16 * i + 8) * 512 == off);
        match crate::disk::open_tables(info).and_then(|mut d| d.read_at(0, &mut s0)) {
            Ok(()) if info.partitions.iter().all(|p| primary(&s0, p.offset)) => {}
            Ok(()) => v.push(format!(
                "disk {} has logical partitions (MBR extended partition); Macrium images are written for primary partitions only: save it as .cimg",
                info.number
            )),
            Err(e) => v.push(format!("cannot read sector 0 of disk {}: {e}", info.number)),
        }
    }
    if info.partitions.first().is_some_and(|p| p.offset < 63 * 512) {
        v.push("the first partition starts inside the first 63 sectors".into());
    }
    v
}

/// Disk facts for the image header. `lead` = sector 0 and 1 of the disk (from the backup source).
pub fn mr_disk(info: &DiskInfo, lead: &[u8]) -> io::Result<MrDisk> {
    let h = open(&disk_path(info.number), GENERIC_READ, 0)?;
    let mut geo = vec![0u8; 256];
    ioctl(&h, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, &[], &mut geo)?;
    let query = [0u8; 12];
    let mut desc = vec![0u8; 1024];
    let (mut vendor, mut product, mut revision, mut serial) = (String::new(), String::new(), String::new(), String::new());
    if ioctl(&h, IOCTL_STORAGE_QUERY_PROPERTY, &query, &mut desc).is_ok() {
        vendor = raw_str(&desc, u32le(&desc, 12));
        product = raw_str(&desc, u32le(&desc, 16));
        revision = raw_str(&desc, u32le(&desc, 20));
        serial = raw_str(&desc, u32le(&desc, 24));
    }
    let disk_id = match info.style {
        Style::Gpt if lead.len() >= 1024 && &lead[512..520] == b"EFI PART" => crate::disk::guid_text(lead[568..584].try_into().unwrap()),
        _ => format!("{:08X}", u32le(lead, 440)),
    };
    Ok(MrDisk {
        number: info.number,
        size: info.size,
        serial,
        vendor,
        product,
        revision,
        cylinders: u64::from_le_bytes(geo[0..8].try_into().unwrap()),
        media_type: u32le(&geo, 8) as u32,
        tracks_per_cylinder: u32le(&geo, 12) as u32,
        sectors_per_track: u32le(&geo, 16) as u32,
        disk_id,
        computer: std::env::var("COMPUTERNAME").unwrap_or_default(),
    })
}

fn volume_label(guid_path: &str) -> String {
    use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationW;
    let w = wide(guid_path);
    let mut label = [0u16; 64];
    let ok = unsafe {
        GetVolumeInformationW(w.as_ptr(), label.as_mut_ptr(), label.len() as u32, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), 0)
    };
    if ok == 0 {
        return String::new();
    }
    String::from_utf16_lossy(&label[..label.iter().position(|&c| c == 0).unwrap_or(label.len())])
}

/// Bytes of Data extents inside `[s, e)`. Zero extents (the zeroed head of a VSS diff-area
/// file) count as free, as Reflect leaves the diff area out entirely.
fn used_in(extents: &[Extent], s: u64, e: u64) -> u64 {
    let mut used = 0u64;
    let i0 = extents.partition_point(|x| x.end() <= s);
    for x in &extents[i0..] {
        if x.offset >= e {
            break;
        }
        if x.kind != ExtentKind::Data {
            continue;
        }
        let (a, b) = (x.offset.max(s), x.end().min(e));
        if a < b {
            used += b - a;
        }
    }
    used
}

/// NTFS numbers from the boot sector and the backup plan.
fn ntfs_fs(boot: &[u8], offset: u64, len: u64, extents: &[Extent]) -> Option<MrFs> {
    let bps = u16le(boot, 0x0b);
    let spc_raw = boot[0x0d] as u64;
    let spc = if spc_raw > 0x80 { 1u64 << (256 - spc_raw).min(16) } else { spc_raw };
    if bps != 512 || !spc.is_power_of_two() || bps * spc > 2 << 20 {
        return None;
    }
    let cluster = bps * spc;
    let frs = boot[0x40] as i8;
    let record = if frs < 0 { 1u64 << (-(frs as i32)).min(20) } else { frs as u64 * cluster };
    let total = u64::from_le_bytes(boot[0x28..0x30].try_into().unwrap()) / spc;
    let area = total.saturating_mul(cluster).min(len);
    let used = used_in(extents, offset, offset + area);
    let mft_lcn = u64::from_le_bytes(boot[0x30..0x38].try_into().unwrap());
    Some(MrFs::Ntfs {
        cluster: cluster as u32,
        record: record as u32,
        free_clusters: total.saturating_sub(used.div_ceil(cluster)),
        mft_at: offset.saturating_add(mft_lcn.saturating_mul(cluster)),
    })
}

/// FAT32 layout; free clusters counted in the first FAT.
fn fat32_fs(src: &mut dyn BlockSource, boot: &[u8], offset: u64, len: u64) -> io::Result<Option<MrFs>> {
    let (bps, spc, rsv, nfat) = (u16le(boot, 0x0b), boot[0x0d] as u64, u16le(boot, 0x0e), boot[0x10] as u64);
    let totsec = if u16le(boot, 0x13) != 0 { u16le(boot, 0x13) } else { u32le(boot, 0x20) };
    let fatsz = u32le(boot, 0x24);
    if bps != 512 || spc == 0 || nfat == 0 || fatsz == 0 || totsec == 0 {
        return Ok(None);
    }
    let heap_rel = (rsv + nfat * fatsz) * bps;
    if heap_rel >= len || heap_rel > 256 << 20 || totsec * bps > len || heap_rel / bps >= totsec {
        return Ok(None);
    }
    let clusters = (totsec - heap_rel / bps) / spc;
    let mut fat = vec![0u8; (fatsz * bps) as usize];
    src.read_at(offset + rsv * bps, &mut fat)?;
    let n = (clusters as usize + 2).min(fat.len() / 4);
    let free = (2..n).filter(|&i| u32le(&fat, i * 4) & 0x0fff_ffff == 0).count() as u64;
    Ok(Some(MrFs::Fat { cluster: (bps * spc) as u32, fat_start: offset + rsv * bps, heap: offset + heap_rel, clusters, free_clusters: free }))
}

/// One descriptor per partition of `info`, in disk order. `src` reads the backup source (NTFS
/// through the snapshot), `extents` is the backup plan.
pub fn mr_partitions(info: &DiskInfo, src: &mut dyn BlockSource, extents: &[Extent], volumes: &[Volume]) -> io::Result<Vec<MrPartition>> {
    let mut sector0 = vec![0u8; 512];
    src.read_at(0, &mut sector0)?;
    let signature = if info.style == Style::Mbr { u32le(&sector0, 440) as u32 } else { 0 };
    let mut out = Vec::new();
    for p in &info.partitions {
        let mut boot = vec![0u8; 512];
        src.read_at(p.offset, &mut boot)?;
        let ntfs = &boot[3..11] == b"NTFS    " && boot[510] == 0x55 && boot[511] == 0xaa;
        let fat32 = &boot[82..90] == b"FAT32   " && boot[510] == 0x55 && boot[511] == 0xaa;
        let exfat = &boot[3..11] == b"EXFAT   ";
        let fs = if ntfs {
            ntfs_fs(&boot, p.offset, p.len, extents).unwrap_or(MrFs::Raw)
        } else if fat32 {
            fat32_fs(src, &boot, p.offset, p.len)?.unwrap_or(MrFs::Raw)
        } else {
            MrFs::Raw
        };
        let (index, entry, kind) = match info.style {
            Style::Mbr => {
                let slot = (0..4)
                    .find(|&i| u32le(&sector0, 446 + 16 * i + 8) * 512 == p.offset && sector0[446 + 16 * i + 4] != 0)
                    .ok_or_else(|| io::Error::other(format!("partition {} is not a primary MBR partition (logical partitions are not written to Macrium images)", p.number)))?;
                let e: [u8; 16] = sector0[446 + 16 * slot..462 + 16 * slot].try_into().unwrap();
                (slot as u16, e, e[4])
            }
            _ => {
                let kind = match &fs {
                    MrFs::Ntfs { .. } => 0x07,
                    MrFs::Fat { .. } => 0x0c,
                    MrFs::Raw if exfat => 0x07,
                    MrFs::Raw => 0x99,
                };
                let mut e = [0u8; 16];
                e[4] = kind;
                e[8..12].copy_from_slice(&((p.offset / 512).min(u32::MAX as u64) as u32).to_le_bytes());
                e[12..16].copy_from_slice(&((p.len / 512).min(u32::MAX as u64) as u32).to_le_bytes());
                (p.number.saturating_sub(1) as u16, e, kind)
            }
        };
        let vol = volumes.iter().find(|v| v.disk == info.number && v.offset == p.offset);
        let (volume, letter, mut label) = match vol {
            Some(v) => (
                format!("\\??\\{}", v.guid_path.trim_start_matches("\\\\?\\").trim_end_matches('\\')),
                crate::wim::existing_letter(&v.guid_path).map(|c| c.to_ascii_uppercase() as u8).unwrap_or(0),
                volume_label(&v.guid_path),
            ),
            None => (String::new(), 0, String::new()),
        };
        if label.is_empty() && fat32 {
            label = String::from_utf8_lossy(&boot[0x47..0x52]).trim_end().to_string();
        }
        out.push(MrPartition { index, offset: p.offset, len: p.len, entry, kind, signature, letter, volume, label, fs });
    }
    Ok(out)
}
