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
    // The rescue stick (found by its marker file), in WinPE and on a desktop alike.
    add("rescue media", Ok(crate::pe::media_disks()));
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
            // A freshly mounted volume is often opened briefly by Explorer/antivirus: retry, never force.
            let mut tries = 0;
            loop {
                match ioctl(&h, FSCTL_LOCK_VOLUME, &[], &mut []) {
                    Ok(_) => break,
                    Err(_) if tries < 4 => {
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

/// After a restore with free space behind it: extends the partition at `offset` on disk `n`
/// (and its filesystem) to the maximum, using the Windows Storage cmdlets.
/// Returns a one-line result; `Err` explains why it was skipped.
pub fn extend_partition(expected: &DiskInfo, offset: u64) -> Result<String, String> {
    let n = expected.number;
    // Same guard as the restore: the number must still name the checked (virtual) disk.
    let now = query_disk(n).map_err(|e| format!("cannot re-check disk {n}: {e}"))?;
    if now.size != expected.size || now.bus_type != expected.bus_type || now.model != expected.model || now.serial != expected.serial {
        return Err(format!("disk {n} is no longer the restored disk; not extending"));
    }
    let script = format!(
        "$ErrorActionPreference='Stop'; Update-Disk -Number {n}; Start-Sleep -Seconds 2; \
         $d = Get-Disk -Number {n}; if ($d.IsOffline) {{ Write-Output \"OFFLINE $($d.OfflineReason)\"; exit 3 }}; \
         $p = Get-Partition -DiskNumber {n} | Where-Object Offset -eq {offset}; \
         if (-not $p) {{ Write-Output 'NOPART'; exit 2 }}; \
         $m = (Get-PartitionSupportedSize -InputObject $p).SizeMax; \
         if ($m -le $p.Size) {{ Write-Output \"NOROOM $($p.Size)\"; exit 0 }}; \
         $old = $p.Size; Resize-Partition -InputObject $p -Size $m; Write-Output \"OK $old $m\""
    );
    let out = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", &script])
        .output()
        .map_err(|e| format!("cannot run PowerShell: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let manual = format!(
        "extend it later: Resize-Partition -DiskNumber {n} -Offset {offset} (or Disk Management > Extend Volume)"
    );
    match out.status.code() {
        Some(0) if text.starts_with("OK ") => {
            let v: Vec<&str> = text.split_whitespace().collect();
            Ok(format!("partition at {offset} extended from {} to {} bytes", v[1], v[2]))
        }
        Some(0) => Ok(format!("partition at {offset} already uses all free space ({text})")),
        Some(3) => Err(format!(
            "disk {n} is offline ({}), probably a disk-ID collision with the source disk still attached; {manual}",
            text.trim_start_matches("OFFLINE ")
        )),
        Some(2) => Err(format!("no partition at offset {offset} on disk {n}; {manual}")),
        _ => Err(format!("extend failed: {text} {err}; {manual}")),
    }
}
