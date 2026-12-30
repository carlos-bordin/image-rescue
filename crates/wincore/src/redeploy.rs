//! Prepare a restored Windows for this PC's hardware (like Macrium ReDeploy): run from the
//! rescue stick on the new PC after restoring onto its disk.
//!
//! 1. Lists this PC's PCI storage controllers (also those WinPE has no driver for: they are
//!    found by class code `PCI\CC_01xx`, not by device class) and checks, for each, whether the
//!    restored Windows has a driver: by class (`storahci` AHCI, `stornvme` NVMe,
//!    `pciide`/`intelide` + `atapi` IDE), an INF of it (`Windows\INF`, its own ones like
//!    `iastorav.inf` for Intel RAID and the added `oem*.inf`), or one in the drivers folder.
//! 2. Adds the drivers folder (default: the stick's `drivers` folder, the same one the rescue
//!    environment loads) with `dism /Image /Add-Driver /Recurse`.
//! 3. In the offline SYSTEM hive (`reg load`), for the storage services: `Start` = 0 (boot) and
//!    `StartOverride` removed (on Windows 10/11 it overrides `Start` and is why a plain AHCI /
//!    NVMe / RAID switch ends in INACCESSIBLE_BOOT_DEVICE). Services: storahci and stornvme
//!    always, plus those of the drivers that cover this PC's controllers.
//!
//! Only the Windows partition of the chosen disk is written (files via DISM, its registry
//! hive). Same target rules as boot repair: never this computer's Windows; real disks only in
//! the rescue environment or with --allow-physical; typed disk number in the GUI.

use crate::disk::query_disk;
use crate::jobs::{JobUi, Stage};
use crate::target::{check_target, volume_at, CheckOptions, TargetCheck};
use crate::wim::{find_windows, run, TempLetter};
use std::path::{Path, PathBuf};

/// Inbox services switched to boot start in every case (cheap, harmless when unused).
const ALWAYS: [&str; 2] = ["storahci", "stornvme"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Controller {
    pub desc: String,
    /// Most specific hardware ID.
    pub hwid: String,
    /// All hardware + compatible IDs, lower case.
    pub ids: Vec<String>,
    /// e.g. "NVMe", "AHCI (SATA)", "RAID".
    pub kind: String,
    /// How the restored Windows drives it, None = no driver found.
    pub driver: Option<String>,
    /// Services to start at boot for it.
    pub services: Vec<String>,
}

pub struct HwPrep {
    pub check: TargetCheck,
    pub allow_physical: bool,
    pub windows: Option<u64>,
    pub version: String,
    pub drivers: Option<PathBuf>,
    /// .inf files in the drivers folder.
    pub driver_infs: usize,
    /// Running in the rescue environment: the controllers are those of the PC the disk is in.
    pub this_pc: bool,
    pub controllers: Vec<Controller>,
    /// Why `controllers` is not known.
    unlisted: Option<String>,
    /// No Windows was found on the disk.
    no_windows: bool,
    /// Partitions that could not be looked into.
    closed: Vec<String>,
    /// Services that get Start=0 and lose StartOverride.
    pub services: Vec<String>,
    pub warnings: Vec<String>,
    pub problems: Vec<String>,
}

/// Whether a disk's Windows can start on this PC.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct BootCheck {
    /// Reasons why it may not.
    pub problems: Vec<String>,
    /// Why it could not be checked.
    pub unchecked: Option<String>,
}

impl BootCheck {
    pub(crate) fn from(r: Result<Option<Vec<String>>, String>) -> BootCheck {
        match r {
            Ok(v) => BootCheck { problems: v.unwrap_or_default(), unchecked: None },
            Err(e) => BootCheck { problems: Vec::new(), unchecked: Some(e) },
        }
    }
}

impl HwPrep {
    pub fn refused(&self) -> bool {
        !self.check.refusals.is_empty() || !self.problems.is_empty() || self.windows.is_none()
    }

    pub fn summary(&self) -> Vec<String> {
        let d = &self.check.disk;
        let mut v = vec![format!(
            "Disk {} - {} {} [{}], serial '{}', {}",
            d.number,
            d.vendor,
            d.model,
            d.bus_name(),
            d.serial,
            crate::jobs::fmt_bytes(d.size)
        )];
        if let Some(w) = self.windows {
            let num = d.partitions.iter().find(|p| p.offset == w).map(|p| p.number).unwrap_or(0);
            v.push(format!("Windows {} on partition {num} (at {w})", self.version));
        }
        v.push(if self.this_pc {
            "Storage controllers of this PC (the one this disk will start in):".into()
        } else {
            "Storage controllers of THIS computer (not in the rescue environment: the PC the disk will start in may differ; \
             run this from the rescue stick on that PC to check its controllers):"
                .into()
        });
        if self.controllers.is_empty() {
            v.push("  none found on PCI (a virtual machine's storage is not on PCI)".into());
        }
        for c in &self.controllers {
            v.push(format!("  {} [{}] {}", c.desc, c.kind, c.hwid));
            v.push(match &c.driver {
                Some(how) => format!("    driver: {how}"),
                None => "    NO DRIVER in that Windows or the drivers folder: if the disk is on this controller, Windows will stop with \
                         INACCESSIBLE_BOOT_DEVICE. Put the controller's driver (.inf, e.g. Intel RST/VMD from the PC maker) in the drivers folder."
                    .into(),
            });
        }
        match &self.drivers {
            Some(p) => v.push(format!("Drivers folder: {} ({} .inf): added to that Windows with DISM", p.display(), self.driver_infs)),
            None => v.push("Drivers folder: none (no drivers are added)".into()),
        }
        v.push(format!(
            "Registry of that Windows: start at boot (Start=0, StartOverride removed): {}",
            self.services.join(", ")
        ));
        v.push("Nothing else is changed; the disk layout and boot files stay as they are (use \"Rebuild boot files\" if the PC does not find it).".into());
        for w in &self.warnings {
            v.push(format!("note: {w}"));
        }
        for p in &self.problems {
            v.push(format!("PROBLEM: {p}"));
        }
        for r in &self.check.refusals {
            v.push(format!("REFUSED: {r}"));
        }
        v
    }
}

// ---------------------------------------------------------------- this PC's controllers

/// Present PCI devices with a mass storage class code (`PCI\CC_01xx`).
pub fn storage_controllers() -> Result<Vec<Controller>, String> {
    Ok(pci_devices(&["01"])?
        .into_iter()
        .map(|d| {
            let kind = match d.cc.as_str() {
                "010601" => "AHCI (SATA)",
                "010802" => "NVMe",
                c if c.starts_with("0101") => "IDE",
                c if c.starts_with("0104") => "RAID (e.g. Intel RST / VMD)",
                c if c.starts_with("0107") => "SAS",
                c if c.starts_with("0100") => "SCSI",
                _ => "storage controller",
            };
            Controller { desc: d.desc, hwid: d.hw.first().cloned().unwrap_or_default(), ids: d.ids, kind: kind.into(), driver: None, services: Vec::new() }
        })
        .collect())
}

/// A present PCI device.
pub(crate) struct PciDevice {
    pub desc: String,
    /// 6-digit class code (class, subclass, interface), e.g. `010802`.
    pub cc: String,
    /// Hardware IDs as reported.
    pub hw: Vec<String>,
    /// Hardware + compatible IDs, lower case.
    pub ids: Vec<String>,
}

/// Present PCI devices whose class code starts with one of `classes` ("01" storage, "02"
/// network).
pub(crate) fn pci_devices(classes: &[&str]) -> Result<Vec<PciDevice>, String> {
    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::*;
    let mut out = Vec::new();
    let pci = crate::handle::wide("PCI");
    let set = unsafe { SetupDiGetClassDevsW(std::ptr::null(), pci.as_ptr(), std::ptr::null_mut(), DIGCF_PRESENT | DIGCF_ALLCLASSES) };
    let failed = |e: std::io::Error| format!("cannot list the devices of this PC: {e}");
    if set as isize == -1 {
        return Err(failed(crate::handle::last_error()));
    }
    let prop = |dd: &SP_DEVINFO_DATA, p: u32| -> Vec<String> {
        let mut buf = vec![0u8; 8192];
        let mut ty = 0u32;
        let ok = unsafe { SetupDiGetDeviceRegistryPropertyW(set, dd, p, &mut ty, buf.as_mut_ptr(), buf.len() as u32, std::ptr::null_mut()) };
        if ok == 0 {
            return Vec::new();
        }
        let w: Vec<u16> = buf.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        w.split(|&c| c == 0).take_while(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
    };
    let mut ended = None;
    for i in 0.. {
        let mut dd: SP_DEVINFO_DATA = unsafe { std::mem::zeroed() };
        dd.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
        if unsafe { SetupDiEnumDeviceInfo(set, i, &mut dd) } == 0 {
            const NO_MORE_ITEMS: i32 = 259;
            ended = Some(crate::handle::last_error()).filter(|e| e.raw_os_error() != Some(NO_MORE_ITEMS));
            break;
        }
        let hw = prop(&dd, SPDRP_HARDWAREID);
        let compat = prop(&dd, SPDRP_COMPATIBLEIDS);
        let ids: Vec<String> = hw.iter().chain(compat.iter()).map(|s| s.to_ascii_lowercase()).collect();
        // The 6-digit class code (class, subclass, interface), e.g. pci\cc_010802.
        let Some(cc) = ids.iter().find_map(|s| s.strip_prefix("pci\\cc_").filter(|c| c.len() == 6 && classes.iter().any(|k| c.starts_with(k)))) else {
            continue;
        };
        let cc = cc.to_string();
        let desc = prop(&dd, SPDRP_DEVICEDESC).into_iter().next().unwrap_or_else(|| "(no driver loaded)".into());
        out.push(PciDevice { desc, cc, hw, ids });
    }
    unsafe { SetupDiDestroyDeviceInfoList(set) };
    match ended {
        Some(e) => Err(failed(e)),
        None => Ok(out),
    }
}

/// Intel IDE controllers that mshdc.inf gives to intelide instead of pciide.
const INTELIDE: &[&str] = &[
    "1222", "1230", "7010", "7111", "2411", "2421", "244a", "244b", "248a", "248b", "24c1", "24ca", "24cb", "24d1", "24db", "25a2", "25a3", "2651", "2652", "2653", "266f",
    "7199", "7601", "27c0", "27c4", "27df", "2820", "2825", "2828", "2850",
];

/// Inbox services for a controller class code (from its IDs); empty = none by class.
fn inbox_services(c: &Controller) -> Vec<&'static str> {
    let has = |cc: &str| c.ids.iter().any(|s| s == &format!("pci\\cc_{cc}"));
    if has("010601") {
        vec!["storahci"]
    } else if has("010802") {
        vec!["stornvme"]
    } else if has("0101") {
        let intel = c.ids.iter().any(|i| INTELIDE.iter().any(|d| i == &format!("pci\\ven_8086&dev_{d}")));
        vec![if intel { "intelide" } else { "pciide" }, "atapi"]
    } else {
        Vec::new()
    }
}

/// INFs that serve a controller and install a service; storage drivers go before others
/// (an extension INF can list the same IDs).
fn infs_for<'a>(infs: &'a [Inf], ids: &[String]) -> Vec<&'a Inf> {
    let all: Vec<&Inf> = infs.iter().filter(|i| inf_matches(&i.text, ids) && !inf_services(&i.text).is_empty()).collect();
    let storage: Vec<&Inf> = all.iter().copied().filter(|i| inf_is_storage(&i.text)).collect();
    if storage.is_empty() {
        all
    } else {
        storage
    }
}

// ---------------------------------------------------------------- INF files

/// An .inf as lower-case text (UTF-16 LE with BOM, or 8-bit).
pub(crate) fn read_inf(p: &Path) -> Option<String> {
    let b = std::fs::read(p).ok()?;
    let s = if b.starts_with(&[0xFF, 0xFE]) {
        let w: Vec<u16> = b[2..].as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        String::from_utf16_lossy(&w)
    } else {
        String::from_utf8_lossy(&b).into_owned()
    };
    Some(s.to_ascii_lowercase())
}

/// Lines `key = value` (comments dropped), lower case.
pub(crate) fn inf_values<'a>(text: &'a str, key: &'a str) -> impl Iterator<Item = &'a str> + 'a {
    text.lines().filter_map(move |l| {
        let l = l.split(';').next().unwrap_or("");
        let (k, v) = l.split_once('=')?;
        (k.trim() == key).then(|| v.trim())
    })
}

/// A storage controller driver (class SCSIAdapter or HDC).
fn inf_is_storage(text: &str) -> bool {
    inf_values(text, "class").any(|v| matches!(v.trim_matches('"'), "scsiadapter" | "hdc"))
        || inf_values(text, "classguid").any(|v| {
            let v = v.trim_matches(|c| c == '"' || c == '{' || c == '}');
            v == "4d36e97b-e325-11ce-bfc1-08002be10318" || v == "4d36e96a-e325-11ce-bfc1-08002be10318"
        })
}

/// Service names from `AddService = name, flags, ...`: those marked as the device's own
/// (SPSVCINST_ASSOCSERVICE), all if none is.
fn inf_services(text: &str) -> Vec<String> {
    let ok = |n: &str| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
    let all: Vec<(String, bool)> = inf_values(text, "addservice")
        .filter_map(|x| {
            let mut f = x.split(',').map(|p| p.trim().trim_matches('"'));
            let n = f.next()?.to_string();
            let flags = f.next().unwrap_or("");
            let num: Option<u32> = match flags.strip_prefix("0x") {
                Some(h) => u32::from_str_radix(h, 16).ok(),
                None => flags.parse().ok(),
            };
            let own = flags == "%spsvcinst_assocservice%" || num.is_some_and(|v| v & 2 != 0);
            ok(&n).then_some((n, own))
        })
        .collect();
    let any = all.iter().any(|s| s.1);
    let mut v: Vec<String> = all.into_iter().filter(|s| s.1 || !any).map(|s| s.0).collect();
    v.sort();
    v.dedup();
    v
}

/// Whether the INF lists one of `ids` as a device ID (whole token match).
pub(crate) fn inf_matches(text: &str, ids: &[String]) -> bool {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || "\\&_.-".contains(c))).any(|t| ids.iter().any(|i| i == t))
}

struct Inf {
    path: PathBuf,
    text: String,
}

fn load_infs(paths: Vec<PathBuf>) -> Vec<Inf> {
    paths.into_iter().filter_map(|p| read_inf(&p).map(|text| Inf { path: p, text })).collect()
}

/// The rescue stick's `drivers` folder (the one the rescue environment loads), if it has drivers.
pub fn default_drivers_folder() -> Option<PathBuf> {
    if !crate::pe::is_winpe() {
        return None;
    }
    crate::pe::drive_roots()
        .into_iter()
        // Not X:, and not the `C:\\Drivers` some PC makers leave on the disk.
        .filter(|r| !r.to_string_lossy().eq_ignore_ascii_case("X:\\") && r.join(crate::pe::MEDIA_MARKER).is_file())
        .map(|r| r.join("drivers"))
        .find(|d| {
            let mut v = Vec::new();
            crate::pe::find_infs(d, &mut v, 0);
            !v.is_empty()
        })
}

/// The ProductVersion string of a PE file (the fixed version block of system files reads 6.2
/// for programs without a Windows 10 manifest).
fn product_version(path: &Path) -> Option<String> {
    use windows_sys::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW};
    let w = crate::handle::wide(&path.to_string_lossy());
    let n = unsafe { GetFileVersionInfoSizeW(w.as_ptr(), std::ptr::null_mut()) };
    if n == 0 {
        return None;
    }
    let mut buf = vec![0u8; n as usize];
    if unsafe { GetFileVersionInfoW(w.as_ptr(), 0, n, buf.as_mut_ptr() as *mut _) } == 0 {
        return None;
    }
    let query = |q: &str| -> Option<(*const u8, u32)> {
        let q = crate::handle::wide(q);
        let mut p: *mut std::ffi::c_void = std::ptr::null_mut();
        let mut len = 0u32;
        (unsafe { VerQueryValueW(buf.as_ptr() as *const _, q.as_ptr(), &mut p, &mut len) } != 0 && !p.is_null()).then_some((p as *const u8, len))
    };
    let (t, tl) = query("\\VarFileInfo\\Translation")?;
    if tl < 4 {
        return None;
    }
    let (lang, cp) = unsafe { (*(t as *const u16), *(t as *const u16).add(1)) };
    let (p, len) = query(&format!("\\StringFileInfo\\{lang:04x}{cp:04x}\\ProductVersion"))?;
    let s = unsafe { std::slice::from_raw_parts(p as *const u16, len as usize) };
    Some(String::from_utf16_lossy(s).trim_end_matches('\0').trim().to_string())
}

// ---------------------------------------------------------------- check

/// Read-only (gives the disk's partitions a temporary drive letter for a moment): finds the
/// Windows on disk `n`, this PC's storage controllers and their drivers, plans the changes.
pub fn prepare_hw(n: u32, drivers: Option<&Path>, allow_physical: bool) -> Result<HwPrep, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let d = query_disk(n).map_err(|e| format!("cannot open disk {n}: {e}"))?;
    let check = check_target(n, &exe, d.sector_size, &mut |_| Ok(Vec::new()), &CheckOptions { allow_physical })
        .map_err(|e| format!("cannot check disk {n}: {e}"))?;
    let this_pc = crate::pe::is_winpe();
    let (controllers, unlisted) = match storage_controllers() {
        Ok(c) => (c, None),
        Err(e) => (Vec::new(), Some(e)),
    };
    let mut prep = HwPrep {
        check,
        allow_physical,
        windows: None,
        version: String::new(),
        drivers: drivers.map(Path::to_path_buf),
        driver_infs: 0,
        this_pc,
        controllers,
        no_windows: false,
        closed: Vec::new(),
        services: Vec::new(),
        warnings: unlisted.iter().cloned().collect(),
        unlisted,
        problems: Vec::new(),
    };
    // A refused disk (e.g. this computer's own) is not probed.
    if !prep.check.refusals.is_empty() {
        return Ok(prep);
    }
    let folder_infs = match drivers {
        Some(dir) if !dir.is_dir() => {
            prep.problems.push(format!("drivers folder not found: {}", dir.display()));
            Vec::new()
        }
        Some(dir) => {
            let mut v = Vec::new();
            crate::pe::find_infs(dir, &mut v, 0);
            if v.is_empty() {
                prep.problems.push(format!("no .inf files in the drivers folder {}", dir.display()));
            }
            prep.driver_infs = v.len();
            load_infs(v)
        }
        None => Vec::new(),
    };
    let (wins, closed) = find_windows(&prep.check.disk);
    prep.closed = closed;
    let w = match wins.as_slice() {
        [one] => *one,
        [] => {
            prep.no_windows = true;
            prep.problems.push(
                "no partition with a Windows folder (Windows\\System32\\config\\SYSTEM) on this disk (a BitLocker-locked volume cannot be read)".into(),
            );
            return Ok(prep);
        }
        _ => {
            prep.problems.push("more than one Windows installation on this disk".into());
            return Ok(prep);
        }
    };
    prep.windows = Some(w);
    let vol = volume_at(n, w).ok_or("the Windows partition is not a volume")?;
    let l = TempLetter::mount(&vol)?;
    let root = PathBuf::from(l.root());
    prep.version = product_version(&root.join("Windows\\System32\\ntoskrnl.exe")).unwrap_or_else(|| "(version unknown)".into());
    let sys = |s: &str| root.join(format!("Windows\\System32\\drivers\\{s}.sys")).is_file();
    // Drivers already in that Windows, read only when the class of a controller does not name one.
    let by_class = |c: &Controller| {
        let s = inbox_services(c);
        !s.is_empty() && s.iter().all(|x| sys(x))
    };
    let installed: Vec<Inf> = if prep.controllers.iter().all(by_class) {
        Vec::new()
    } else {
        load_infs(
            std::fs::read_dir(root.join("Windows\\INF"))
                .map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("inf"))).collect())
                .unwrap_or_default(),
        )
    };
    let mut services: Vec<String> = ALWAYS.iter().filter(|s| sys(s)).map(|s| s.to_string()).collect();
    let name = |p: &Path| p.file_name().unwrap_or_default().to_string_lossy().to_string();
    for c in prep.controllers.iter_mut() {
        let oem = |i: &Inf| name(&i.path).to_ascii_lowercase().starts_with("oem");
        if by_class(c) {
            let s = inbox_services(c);
            c.driver = Some(format!("built into Windows ({})", s.join(", ")));
            c.services = s.iter().map(|s| s.to_string()).collect();
        } else if let Some(i) = infs_for(&installed, &c.ids).into_iter().find(|i| oem(i) || inf_services(&i.text).iter().any(|s| sys(s))) {
            c.driver = Some(format!("{} ({})", if oem(i) { "already installed in that Windows" } else { "built into Windows" }, name(&i.path)));
            c.services = inf_services(&i.text);
        }
        // The drivers folder may hold a newer one; it is added either way.
        if let Some(i) = infs_for(&folder_infs, &c.ids).first() {
            if c.driver.is_none() {
                c.driver = Some(format!("from the drivers folder ({}), added now", i.path.display()));
            }
            c.services.extend(inf_services(&i.text));
        }
        services.extend(c.services.iter().cloned());
    }
    if !this_pc {
        // The PC the disk will start in is unknown: every storage driver in the folder.
        for i in folder_infs.iter().filter(|i| inf_is_storage(&i.text)) {
            services.extend(inf_services(&i.text));
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    services.retain(|s| seen.insert(s.to_ascii_lowercase()));
    prep.services = services;
    // Fast Startup / hibernation: Windows may resume the old session and skip these changes.
    if let Ok(mut f) = std::fs::File::open(root.join("hiberfil.sys")) {
        use std::io::Read;
        let mut sig = [0u8; 4];
        if f.read_exact(&mut sig).is_ok() && (sig.eq_ignore_ascii_case(b"hibr") || sig.eq_ignore_ascii_case(b"wake")) {
            prep.warnings.push(
                "that Windows was hibernated (Fast Startup). If it starts with \"resume\" problems, choose to delete the restoration data and continue"
                    .into(),
            );
        }
    }
    Ok(prep)
}

// ---------------------------------------------------------------- write

/// The offline SYSTEM hive, loaded under HKLM\<name>; unloaded on drop.
struct OfflineHive {
    name: String,
}

impl OfflineHive {
    fn load(file: &Path) -> Result<OfflineHive, String> {
        crate::bootfix::unload_leftovers();
        let name = format!("{}{}", crate::bootfix::OFFLINE_PREFIX, std::process::id());
        run("reg.exe", &["load", &format!("HKLM\\{name}"), &file.to_string_lossy()]).map_err(|e| format!("cannot load the registry of that Windows: {e}"))?;
        Ok(OfflineHive { name })
    }

    fn key(&self, sub: &str) -> String {
        format!("HKLM\\{}\\{sub}", self.name)
    }

    fn dword(&self, sub: &str, value: &str) -> Result<Option<u32>, String> {
        crate::target::read_dword(&format!("{}\\{sub}", self.name), value).map_err(|e| format!("cannot read {sub} in the registry of that Windows: {e}"))
    }

    fn exists(&self, sub: &str) -> Result<bool, String> {
        crate::target::key_exists(&format!("{}\\{sub}", self.name)).map_err(|e| format!("cannot read {sub} in the registry of that Windows: {e}"))
    }

    fn unload(&mut self) -> Result<(), String> {
        let mut last = String::new();
        for _ in 0..10 {
            match run("reg.exe", &["unload", &format!("HKLM\\{}", self.name)]) {
                Ok(_) => {
                    self.name.clear();
                    return Ok(());
                }
                Err(e) => last = e,
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        Err(last)
    }
}

impl Drop for OfflineHive {
    fn drop(&mut self) {
        if !self.name.is_empty() {
            if let Err(e) = self.unload() {
                crate::trace::line("redeploy", &format!("the registry of that Windows could not be unloaded: {e}"));
            }
        }
    }
}

/// No Windows was found: that is only an answer when every partition could be looked into.
fn nothing_found(closed: Vec<String>) -> Result<Option<Vec<String>>, String> {
    if closed.is_empty() { Ok(None) } else { Err(closed.join("; ")) }
}

/// After a restore / clone in the rescue environment: would the Windows now on disk `n` start
/// on this PC? Read-only (loads its SYSTEM hive for reading). Returns warnings (empty = no
/// problem found, None = no Windows on it); an error says why it could not be checked.
/// `allow_physical`: as for a restore (outside WinPE only virtual disks are checked).
pub fn boot_check(n: u32, allow_physical: bool) -> Result<Option<Vec<String>>, String> {
    let prep = prepare_hw(n, None, allow_physical)?;
    if !prep.check.refusals.is_empty() {
        return Err(prep.check.refusals.join("; "));
    }
    if prep.no_windows {
        let locked = crate::bitlocker::partitions(n).into_iter().filter(|p| !p.unlocked).map(|p| format!("partition {} is locked by BitLocker", p.number));
        return nothing_found(prep.closed.into_iter().chain(locked).collect());
    }
    let w = prep.windows.ok_or_else(|| prep.problems.join("; "))?;
    if let Some(e) = prep.unlisted {
        return Err(e);
    }
    let mut issues = Vec::new();
    for c in prep.controllers.iter().filter(|c| c.driver.is_none()) {
        issues.push(format!("no driver for this PC's {} controller {} in that Windows", c.kind, c.desc));
    }
    let vol = volume_at(n, w).ok_or("the Windows partition is not a volume")?;
    let l = TempLetter::mount(&vol)?;
    let mut hive = OfflineHive::load(&PathBuf::from(l.root()).join("Windows\\System32\\config\\SYSTEM"))?;
    let cs = hive.dword("Select", "Current")?.ok_or("the registry of that Windows has no current control set")?;
    for c in prep.controllers.iter().filter(|c| c.driver.is_some()) {
        for svc in &c.services {
            let key = format!("ControlSet{cs:03}\\Services\\{svc}");
            let start = hive.dword(&key, "Start")?;
            let over = hive.exists(&format!("{key}\\StartOverride"))?;
            if start != Some(0) || over {
                issues.push(format!("the driver of this PC's {} controller ({svc}) does not start at boot in that Windows", c.kind));
            }
        }
    }
    hive.unload().map_err(|e| format!("the registry of that Windows could not be unloaded, the disk stays in use until this PC restarts: {e}{}", issues.iter().map(|i| format!("; {i}")).collect::<String>()))?;
    let mut seen = std::collections::BTreeSet::new();
    issues.retain(|i| seen.insert(i.clone()));
    if issues.is_empty() {
        return Ok(Some(issues));
    }
    issues.push(format!(
        "Windows on disk {n} may stop with INACCESSIBLE_BOOT_DEVICE on this PC. Run \"Add drivers for this PC...\" for disk {n} (cimg prepare-hw {n}) before restarting"
    ));
    Ok(Some(issues))
}

pub fn prepare_for_hardware(prep: &HwPrep, ui: &dyn JobUi) -> Result<String, String> {
    let n = prep.check.disk.number;
    let fresh = prepare_hw(n, prep.drivers.as_deref(), prep.allow_physical)?;
    if fresh.refused() {
        return Err(format!("disk {n} is refused:\n{}", fresh.summary().join("\n")));
    }
    if fresh.check.disk != prep.check.disk || fresh.windows != prep.windows || fresh.services != prep.services || fresh.driver_infs != prep.driver_infs {
        return Err(format!("disk {n} or the drivers folder changed since you confirmed; nothing was written"));
    }
    let w = fresh.windows.unwrap();
    let vol = volume_at(n, w).ok_or("the Windows partition is not a volume")?;
    let l = TempLetter::mount(&vol)?;
    let root = PathBuf::from(l.root());
    let total = 3u64;
    let mut report = Vec::new();

    if let Some(dir) = &fresh.drivers {
        ui.progress(Stage::Apply, 0, total);
        ui.message(&format!("adding the drivers from {} to that Windows (DISM)...", dir.display()));
        let scratch = root.join("ImageRescue-scratch");
        std::fs::create_dir_all(&scratch).map_err(|e| format!("cannot create {}: {e}", scratch.display()))?;
        let r = run(
            "dism.exe",
            &[
                "/English",
                &format!("/Image:{}", l.root()),
                "/Add-Driver",
                &format!("/Driver:{}", dir.display()),
                "/Recurse",
                &format!("/ScratchDir:{}", scratch.display()),
            ],
        );
        let _ = std::fs::remove_dir_all(&scratch);
        let out = r.map_err(|e| format!("adding the drivers failed (the registry was not changed): {e}"))?;
        let ok = out.lines().filter(|x| x.contains("successfully installed")).count();
        let bad: Vec<&str> = out.lines().filter(|x| x.trim_start().starts_with("Installing") && !x.contains("successfully installed")).collect();
        for b in &bad {
            ui.message(b.trim());
        }
        let line = format!("drivers added: {ok} of {} from {}", ok + bad.len(), dir.display());
        ui.message(&line);
        report.push(line);
    }
    if ui.cancelled() {
        return Err("cancelled; the drivers were added, the registry was not changed".into());
    }

    ui.progress(Stage::Apply, 1, total);
    ui.message("loading the registry (SYSTEM) of that Windows...");
    let mut hive = OfflineHive::load(&root.join("Windows\\System32\\config\\SYSTEM"))?;
    let result = (|| -> Result<Vec<String>, String> {
        let sets = ["Current", "Default"].iter().map(|v| hive.dword("Select", v)).collect::<Result<Vec<_>, _>>()?;
        let mut sets: Vec<u32> = sets.into_iter().flatten().collect();
        sets.dedup();
        if sets.is_empty() {
            return Err("that Windows' registry has no Select\\Current; nothing was changed".into());
        }
        let mut lines = Vec::new();
        for cs in sets {
            for svc in &fresh.services {
                let key = format!("ControlSet{cs:03}\\Services\\{svc}");
                if !hive.exists(&key)? {
                    lines.push(format!("{svc}: not in that Windows (skipped)"));
                    continue;
                }
                let start = hive.dword(&key, "Start")?;
                let over = hive.exists(&format!("{key}\\StartOverride"))?;
                if start != Some(0) {
                    run("reg.exe", &["add", &hive.key(&key), "/v", "Start", "/t", "REG_DWORD", "/d", "0", "/f"])
                        .map_err(|e| format!("setting {svc} Start: {e}"))?;
                }
                if over {
                    run("reg.exe", &["delete", &hive.key(&format!("{key}\\StartOverride")), "/f"]).map_err(|e| format!("removing {svc} StartOverride: {e}"))?;
                }
                lines.push(if start == Some(0) && !over {
                    format!("{svc}: already starts at boot")
                } else {
                    format!(
                        "{svc}: Start {} -> 0{}",
                        start.map(|s| s.to_string()).unwrap_or("(none)".into()),
                        if over { ", StartOverride removed" } else { "" }
                    )
                });
            }
        }
        Ok(lines)
    })();
    ui.progress(Stage::Apply, 2, total);
    let unloaded = hive.unload();
    let lines = result?;
    unloaded.map_err(|e| format!("the registry was changed, but could not be unloaded (restart before using that disk): {e}"))?;
    for x in &lines {
        ui.message(x);
    }
    report.extend(lines);
    ui.progress(Stage::Apply, total, total);
    drop(l);
    let missing: Vec<String> = fresh.controllers.iter().filter(|c| c.driver.is_none()).map(|c| format!("{} ({})", c.desc, c.hwid)).collect();
    let mut msg = format!("Windows on disk {n} is prepared for {}:\n{}", if fresh.this_pc { "this PC" } else { "new hardware" }, report.join("\n"));
    if !missing.is_empty() {
        msg.push_str(&format!("\nStill no driver for: {}. If the disk is on that controller, Windows will not start until its driver is added.", missing.join("; ")));
    }
    Ok(msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn controller(ids: &[&str]) -> Controller {
        Controller { desc: String::new(), hwid: String::new(), ids: ids.iter().map(|s| s.to_string()).collect(), kind: String::new(), driver: None, services: Vec::new() }
    }

    #[test]
    fn a_locked_partition_is_not_a_disk_without_windows() {
        assert_eq!(nothing_found(Vec::new()), Ok(None));
        assert!(nothing_found(vec!["partition 3 is locked by BitLocker".into()]).unwrap_err().contains("partition 3"));
    }

    #[test]
    fn inbox_drivers_by_class() {
        assert_eq!(inbox_services(&controller(&["pci\\ven_8086&dev_7111", "pci\\cc_0101"])), ["intelide", "atapi"]);
        assert_eq!(inbox_services(&controller(&["pci\\cc_0101"])), ["pciide", "atapi"]);
        assert!(inbox_services(&controller(&["pci\\cc_0104"])).is_empty());
    }

    #[test]
    fn a_storage_driver_goes_before_an_extension() {
        let inf = |name: &str, class: &str| Inf {
            path: name.into(),
            text: format!("[version]\nclass={class}\n%a% = b, pci\\ven_8086&dev_282a&cc_0104\naddservice = iastoravc, 0x2, s\n"),
        };
        let infs = [inf("ext.inf", "extension"), inf("iastorav.inf", "scsiadapter")];
        let ids = vec!["pci\\ven_8086&dev_282a&cc_0104".to_string()];
        assert_eq!(infs_for(&infs, &ids).iter().map(|i| i.path.to_str().unwrap()).collect::<Vec<_>>(), ["iastorav.inf"]);
        assert_eq!(infs_for(&infs[..1], &ids).len(), 1);
        assert!(infs_for(&infs, &["pci\\ven_1".to_string()]).is_empty());
    }

    #[test]
    fn inf_parsing() {
        let t = "[Version]\r\nClass = SCSIAdapter ; storage\r\n[Models]\r\n%dev% = inst, PCI\\VEN_8086&DEV_9A0B&CC_0104\r\n[inst.Services]\r\nAddService = iaStorVD, 0x00000002, svc\r\nAddService = , 0x2\r\n"
            .to_ascii_lowercase();
        assert!(inf_is_storage(&t));
        assert_eq!(inf_services(&t), vec!["iastorvd".to_string()]);
        assert!(inf_matches(&t, &["pci\\ven_8086&dev_9a0b&cc_0104".into()]));
        assert!(!inf_matches(&t, &["pci\\ven_8086&dev_9a0b".into()]));
        assert!(!inf_is_storage("class = net\r\n"));
        // A filter driver in the same package is not the controller's service.
        assert_eq!(inf_services("addservice = amdsata, %spsvcinst_assocservice%, a\naddservice = amdxata,, b\n"), ["amdsata"]);
        assert_eq!(inf_services("addservice = one,, a\n"), ["one"]);
    }
}
