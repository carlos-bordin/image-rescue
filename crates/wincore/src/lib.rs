//! Windows-specific layer: physical disks, volumes, NTFS queries, snapshots.
#![cfg(windows)]

pub mod analyze;
pub mod bitlocker;
pub mod bootfix;
pub mod damage;
pub mod disk;
pub mod diskview;
mod drive_layout;
pub mod handle;
pub mod harvest;
pub mod images;
pub mod jobs;
pub mod mrout;
pub mod ntfs;
pub mod pe;
pub mod net;
pub mod redeploy;
pub mod regf;
pub mod savedrivers;
pub mod secboot;
pub mod rescue;
pub mod shrink;
pub mod sysinfo;
pub mod target;
pub mod trace;
pub mod volume;
pub mod vhd;
pub mod vss;
pub mod usb;
pub mod wim;
pub mod wininfo;

/// No console window for a helper program (DISM, format, reg, bcdboot...) started from the
/// GUI; output is still captured.
pub(crate) fn quiet(cmd: &mut std::process::Command) -> &mut std::process::Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW)
}

/// A program of Windows itself, by its full path: a bare name would also be looked for in the
/// folder of this (elevated) program first.
pub(crate) fn system32(exe: &str) -> std::path::PathBuf {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
    std::path::Path::new(&root).join("System32").join(exe)
}

/// Output of a console program: OEM code page, not UTF-8 (accented letters of a translated Windows).
pub(crate) fn console_text(b: &[u8]) -> String {
    use windows_sys::Win32::Globalization::{MultiByteToWideChar, CP_OEMCP};
    if b.is_empty() || b.is_ascii() {
        return String::from_utf8_lossy(b).into_owned();
    }
    let mut w = vec![0u16; b.len()];
    let n = unsafe { MultiByteToWideChar(CP_OEMCP, 0, b.as_ptr(), b.len() as i32, w.as_mut_ptr(), w.len() as i32) };
    String::from_utf16_lossy(&w[..n.max(0) as usize])
}
