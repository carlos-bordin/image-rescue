//! What the session log says about the computer: hardware, firmware, disks, volumes, network and
//! everything else that differs from one run to the next. The first time all of it, later only
//! what changed. Only reads.

use crate::disk::{disk_path, list_disks, DiskInfo, Style};
use crate::handle::*;
use crate::target::{reg_dword, reg_sz};
use crate::trace::{job_runs, line};
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const BIOS: &str = "HARDWARE\\DESCRIPTION\\System\\BIOS";
const CV: &str = "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion";

/// Key ("disk 0", "part 0.2", "free") and text.
type Items = Vec<(String, String)>;

struct Known {
    quick: Option<BTreeMap<String, String>>,
    slow: Option<BTreeMap<String, String>>,
}

static KNOWN: Mutex<Known> = Mutex::new(Known { quick: None, slow: None });

fn soon<T>(m: &Mutex<T>, wait: Duration) -> Option<std::sync::MutexGuard<'_, T>> {
    let t = Instant::now();
    loop {
        match m.try_lock() {
            Ok(g) => return Some(g),
            Err(std::sync::TryLockError::Poisoned(e)) => return Some(e.into_inner()),
            Err(_) if t.elapsed() >= wait => return None,
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// Logs the state of the computer (everything the first time, then the differences). `when` names
/// the moment. Not while a job writes: looking at a volume could get in the way of locking it.
pub fn log_state(when: &str) {
    let Some(mut k) = soon(&KNOWN, Duration::from_secs(3)) else {
        line("state", &format!("{when} skipped: another look at the disks has not finished"));
        return;
    };
    let t = Instant::now();
    let now = quick();
    tell(when, t, &mut k.quick, now);
}

/// `log_state` on a thread of its own, then what takes longer (health, BitLocker). Nothing if a job
/// runs or starts.
pub fn log_state_later(when: &'static str) {
    std::thread::spawn(move || {
        if job_runs() {
            return;
        }
        log_state(when);
        let Some(mut k) = soon(&KNOWN, Duration::from_secs(3)) else { return };
        let t = Instant::now();
        if let Some(now) = slow() {
            tell(when, t, &mut k.slow, now);
        }
    });
}

fn tell(when: &str, t: Instant, old: &mut Option<BTreeMap<String, String>>, now: Items) {
    let put = |mark: &str, key: &str, text: &str| {
        let (tag, rest) = key.split_once(' ').unwrap_or((key, ""));
        line(tag, [mark, rest, text].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join(" ").as_str());
    };
    let ms = t.elapsed().as_millis();
    match old {
        None => {
            line("state", &format!("{when} full items={} ms={ms}", now.len()));
            now.iter().for_each(|(k, v)| put("", k, v));
        }
        Some(o) => {
            let gone: Vec<&String> = o.keys().filter(|k| !now.iter().any(|(n, _)| n == *k)).collect();
            let new: Vec<_> = now.iter().filter(|(k, v)| o.get(k) != Some(v)).collect();
            line("state", &format!("{when} changed={} ms={ms}", gone.len() + new.len()));
            gone.iter().for_each(|k| put("-", k, ""));
            new.iter().for_each(|(k, v)| put(if o.contains_key(k) { "~" } else { "+" }, k, v));
        }
    }
    *old = Some(now.into_iter().collect());
}

pub fn model() -> Option<String> {
    let v = |n| reg_sz(BIOS, n).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    v("SystemProductName").or_else(|| v("BaseBoardProduct"))
}

#[link(name = "shell32")]
extern "system" {
    fn IsUserAnAdmin() -> i32;
}

pub fn is_admin() -> bool {
    unsafe { IsUserAnAdmin() != 0 }
}

/// Seconds since the computer started.
pub fn uptime() -> u64 {
    unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() / 1000 }
}

fn quick() -> Items {
    // A drive without a medium must not open a message box.
    use windows_sys::Win32::System::Diagnostics::Debug::{SetThreadErrorMode, SEM_FAILCRITICALERRORS};
    let mut old = 0;
    unsafe { SetThreadErrorMode(SEM_FAILCRITICALERRORS, &mut old) };
    let mut v = computer();
    v.extend(devices());
    v.extend(disks());
    v.extend(network());
    unsafe { SetThreadErrorMode(old, std::ptr::null_mut()) };
    v
}

fn computer() -> Items {
    let mut v: Items = Vec::new();
    let mut add = |k: &str, t: String| v.push((k.into(), t));
    let b = |n| reg_sz(BIOS, n).unwrap_or_default().trim().to_string();
    add("pc", format!("maker=\"{}\" model=\"{}\" sku=\"{}\" board=\"{} {}\"", b("SystemManufacturer"), b("SystemProductName"), b("SystemSKU"), b("BaseBoardManufacturer"), b("BaseBoardProduct")));
    add("bios", format!("vendor=\"{}\" version=\"{}\" date={}", b("BIOSVendor"), b("BIOSVersion"), b("BIOSReleaseDate")));
    add(
        "cpu",
        format!(
            "\"{}\" threads={} ram={}M",
            reg_sz("HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0", "ProcessorNameString").unwrap_or_default().trim(),
            std::thread::available_parallelism().map_or(0, |n| n.get()),
            total_memory() >> 20
        ),
    );
    add(
        "fw",
        match crate::secboot::read_firmware() {
            Ok(f) => {
                let has = |year: &str| f.db.certs.iter().any(|c| crate::secboot::Cert::cn(&c.subject).contains(year)) as u8;
                format!("mode=UEFI secureboot={} db={} ca2011={} ca2023={} dbx_hashes={}", f.secure_boot_on as u8, f.db.certs.len(), has("2011"), has("2023"), f.dbx.sha256.len())
            }
            Err(e) => format!("mode={} ({e})", crate::pe::firmware_mode().unwrap_or("?")),
        },
    );
    let c = |n| reg_sz(CV, n).unwrap_or_default();
    add(
        "os",
        format!(
            "\"{}\" {} build={}.{} edition={} type={} lang={}{}",
            crate::wininfo::product_name(&c("ProductName"), c("CurrentBuild").parse().unwrap_or(0)),
            c("DisplayVersion"),
            c("CurrentBuild"),
            reg_dword(CV, "UBR").unwrap_or(0),
            c("EditionID"),
            c("InstallationType"),
            reg_sz("SYSTEM\\CurrentControlSet\\Control\\Nls\\Language", "InstallLanguage").unwrap_or_default(),
            reg_sz(&format!("{CV}\\WinPE"), "Version").map(|p| format!(" winpe={p}")).unwrap_or_default()
        ),
    );
    add("tz", reg_sz("SYSTEM\\CurrentControlSet\\Control\\TimeZoneInformation", "TimeZoneKeyName").unwrap_or_default());
    let svc = |n: &str| reg_dword(&format!("SYSTEM\\CurrentControlSet\\Services\\{n}"), "Start").map_or("-".into(), |s| s.to_string());
    add("svc", ["VSS", "swprv", "vds", "vhdmp", "fvevol", "stornvme", "storahci", "iaStorVD", "UASPStor", "LanmanWorkstation"].map(|n| format!("{n}={}", svc(n))).join(" "));
    let mm = "SYSTEM\\CurrentControlSet\\Control\\Session Manager";
    let pending: Vec<&str> = [
        ("cbs", reg_key("SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Component Based Servicing\\RebootPending")),
        ("update", reg_key("SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\WindowsUpdate\\Auto Update\\RebootRequired")),
    ]
    .iter()
    .filter(|p| p.1)
    .map(|p| p.0)
    .collect();
    add("boot", format!("restart_pending={} faststart={}", if pending.is_empty() { "no".into() } else { pending.join(",") }, reg_dword(&format!("{mm}\\Power"), "HiberbootEnabled").map_or("-".into(), |n| n.to_string())));
    let mut p: windows_sys::Win32::System::Power::SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
    if unsafe { windows_sys::Win32::System::Power::GetSystemPowerStatus(&mut p) } != 0 {
        let battery = if p.BatteryFlag & 128 != 0 || p.BatteryLifePercent > 100 { "none".into() } else { format!("{}0-{0}9%", p.BatteryLifePercent / 10) };
        add("power", format!("ac={} battery={battery}", p.ACLineStatus));
    }
    v
}

fn total_memory() -> u64 {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    unsafe { GlobalMemoryStatusEx(&mut m) };
    m.ullTotalPhys
}

fn reg_key(key: &str) -> bool {
    use windows_sys::Win32::System::Registry::*;
    let mut h: HKEY = std::ptr::null_mut();
    let ok = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, wide(key).as_ptr(), 0, KEY_READ, &mut h) } == 0;
    if ok {
        unsafe { RegCloseKey(h) };
    }
    ok
}

/// Storage, network and USB controllers with their drivers, and devices that do not work.
fn devices() -> Items {
    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::*;
    const HAS_PROBLEM: u32 = 0x400;
    let mut out: Items = Vec::new();
    let mut broken: Items = Vec::new();
    let set = unsafe { SetupDiGetClassDevsW(std::ptr::null(), std::ptr::null(), std::ptr::null_mut(), DIGCF_PRESENT | DIGCF_ALLCLASSES) };
    if set as isize == -1 {
        return out;
    }
    let prop = |dd: &SP_DEVINFO_DATA, p: u32| -> Vec<String> {
        let mut b = vec![0u16; 4096];
        if unsafe { SetupDiGetDeviceRegistryPropertyW(set, dd, p, std::ptr::null_mut(), b.as_mut_ptr() as *mut u8, 8192, std::ptr::null_mut()) } == 0 {
            return Vec::new();
        }
        b.split(|&c| c == 0).take_while(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
    };
    for i in 0.. {
        let mut dd: SP_DEVINFO_DATA = unsafe { std::mem::zeroed() };
        dd.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
        if unsafe { SetupDiEnumDeviceInfo(set, i, &mut dd) } == 0 {
            break;
        }
        let (mut status, mut problem) = (0u32, 0u32);
        let known = unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, dd.DevInst, 0) } == 0;
        let problem = if known && status & HAS_PROBLEM != 0 { problem } else { 0 };
        let hw = prop(&dd, SPDRP_HARDWAREID);
        let cc = hw.iter().chain(prop(&dd, SPDRP_COMPATIBLEIDS).iter()).find_map(|s| s.to_ascii_uppercase().strip_prefix("PCI\\CC_").filter(|c| c.len() == 6).map(String::from)).unwrap_or_default();
        let controller = ["01", "02", "0C03"].iter().any(|c| cc.starts_with(c));
        if !controller && problem == 0 {
            continue;
        }
        let first = |p| prop(&dd, p).into_iter().next().unwrap_or_default();
        let id = hw.first().cloned().unwrap_or_default();
        let drv = format!("SYSTEM\\CurrentControlSet\\Control\\Class\\{}", first(SPDRP_DRIVER));
        let d = |n| reg_sz(&drv, n).unwrap_or_default();
        let text = format!("\"{}\" svc={} drv={} {} inf={} problem={problem}", first(SPDRP_DEVICEDESC), first(SPDRP_SERVICE), d("DriverVersion"), d("ProviderName"), d("InfPath"));
        if controller {
            out.push((format!("ctrl {cc} {id}"), text));
        } else {
            broken.push((format!("dev {id}"), text));
        }
    }
    unsafe { SetupDiDestroyDeviceInfoList(set) };
    if broken.len() > 40 {
        let more = broken.len() - 40;
        broken.truncate(40);
        broken.push(("dev more".into(), format!("{more} other devices with a problem")));
    }
    out.extend(broken);
    // Two of the same kind.
    for i in 1..out.len() {
        let same = out[..i].iter().filter(|(k, _)| k.split(" #").next() == Some(out[i].0.as_str())).count();
        if same > 0 {
            let k = format!("{} #{}", out[i].0, same + 1);
            out[i].0 = k;
        }
    }
    out
}

fn kind(type_guid: &str, mbr: u8) -> String {
    match type_guid.to_ascii_uppercase().get(..8) {
        Some("C12A7328") => "ESP".into(),
        Some("E3C9E316") => "MSR".into(),
        Some("EBD0A0A2") => "data".into(),
        Some("DE94BBA4") => "WinRE".into(),
        Some("0FC63DAF" | "0657FD6D") => "linux".into(),
        Some("AF9B60A0" | "5808C8AA") => "LDM".into(),
        Some("E75CAF8F") => "spaces".into(),
        Some(g) => g.into(),
        None => format!("{mbr:#04x}"),
    }
}

/// Firmware version, Windows' offline/read-only marks, identity in the partition table.
fn disk_extra(d: &DiskInfo) -> String {
    use windows_sys::Win32::System::Ioctl::*;
    let Ok(h) = open(&disk_path(d.number), GENERIC_READ, 0) else { return String::new() };
    let mut b = vec![0u8; 1024];
    let mut s = String::new();
    if ioctl(&h, IOCTL_STORAGE_QUERY_PROPERTY, &[0u8; 12], &mut b).is_ok() {
        let at = u32::from_le_bytes(b[20..24].try_into().unwrap()) as usize;
        if at > 0 && at < b.len() {
            s.push_str(&format!(" fw={}", String::from_utf8_lossy(b[at..].split(|&c| c == 0).next().unwrap_or(&[])).trim()));
        }
    }
    let mut a = [0u8; 16];
    if ioctl(&h, IOCTL_DISK_GET_DISK_ATTRIBUTES, &[], &mut a).is_ok() {
        s.push_str(&format!(" offline={} readonly={}", a[8] & 1, a[8] >> 1 & 1));
    }
    let mut l = vec![0u8; 64 * 1024];
    if ioctl(&h, IOCTL_DISK_GET_DRIVE_LAYOUT_EX, &[], &mut l).is_ok() {
        match d.style {
            Style::Gpt => s.push_str(&format!(" id={}", crate::disk::guid_text(l[8..24].try_into().unwrap()))),
            Style::Mbr => s.push_str(&format!(" id={:08X}", u32::from_le_bytes(l[8..12].try_into().unwrap()))),
            Style::Raw => {}
        }
    }
    s
}

fn disks() -> Items {
    let mut out: Items = Vec::new();
    let mut free = Vec::new();
    let mut vols: Vec<(String, u32, u64)> = Vec::new();
    let mut other = Vec::new();
    for (path, ext) in crate::volume::all_volumes() {
        match ext.as_deref() {
            Ok([e]) => vols.push((path, e.disk, e.offset)),
            Ok(e) => other.push((path, format!("pieces={}", e.len()))),
            Err(e) => other.push((path, format!("err={}", e.raw_os_error().unwrap_or(-1)))),
        }
    }
    // Only a report; the volume that hid them is listed above with its error.
    let media = crate::pe::media_disks().unwrap_or_default();
    for d in list_disks() {
        let n = d.number;
        out.push((
            format!("disk {n}"),
            format!(
                "bus={} model=\"{}\" sn=\"{}\" bytes={} sector={}/{} style={:?} parts={} removable={} reads={}{}{}",
                d.bus_name(),
                format!("{} {}", d.vendor, d.model).trim(),
                d.serial,
                d.size,
                d.sector_size,
                crate::disk::physical_sector(&d),
                d.style,
                d.partitions.len(),
                d.removable as u8,
                crate::disk::reads_at_once(&d),
                disk_extra(&d),
                if media.contains(&n) { " rescue-media" } else { "" }
            ),
        ));
        for p in &d.partitions {
            let vol = vols.iter().position(|(_, disk, off)| *disk == n && *off == p.offset).map(|i| vols.remove(i));
            let text = vol.map_or("no-volume".into(), |(path, _, _)| volume(&path, &mut free));
            out.push((format!("part {n}.{}", p.number), format!("{} off={} len={} {text}", kind(&p.type_guid, p.mbr_type), p.offset, p.len)));
        }
    }
    for (path, why) in vols.into_iter().map(|(p, d, o)| (p, format!("disk={d} off={o}"))).chain(other) {
        let id = path.split(['{', '-']).nth(1).unwrap_or("?").to_string();
        out.push((format!("vol {id}"), format!("{why} {}", volume(&path, &mut free))));
    }
    if !free.is_empty() {
        out.push(("free".into(), free.join(" ")));
    }
    out
}

fn volume(path: &str, free: &mut Vec<String>) -> String {
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumeInformationW};
    let letter = crate::wim::existing_letter(path).map_or("-".into(), |c| format!("{c}:"));
    if unsafe { GetDriveTypeW(wide(path).as_ptr()) } == 5 {
        return format!("{letter} cdrom");
    }
    let (mut label, mut fs, mut flags, mut serial) = ([0u16; 64], [0u16; 32], 0u32, 0u32);
    let ok = unsafe { GetVolumeInformationW(wide(path).as_ptr(), label.as_mut_ptr(), 64, &mut serial, std::ptr::null_mut(), &mut flags, fs.as_mut_ptr(), 32) };
    if ok == 0 {
        // 0x80310000: locked by BitLocker; 1005: no file system Windows knows.
        return format!("{letter} fs=? err={:#x}", last_error().raw_os_error().unwrap_or(0));
    }
    let text = |w: &[u16]| String::from_utf16_lossy(w.split(|&c| c == 0).next().unwrap_or(&[]));
    if let Some((_, f)) = crate::volume::sizes(path) {
        let id = if letter == "-" { path.split(['{', '-']).nth(1).unwrap_or("?").to_string() } else { letter.clone() };
        free.push(format!("{id}={:.1}G", f as f64 / (1u64 << 30) as f64));
    }
    let dirty = || -> Option<u8> {
        const FSCTL_IS_VOLUME_DIRTY: u32 = 0x0009_0078;
        let h = open(path.trim_end_matches('\\'), GENERIC_READ, 0).ok()?;
        let mut b = [0u8; 4];
        ioctl(&h, FSCTL_IS_VOLUME_DIRTY, &[], &mut b).ok()?;
        Some(b[0] & 1)
    };
    format!("{letter} fs={} label=\"{}\" sn={serial:08X} dirty={}{}", text(&fs), text(&label), dirty().map_or("?".into(), |d| d.to_string()), if flags & 0x8_0000 != 0 { " readonly" } else { "" })
}

/// Adapters (not loopback) and network drives.
fn network() -> Items {
    use windows_sys::Win32::NetworkManagement::IpHelper::*;
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_UNSPEC, SOCKADDR_IN, SOCKET_ADDRESS};
    let mut out: Items = Vec::new();
    // u64: the list needs that alignment.
    let mut buf = vec![0u64; 8 * 1024];
    let mut len = (buf.len() * 8) as u32;
    let mut r = 1;
    for _ in 0..3 {
        r = unsafe { GetAdaptersAddresses(AF_UNSPEC as u32, GAA_FLAG_INCLUDE_GATEWAYS, std::ptr::null(), buf.as_mut_ptr() as *mut _, &mut len) };
        if r != 111 {
            break;
        }
        buf.resize(len as usize / 8 + 1024, 0);
        len = (buf.len() * 8) as u32;
    }
    let ip = |a: &SOCKET_ADDRESS| -> Option<String> {
        unsafe {
            let s = (a.lpSockaddr as *const SOCKADDR_IN).as_ref().filter(|s| s.sin_family == AF_INET)?;
            Some(std::net::Ipv4Addr::from(u32::from_be(s.sin_addr.S_un.S_addr)).to_string())
        }
    };
    let text = |p: *const u16| unsafe {
        if p.is_null() { String::new() } else { String::from_utf16_lossy(std::slice::from_raw_parts(p, (0..).take_while(|&k| *p.add(k) != 0).count())) }
    };
    if r == 0 {
        let mut p = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while let Some(a) = unsafe { p.as_ref() } {
            p = a.Next;
            if a.IfType == 24 {
                continue;
            }
            let (mut ips, mut gws) = (Vec::new(), Vec::new());
            let mut u = a.FirstUnicastAddress;
            while let Some(x) = unsafe { u.as_ref() } {
                ips.extend(ip(&x.Address).map(|i| format!("{i}/{}", x.OnLinkPrefixLength)));
                u = x.Next;
            }
            let mut g = a.FirstGatewayAddress;
            while let Some(x) = unsafe { g.as_ref() } {
                gws.extend(ip(&x.Address));
                g = x.Next;
            }
            let up = a.OperStatus == 1;
            let speed = if up { format!(" mbps={}", a.TransmitLinkSpeed / 1_000_000) } else { String::new() };
            out.push((format!("net \"{}\"", text(a.Description)), format!("up={}{speed} ip={} gw={}", up as u8, ips.join(","), gws.join(","))));
        }
    } else {
        out.push(("net".into(), format!("err={r}")));
    }
    for (l, unc) in crate::net::mapped_drives() {
        out.push((format!("share {l}"), unc));
    }
    out
}

/// Health of the disks, BitLocker, where WinRE is. None: a job started meanwhile.
fn slow() -> Option<Items> {
    let mut out: Items = Vec::new();
    for d in list_disks() {
        if job_runs() {
            return None;
        }
        out.push((format!("smart {}", d.number), crate::damage::raw_health(&d)));
        if job_runs() {
            return None;
        }
        for p in crate::bitlocker::partitions(d.number) {
            out.push((format!("bitlk {}.{}", d.number, p.number), if p.unlocked { "unlocked" } else { "LOCKED" }.into()));
        }
    }
    if !crate::pe::is_winpe() {
        out.push(("winre".into(), crate::rescue::winre_wim().map_or_else(|_| "none".into(), |p| p.display().to_string())));
    }
    Some(out)
}

/// Errors and warnings about disks, file systems, snapshots and power in Windows' own event log
/// within the last `secs` seconds. Nothing in the rescue environment (it has no event log).
pub fn events(secs: u64) -> Vec<String> {
    if crate::pe::is_winpe() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for log in ["System", "Application"] {
        let q = format!("/q:*[System[(Level=1 or Level=2 or Level=3) and TimeCreated[timediff(@SystemTime) <= {}]]]", secs * 1000);
        let r = crate::quiet(&mut std::process::Command::new(crate::system32("wevtutil.exe"))).args(["qe", log, &q, "/f:xml", "/c:200"]).output();
        if let Ok(o) = r {
            out.extend(crate::console_text(&o.stdout).split("<Event ").skip(1).filter_map(event));
        }
    }
    // The same one again and again: once, with how often.
    let mut told: Vec<(String, u32)> = Vec::new();
    for e in out {
        match told.iter_mut().find(|t| t.0 == e) {
            Some(t) => t.1 += 1,
            None => told.push((e, 1)),
        }
    }
    let more = told.len().saturating_sub(30);
    let mut v: Vec<String> = told.into_iter().take(30).map(|(e, n)| if n > 1 { format!("x{n} {e}") } else { e }).collect();
    if more > 0 {
        v.push(format!("{more} more"));
    }
    v
}

/// One event of `wevtutil /f:xml` as a line, if it comes from a source that matters here.
fn event(x: &str) -> Option<String> {
    const SOURCES: [&str; 19] = [
        "disk", "ntfs", "volsnap", "volmgr", "partmgr", "stor", "nvme", "usb", "vss", "spp", "vds", "virtual disk", "vhdmp", "bitlocker", "kernel-power", "whea", "fastfat", "exfat", "smb",
    ];
    let between = |a: &str, b: &str| x.split_once(a).and_then(|(_, r)| r.split_once(b)).map(|(v, _)| v.trim());
    // Attributes come in ' or ".
    let source = between("Provider Name='", "'").or_else(|| between("Provider Name=\"", "\""))?;
    let low = source.to_ascii_lowercase();
    if !SOURCES.iter().any(|s| low.contains(s)) {
        return None;
    }
    let id = x.split_once("<EventID").and_then(|(_, r)| r.split_once('>')).and_then(|(_, r)| r.split_once('<')).map_or("?", |(v, _)| v);
    let data: Vec<&str> = x.split("<Data").skip(1).filter_map(|d| d.split_once('>')?.1.split_once("</Data>").map(|(v, _)| v.trim())).filter(|v| !v.is_empty()).take(8).collect();
    let data: String = data.join("; ").chars().take(300).collect();
    Some(format!("{source} id={id} level={} {data}", between("<Level>", "<").unwrap_or("?")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_of_other_programs_are_left_out() {
        let x = "xmlns='u'><System><Provider Name='disk'/><EventID Qualifiers='49156'>7</EventID><Level>2</Level></System><EventData><Data>\\Device\\Harddisk1\\DR1</Data><Data Name='n'>5</Data></EventData></Event>";
        assert_eq!(event(x).unwrap(), "disk id=7 level=2 \\Device\\Harddisk1\\DR1; 5");
        assert!(event(&x.replace("'disk'", "'DistributedCOM'")).is_none());
        assert!(event("<System>").is_none());
    }

    /// Looks at this computer; only reads.
    #[test]
    fn the_state_is_complete_and_stable() {
        let a = quick();
        for k in ["pc", "bios", "cpu", "fw", "os", "svc", "boot"] {
            assert!(a.iter().any(|(n, _)| n == k), "{k} is missing");
        }
        let keys: std::collections::BTreeSet<&String> = a.iter().map(|(k, _)| k).collect();
        assert_eq!(keys.len(), a.len(), "a key is there twice: {a:?}");
    }
}
