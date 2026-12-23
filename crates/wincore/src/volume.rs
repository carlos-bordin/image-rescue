//! Volume enumeration: which `\\?\Volume{GUID}` sits at which disk offset.

use crate::handle::*;
use std::io;
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Storage::FileSystem::{FindFirstVolumeW, FindNextVolumeW, FindVolumeClose, GetDiskFreeSpaceExW};

/// CTL_CODE(IOCTL_VOLUME_BASE 'V', 0, METHOD_BUFFERED, FILE_ANY_ACCESS); not in windows-sys.
const IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS: u32 = 0x0056_0000;

#[derive(Clone, Debug)]
pub struct Volume {
    /// `\\?\Volume{GUID}\` (trailing backslash, as VSS wants it).
    pub guid_path: String,
    pub disk: u32,
    pub offset: u64,
    pub len: u64,
}

/// The volumes that lie on one disk in one piece.
pub fn list_volumes() -> Vec<Volume> {
    all_volumes()
        .into_iter()
        .filter_map(|(guid_path, ext)| match ext.ok()?[..] {
            [e] => Some(Volume { guid_path, disk: e.disk, offset: e.offset, len: e.len }),
            _ => None,
        })
        .collect()
}

/// `(total, free)` bytes of the volume mounted at `root` (a path ending with a backslash).
pub fn sizes(root: &str) -> Option<(u64, u64)> {
    let (mut total, mut free) = (0u64, 0u64);
    let ok = unsafe { GetDiskFreeSpaceExW(wide(root).as_ptr(), std::ptr::null_mut(), &mut total, &mut free) };
    (ok != 0).then_some((total, free))
}

/// Used bytes of a volume.
pub fn used(root: &str) -> Option<u64> {
    sizes(root).map(|(total, free)| total.saturating_sub(free))
}

/// One piece of a volume on a physical disk.
#[derive(Clone, Copy, Debug)]
pub struct VolExtent {
    pub disk: u32,
    pub offset: u64,
    pub len: u64,
}

/// Every disk extent of a volume (spanned/striped volumes included).
/// `path` is a device path without trailing backslash (`\\?\Volume{..}`, `\\.\C:`, `\\.\GLOBALROOT\..`).
pub fn volume_extents(path: &str) -> io::Result<Vec<VolExtent>> {
    let h = open(path, 0, 0)?;
    let mut b = vec![0u8; 8 + 24 * 64];
    ioctl(&h, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, &[], &mut b)?;
    // More than fit are an error of the call above.
    let n = (u32::from_le_bytes(b[0..4].try_into().unwrap()) as usize).min(64);
    Ok((0..n)
        .map(|i| {
            let o = 8 + 24 * i;
            VolExtent {
                disk: u32::from_le_bytes(b[o..o + 4].try_into().unwrap()),
                offset: i64::from_le_bytes(b[o + 8..o + 16].try_into().unwrap()) as u64,
                len: i64::from_le_bytes(b[o + 16..o + 24].try_into().unwrap()) as u64,
            }
        })
        .collect())
}

/// All volume GUID paths (trailing backslash), with their extents or the error that hid them.
pub fn all_volumes() -> Vec<(String, io::Result<Vec<VolExtent>>)> {
    let mut out = Vec::new();
    let mut buf = [0u16; 260];
    unsafe {
        let h = FindFirstVolumeW(buf.as_mut_ptr(), buf.len() as u32);
        if h == INVALID_HANDLE_VALUE {
            return out;
        }
        loop {
            let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
            let guid_path = String::from_utf16_lossy(&buf[..n]);
            let ext = volume_extents(guid_path.trim_end_matches('\\'));
            out.push((guid_path, ext));
            if FindNextVolumeW(h, buf.as_mut_ptr(), buf.len() as u32) == 0 {
                break;
            }
        }
        FindVolumeClose(h);
    }
    out
}
