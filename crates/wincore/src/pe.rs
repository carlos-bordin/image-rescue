//! Rescue environment (WinPE) helpers: detection, the boot stick marker, drivers folder.

use crate::handle::wide;
use crate::volume::volumes_on_disks;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use windows_sys::Win32::System::Registry::{RegCloseKey, RegOpenKeyExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ};

/// File the ISO builder puts in the media root. Any disk holding a volume with this file is
/// treated as the rescue stick and protected from restores (also outside WinPE).
pub const MEDIA_MARKER: &str = "ImageRescue-media.txt";

/// True only inside WinPE: the `MiniNT` key exists and the system drive is X: (the RAM disk).
/// Both are required, so a desktop Windows can never be taken for WinPE.
pub fn is_winpe() -> bool {
    let sysdrive = std::env::var("SystemDrive").unwrap_or_default();
    if !sysdrive.eq_ignore_ascii_case("X:") {
        return false;
    }
    let key = wide("SYSTEM\\CurrentControlSet\\Control\\MiniNT");
    let mut h: HKEY = null_mut();
    let rc = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, key.as_ptr(), 0, KEY_READ, &mut h) };
    if rc == 0 {
        unsafe { RegCloseKey(h) };
        true
    } else {
        false
    }
}

/// In WinPE: the drive the boot WIM was loaded from (`PEBootRamdiskSourceDrive`, e.g. `D:\`).
pub fn boot_source_drive() -> Option<String> {
    let v = crate::target::reg_sz("SYSTEM\\CurrentControlSet\\Control", "PEBootRamdiskSourceDrive")?;
    let v = v.trim().to_string();
    // Only a drive root; anything else (empty, X:) is not a disk we can map.
    let b = v.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && !v.to_ascii_uppercase().starts_with("X:") {
        Some(format!("{}:\\", b[0] as char))
    } else {
        None
    }
}

/// Disks holding a volume with the rescue-media marker in its root. An error when a volume
/// does not say where it is.
pub fn media_disks() -> std::io::Result<Vec<u32>> {
    let mut out = Vec::new();
    for (guid, ext) in volumes_on_disks()? {
        let marker = format!("{}{}", guid, MEDIA_MARKER);
        if Path::new(&marker).is_file() {
            out.extend(ext.iter().map(|e| e.disk));
        }
    }
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

/// Drive letters that exist.
pub fn drive_letters() -> Vec<char> {
    drive_roots().iter().filter_map(|r| r.to_string_lossy().chars().next()).collect()
}

/// Drive roots (`C:\` ...) that exist.
pub(crate) fn drive_roots() -> Vec<PathBuf> {
    let mask = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
    (0..26u8)
        .filter(|i| mask & (1 << i) != 0)
        .map(|i| PathBuf::from(format!("{}:\\", (b'A' + i) as char)))
        .collect()
}

pub(crate) fn find_infs(dir: &Path, out: &mut Vec<PathBuf>, depth: u32) {
    if depth > 6 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            find_infs(&p, out, depth + 1);
        } else if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("inf")) {
            out.push(p);
        }
    }
}

/// `drivers` folders of the rescue media among `roots`.
fn media_drivers(roots: Vec<PathBuf>) -> Vec<PathBuf> {
    let media = |r: &PathBuf| !r.to_string_lossy().eq_ignore_ascii_case("X:\\") && r.join(MEDIA_MARKER).is_file();
    roots.into_iter().filter(media).map(|r| r.join("drivers")).filter(|d| d.is_dir()).collect()
}

/// In WinPE: load every driver (`*.inf`, any depth) from the `drivers` folder of the
/// rescue media, with `drvload`. Returns one line per driver for the log.
pub fn load_drivers() -> Vec<String> {
    let mut lines = Vec::new();
    for dir in media_drivers(drive_roots()) {
        let mut infs = Vec::new();
        find_infs(&dir, &mut infs, 0);
        for inf in infs {
            let r = crate::trace::output(crate::quiet(&mut std::process::Command::new(crate::system32("drvload.exe"))).arg(&inf));
            lines.push(match r {
                Ok(o) if o.status.success() => format!("driver loaded: {}", inf.display()),
                Ok(o) => format!(
                    "driver NOT loaded ({}): {}",
                    o.status.code().unwrap_or(-1),
                    inf.display()
                ),
                Err(e) => format!("driver NOT loaded ({e}): {}", inf.display()),
            });
        }
    }
    lines
}

#[link(name = "kernel32")]
extern "system" {
    fn GetFirmwareType(t: *mut u32) -> i32;
}

/// How this PC started: "UEFI" or "BIOS" (legacy / CSM); None if unknown.
pub fn firmware_mode() -> Option<&'static str> {
    let mut t = 0u32;
    if unsafe { GetFirmwareType(&mut t) } == 0 {
        return None;
    }
    match t {
        1 => Some("BIOS"),
        2 => Some("UEFI"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drivers_come_only_from_rescue_media() {
        let dir = std::env::temp_dir().join(format!("ir-media-{}", std::process::id()));
        let (stick, other) = (dir.join("stick"), dir.join("other"));
        std::fs::create_dir_all(stick.join("drivers")).unwrap();
        std::fs::create_dir_all(other.join("drivers")).unwrap();
        std::fs::write(stick.join(MEDIA_MARKER), b"").unwrap();
        let found = media_drivers(vec![other, stick.clone()]);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(found, [stick.join("drivers")]);
    }
}
