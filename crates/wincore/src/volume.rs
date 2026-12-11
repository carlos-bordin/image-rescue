//! Volume enumeration: which `\\?\Volume{GUID}` sits at which disk offset.

use crate::handle::*;
use std::io;
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Storage::FileSystem::{FindFirstVolumeW, FindNextVolumeW, FindVolumeClose};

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

fn disk_extent(path_no_slash: &str) -> io::Result<(u32, u64, u64)> {
    let h = open(path_no_slash, 0, 0)?;
    let mut b = vec![0u8; 1024];
    ioctl(&h, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, &[], &mut b)?;
    let n = u32::from_le_bytes(b[0..4].try_into().unwrap());
    if n != 1 {
        return Err(io::Error::new(io::ErrorKind::Unsupported, "volume spans several disks"));
    }
    let disk = u32::from_le_bytes(b[8..12].try_into().unwrap());
    let off = i64::from_le_bytes(b[16..24].try_into().unwrap()) as u64;
    let len = i64::from_le_bytes(b[24..32].try_into().unwrap()) as u64;
    Ok((disk, off, len))
}

pub fn list_volumes() -> Vec<Volume> {
    let mut out = Vec::new();
    let mut buf = [0u16; 260];
    unsafe {
        let h = FindFirstVolumeW(buf.as_mut_ptr(), buf.len() as u32);
        if h == INVALID_HANDLE_VALUE {
            return out;
        }
        loop {
            let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
            let guid_path = String::from_utf16_lossy(&buf[..n]); // ends with backslash
            let trimmed = guid_path.trim_end_matches('\\');
            if let Ok((disk, offset, len)) = disk_extent(trimmed) {
                out.push(Volume {
                    guid_path: guid_path.clone(),
                    disk,
                    offset,
                    len,
                });
            }
            if FindNextVolumeW(h, buf.as_mut_ptr(), buf.len() as u32) == 0 {
                break;
            }
        }
        FindVolumeClose(h);
    }
    out
}
