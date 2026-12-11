//! Restore target: safety checks, volume locking and sector-level writes to a physical disk.
//!
//! Order on the write path (DESIGN.md section 5): check -> lock+dismount every volume on the
//! disk (refuse if any lock fails, never force) -> write -> flush -> IOCTL_DISK_UPDATE_PROPERTIES
//! -> only then release the volume locks (else a volume could remount on the stale layout).

use crate::disk::{disk_path, query_disk, query_handle, DiskInfo};
use crate::handle::*;
use crate::volume::{all_volumes, volume_extents};
use imgcore::SectorDevice;
use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::ptr::null_mut;
use windows_sys::Win32::Storage::FileSystem::{
    FlushFileBuffers, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
};
use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};

const FSCTL_LOCK_VOLUME: u32 = 0x0009_0018;
const FSCTL_DISMOUNT_VOLUME: u32 = 0x0009_0020;
const IOCTL_DISK_UPDATE_PROPERTIES: u32 = 0x0007_0140;
const FLAG_WRITE_THROUGH: u32 = 0x8000_0000;
pub const BUS_FILE_BACKED_VIRTUAL: u32 = 15;

fn io_err(msg: String) -> io::Error {
    io::Error::other(msg)
}

/// Disks holding the volume that contains `path` (all extents).
fn disks_of_path(path: &Path) -> io::Result<Vec<u32>> {
    let w = wide(&path.to_string_lossy());
    let mut mount = [0u16; 1024];
    let mut vol = [0u16; 128];
    unsafe {
        if GetVolumePathNameW(w.as_ptr(), mount.as_mut_ptr(), mount.len() as u32) == 0 {
            return Err(last_error());
        }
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
    let key = wide("SYSTEM\\Setup");
    let val = wide("SystemPartition");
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
    // TODO(ISO): in WinPE also protect the boot stick (boot source from the WinPE registry).
    (out, problems)
}

/// Volumes with at least one extent on disk `n` (GUID paths with trailing backslash).
pub fn volumes_on_disk(n: u32) -> Vec<String> {
    all_volumes()
        .into_iter()
        .filter(|(_, ext)| matches!(ext, Ok(v) if v.iter().any(|e| e.disk == n)))
        .map(|(g, _)| g)
        .collect()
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
    pub allow_larger: bool,
}

/// Read-only check of disk `n` as a target for an image of `image_size` bytes / `image_sector`.
pub fn check_target(
    n: u32,
    image: &Path,
    image_size: u64,
    image_sector: u32,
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
    }
    if disk.size < image_size {
        refusals.push(format!("target is smaller than the image disk ({} < {} bytes)", disk.size, image_size));
    } else if disk.size > image_size {
        let msg = "target is larger than the image disk; the backup GPT is not moved to the new end yet";
        if opts.allow_larger {
            warnings.push(msg.into());
        } else {
            refusals.push(format!("{msg} (use --allow-larger)"));
        }
    }
    Ok(TargetCheck { volumes: volumes_on_disk(n), disk, refusals, warnings })
}

/// A locked, writable physical disk. Implements `SectorDevice` for `imgcore::AlignedSink`.
pub struct DiskTarget {
    // Drop closes `dev` before releasing `locks`.
    dev: Option<Handle>,
    locks: Vec<Handle>,
    size: u64,
    sector: usize,
    flushed: bool,
}

impl Drop for DiskTarget {
    /// On an aborted restore, still flush and re-read the layout before the locks go,
    /// so half-written old volumes do not remount on the stale layout.
    fn drop(&mut self) {
        if let Some(h) = self.dev.take() {
            if !self.flushed {
                unsafe { FlushFileBuffers(h.0) };
                let _ = ioctl(&h, IOCTL_DISK_UPDATE_PROPERTIES, &[], &mut []);
                eprintln!("warning: restore did not finish; the target disk is now inconsistent");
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
        if volumes_on_disk(n) != check.volumes {
            return Err(io_err(format!("the volumes on disk {n} changed since the check; nothing was written")));
        }
        let mut locks = Vec::new();
        for v in &check.volumes {
            let p = v.trim_end_matches('\\');
            let h = open(p, GENERIC_READ | GENERIC_WRITE, 0)
                .map_err(|e| io_err(format!("cannot open volume {v}: {e}")))?;
            ioctl(&h, FSCTL_LOCK_VOLUME, &[], &mut [])
                .map_err(|e| io_err(format!("cannot lock volume {v} (files open on it?): {e}")))?;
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
        Ok(DiskTarget {
            dev: Some(dev),
            locks,
            size: check.disk.size,
            sector: check.disk.sector_size as usize,
            flushed: false,
        })
    }

    /// Closes the disk handle, then releases the volume locks (after `flush`).
    pub fn close(self) {
        drop(self);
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
        let n = read_at(self.h()?, offset, buf)?;
        if n != buf.len() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short read from target"));
        }
        Ok(())
    }
    fn write_sectors(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
        let n = write_at(self.h()?, offset, buf)?;
        if n != buf.len() {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "short write to target"));
        }
        Ok(())
    }
    /// Flush, then make Windows re-read the (new) partition table while volumes stay locked.
    fn flush(&mut self) -> io::Result<()> {
        let h = self.h()?;
        if unsafe { FlushFileBuffers(h.0) } == 0 {
            return Err(last_error());
        }
        ioctl(h, IOCTL_DISK_UPDATE_PROPERTIES, &[], &mut [])?;
        self.flushed = true;
        Ok(())
    }
}
