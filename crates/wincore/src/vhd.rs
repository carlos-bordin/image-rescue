//! Test virtual disks (VHDX) through virtdisk.dll: create + attach, detach.
//! Used by the GUI so the owner can make restore targets without PowerShell.

use crate::handle::{wide, Handle};
use std::io;
use std::path::Path;
use std::ptr::{null, null_mut};
use windows_sys::core::GUID;
use windows_sys::Win32::Storage::Vhd::*;

const VENDOR_MICROSOFT: GUID = GUID {
    data1: 0xEC984AEC,
    data2: 0xA0F9,
    data3: 0x47E9,
    data4: [0x90, 0x1F, 0x71, 0x41, 0x5A, 0x66, 0x34, 0x5B],
};

fn vhdx() -> VIRTUAL_STORAGE_TYPE {
    VIRTUAL_STORAGE_TYPE { DeviceId: VIRTUAL_STORAGE_TYPE_DEVICE_VHDX, VendorId: VENDOR_MICROSOFT }
}

fn check(rc: u32, what: &str) -> io::Result<()> {
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::new(
            io::Error::from_raw_os_error(rc as i32).kind(),
            format!("{what}: {}", io::Error::from_raw_os_error(rc as i32)),
        ))
    }
}

/// Size rounded up to a whole MiB (VHDX sizes must be MiB multiples).
pub fn round_size(size: u64) -> u64 {
    size.div_ceil(1 << 20) << 20
}

/// Creates a dynamic VHDX of `size` bytes (rounded up to 1 MiB) with `sector` byte logical
/// sectors, attaches it permanently (until `detach` or reboot) and returns its disk number.
fn create(path: &Path, size: u64, sector: u32, flags: ATTACH_VIRTUAL_DISK_FLAG) -> io::Result<(Handle, u32)> {
    if path.exists() {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "the file already exists"));
    }
    let w = wide(&path.to_string_lossy());
    let mut params: CREATE_VIRTUAL_DISK_PARAMETERS = unsafe { std::mem::zeroed() };
    params.Version = CREATE_VIRTUAL_DISK_VERSION_2;
    params.Anonymous.Version2.MaximumSize = round_size(size);
    params.Anonymous.Version2.SectorSizeInBytes = sector;
    let st = vhdx();
    let mut h = null_mut();
    check(
        unsafe {
            CreateVirtualDisk(
                &st,
                w.as_ptr(),
                VIRTUAL_DISK_ACCESS_NONE,
                null_mut(),
                CREATE_VIRTUAL_DISK_FLAG_NONE,
                0,
                &params,
                null(),
                &mut h,
            )
        },
        "create virtual disk",
    )?;
    let h = Handle(h);
    match attach_handle(&h, flags) {
        Ok(n) => Ok((h, n)),
        Err(e) => {
            // The file was made here: no empty one stays behind.
            unsafe { DetachVirtualDisk(h.0, DETACH_VIRTUAL_DISK_FLAG_NONE, 0) };
            drop(h);
            let _ = std::fs::remove_file(path);
            Err(e)
        }
    }
}

/// Creates a dynamic VHDX like `create`, attached until `detach` or reboot; returns its disk number.
pub fn create_and_attach(path: &Path, size: u64, sector: u32) -> io::Result<u32> {
    create(path, size, sector, ATTACH_VIRTUAL_DISK_FLAG_PERMANENT_LIFETIME).map(|r| r.1)
}

/// Attached only while the handle lives: also gone after a crash.
pub(crate) fn create_and_attach_temp(path: &Path, size: u64, sector: u32) -> io::Result<(Handle, u32)> {
    create(path, size, sector, ATTACH_VIRTUAL_DISK_FLAG_NONE)
}

/// Attaches an existing VHDX read-only while the handle lives.
pub(crate) fn attach_read_only_temp(path: &Path) -> io::Result<(Handle, u32)> {
    let h = open(path, VIRTUAL_DISK_ACCESS_ATTACH_RO | VIRTUAL_DISK_ACCESS_GET_INFO)?;
    let n = attach_handle(&h, ATTACH_VIRTUAL_DISK_FLAG_READ_ONLY)?;
    Ok((h, n))
}

/// Attaches with exactly these `flags` (without PERMANENT_LIFETIME only while `h` lives).
fn attach_handle(h: &Handle, flags: ATTACH_VIRTUAL_DISK_FLAG) -> io::Result<u32> {
    let mut ap: ATTACH_VIRTUAL_DISK_PARAMETERS = unsafe { std::mem::zeroed() };
    ap.Version = ATTACH_VIRTUAL_DISK_VERSION_1;
    check(
        unsafe {
            AttachVirtualDisk(h.0, null_mut(), flags, 0, &ap, null())
        },
        "attach virtual disk",
    )?;
    disk_number(h)
}

fn disk_number(h: &Handle) -> io::Result<u32> {
    let mut buf = [0u16; 260];
    let mut bytes = (buf.len() * 2) as u32;
    check(unsafe { GetVirtualDiskPhysicalPath(h.0, &mut bytes, buf.as_mut_ptr()) }, "get disk path")?;
    let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
    let p = String::from_utf16_lossy(&buf[..n]); // \\.\PhysicalDriveN
    p.trim_start_matches(|c: char| !c.is_ascii_digit())
        .parse()
        .map_err(|_| io::Error::other(format!("unexpected disk path '{p}'")))
}

fn open(path: &Path, access: VIRTUAL_DISK_ACCESS_MASK) -> io::Result<Handle> {
    let w = wide(&path.to_string_lossy());
    let st = vhdx();
    let mut h = null_mut();
    check(
        unsafe { OpenVirtualDisk(&st, w.as_ptr(), access, OPEN_VIRTUAL_DISK_FLAG_NONE, null(), &mut h) },
        "open virtual disk",
    )?;
    Ok(Handle(h))
}

/// Detaches through the handle of `create_and_attach_temp`: while it is open Windows refuses to
/// open the file a second time, so `detach` cannot be used.
pub(crate) fn detach_held(h: Handle) -> io::Result<()> {
    check(unsafe { DetachVirtualDisk(h.0, DETACH_VIRTUAL_DISK_FLAG_NONE, 0) }, "detach virtual disk")
}

/// Detaches a VHDX (needed before Hyper-V can use it).
pub fn detach(path: &Path) -> io::Result<()> {
    let h = open(path, VIRTUAL_DISK_ACCESS_DETACH)?;
    let rc = unsafe { DetachVirtualDisk(h.0, DETACH_VIRTUAL_DISK_FLAG_NONE, 0) };
    if rc == 21 {
        // ERROR_NOT_READY: the file exists but is not attached.
        return Err(io::Error::new(io::ErrorKind::NotFound, "this virtual disk is not attached"));
    }
    check(rc, "detach virtual disk")
}

/// Attaches an existing VHDX read-only (browsing a restored image without changing it) and
/// returns its disk number.
pub fn attach_read_only(path: &Path) -> io::Result<u32> {
    let h = open(path, VIRTUAL_DISK_ACCESS_ATTACH_RO | VIRTUAL_DISK_ACCESS_GET_INFO)?;
    attach_handle(&h, ATTACH_VIRTUAL_DISK_FLAG_PERMANENT_LIFETIME | ATTACH_VIRTUAL_DISK_FLAG_READ_ONLY)
}
