//! Volume enumeration: which `\\?\Volume{GUID}` sits at which disk offset.

use crate::handle::*;
use std::io;
use std::time::Duration;
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Storage::FileSystem::{FindFirstVolumeW, FindNextVolumeW, FindVolumeClose, GetDiskFreeSpaceExW, GetDriveTypeW};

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

type Found = Vec<(String, io::Result<Vec<VolExtent>>)>;

/// All volume GUID paths (trailing backslash), with their extents or the error that hid them.
/// For lists and lookups; where a missing volume is a danger, use `volumes_on_disks`.
pub fn all_volumes() -> Found {
    // A search that stopped early still shows what it found.
    search().0
}

/// The volumes that lie on disks, with their extents. An error when the search stopped early
/// or a volume does not say where it is: a volume must not be missing without a word where it
/// decides what may be overwritten.
///
/// A device that is just coming or going makes a volume fail for a moment: asked up to three times.
pub fn volumes_on_disks() -> io::Result<Vec<(String, Vec<VolExtent>)>> {
    retried(3, Duration::from_secs(1), || {
        let (found, stopped) = search();
        placed(found, stopped, &has_no_disk)
    })
}

/// `ask` until it succeeds, at most `times` with `pause` in between; the last error.
fn retried<T>(times: u32, pause: Duration, mut ask: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    for _ in 1..times {
        if let Ok(v) = ask() {
            return Ok(v);
        }
        std::thread::sleep(pause);
    }
    ask()
}

fn placed(found: Found, stopped: Option<io::Error>, no_disk: &dyn Fn(&str, &io::Error) -> bool) -> io::Result<Vec<(String, Vec<VolExtent>)>> {
    if let Some(e) = stopped {
        return Err(io::Error::new(e.kind(), format!("the list of volumes is incomplete: {e}")));
    }
    let mut out = Vec::new();
    for (guid, ext) in found {
        match ext {
            Ok(v) => out.push((guid, v)),
            Err(e) if no_disk(&guid, &e) => {}
            Err(e) => return Err(io::Error::new(e.kind(), format!("cannot find out on which disk the volume {guid} is: {e}"))),
        }
    }
    Ok(out)
}

/// True when `e` is the normal answer of a volume that is on no disk: CD drives, RAM disks,
/// empty card readers, virtual drives of other programs, a volume that has just gone.
pub(crate) fn has_no_disk(guid: &str, e: &io::Error) -> bool {
    const DRIVE_CDROM: u32 = 5;
    const DRIVE_RAMDISK: u32 = 6;
    // FILE_NOT_FOUND, PATH_NOT_FOUND, NOT_READY, NOT_SUPPORTED, DEV_NOT_EXIST, NO_MEDIA_IN_DRIVE,
    // DEVICE_NOT_CONNECTED, NO_SUCH_DEVICE, DEVICE_REMOVED; INVALID_FUNCTION = the driver does not
    // know the question.
    if matches!(e.raw_os_error(), Some(1 | 2 | 3 | 21 | 50 | 55 | 433 | 1112 | 1167 | 1617)) {
        return true;
    }
    let root = wide(&format!("{}\\", guid.trim_end_matches('\\')));
    // SAFETY: `root` is a NUL-terminated string that outlives the call.
    matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, DRIVE_CDROM | DRIVE_RAMDISK)
}

/// The volumes, and the error that ended the search before the last one.
fn search() -> (Found, Option<io::Error>) {
    const ERROR_NO_MORE_FILES: i32 = 18;
    let mut out = Vec::new();
    let ended = || Some(last_error()).filter(|e| e.raw_os_error() != Some(ERROR_NO_MORE_FILES));
    let mut buf = [0u16; 260];
    unsafe {
        let h = FindFirstVolumeW(buf.as_mut_ptr(), buf.len() as u32);
        if h == INVALID_HANDLE_VALUE {
            return (out, ended());
        }
        let stopped = loop {
            let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
            let guid_path = String::from_utf16_lossy(&buf[..n]);
            let ext = volume_extents(guid_path.trim_end_matches('\\'));
            out.push((guid_path, ext));
            if FindNextVolumeW(h, buf.as_mut_ptr(), buf.len() as u32) == 0 {
                break ended();
            }
        };
        FindVolumeClose(h);
        (out, stopped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on(disk: u32) -> io::Result<Vec<VolExtent>> {
        Ok(vec![VolExtent { disk, offset: 0, len: 1 }])
    }

    #[test]
    fn a_volume_that_cannot_be_asked_is_an_error_not_left_out() {
        let found = vec![("a".to_string(), on(1)), ("b".to_string(), Err(io::Error::from_raw_os_error(1117)))];
        let e = placed(found, None, &|_, _| false).unwrap_err();
        assert!(e.to_string().contains("volume b"), "{e}");
    }

    #[test]
    fn a_passing_error_is_asked_again_a_lasting_one_is_reported() {
        let mut left = 2;
        let r = retried(3, Duration::ZERO, || {
            left -= 1;
            if left > 0 { Err(io::Error::from_raw_os_error(1117)) } else { Ok(7) }
        });
        assert_eq!(r.unwrap(), 7);

        let mut asked = 0;
        let r: io::Result<()> = retried(3, Duration::ZERO, || {
            asked += 1;
            Err(io::Error::from_raw_os_error(1117))
        });
        assert_eq!((r.unwrap_err().raw_os_error(), asked), (Some(1117), 3));
    }

    #[test]
    fn a_search_that_stops_early_is_an_error() {
        assert!(placed(vec![("a".to_string(), on(1))], Some(io::Error::from_raw_os_error(1450)), &|_, _| true).is_err());
    }

    #[test]
    fn volumes_without_a_disk_are_left_out() {
        let found = vec![("cd".to_string(), Err(io::Error::from_raw_os_error(1))), ("a".to_string(), on(3))];
        let v = placed(found, None, &has_no_disk).unwrap();
        assert_eq!((v.len(), v[0].0.as_str(), v[0].1[0].disk), (1, "a", 3));
    }

    #[test]
    fn a_read_error_does_not_pass_for_a_volume_without_a_disk() {
        let guid = r"\\?\Volume{00000000-0000-0000-0000-000000000000}\";
        for code in [433, 1167, 1617] {
            assert!(has_no_disk(guid, &io::Error::from_raw_os_error(code)), "{code}: the device is gone");
        }
        for code in [5, 23, 121, 170, 234, 1117] {
            assert!(!has_no_disk(guid, &io::Error::from_raw_os_error(code)), "{code}");
        }
    }
}
