//! This PC's storage, network and USB controller drivers, collected for the rescue media
//! (Macrium does the same), so the rescue USB sees this PC's disks (RAID/VMD/NVMe drivers)
//! and network (for network folders) without a drivers folder.
//!
//! Present PCI/USB devices of the classes below; their driver package (the INF's folder in
//! the DriverStore) is copied unless WinPE already has that INF. Wi-Fi adapters are left out
//! (WinPE has no Wi-Fi support).

use crate::handle::wide;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::*;
use windows_sys::Win32::System::Registry::*;

const CLASSES: [&str; 4] = ["SCSIAdapter", "HDC", "Net", "USB"];
/// A single package larger than this is skipped (vendor tool bundles, not boot drivers).
pub(crate) const MAX_PACKAGE: u64 = 150 << 20;

/// A driver package of a present device.
#[derive(Debug, Clone)]
pub struct Package {
    /// INF name as installed, e.g. `oem12.inf` or `iastorvd.inf`.
    pub inf: String,
    /// Its DriverStore folder.
    pub folder: PathBuf,
    /// Device descriptions using it.
    pub devices: Vec<String>,
    pub class: String,
    pub bytes: u64,
}

fn reg_string(key: HKEY, name: &str) -> Option<String> {
    let n = wide(name);
    let mut buf = vec![0u16; 1024];
    let mut len = (buf.len() * 2) as u32;
    let mut ty = 0u32;
    let r = unsafe { RegQueryValueExW(key, n.as_ptr(), std::ptr::null(), &mut ty, buf.as_mut_ptr() as *mut u8, &mut len) };
    if r != 0 {
        return None;
    }
    match ty {
        REG_SZ | REG_EXPAND_SZ => {
            let s = &buf[..(len as usize / 2)];
            Some(String::from_utf16_lossy(&s[..s.iter().position(|&c| c == 0).unwrap_or(s.len())]))
        }
        REG_DWORD => Some(u32::from_le_bytes([buf[0] as u8, (buf[0] >> 8) as u8, buf[1] as u8, (buf[1] >> 8) as u8]).to_string()),
        _ => None,
    }
}

pub(crate) fn tree_bytes(p: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(p) else { return 0 };
    rd.flatten()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => tree_bytes(&e.path()),
            Ok(_) => e.metadata().map(|m| m.len()).unwrap_or(0),
            Err(_) => 0,
        })
        .sum()
}

#[link(name = "setupapi")]
extern "system" {
    // windows-sys gates it behind two unrelated features; declared here instead.
    fn SetupGetInfDriverStoreLocationW(
        filename: *const u16,
        alt_platform: *const core::ffi::c_void,
        locale: *const u16,
        buf: *mut u16,
        size: u32,
        required: *mut u32,
    ) -> i32;
}

fn store_folder(inf: &str) -> Option<PathBuf> {
    let w = wide(inf);
    let mut buf = vec![0u16; 1024];
    let mut need = 0u32;
    let ok = unsafe { SetupGetInfDriverStoreLocationW(w.as_ptr(), std::ptr::null(), std::ptr::null(), buf.as_mut_ptr(), buf.len() as u32, &mut need) };
    if ok == 0 {
        return None;
    }
    let p = PathBuf::from(String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(0)]));
    p.parent().map(Path::to_path_buf)
}

/// Driver packages of this PC's present storage / network / USB controllers.
/// `skip_inf(name)` = true for INFs the target image already has.
pub fn this_pc_packages(skip_inf: &dyn Fn(&str) -> bool) -> (Vec<Package>, Vec<String>) {
    let mut notes = Vec::new();
    let mut by_folder: BTreeMap<PathBuf, Package> = BTreeMap::new();
    let set = unsafe { SetupDiGetClassDevsW(std::ptr::null(), std::ptr::null(), std::ptr::null_mut(), DIGCF_PRESENT | DIGCF_ALLCLASSES) };
    if set as isize == -1 {
        return (Vec::new(), vec!["cannot list this PC's devices".into()]);
    }
    let prop = |dd: &SP_DEVINFO_DATA, p: u32| -> String {
        let mut buf = vec![0u8; 4096];
        let mut ty = 0u32;
        let ok = unsafe { SetupDiGetDeviceRegistryPropertyW(set, dd, p, &mut ty, buf.as_mut_ptr(), buf.len() as u32, std::ptr::null_mut()) };
        if ok == 0 {
            return String::new();
        }
        let w: Vec<u16> = buf.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        String::from_utf16_lossy(&w[..w.iter().position(|&c| c == 0).unwrap_or(0)])
    };
    let mut i = 0;
    loop {
        let mut dd: SP_DEVINFO_DATA = unsafe { std::mem::zeroed() };
        dd.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
        if unsafe { SetupDiEnumDeviceInfo(set, i, &mut dd) } == 0 {
            break;
        }
        i += 1;
        let class = prop(&dd, SPDRP_CLASS);
        let Some(class) = CLASSES.iter().find(|c| c.eq_ignore_ascii_case(&class)) else { continue };
        let en = prop(&dd, SPDRP_ENUMERATOR_NAME).to_ascii_uppercase();
        if en != "PCI" && en != "USB" {
            continue;
        }
        let mut desc = prop(&dd, SPDRP_FRIENDLYNAME);
        if desc.is_empty() {
            desc = prop(&dd, SPDRP_DEVICEDESC);
        }
        let key = unsafe { SetupDiOpenDevRegKey(set, &dd, DICS_FLAG_GLOBAL, 0, DIREG_DRV, KEY_READ) };
        if key as isize == -1 || key.is_null() {
            continue;
        }
        let inf = reg_string(key, "InfPath");
        let if_type = reg_string(key, "*IfType");
        unsafe { RegCloseKey(key) };
        let Some(inf) = inf else { continue };
        // 71 = IF_TYPE_IEEE80211 (Wi-Fi).
        if *class == "Net" && if_type.as_deref() == Some("71") {
            continue;
        }
        if skip_inf(&inf) {
            continue;
        }
        let Some(folder) = store_folder(&inf) else {
            notes.push(format!("{desc}: driver package {inf} not found in the DriverStore"));
            continue;
        };
        by_folder
            .entry(folder.clone())
            .or_insert_with(|| Package { inf: inf.clone(), folder: folder.clone(), devices: Vec::new(), class: class.to_string(), bytes: tree_bytes(&folder) })
            .devices
            .push(desc);
    }
    unsafe { SetupDiDestroyDeviceInfoList(set) };
    let mut out = Vec::new();
    for (_, p) in by_folder {
        if p.bytes > MAX_PACKAGE {
            notes.push(format!("{} ({}): package too large ({}), left out", p.devices.join(", "), p.inf, crate::jobs::fmt_bytes(p.bytes)));
            continue;
        }
        out.push(p);
    }
    (out, notes)
}

pub(crate) fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let t = to.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy_dir(&e.path(), &t)?;
        } else {
            std::fs::copy(e.path(), &t)?;
        }
    }
    Ok(())
}

/// The folder of package number `k` below `dest`.
pub fn package_dir(p: &Package, k: usize, dest: &Path) -> PathBuf {
    dest.join(p.folder.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| format!("pkg{k}")))
}

/// Copies the packages into `dest` (one subfolder each).
pub fn copy_packages(pkgs: &[Package], dest: &Path) -> Result<(), String> {
    for (k, p) in pkgs.iter().enumerate() {
        copy_dir(&p.folder, &package_dir(p, k, dest)).map_err(|e| format!("copying driver package {}: {e}", p.folder.display()))?;
    }
    Ok(())
}
