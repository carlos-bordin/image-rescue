//! Restore target: safety checks, volume locking and sector-level writes to a physical disk.
//!
//! Order on the write path (DESIGN.md section 5): check -> lock+dismount every volume on the
//! disk (refuse if any lock fails, never force) -> write -> flush -> IOCTL_DISK_UPDATE_PROPERTIES
//! -> only then release the volume locks (else a volume could remount on the stale layout).

use crate::disk::{disk_path, query_disk, query_handle, DiskInfo, Style};
use crate::handle::*;
use crate::volume::{all_volumes, has_no_disk, volume_extents, volumes_on_disks};
use imgcore::SectorDevice;
use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::ptr::null_mut;
use windows_sys::core::GUID;
use windows_sys::Win32::Storage::FileSystem::{
    FlushFileBuffers, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
};
use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_UNSUPPORTED_TYPE};
use windows_sys::Win32::System::Registry::{RegCloseKey, RegGetValueW, RegOpenKeyExW, HKEY_LOCAL_MACHINE, KEY_READ, RRF_RT_REG_DWORD, RRF_RT_REG_SZ};

const FSCTL_LOCK_VOLUME: u32 = 0x0009_0018;
const FSCTL_DISMOUNT_VOLUME: u32 = 0x0009_0020;
const IOCTL_DISK_UPDATE_PROPERTIES: u32 = 0x0007_0140;
const FLAG_WRITE_THROUGH: u32 = 0x8000_0000;
pub const BUS_FILE_BACKED_VIRTUAL: u32 = 15;

fn io_err(msg: String) -> io::Error {
    io::Error::other(msg)
}

/// Disks holding the volume that contains `path` (all extents).
pub(crate) fn disks_of_path(path: &Path) -> io::Result<Vec<u32>> {
    // GetVolumePathNameW answers a relative path with the boot volume.
    let path = &std::path::absolute(path)?;
    let w = wide(&path.to_string_lossy());
    let mut mount = [0u16; 1024];
    let mut vol = [0u16; 128];
    unsafe {
        if GetVolumePathNameW(w.as_ptr(), mount.as_mut_ptr(), mount.len() as u32) == 0 {
            return Err(last_error());
        }
    }
    // A network folder is on no local disk, unless it is this PC's own share (it could sit on
    // the disk being written): those are refused, the local path must be used.
    let m = String::from_utf16_lossy(&mount[..mount.iter().position(|&c| c == 0).unwrap_or(0)]);
    let remote = if m.starts_with(r"\\") {
        Some(m.clone())
    } else if unsafe { windows_sys::Win32::Storage::FileSystem::GetDriveTypeW(mount.as_ptr()) } == 4 {
        crate::net::mapped_drives().into_iter().find(|(l, _)| m.to_ascii_uppercase().starts_with(&l.to_ascii_uppercase())).map(|(_, r)| r)
    } else {
        None
    };
    if let Some(unc) = remote {
        // SMB reports the serial number of the server's volume: equal to a local volume's
        // serial = most likely a share of this PC (by any name or address).
        let serial = |root: &[u16]| -> Option<u32> {
            let mut sn = 0u32;
            let ok = unsafe {
                windows_sys::Win32::Storage::FileSystem::GetVolumeInformationW(root.as_ptr(), null_mut(), 0, &mut sn, null_mut(), null_mut(), null_mut(), 0)
            };
            (ok != 0).then_some(sn)
        };
        match serial(&mount) {
            // The rescue environment shares nothing itself; PCs restored from one image have equal serials.
            Some(_) if crate::pe::is_winpe() && !m.starts_with(r"\\?\") && !m.starts_with(r"\\.\") => return Ok(Vec::new()),
            Some(sn) => {
                let mut disks = Vec::new();
                for (guid, ext) in all_volumes() {
                    let root = wide(&format!("{}\\", guid.trim_end_matches('\\')));
                    if serial(&root) == Some(sn) {
                        match ext {
                            Ok(v) => disks.extend(v.iter().map(|e| e.disk)),
                            Err(e) if has_no_disk(&guid, &e) => {}
                            Err(e) => return Err(io_err(format!("cannot find out on which disk the volume {guid} is: {e}"))),
                        }
                    }
                }
                return Ok(disks);
            }
            None if crate::net::is_this_pc(&unc) => {
                return Err(io_err(format!("{} is a network path to this PC itself; use its local path instead", path.display())));
            }
            None => return Ok(Vec::new()),
        }
    }
    unsafe {
        if GetVolumeNameForVolumeMountPointW(mount.as_ptr(), vol.as_mut_ptr(), vol.len() as u32) == 0 {
            return Err(last_error());
        }
    }
    let n = vol.iter().position(|&c| c == 0).unwrap_or(0);
    let guid = String::from_utf16_lossy(&vol[..n]);
    Ok(volume_extents(guid.trim_end_matches('\\'))?.iter().map(|e| e.disk).collect())
}

/// `HKLM\SYSTEM\Setup\SystemPartition`, e.g. `\Device\HarddiskVolume1` (the ESP / active partition).
fn system_partition_device() -> Option<String> {
    reg_sz("SYSTEM\\Setup", "SystemPartition")
}

/// A REG_DWORD value under HKLM, `None` if missing or unreadable.
pub(crate) fn reg_dword(key: &str, val: &str) -> Option<u32> {
    read_dword(key, val).ok().flatten()
}

/// A REG_DWORD value under HKLM, `None` if there is none (no such key, value or another type).
pub(crate) fn read_dword(key: &str, val: &str) -> io::Result<Option<u32>> {
    let (key, val) = (wide(key), wide(val));
    let (mut v, mut len) = (0u32, 4u32);
    // SAFETY: the strings are NUL-terminated and outlive the call; `v` is writable for `len` = 4 bytes.
    let rc = unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), val.as_ptr(), RRF_RT_REG_DWORD, null_mut(), &mut v as *mut u32 as *mut _, &mut len) };
    match rc {
        0 => Ok(Some(v)),
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND | ERROR_UNSUPPORTED_TYPE => Ok(None),
        e => Err(io::Error::from_raw_os_error(e as i32)),
    }
}

/// Whether a key exists under HKLM.
pub(crate) fn key_exists(key: &str) -> io::Result<bool> {
    let mut h = null_mut();
    // SAFETY: the name is NUL-terminated and outlives the call; `h` is a valid out pointer.
    match unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, wide(key).as_ptr(), 0, KEY_READ, &mut h) } {
        0 => {
            // SAFETY: the key was opened above and is closed once.
            unsafe { RegCloseKey(h) };
            Ok(true)
        }
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok(false),
        e => Err(io::Error::from_raw_os_error(e as i32)),
    }
}

/// A REG_SZ value under HKLM, `None` if missing.
pub(crate) fn reg_sz(key: &str, val: &str) -> Option<String> {
    let key = wide(key);
    let val = wide(val);
    let mut buf = [0u16; 260];
    let mut len = (buf.len() * 2) as u32;
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            val.as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            buf.as_mut_ptr() as *mut _,
            &mut len,
        )
    };
    if rc != 0 {
        return None;
    }
    let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
    Some(String::from_utf16_lossy(&buf[..n]))
}

/// Disks that must never be a restore target, with the reason. Errors resolving a reason
/// are reported as `None` disk so the caller can refuse to continue.
pub fn protected_disks(image: &Path) -> (BTreeMap<u32, Vec<String>>, Vec<String>) {
    let mut out: BTreeMap<u32, Vec<String>> = BTreeMap::new();
    let mut problems = Vec::new();
    let mut add = |what: &str, r: io::Result<Vec<u32>>| match r {
        Ok(ds) => {
            for d in ds {
                out.entry(d).or_default().push(what.to_string());
            }
        }
        Err(e) => problems.push(format!("cannot locate the disk of the {what}: {e}")),
    };
    // In WinPE these live on the X: ramdisk and resolve to no disk (Ok(empty) or error).
    let windir = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
    match disks_of_path(Path::new(&windir)) {
        Err(_) if windir.to_ascii_uppercase().starts_with("X:") => {}
        r => add("running Windows", r),
    }
    add("image file", disks_of_path(image));
    if let Ok(exe) = std::env::current_exe() {
        match disks_of_path(&exe) {
            Err(_) if exe.to_string_lossy().to_ascii_uppercase().starts_with("X:") => {}
            r => add("running program", r),
        }
    }
    if let Some(dev) = system_partition_device() {
        let p = format!("\\\\.\\GLOBALROOT{dev}");
        match volume_extents(&p) {
            Ok(v) => add("system (boot) partition", Ok(v.iter().map(|e| e.disk).collect())),
            Err(_) if windir.to_ascii_uppercase().starts_with("X:") => {}
            Err(e) => add("system (boot) partition", Err(e)),
        }
    }
    // The rescue stick (found by its marker file), in WinPE and on a desktop alike.
    add("rescue media", crate::pe::media_disks());
    // WinPE also records the drive it booted from (absent on PXE boots). If the stick was
    // pulled after boot the path no longer resolves: nothing left to protect.
    if crate::pe::is_winpe() {
        if let Some(src) = crate::pe::boot_source_drive() {
            if let Ok(ds) = disks_of_path(Path::new(&src)) {
                add("rescue media (boot source)", Ok(ds));
            }
        }
    }
    (out, problems)
}

/// Volumes with at least one extent on disk `n` (GUID paths with trailing backslash). An error
/// when a volume does not say where it is: it could be on this disk.
pub fn volumes_on_disk(n: u32) -> io::Result<Vec<String>> {
    Ok(volumes_on_disks()?
        .into_iter()
        .filter(|(_, ext)| ext.iter().any(|e| e.disk == n))
        .map(|(g, _)| g)
        .collect())
}

/// `volumes_on_disk` for a check: an error becomes a refusal.
pub(crate) fn volumes_or_refusal(n: u32, refusals: &mut Vec<String>) -> Vec<String> {
    volumes_on_disk(n).unwrap_or_else(|e| {
        refusals.push(format!("the volumes on disk {n} cannot be determined: {e}"));
        Vec::new()
    })
}

pub struct TargetCheck {
    pub disk: DiskInfo,
    pub volumes: Vec<String>,
    /// Non-empty = refuse.
    pub refusals: Vec<String>,
    pub warnings: Vec<String>,
}

pub struct CheckOptions {
    pub allow_physical: bool,
}

/// Read-only check of disk `n` as a target for an image with `image_sector` sectors.
/// `fits(target_size)` asks the layout planner; `Err` is a refusal, `Ok` gives notes.
pub fn check_target(
    n: u32,
    image: &Path,
    image_sector: u32,
    fits: &mut dyn FnMut(u64) -> Result<Vec<String>, String>,
    opts: &CheckOptions,
) -> io::Result<TargetCheck> {
    let disk = query_disk(n)?;
    let mut refusals = Vec::new();
    let mut warnings = Vec::new();
    let (prot, problems) = protected_disks(image);
    if let Some(why) = prot.get(&n) {
        refusals.push(format!("disk {n} holds the {}", why.join(", ")));
    }
    refusals.extend(problems);
    if disk.bus_type != BUS_FILE_BACKED_VIRTUAL && !opts.allow_physical {
        refusals.push(format!(
            "disk {n} is a physical {} disk; only virtual disks (VHD/VHDX) are allowed without --allow-physical",
            disk.bus_name()
        ));
    }
    if disk.sector_size != image_sector {
        refusals.push(format!(
            "logical sector size differs (target {} B, image {} B)",
            disk.sector_size, image_sector
        ));
    } else {
        match fits(disk.size) {
            Ok(notes) => warnings.extend(notes),
            Err(e) => refusals.push(format!("layout: {e}")),
        }
    }
    let volumes = volumes_or_refusal(n, &mut refusals);
    Ok(TargetCheck { volumes, disk, refusals, warnings })
}

/// A locked, writable physical disk. Implements `SectorDevice` for `imgcore::AlignedSink`.
pub struct DiskTarget {
    // Drop closes `dev` before releasing `locks`.
    dev: Option<Handle>,
    locks: Vec<Handle>,
    size: u64,
    sector: usize,
    flushed: bool,
    /// `flush` makes the data durable but leaves the layout re-read (which lets Windows see
    /// and mount the new volumes) to `close`, so a read-back can run while nothing else can
    /// touch the disk.
    defer_update: bool,
    /// Largest single read/write that works (0 = any). Lowered when the disk (typically a
    /// USB bridge) reports success but transfers nothing for large requests.
    max_io: usize,
}

impl Drop for DiskTarget {
    /// On an aborted restore, still flush and re-read the layout before the locks go,
    /// so half-written old volumes do not remount on the stale layout. A deferred layout
    /// re-read also happens here, before the locks go.
    fn drop(&mut self) {
        if let Some(h) = self.dev.take() {
            if !self.flushed {
                unsafe { FlushFileBuffers(h.0) };
                let _ = ioctl(&h, IOCTL_DISK_UPDATE_PROPERTIES, &[], &mut []);
                eprintln!("warning: restore did not finish; the target disk is now inconsistent");
                crate::trace::line("target", "closed unfinished: the disk is inconsistent");
            } else if self.defer_update {
                let _ = ioctl(&h, IOCTL_DISK_UPDATE_PROPERTIES, &[], &mut []);
            }
        }
        self.locks.clear();
    }
}

impl DiskTarget {
    /// Locks and dismounts every volume on the disk, then opens it for unbuffered writes.
    /// Call only after `check_target` returned no refusals and the user confirmed.
    pub fn open(check: &TargetCheck) -> io::Result<DiskTarget> {
        if !check.refusals.is_empty() {
            return Err(io_err("target check has refusals".into()));
        }
        let n = check.disk.number;
        // Disk numbers are reused: make sure #n is still the disk that was checked.
        if volumes_on_disk(n)? != check.volumes {
            return Err(io_err(format!("the volumes on disk {n} changed since the check; nothing was written")));
        }
        let mut locks = Vec::new();
        for v in &check.volumes {
            let p = v.trim_end_matches('\\');
            let h = open(p, GENERIC_READ | GENERIC_WRITE, 0)
                .map_err(|e| io_err(format!("cannot open volume {v}: {e}")))?;
            // A freshly mounted volume is often opened briefly by Explorer/antivirus: retry, never force.
            let mut tries = 0;
            loop {
                match ioctl(&h, FSCTL_LOCK_VOLUME, &[], &mut []) {
                    Ok(_) => break,
                    Err(e) if tries < 4 => {
                        crate::trace::line("target", &format!("lock {v} try={} err={}", tries + 1, e.raw_os_error().unwrap_or(-1)));
                        tries += 1;
                        std::thread::sleep(std::time::Duration::from_secs(1));
                    }
                    Err(e) => {
                        return Err(io_err(format!("cannot lock volume {v} (files open on it?): {e}")));
                    }
                }
            }
            ioctl(&h, FSCTL_DISMOUNT_VOLUME, &[], &mut [])
                .map_err(|e| io_err(format!("cannot dismount volume {v}: {e}")))?;
            locks.push(h);
        }
        let dev = open(&disk_path(n), GENERIC_READ | GENERIC_WRITE, FLAG_NO_BUFFERING | FLAG_WRITE_THROUGH)?;
        // Re-query identity and layout on the very handle we will write through.
        let now = query_handle(&dev, n)?;
        if now != check.disk {
            return Err(io_err(format!(
                "disk {n} is not the disk that was checked (identity or layout changed); nothing was written"
            )));
        }
        crate::trace::line("target", &format!("open disk={n} volumes_locked={}", locks.len()));
        Ok(DiskTarget {
            dev: Some(dev),
            locks,
            size: check.disk.size,
            sector: check.disk.sector_size as usize,
            flushed: false,
            defer_update: false,
            max_io: 0,
        })
    }

    /// Note for the log when large transfers had to be split (see `max_io`).
    pub fn io_note(&self) -> Option<String> {
        (self.max_io != 0).then(|| {
            format!(
                "note: this disk (or its USB adapter) does not take large transfers; it is written {} at a time (slower)",
                crate::jobs::fmt_bytes(self.max_io as u64)
            )
        })
    }

    /// Next smaller transfer size after one that moved nothing, or None at one sector.
    fn smaller_io(&self) -> Option<usize> {
        match self.max_io {
            0 => Some(256 << 10),
            m if m > (64 << 10) => Some(64 << 10),
            m if m > self.sector => Some(self.sector),
            _ => None,
        }
    }

    fn make_online_writable(&mut self) -> io::Result<Vec<String>> {
        clear_disk_marks(self.h()?)
    }

    /// From now on `flush` only makes the data durable; Windows re-reads the new layout in
    /// `close` (still before the volume locks go). For a read-back between the two.
    pub fn defer_layout_update(&mut self) {
        self.defer_update = true;
    }

    /// Closes the disk handle, then releases the volume locks (after `flush`).
    pub fn close(self) {
        drop(self);
    }

    /// Replaces the partition table with a new, empty-disk GPT holding `parts`
    /// (offset, length, type GUID, name), all 1 MiB-aligned. The first MiB of every new
    /// partition is zeroed first so no old filesystem remounts on it. Then flushes and makes
    /// Windows re-read the layout while the old volumes are still locked.
    pub fn write_new_gpt(&mut self, parts: &[(u64, u64, GUID, &str)]) -> io::Result<()> {
        use windows_sys::Win32::System::Ioctl::*;
        for (off, len, _, _) in parts {
            if off % MIB != 0 || len % MIB != 0 || off + len > self.size {
                return Err(io_err(format!("bad partition {off}+{len}")));
            }
            let mut z = AlignedBuf::new(MIB as usize);
            self.write_sectors(*off, z.as_mut_slice())?;
        }
        let h = self.h()?;
        let mut create: CREATE_DISK = unsafe { std::mem::zeroed() };
        create.PartitionStyle = PARTITION_STYLE_GPT;
        create.Anonymous.Gpt = CREATE_DISK_GPT { DiskId: new_guid(), MaxPartitionCount: 128 };
        let cb = unsafe {
            std::slice::from_raw_parts(&create as *const _ as *const u8, std::mem::size_of::<CREATE_DISK>())
        };
        ioctl(h, IOCTL_DISK_CREATE_DISK, cb, &mut []).map_err(|e| io_err(format!("creating the GPT failed: {e}")))?;
        ioctl(h, IOCTL_DISK_UPDATE_PROPERTIES, &[], &mut [])?;

        // Read back the usable range CREATE_DISK chose, then set our entries.
        let mut cur = vec![0u8; 64 * 1024];
        ioctl(h, IOCTL_DISK_GET_DRIVE_LAYOUT_EX, &[], &mut cur)?;
        let cur_li = unsafe { &*(cur.as_ptr() as *const DRIVE_LAYOUT_INFORMATION_EX) };
        let gpt = unsafe { cur_li.Anonymous.Gpt };
        let usable_end = gpt.StartingUsableOffset as u64 + gpt.UsableLength as u64;
        for (off, len, _, _) in parts {
            if *off < gpt.StartingUsableOffset as u64 || off + len > usable_end {
                return Err(io_err(format!("partition {off}+{len} is outside the usable area")));
            }
        }
        let hdr = std::mem::offset_of!(DRIVE_LAYOUT_INFORMATION_EX, PartitionEntry);
        let esz = std::mem::size_of::<PARTITION_INFORMATION_EX>();
        let mut buf = vec![0u8; hdr + esz * parts.len().max(1)];
        let li = unsafe { &mut *(buf.as_mut_ptr() as *mut DRIVE_LAYOUT_INFORMATION_EX) };
        li.PartitionStyle = PARTITION_STYLE_GPT as u32;
        li.PartitionCount = parts.len() as u32;
        li.Anonymous.Gpt = gpt;
        for (i, (off, len, ty, name)) in parts.iter().enumerate() {
            let e = unsafe { &mut *(buf.as_mut_ptr().add(hdr + i * esz) as *mut PARTITION_INFORMATION_EX) };
            e.PartitionStyle = PARTITION_STYLE_GPT;
            e.StartingOffset = *off as i64;
            e.PartitionLength = *len as i64;
            e.PartitionNumber = i as u32 + 1;
            e.RewritePartition = 1;
            let mut g: PARTITION_INFORMATION_GPT = unsafe { std::mem::zeroed() };
            g.PartitionType = *ty;
            g.PartitionId = new_guid();
            for (j, ch) in name.encode_utf16().take(35).enumerate() {
                g.Name[j] = ch;
            }
            e.Anonymous.Gpt = g;
        }
        let h = self.h()?;
        ioctl(h, IOCTL_DISK_SET_DRIVE_LAYOUT_EX, &buf, &mut []).map_err(|e| io_err(format!("writing the partition table failed: {e}")))?;
        // Only now: earlier, the old volumes would come online unlocked.
        for note in self.make_online_writable()? {
            crate::trace::line("target", &note);
        }
        self.flush()
    }

    /// Erases the partition table and writes a new MBR one with `parts` (offset, length, type,
    /// active). Order matters on removable media: while the old volumes are locked, Windows'
    /// offline / read-only marks are cleared and the partition starts and the end of the disk
    /// zeroed; then the new table is written in one go (CREATE_DISK only for a non-MBR disk,
    /// immediately followed by the layout, no re-read in between). A removable disk that
    /// Windows sees without partitions even for a moment gets a whole-disk "superfloppy"
    /// volume, and the new partitions then stay offline. Returns notes for the log.
    pub fn write_new_mbr(&mut self, parts: &[(u64, u64, u8, bool)]) -> io::Result<Vec<String>> {
        use windows_sys::Win32::System::Ioctl::*;
        if parts.is_empty() || parts.len() > 4 {
            return Err(io_err("an MBR holds 1 to 4 primary partitions".into()));
        }
        for (off, len, _, _) in parts {
            if off % MIB != 0 || len % MIB != 0 || *off < MIB || off + len > self.size || off + len > (1u64 << 32) * self.sector as u64 {
                return Err(io_err(format!("bad partition {off}+{len}")));
            }
        }
        let mut notes = self.make_online_writable()?;
        // The first MiB: old MBR and, behind it, an old GPT header + entries. Windows reads a
        // stale GPT behind an MBR as partition attributes (it made a stick's partitions offline
        // and hidden, and silently dropped raw writes into them). Outside any partition, so
        // never blocked.
        let mut z = AlignedBuf::new(MIB as usize);
        self.write_sectors(0, z.as_mut_slice())?;
        // Old file system starts at the new partition offsets (best effort: Windows may block
        // writes into an old partition; format overwrites them anyway).
        for (off, _, _, _) in parts {
            let keep = self.max_io;
            if self.write_sectors(*off, z.as_mut_slice()).is_err() {
                self.max_io = keep;
            }
        }
        // Clear the old backup GPT at the end. Some USB bridges report a slightly larger size
        // than the drive has: then the end is written sector by sector up to where it fails.
        let tail = (self.size / MIB).saturating_sub(1) * MIB;
        if tail >= MIB && parts.iter().all(|(off, len, _, _)| off + len <= tail) {
            let mut z = AlignedBuf::new((self.size - tail) as usize);
            // A failure here is about the end of the disk, not the transfer size.
            let keep = self.max_io;
            if self.write_sectors(tail, z.as_mut_slice()).is_err() {
                self.max_io = keep;
                let s = self.sector;
                let mut at = tail;
                while at < self.size {
                    if self.write_sectors(at, &z.as_mut_slice()[..s]).is_err() {
                        self.max_io = keep;
                        notes.push(format!(
                            "note: the last {} of the disk cannot be written (its USB adapter reports a slightly larger size than the drive has); that area is not used",
                            crate::jobs::fmt_bytes(self.size - at)
                        ));
                        break;
                    }
                    at += s as u64;
                }
            }
        }
        let h = self.h()?;
        let signature = new_guid().data1 | 1;
        let mut cur = vec![0u8; 64 * 1024];
        let is_mbr = ioctl(h, IOCTL_DISK_GET_DRIVE_LAYOUT_EX, &[], &mut cur).is_ok()
            && unsafe { (*(cur.as_ptr() as *const DRIVE_LAYOUT_INFORMATION_EX)).PartitionStyle } == PARTITION_STYLE_MBR as u32;
        if !is_mbr {
            let mut create: CREATE_DISK = unsafe { std::mem::zeroed() };
            create.PartitionStyle = PARTITION_STYLE_MBR;
            create.Anonymous.Mbr = CREATE_DISK_MBR { Signature: signature };
            let cb = unsafe { std::slice::from_raw_parts(&create as *const _ as *const u8, std::mem::size_of::<CREATE_DISK>()) };
            ioctl(h, IOCTL_DISK_CREATE_DISK, cb, &mut []).map_err(|e| io_err(format!("creating the MBR failed: {e}")))?;
        }
        // MBR layouts are passed in groups of 4 entries; all 4 rewritten (old ones cleared).
        let hdr = std::mem::offset_of!(DRIVE_LAYOUT_INFORMATION_EX, PartitionEntry);
        let esz = std::mem::size_of::<PARTITION_INFORMATION_EX>();
        let mut buf = vec![0u8; hdr + esz * 4];
        let li = unsafe { &mut *(buf.as_mut_ptr() as *mut DRIVE_LAYOUT_INFORMATION_EX) };
        li.PartitionStyle = PARTITION_STYLE_MBR as u32;
        li.PartitionCount = 4;
        li.Anonymous.Mbr = DRIVE_LAYOUT_INFORMATION_MBR { Signature: signature, CheckSum: 0 };
        for i in 0..4 {
            let e = unsafe { &mut *(buf.as_mut_ptr().add(hdr + i * esz) as *mut PARTITION_INFORMATION_EX) };
            e.PartitionStyle = PARTITION_STYLE_MBR;
            e.RewritePartition = 1;
            if let Some((off, len, ty, active)) = parts.get(i) {
                e.StartingOffset = *off as i64;
                e.PartitionLength = *len as i64;
                e.PartitionNumber = i as u32 + 1;
                let mut m: PARTITION_INFORMATION_MBR = unsafe { std::mem::zeroed() };
                m.PartitionType = *ty;
                m.BootIndicator = *active as _;
                m.RecognizedPartition = 1 as _;
                m.HiddenSectors = (*off / self.sector as u64) as u32;
                e.Anonymous.Mbr = m;
            }
        }
        ioctl(h, IOCTL_DISK_SET_DRIVE_LAYOUT_EX, &buf, &mut []).map_err(|e| io_err(format!("writing the partition table failed: {e}")))?;
        self.flush()?;
        notes.extend(self.io_note());
        Ok(notes)
    }

    fn h(&self) -> io::Result<&Handle> {
        self.dev.as_ref().ok_or_else(|| io_err("disk target is closed".into()))
    }
}

impl SectorDevice for DiskTarget {
    fn sector_size(&self) -> usize {
        self.sector
    }
    fn size(&self) -> u64 {
        self.size
    }
    fn read_sectors(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let mut done = 0;
        while done < buf.len() {
            let want = if self.max_io > 0 { (buf.len() - done).min(self.max_io) } else { buf.len() - done };
            let n = read_at(self.h()?, offset + done as u64, &mut buf[done..done + want])?;
            if n > 0 && n % self.sector == 0 {
                done += n;
                continue;
            }
            match self.smaller_io() {
                Some(m) => self.max_io = m,
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        format!("short read from target at offset {} ({n} of {want} bytes read, even one sector at a time)", offset + done as u64),
                    ))
                }
            }
        }
        Ok(())
    }
    fn write_sectors(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
        // Some USB bridges report success but move nothing for large transfers: then the
        // transfer size is lowered (256 KiB, 64 KiB, one sector) and kept for the rest.
        let mut done = 0;
        while done < buf.len() {
            let want = if self.max_io > 0 { (buf.len() - done).min(self.max_io) } else { buf.len() - done };
            let n = write_at(self.h()?, offset + done as u64, &buf[done..done + want])?;
            if n > 0 && n % self.sector == 0 {
                done += n;
                continue;
            }
            match self.smaller_io() {
                Some(m) => self.max_io = m,
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        format!(
                            "short write to target at offset {} ({n} of {want} bytes written, even one sector at a time): Windows or the disk \
                             (or its USB adapter) drops what is written there. Unplug the disk, plug it in again and retry; else try another USB port, cable or adapter",
                            offset + done as u64
                        ),
                    ))
                }
            }
        }
        Ok(())
    }
    /// Flush, then make Windows re-read the (new) partition table while volumes stay locked
    /// (deferred to `close` after `defer_layout_update`).
    fn flush(&mut self) -> io::Result<()> {
        let h = self.h()?;
        if unsafe { FlushFileBuffers(h.0) } == 0 {
            return Err(last_error());
        }
        if !self.defer_update {
            ioctl(h, IOCTL_DISK_UPDATE_PROPERTIES, &[], &mut [])?;
        }
        self.flushed = true;
        Ok(())
    }
}

const IOCTL_DISK_GET_DRIVE_LAYOUT_EX: u32 = 0x0007_0050;

/// Opens the disk of `expected` for writing; the identity is checked on that same handle.
fn open_same(expected: &DiskInfo) -> Result<(Handle, DiskInfo), String> {
    let n = expected.number;
    let h = open(&disk_path(n), GENERIC_READ | GENERIC_WRITE, 0).map_err(|e| format!("cannot open disk {n}: {e}"))?;
    let now = query_handle(&h, n).map_err(|e| format!("cannot re-check disk {n}: {e}"))?;
    if !now.same_device(expected) {
        return Err(format!("disk {n} is no longer the target disk; not changing it"));
    }
    Ok((h, now))
}

/// Changes the GPT type of the partition at `offset` on disk `expected.number` (identity
/// re-checked first). Used to turn a freshly prepared FAT32 partition into the EFI system
/// partition after it was formatted and given boot files (Windows does not mount ESPs).
pub fn set_gpt_type(expected: &DiskInfo, offset: u64, ty: GUID) -> Result<(), String> {
    use windows_sys::Win32::System::Ioctl::*;
    let n = expected.number;
    let (h, _) = open_same(expected)?;
    let mut cur = vec![0u8; 64 * 1024];
    ioctl(&h, IOCTL_DISK_GET_DRIVE_LAYOUT_EX, &[], &mut cur).map_err(|e| e.to_string())?;
    let li = unsafe { &*(cur.as_ptr() as *const DRIVE_LAYOUT_INFORMATION_EX) };
    if li.PartitionStyle as i32 != PARTITION_STYLE_GPT {
        return Err(format!("disk {n} is not GPT"));
    }
    let hdr = std::mem::offset_of!(DRIVE_LAYOUT_INFORMATION_EX, PartitionEntry);
    let esz = std::mem::size_of::<PARTITION_INFORMATION_EX>();
    let count = li.PartitionCount as usize;
    let mut buf = cur[..hdr + esz * count].to_vec();
    let li2 = unsafe { &mut *(buf.as_mut_ptr() as *mut DRIVE_LAYOUT_INFORMATION_EX) };
    let first = li2.PartitionEntry.as_mut_ptr();
    let mut found = false;
    for i in 0..count {
        let p = unsafe { &mut *first.add(i) };
        if p.StartingOffset as u64 == offset {
            p.Anonymous.Gpt.PartitionType = ty;
            found = true;
        }
        p.RewritePartition = 1;
    }
    if !found {
        return Err(format!("no partition at offset {offset} on disk {n}"));
    }
    ioctl(&h, IOCTL_DISK_SET_DRIVE_LAYOUT_EX, &buf, &mut []).map_err(|e| format!("changing the partition type failed: {e}"))?;
    let _ = ioctl(&h, IOCTL_DISK_UPDATE_PROPERTIES, &[], &mut []);
    Ok(())
}

/// A random (version 4) GUID.
pub fn new_guid() -> GUID {
    use std::hash::{BuildHasher, Hasher};
    let mut words = [0u64; 2];
    for (i, w) in words.iter_mut().enumerate() {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(i as u64);
        h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
        *w = h.finish();
    }
    let v = ((words[0] as u128) << 64 | words[1] as u128) & !(0xF000u128 << 64) | (0x4000u128 << 64);
    let v = v & !(0xC000u128 << 48) | (0x8000u128 << 48);
    GUID::from_u128(v)
}
const IOCTL_DISK_GROW_PARTITION: u32 = 0x0007_C0D0;
const FSCTL_EXTEND_VOLUME: u32 = 0x0009_00F0;
const MIB: u64 = 1 << 20;

/// End of the GPT usable area (`StartingUsableOffset + UsableLength`), or None if not GPT.
fn gpt_usable_end(h: &Handle) -> Option<u64> {
    use windows_sys::Win32::System::Ioctl::{DRIVE_LAYOUT_INFORMATION_EX, PARTITION_STYLE_GPT};
    let mut buf = vec![0u8; 64 * 1024];
    ioctl(h, IOCTL_DISK_GET_DRIVE_LAYOUT_EX, &[], &mut buf).ok()?;
    let li = unsafe { &*(buf.as_ptr() as *const DRIVE_LAYOUT_INFORMATION_EX) };
    if li.PartitionStyle as i32 != PARTITION_STYLE_GPT {
        return None;
    }
    let g = unsafe { &li.Anonymous.Gpt };
    Some(g.StartingUsableOffset as u64 + g.UsableLength as u64)
}

/// The mounted volume (GUID path, no trailing backslash) whose extent starts at `offset` on
/// disk `n`. Waits up to ~10 s: right after a restore Windows is still remounting.
pub fn volume_at(n: u32, offset: u64) -> Option<String> {
    for _ in 0..20 {
        if let Some(v) = volume_now(n, offset) {
            return Some(v);
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    None
}

/// Like `volume_at`, without waiting.
pub fn volume_now(n: u32, offset: u64) -> Option<String> {
    all_volumes()
        .into_iter()
        .find(|(_, ext)| matches!(ext, Ok(v) if v.iter().any(|e| e.disk == n && e.offset == offset)))
        .map(|(guid, _)| guid.trim_end_matches('\\').to_string())
}

/// After a restore with free space behind it: extends the partition at `offset` on disk `n`
/// up to the next partition (or the end of the usable area), 1 MiB-aligned, then extends its
/// NTFS filesystem. Native calls only (IOCTL_DISK_GROW_PARTITION + FSCTL_EXTEND_VOLUME, as
/// diskpart does), so it works in WinPE without PowerShell.
/// Returns a one-line result; `Err` explains why it was skipped.
pub fn extend_partition(expected: &DiskInfo, offset: u64) -> Result<String, String> {
    let n = expected.number;
    let (h, now) = open_same(expected)?;
    let manual = format!("extend it later in Disk Management (Extend Volume) or with diskpart (disk {n}, partition at {offset})");
    let part = now
        .partitions
        .iter()
        .find(|p| p.offset == offset)
        .cloned()
        .ok_or_else(|| format!("no partition at offset {offset} on disk {n}; {manual}"))?;
    let cur_end = part.offset + part.len;
    let limit = now
        .partitions
        .iter()
        .filter(|p| p.offset > part.offset)
        .map(|p| p.offset)
        .min()
        .or_else(|| gpt_usable_end(&h))
        .unwrap_or(now.size);
    // An MBR counts sectors in 32 bits.
    let limit = if now.style == Style::Mbr { limit.min((1 << 32) * now.sector_size as u64) } else { limit };
    let new_end = limit / MIB * MIB;
    if new_end <= cur_end {
        return Ok(format!("partition at {offset} already uses all free space"));
    }
    // Find the filesystem first: if the volume is not mounted (offline disk, e.g. a disk-ID
    // collision), change nothing rather than leave a grown partition with a small filesystem.
    let vol = volume_at(n, offset).ok_or_else(|| {
        format!("the volume of the partition at {offset} on disk {n} is not mounted (disk offline?); {manual}")
    })?;
    let grow = new_end - cur_end;
    let mut input = [0u8; 16]; // DISK_GROW_PARTITION { u32 PartitionNumber; (pad); i64 BytesToGrow }
    input[0..4].copy_from_slice(&part.number.to_le_bytes());
    input[8..16].copy_from_slice(&(grow as i64).to_le_bytes());
    ioctl(&h, IOCTL_DISK_GROW_PARTITION, &input, &mut [])
        .map_err(|e| format!("growing partition {} failed: {e}; {manual}", part.number))?;
    let _ = ioctl(&h, IOCTL_DISK_UPDATE_PROPERTIES, &[], &mut []);
    drop(h);
    // NTFS: the new size in sectors of the volume.
    let sectors = (new_end - part.offset) / expected.sector_size as u64;
    let mut last = None;
    for _ in 0..10 {
        let r = open(&vol, GENERIC_READ | GENERIC_WRITE, 0)
            .and_then(|vh| ioctl(&vh, FSCTL_EXTEND_VOLUME, &(sectors as i64).to_le_bytes(), &mut []));
        match r {
            Ok(_) => {
                return Ok(format!("partition at {offset} extended from {} to {} bytes", part.len, new_end - part.offset));
            }
            Err(e) => last = Some(e),
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    Err(format!(
        "the partition was grown but the filesystem could not be extended: {}; {manual}",
        last.map(|e| e.to_string()).unwrap_or_default()
    ))
}

/// Windows' "offline" / "read-only" disk attributes, cleared (persistently) if set. The
/// disk is about to be erased: an offline disk would not show its new partitions.
pub(crate) fn clear_disk_marks(h: &Handle) -> io::Result<Vec<String>> {
    use windows_sys::Win32::System::Ioctl::{DISK_ATTRIBUTE_OFFLINE, DISK_ATTRIBUTE_READ_ONLY, IOCTL_DISK_GET_DISK_ATTRIBUTES, IOCTL_DISK_SET_DISK_ATTRIBUTES};
    #[repr(C)]
    struct SetAttr {
        version: u32,
        persist: u8,
        r1: [u8; 3],
        attributes: u64,
        mask: u64,
        r2: [u32; 4],
    }
    let mut get = [0u8; 16];
    if ioctl(h, IOCTL_DISK_GET_DISK_ATTRIBUTES, &[], &mut get).is_err() {
        return Ok(Vec::new());
    }
    let attrs = u64::from_le_bytes(get[8..16].try_into().unwrap());
    let mask = attrs & (DISK_ATTRIBUTE_OFFLINE | DISK_ATTRIBUTE_READ_ONLY);
    if mask == 0 {
        return Ok(Vec::new());
    }
    let set = SetAttr { version: std::mem::size_of::<SetAttr>() as u32, persist: 1, r1: [0; 3], attributes: 0, mask, r2: [0; 4] };
    let b = unsafe { std::slice::from_raw_parts(&set as *const _ as *const u8, std::mem::size_of::<SetAttr>()) };
    ioctl(h, IOCTL_DISK_SET_DISK_ATTRIBUTES, b, &mut []).map_err(|e| io_err(format!("cannot make the disk online and writable: {e}")))?;
    let mut v = Vec::new();
    if mask & DISK_ATTRIBUTE_OFFLINE != 0 {
        v.push("note: the disk was set offline in Windows; it was brought online".into());
    }
    if mask & DISK_ATTRIBUTE_READ_ONLY != 0 {
        v.push("note: the disk was marked read-only in Windows; that mark was cleared".into());
    }
    Ok(v)
}

/// Clears Windows' offline / read-only marks of disk `n` (to be erased) before its volumes
/// are locked: a read-only disk's volumes cannot be locked for writing.
pub fn clear_offline_readonly(n: u32) -> io::Result<Vec<String>> {
    let h = open(&disk_path(n), GENERIC_READ | GENERIC_WRITE, 0)?;
    clear_disk_marks(&h)
}

/// Resets Windows' partition attributes (hidden, offline, read-only, no drive letter) of
/// partitions 1..=`count` of disk `n`, persistently. For an MBR disk Windows keeps them in
/// the registry, and it took them from a stale GPT left behind an MBR: such partitions stay
/// offline (no volume, raw writes into them dropped) even after the disk is rewritten. Setting
/// them also makes Windows bring the partitions online. Returns one error line per failure.
pub fn reset_partition_attributes(n: u32, count: usize) -> Vec<String> {
    // ntdddisk.h: CTL_CODE(IOCTL_DISK_BASE, 0x3b, METHOD_BUFFERED, FILE_READ_ACCESS | FILE_WRITE_ACCESS)
    const IOCTL_DISK_SET_PARTITION_ATTRIBUTES: u32 = 0x0007_C0EC;
    #[repr(C)]
    struct SetPartAttr {
        version: u32,
        persist: u8,
        r1: [u8; 3],
        attributes: u64,
        mask: u64,
    }
    let mut errs = Vec::new();
    for k in 1..=count {
        let path = format!(r"\\?\GLOBALROOT\Device\Harddisk{n}\Partition{k}");
        let r = open(&path, GENERIC_READ | GENERIC_WRITE, 0).and_then(|h| {
            let a = SetPartAttr { version: std::mem::size_of::<SetPartAttr>() as u32, persist: 1, r1: [0; 3], attributes: 0, mask: u64::MAX };
            let b = unsafe { std::slice::from_raw_parts(&a as *const _ as *const u8, std::mem::size_of::<SetPartAttr>()) };
            ioctl(&h, IOCTL_DISK_SET_PARTITION_ATTRIBUTES, b, &mut []).map(|_| ())
        });
        if let Err(e) = r {
            errs.push(format!("partition {k}: resetting its Windows attributes failed: {e}"));
        }
    }
    errs
}

/// MBR disk `n`: offset of the active (boot) partition, if any.
pub fn mbr_active(n: u32) -> io::Result<Option<u64>> {
    use windows_sys::Win32::System::Ioctl::*;
    let h = open(&disk_path(n), GENERIC_READ, 0)?;
    let mut cur = vec![0u8; 64 * 1024];
    ioctl(&h, IOCTL_DISK_GET_DRIVE_LAYOUT_EX, &[], &mut cur)?;
    let li = unsafe { &*(cur.as_ptr() as *const DRIVE_LAYOUT_INFORMATION_EX) };
    if li.PartitionStyle as i32 != PARTITION_STYLE_MBR {
        return Ok(None);
    }
    let first = li.PartitionEntry.as_ptr();
    for i in 0..li.PartitionCount as usize {
        let p = unsafe { &*first.add(i) };
        if unsafe { p.Anonymous.Mbr.PartitionType } != 0 && unsafe { p.Anonymous.Mbr.BootIndicator } as u8 != 0 {
            return Ok(Some(p.StartingOffset as u64));
        }
    }
    Ok(None)
}

/// Marks the partition at `offset` as the only active one on MBR disk `expected.number`
/// (re-checked first). Only the boot flags change.
pub fn set_mbr_active(expected: &DiskInfo, offset: u64) -> Result<(), String> {
    use windows_sys::Win32::System::Ioctl::*;
    let n = expected.number;
    let (h, _) = open_same(expected)?;
    let mut cur = vec![0u8; 64 * 1024];
    ioctl(&h, IOCTL_DISK_GET_DRIVE_LAYOUT_EX, &[], &mut cur).map_err(|e| e.to_string())?;
    let li = unsafe { &*(cur.as_ptr() as *const DRIVE_LAYOUT_INFORMATION_EX) };
    if li.PartitionStyle as i32 != PARTITION_STYLE_MBR {
        return Err(format!("disk {n} is not MBR"));
    }
    let hdr = std::mem::offset_of!(DRIVE_LAYOUT_INFORMATION_EX, PartitionEntry);
    let esz = std::mem::size_of::<PARTITION_INFORMATION_EX>();
    let count = li.PartitionCount as usize;
    let mut buf = cur[..hdr + esz * count].to_vec();
    let li2 = unsafe { &mut *(buf.as_mut_ptr() as *mut DRIVE_LAYOUT_INFORMATION_EX) };
    let first = li2.PartitionEntry.as_mut_ptr();
    let mut found = false;
    for i in 0..count {
        let p = unsafe { &mut *first.add(i) };
        if unsafe { p.Anonymous.Mbr.PartitionType } == 0 {
            continue;
        }
        let on = p.StartingOffset as u64 == offset;
        found |= on;
        p.Anonymous.Mbr.BootIndicator = on as _;
        p.RewritePartition = 1;
    }
    if !found {
        return Err(format!("no partition at offset {offset} on disk {n}"));
    }
    ioctl(&h, IOCTL_DISK_SET_DRIVE_LAYOUT_EX, &buf, &mut []).map_err(|e| format!("marking the partition active failed: {e}"))?;
    let _ = ioctl(&h, IOCTL_DISK_UPDATE_PROPERTIES, &[], &mut []);
    Ok(())
}
