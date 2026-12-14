//! Apply a Windows image file (.wim / .esd) onto a whole disk: new GPT (EFI system, MSR,
//! Windows), format, `dism /Apply-Image`, then `bcdboot` to make it bootable (UEFI).
//!
//! The disk goes through the same guard as a restore: `check_target` (protected disks,
//! virtual-only unless allowed), the user's confirmation, a fresh re-check that must match,
//! then `DiskTarget::open` (lock + dismount + identity check on the write handle).

use crate::disk::{query_disk, DiskInfo};
use crate::handle::wide;
use crate::jobs::{fmt_bytes, JobUi, Stage};
use crate::target::{check_target, set_gpt_type, volume_at, CheckOptions, DiskTarget, TargetCheck, BUS_FILE_BACKED_VIRTUAL};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;
use windows_sys::core::GUID;

const MIB: u64 = 1 << 20;
const ESP_BYTES: u64 = 260 * MIB; // FAT32 minimum on 4Kn disks
const MSR_BYTES: u64 = 16 * MIB;
const ESP_TYPE: GUID = GUID::from_u128(0xC12A7328_F81F_11D2_BA4B_00A0C93EC93B);
const MSR_TYPE: GUID = GUID::from_u128(0xE3C9E316_0B5C_4DB8_817D_F92DF00215AE);
const DATA_TYPE: GUID = GUID::from_u128(0xEBD0A0A2_B9E5_4433_87C0_68B6B72699C7);
const CANCELLED: &str = "cancelled by the user; the target disk is incomplete and will not boot";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WimImage {
    pub index: u32,
    pub name: String,
    pub description: String,
    /// Expanded size of the files, bytes.
    pub size: u64,
}

fn system32(exe: &str) -> PathBuf {
    PathBuf::from(std::env::var("SystemRoot").unwrap_or("C:\\Windows".into())).join("System32").join(exe)
}

pub(crate) fn run(exe: &str, args: &[&str]) -> Result<String, String> {
    let o = crate::quiet(&mut Command::new(system32(exe))).args(args).output().map_err(|e| format!("cannot run {exe}: {e}"))?;
    let text = String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr);
    if o.status.success() {
        Ok(text)
    } else {
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty() && !l.contains('%')).collect();
        Err(format!(
            "{exe} failed (exit code {}):\n{}",
            o.status.code().unwrap_or(-1),
            lines[lines.len().saturating_sub(6)..].join("\n")
        ))
    }
}

/// Images in a .wim/.esd file (index, name, description, size).
pub fn list_images(wim: &Path) -> Result<Vec<WimImage>, String> {
    let ext = wim.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    if ext == "swm" {
        return Err("split images (.swm) are not supported yet; join them into one .wim first".into());
    }
    if !wim.is_file() {
        return Err(format!("{} not found", wim.display()));
    }
    if ext == "mrimg" {
        return Err(format!(
            "{} is a Macrium Reflect image, not a Windows image (.wim/.esd). Image Rescue cannot open it: restore it with Macrium Reflect's own rescue media, or back up the source disk with Image Rescue (.cimg) instead",
            wim.display()
        ));
    }
    // .wim and .esd both start with "MSWIM\0\0\0"; anything else would only get a cryptic DISM error.
    let mut magic = [0u8; 8];
    let ok = std::fs::File::open(wim).and_then(|mut f| f.read_exact(&mut magic)).is_ok();
    if !ok || &magic != b"MSWIM\0\0\0" {
        return Err(format!("{} is not a Windows image (.wim/.esd): no WIM header", wim.display()));
    }
    let out = run("dism.exe", &["/English", "/Get-WimInfo", &format!("/WimFile:{}", wim.display())])?;
    let mut v: Vec<WimImage> = Vec::new();
    for l in out.lines() {
        let l = l.trim();
        let val = |k: &str| l.strip_prefix(k).map(|s| s.trim().to_string());
        if let Some(i) = val("Index :") {
            v.push(WimImage { index: i.parse().unwrap_or(0), name: String::new(), description: String::new(), size: 0 });
        } else if let Some(last) = v.last_mut() {
            if let Some(n) = val("Name :") {
                last.name = n;
            } else if let Some(d) = val("Description :") {
                last.description = d;
            } else if let Some(s) = val("Size :") {
                last.size = s.chars().filter(|c| c.is_ascii_digit()).collect::<String>().parse().unwrap_or(0);
            }
        }
    }
    if v.is_empty() {
        return Err(format!("no images found in {}", wim.display()));
    }
    Ok(v)
}

/// Warning text if image `img` is a setup or WinPE image rather than an installable Windows
/// (Media Creation Tool `.esd` files list those before the editions).
fn not_installable(wim: &Path, img: &WimImage) -> Option<String> {
    let out = run(
        "dism.exe",
        &["/English", "/Get-WimInfo", &format!("/WimFile:{}", wim.display()), &format!("/Index:{}", img.index)],
    )
    .ok()?;
    let inst = out.lines().find_map(|l| l.trim().strip_prefix("Installation :").map(|s| s.trim().to_string()));
    let name = img.name.to_ascii_lowercase();
    let pe = inst.as_deref().is_some_and(|s| s.eq_ignore_ascii_case("WindowsPE"));
    if pe || name.contains("setup") || name.contains("windows pe") {
        Some(format!(
            "\"{}\" is a setup/WinPE image ({}), not an installable Windows; it will not boot to a desktop. Pick an edition such as \"Windows 11 Pro\"",
            img.name,
            inst.unwrap_or_else(|| "type unknown".into())
        ))
    } else {
        None
    }
}

/// (offset, length, type, name) of the new partitions for a disk of `size` bytes.
fn layout_for(size: u64) -> Vec<(u64, u64, GUID, &'static str)> {
    let esp = MIB;
    let msr = esp + ESP_BYTES;
    let win = msr + MSR_BYTES;
    // Leave the last MiB for the backup GPT (needs 33 sectors) and alignment.
    let end = (size / MIB).saturating_sub(1) * MIB;
    vec![
        // Created as basic data so it can get a drive letter for format + bcdboot; turned into
        // the EFI system partition at the end (Windows does not mount ESPs).
        (esp, ESP_BYTES, DATA_TYPE, "EFI system partition"),
        (msr, MSR_BYTES, MSR_TYPE, "Microsoft reserved partition"),
        (win, end.saturating_sub(win), DATA_TYPE, "Basic data partition"),
    ]
}

pub struct ApplyPrep {
    pub wim: PathBuf,
    pub image: WimImage,
    pub check: TargetCheck,
    pub allow_physical: bool,
    pub layout: Vec<(u64, u64, GUID, &'static str)>,
}

impl ApplyPrep {
    pub fn refused(&self) -> bool {
        !self.check.refusals.is_empty()
    }

    pub fn summary(&self) -> Vec<String> {
        let d = &self.check.disk;
        let mut v = vec![
            format!(
                "Target: disk {} - {} {} [{}], {} ({} B sectors), currently {}",
                d.number,
                d.vendor,
                d.model,
                d.bus_name(),
                fmt_bytes(d.size),
                d.sector_size,
                if d.partitions.is_empty() { "empty".to_string() } else { format!("{} partitions", d.partitions.len()) }
            ),
            format!(
                "Image: {} (index {}), {} of files, from {}",
                self.image.name,
                self.image.index,
                fmt_bytes(self.image.size),
                self.wim.display()
            ),
            "New layout (UEFI, GPT):".into(),
            format!("  1  EFI system partition  {}  FAT32", fmt_bytes(self.layout[0].1)),
            format!("  2  Microsoft reserved    {}", fmt_bytes(self.layout[1].1)),
            format!("  3  Windows               {}  NTFS", fmt_bytes(self.layout[2].1)),
            "Then: apply the image to partition 3 and install the boot files (bcdboot) on partition 1.".into(),
        ];
        for w in &self.check.warnings {
            v.push(format!("note: {w}"));
        }
        for r in &self.check.refusals {
            v.push(format!("REFUSED: {r}"));
        }
        v
    }
}

/// Read-only: checks disk `disk` as a target for image `index` of `wim`.
pub fn prepare_apply(wim: &Path, index: u32, disk: u32, allow_physical: bool) -> Result<ApplyPrep, String> {
    let image = list_images(wim)?
        .into_iter()
        .find(|i| i.index == index)
        .ok_or_else(|| format!("image index {index} not found in {}", wim.display()))?;
    let d0 = query_disk(disk).map_err(|e| format!("cannot read disk {disk}: {e}"))?;
    let need = image.size + image.size / 10 + (1 << 30);
    let mut fits = |size: u64| -> Result<Vec<String>, String> {
        let l = layout_for(size);
        if l[2].1 < need {
            return Err(format!(
                "the disk is too small: the Windows partition would be {}, the image needs about {}",
                fmt_bytes(l[2].1),
                fmt_bytes(need)
            ));
        }
        Ok(vec![format!("everything on disk {disk} is erased")])
    };
    let mut check = check_target(disk, wim, d0.sector_size, &mut fits, &CheckOptions { allow_physical })
        .map_err(|e| format!("cannot check disk {disk}: {e}"))?;
    if let Some(w) = not_installable(wim, &image) {
        check.warnings.push(w);
    }
    let layout = layout_for(check.disk.size);
    Ok(ApplyPrep { wim: wim.to_path_buf(), image, check, allow_physical, layout })
}

fn free_letter() -> Option<char> {
    let mask = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
    // From the end, away from the letters Windows hands out first.
    (b'G'..=b'Y').rev().find(|i| mask & (1 << (i - b'A')) == 0).map(|i| i as char)
}

/// A drive letter for a volume: the one Windows already gave it, or a temporary one that is
/// removed on drop.
pub(crate) struct TempLetter(char, bool);

impl TempLetter {
    pub(crate) fn mount(volume: &str) -> Result<TempLetter, String> {
        use windows_sys::Win32::Storage::FileSystem::SetVolumeMountPointW;
        if let Some(l) = existing_letter(volume) {
            return Ok(TempLetter(l, false));
        }
        let l = free_letter().ok_or("no free drive letter")?;
        let mp = wide(&format!("{l}:\\"));
        let vol = wide(&format!("{}\\", volume.trim_end_matches('\\')));
        if unsafe { SetVolumeMountPointW(mp.as_ptr(), vol.as_ptr()) } == 0 {
            return Err(format!("cannot assign {l}: to the new volume: {}", std::io::Error::last_os_error()));
        }
        Ok(TempLetter(l, true))
    }
    pub(crate) fn root(&self) -> String {
        format!("{}:\\", self.0)
    }
    pub(crate) fn drive(&self) -> String {
        format!("{}:", self.0)
    }
}

impl Drop for TempLetter {
    fn drop(&mut self) {
        if !self.1 {
            return;
        }
        let mp = wide(&self.root());
        unsafe { windows_sys::Win32::Storage::FileSystem::DeleteVolumeMountPointW(mp.as_ptr()) };
    }
}

/// The drive letter a volume already has, if any.
pub(crate) fn existing_letter(volume: &str) -> Option<char> {
    use windows_sys::Win32::Storage::FileSystem::GetVolumePathNamesForVolumeNameW;
    let vol = wide(&format!("{}\\", volume.trim_end_matches('\\')));
    let mut buf = [0u16; 1024];
    let mut len = 0u32;
    if unsafe { GetVolumePathNamesForVolumeNameW(vol.as_ptr(), buf.as_mut_ptr(), buf.len() as u32, &mut len) } == 0 {
        return None;
    }
    String::from_utf16_lossy(&buf[..len as usize])
        .split('\0')
        .find(|p| p.len() == 3 && p.ends_with(":\\"))
        .and_then(|p| p.chars().next())
}

fn same_disk(a: &DiskInfo, b: &DiskInfo) -> bool {
    a.size == b.size && a.bus_type == b.bus_type && a.model == b.model && a.serial == b.serial && a.sector_size == b.sector_size
}

/// Runs `dism /Apply-Image`, reporting its percentage; kills it on cancel.
fn dism_apply(wim: &Path, index: u32, dir: &str, ui: &dyn JobUi) -> Result<(), String> {
    let mut child = crate::quiet(&mut Command::new(system32("dism.exe")))
        .args([
            "/English",
            "/Apply-Image",
            &format!("/ImageFile:{}", wim.display()),
            &format!("/Index:{index}"),
            &format!("/ApplyDir:{dir}"),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run dism: {e}"))?;
    let mut out = child.stdout.take().unwrap();
    // Drain stderr on its own thread so a chatty dism can never block on a full pipe.
    let mut errp = child.stderr.take().unwrap();
    let err_reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = errp.read_to_string(&mut s);
        s
    });
    let mut all = String::new();
    let mut buf = [0u8; 4096];
    let cancel = ui.cancel_flag();
    // Read on this thread; a watcher thread kills dism if the user cancels.
    let pid = child.id();
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let done_w = done.clone();
    let watch = std::thread::spawn(move || loop {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            let _ = crate::quiet(&mut Command::new(system32("taskkill.exe"))).args(["/PID", &pid.to_string(), "/T", "/F"]).output();
            return;
        }
        if done_w.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
    });
    loop {
        let n = out.read(&mut buf).unwrap_or(0);
        if n == 0 {
            break;
        }
        let chunk = String::from_utf8_lossy(&buf[..n]).to_string();
        all.push_str(&chunk);
        // Progress looks like "[====   45.0%   ]"; take the last percentage seen.
        if let Some(p) = chunk.rfind('%') {
            let head = &chunk[..p];
            let start = head.rfind(|c: char| !(c.is_ascii_digit() || c == '.')).map(|i| i + 1).unwrap_or(0);
            if let Ok(pct) = head[start..].parse::<f64>() {
                ui.progress(Stage::Apply, (pct * 10.0) as u64, 1000);
            }
        }
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = watch.join();
    if ui.cancelled() {
        return Err(CANCELLED.into());
    }
    if !status.success() {
        let err = err_reader.join().unwrap_or_default();
        let text = all + &err;
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty() && !l.contains('%')).map(str::trim).collect();
        return Err(format!(
            "applying the image failed (dism exit code {}):\n{}",
            status.code().unwrap_or(-1),
            lines[lines.len().saturating_sub(6)..].join("\n")
        ));
    }
    Ok(())
}

/// Erases disk `prep.check.disk`, lays out UEFI/GPT, applies the image and installs boot files.
/// Returns a summary for the user.
pub fn apply_to_disk(prep: &ApplyPrep, ui: &dyn JobUi) -> Result<String, String> {
    let t0 = Instant::now();
    let n = prep.check.disk.number;
    // Fresh check: must match what the user confirmed.
    let fresh = prepare_apply(&prep.wim, prep.image.index, n, prep.allow_physical)?;
    if fresh.refused() {
        return Err(format!("disk {n} is now refused:\n{}", fresh.check.refusals.join("\n")));
    }
    if fresh.check.disk != prep.check.disk || fresh.check.volumes != prep.check.volumes || fresh.image != prep.image {
        return Err(format!("disk {n} or the image changed since you confirmed; nothing was written"));
    }
    ui.progress(Stage::Apply, 0, 1000);
    ui.message(&format!("writing a new partition table to disk {n}..."));
    let mut t = DiskTarget::open(&fresh.check).map_err(|e| format!("{e}; nothing was written"))?;
    t.write_new_gpt(&fresh.layout).map_err(|e| format!("disk {n}: {e}"))?;
    t.close();
    if ui.cancelled() {
        return Err(CANCELLED.into());
    }

    // The new volumes, by disk and offset; then the same identity check before formatting.
    let (esp_off, win_off) = (fresh.layout[0].0, fresh.layout[2].0);
    let esp_vol = volume_at(n, esp_off).ok_or("the new EFI system partition did not appear")?;
    let win_vol = volume_at(n, win_off).ok_or("the new Windows partition did not appear")?;
    let now = query_disk(n).map_err(|e| format!("cannot re-check disk {n}: {e}"))?;
    let offs: Vec<u64> = now.partitions.iter().map(|p| p.offset).collect();
    if !same_disk(&now, &fresh.check.disk) || offs != vec![esp_off, fresh.layout[1].0, win_off] {
        return Err(format!("disk {n} does not look like the disk just partitioned; stopping before formatting"));
    }
    let s = TempLetter::mount(&esp_vol)?;
    let w = TempLetter::mount(&win_vol)?;
    ui.message(&format!("formatting the EFI system partition (FAT32) as {}...", s.drive()));
    run("format.com", &[&s.drive(), "/FS:FAT32", "/Q", "/Y", "/V:SYSTEM"]).map_err(|e| format!("formatting the EFI system partition: {e}"))?;
    ui.message(&format!("formatting the Windows partition (NTFS) as {}...", w.drive()));
    run("format.com", &[&w.drive(), "/FS:NTFS", "/Q", "/Y", "/V:Windows"]).map_err(|e| format!("formatting the Windows partition: {e}"))?;
    if ui.cancelled() {
        return Err(CANCELLED.into());
    }

    ui.message(&format!("applying {} (index {})...", prep.image.name, prep.image.index));
    dism_apply(&prep.wim, prep.image.index, &w.root(), ui)?;

    let windir = format!("{}Windows", w.root());
    let boot = if Path::new(&format!("{windir}\\System32\\config\\SYSTEM")).is_file() {
        ui.message("installing the boot files (bcdboot)...");
        let sd = s.drive();
        let mut args = vec![windir.as_str(), "/s", sd.as_str(), "/f", "UEFI"];
        // Only in the rescue environment onto a real disk is the target this computer's own disk
        // (like Windows Setup). Otherwise: never touch this computer's firmware boot menu, and do
        // not let bcdboot pick boot files by this computer's Secure Boot DB (it chose the
        // 2023-signed EFI_EX files here): /offline without /bootex = the 2011-signed files, which
        // every Secure Boot machine accepts, same default as the rescue ISO.
        if !crate::pe::is_winpe() || fresh.check.disk.bus_type == BUS_FILE_BACKED_VIRTUAL {
            args.extend(["/nofirmwaresync", "/offline"]);
        }
        run("bcdboot.exe", &args).map_err(|e| format!("installing the boot files: {e}"))?;
        "boot files installed (UEFI)".to_string()
    } else {
        "the image has no Windows folder, so no boot files were installed (data image?)".to_string()
    };
    drop(w);
    drop(s);
    // Windows may have given the (then basic data) ESP a letter of its own: an ESP has none.
    if let Some(l) = existing_letter(&esp_vol) {
        let mp = wide(&format!("{l}:\\"));
        unsafe { windows_sys::Win32::Storage::FileSystem::DeleteVolumeMountPointW(mp.as_ptr()) };
    }
    ui.message("marking partition 1 as the EFI system partition...");
    set_gpt_type(&fresh.check.disk, esp_off, ESP_TYPE)?;
    ui.progress(Stage::Apply, 1000, 1000);
    Ok(format!(
        "Applied {} (index {}) to disk {n} in {}.\n{}.",
        prep.image.name,
        prep.image.index,
        crate::jobs::fmt_dur(t0.elapsed().as_secs_f64()),
        boot
    ))
}

// ---------------------------------------------------------------- boot repair

/// A confirmed boot repair: rebuild the UEFI boot files of the Windows on `disk` with bcdboot
/// (Macrium's "Fix Windows boot problems"). Only the EFI system partition's files change; the
/// partition is briefly marked as basic data so it can get a drive letter, then marked back.
pub struct BootRepairPrep {
    pub check: TargetCheck,
    pub allow_physical: bool,
    /// Offsets of the system partition (EFI system partition on GPT; on MBR the active
    /// partition, or the Windows partition) and the Windows partition.
    pub esp: Option<u64>,
    /// MBR disk: legacy BIOS boot files + boot code.
    pub bios: bool,
    pub windows: Option<u64>,
    pub problems: Vec<String>,
}

impl BootRepairPrep {
    pub fn refused(&self) -> bool {
        !self.check.refusals.is_empty() || !self.problems.is_empty() || self.esp.is_none() || self.windows.is_none()
    }

    pub fn summary(&self) -> Vec<String> {
        let d = &self.check.disk;
        let num = |off: Option<u64>| d.partitions.iter().find(|p| Some(p.offset) == off).map(|p| p.number).unwrap_or(0);
        let mut v = vec![format!("Disk {} - {} {} [{}], serial '{}', {}", d.number, d.vendor, d.model, d.bus_name(), d.serial, fmt_bytes(d.size))];
        if let (Some(e), Some(w), true) = (self.esp, self.windows, self.bios) {
            v.push(format!("Windows: partition {} (at {}); system partition: partition {} (at {})", num(Some(w)), w, num(Some(e)), e));
            v.push(
                "MBR disk (legacy BIOS boot): bcdboot rebuilds the boot files (BCD store, bootmgr) on the system partition from that Windows, \
                 bootsect writes the Windows boot code into the disk's MBR and the system partition's boot sector, and the system partition \
                 is marked active. Nothing else is written."
                    .into(),
            );
        } else if let (Some(e), Some(w)) = (self.esp, self.windows) {
            v.push(format!("Windows: partition {} (at {}); EFI system partition: partition {} (at {})", num(Some(w)), w, num(Some(e)), e));
            v.push("bcdboot rebuilds the boot files (BCD store, boot manager, fallback BOOTX64.EFI) on the EFI system partition from that Windows. Nothing else is written.".into());
            v.push(if crate::pe::is_winpe() && d.bus_type != BUS_FILE_BACKED_VIRTUAL {
                "This computer's firmware boot menu gets a Windows Boot Manager entry for this disk.".into()
            } else {
                "This computer's firmware boot menu is not changed (/nofirmwaresync); the 2011-signed boot files from that Windows are used (/offline).".into()
            });
        }
        for w in &self.check.warnings {
            v.push(format!("note: {w}"));
        }
        for p in &self.problems {
            v.push(format!("REFUSED: {p}"));
        }
        for r in &self.check.refusals {
            v.push(format!("REFUSED: {r}"));
        }
        v
    }
}

const ESP_TYPE_STR: &str = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";
const DATA_TYPE_STR: &str = "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7";

/// Read-only: finds the EFI system partition and the Windows partition on `disk` and runs the
/// same target gates as a restore (protected disks, virtual disks only on the desktop).
pub fn prepare_boot_repair(disk: u32, allow_physical: bool) -> Result<BootRepairPrep, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let d = query_disk(disk).map_err(|e| format!("cannot open disk {disk}: {e}"))?;
    let check = check_target(disk, &exe, d.sector_size, &mut |_| Ok(Vec::new()), &CheckOptions { allow_physical })
        .map_err(|e| format!("cannot check disk {disk}: {e}"))?;
    let mut problems = Vec::new();
    let d = &check.disk;
    let bios = matches!(d.style, crate::disk::Style::Mbr);
    if !bios && !matches!(d.style, crate::disk::Style::Gpt) {
        problems.push("the disk has no partition table".into());
    }
    if bios {
        if !check.refusals.is_empty() {
            return Ok(BootRepairPrep { esp: None, bios, windows: None, problems, check, allow_physical });
        }
        let wins = windows_partitions(d);
        let windows = match wins.as_slice() {
            [one] => Some(*one),
            [] => {
                problems.push("no partition with a Windows folder (Windows\\System32\\config\\SYSTEM) on this disk".into());
                None
            }
            _ => {
                problems.push("more than one Windows installation on this disk; repair it with bcdboot by hand".into());
                None
            }
        };
        // The active partition holds the boot files ("System Reserved"), if it is a file system
        // bcdboot can write (NTFS / FAT); otherwise the Windows partition becomes the system one.
        let active = crate::target::mbr_active(disk).ok().flatten();
        let fs_ok = |off: u64| d.partitions.iter().any(|p| p.offset == off && matches!(p.mbr_type, 0x07 | 0x06 | 0x0B | 0x0C | 0x0E));
        let sys = match active {
            Some(a) if fs_ok(a) => Some(a),
            _ => windows,
        };
        return Ok(BootRepairPrep { check, allow_physical, esp: sys, bios, windows, problems });
    }
    let esps: Vec<u64> = d.partitions.iter().filter(|p| p.type_guid.eq_ignore_ascii_case(ESP_TYPE_STR)).map(|p| p.offset).collect();
    let esp = match esps.as_slice() {
        [one] => Some(*one),
        [] => {
            problems.push("no EFI system partition on this disk".into());
            None
        }
        _ => {
            problems.push("more than one EFI system partition on this disk".into());
            None
        }
    };
    // A refused disk (e.g. this computer's own) is not probed: no temporary drive letters there.
    if !check.refusals.is_empty() {
        return Ok(BootRepairPrep { esp, bios, windows: None, problems, check, allow_physical });
    }
    let wins = windows_partitions(d);
    let windows = match wins.as_slice() {
        [one] => Some(*one),
        [] => {
            problems.push("no partition with a Windows folder (Windows\\System32\\config\\SYSTEM) on this disk".into());
            None
        }
        _ => {
            problems.push("more than one Windows installation on this disk; repair it with bcdboot by hand".into());
            None
        }
    };
    Ok(BootRepairPrep { check, allow_physical, esp, bios, windows, problems })
}

/// Offsets of the partitions (GPT basic data, MBR NTFS) holding a Windows installation
/// (`Windows\System32\config\SYSTEM`). Gives them temporary drive letters for a moment.
pub(crate) fn windows_partitions(d: &DiskInfo) -> Vec<u64> {
    let mut wins = Vec::new();
    for p in d.partitions.iter().filter(|p| p.type_guid.eq_ignore_ascii_case(DATA_TYPE_STR) || p.mbr_type == 0x07) {
        let Some(vol) = volume_at(d.number, p.offset) else { continue };
        let Ok(l) = TempLetter::mount(&vol) else { continue };
        if Path::new(&format!("{}Windows\\System32\\config\\SYSTEM", l.root())).is_file() {
            wins.push(p.offset);
        }
    }
    wins
}

/// MBR / legacy BIOS boot repair: bcdboot /f BIOS onto the system partition, bootsect /nt60
/// (MBR + partition boot code), system partition marked active.
fn repair_bios(d: &DiskInfo, sys: u64, win: u64, ui: &dyn JobUi) -> Result<String, String> {
    let n = d.number;
    ui.progress(Stage::Apply, 0, 4);
    let sys_vol = volume_at(n, sys).ok_or("the system partition is not a volume")?;
    let win_vol = volume_at(n, win).ok_or("the Windows partition is not a volume")?;
    let w = TempLetter::mount(&win_vol)?;
    let s = if sys == win { None } else { Some(TempLetter::mount(&sys_vol)?) };
    let sd = s.as_ref().map(|s| s.drive()).unwrap_or_else(|| w.drive());
    let windir = format!("{}Windows", w.root());
    let args = [windir.as_str(), "/s", sd.as_str(), "/f", "BIOS"];
    ui.message(&format!("bcdboot {}", args.join(" ")));
    run("bcdboot.exe", &args).map_err(|e| format!("bcdboot failed: {e}"))?;
    ui.progress(Stage::Apply, 1, 4);
    let bootsect = ["/nt60", sd.as_str(), "/mbr", "/force"];
    ui.message(&format!("bootsect {}", bootsect.join(" ")));
    run("bootsect.exe", &bootsect).map_err(|e| format!("bootsect failed (the boot files are in place, the boot code is not): {e}"))?;
    ui.progress(Stage::Apply, 2, 4);
    drop(s);
    drop(w);
    let was_active = crate::target::mbr_active(n).ok().flatten() == Some(sys);
    if !was_active {
        ui.message("marking the system partition active...");
        crate::target::set_mbr_active(d, sys)?;
    }
    ui.progress(Stage::Apply, 4, 4);
    Ok(format!(
        "Boot files rebuilt on disk {n} for legacy BIOS boot (bcdboot, bootsect /nt60 /mbr){}.",
        if was_active { "" } else { "; the system partition is now the active partition" }
    ))
}

/// Puts the ESP type back even when bcdboot fails halfway.
struct EspTypeGuard<'a>(&'a DiskInfo, u64, bool);

impl Drop for EspTypeGuard<'_> {
    fn drop(&mut self) {
        if self.2 {
            let _ = set_gpt_type(self.0, self.1, ESP_TYPE);
        }
    }
}

pub fn repair_boot(prep: &BootRepairPrep, ui: &dyn JobUi) -> Result<String, String> {
    let n = prep.check.disk.number;
    let fresh = prepare_boot_repair(n, prep.allow_physical)?;
    if fresh.refused() {
        return Err(format!("disk {n} is refused:\n{}", fresh.summary().join("\n")));
    }
    if fresh.check.disk != prep.check.disk || fresh.esp != prep.esp || fresh.windows != prep.windows {
        return Err(format!("disk {n} changed since you confirmed; nothing was written"));
    }
    let (esp, win) = (fresh.esp.unwrap(), fresh.windows.unwrap());
    let d = &fresh.check.disk;
    if fresh.bios {
        return repair_bios(d, esp, win, ui);
    }
    ui.progress(Stage::Apply, 0, 3);
    ui.message("giving the EFI system partition a temporary drive letter...");
    set_gpt_type(d, esp, DATA_TYPE)?;
    let guard = EspTypeGuard(d, esp, true);
    let esp_vol = volume_at(n, esp).ok_or("the EFI system partition did not appear as a volume")?;
    let win_vol = volume_at(n, win).ok_or("the Windows partition is not a volume")?;
    let s = TempLetter::mount(&esp_vol)?;
    let w = TempLetter::mount(&win_vol)?;
    ui.progress(Stage::Apply, 1, 3);
    let windir = format!("{}Windows", w.root());
    let sd = s.drive();
    let mut args = vec![windir.as_str(), "/s", sd.as_str(), "/f", "UEFI"];
    if !crate::pe::is_winpe() || d.bus_type == BUS_FILE_BACKED_VIRTUAL {
        args.extend(["/nofirmwaresync", "/offline"]);
    }
    ui.message(&format!("bcdboot {}", args.join(" ")));
    run("bcdboot.exe", &args).map_err(|e| format!("bcdboot failed: {e}"))?;
    ui.progress(Stage::Apply, 2, 3);
    // Secure Boot (rescue environment: this is the PC it will start on): warn only.
    let secure = if crate::pe::is_winpe() { crate::secboot::check_esp(std::path::Path::new(&s.root())) } else { Vec::new() };
    for l in &secure {
        ui.message(l);
    }
    drop(w);
    drop(s);
    if let Some(l) = existing_letter(&esp_vol) {
        let mp = wide(&format!("{l}:\\"));
        unsafe { windows_sys::Win32::Storage::FileSystem::DeleteVolumeMountPointW(mp.as_ptr()) };
    }
    std::mem::forget(guard);
    ui.message("marking the partition as the EFI system partition again...");
    set_gpt_type(d, esp, ESP_TYPE)?;
    ui.progress(Stage::Apply, 3, 3);
    let mut msg = format!("Boot files rebuilt on disk {n} (bcdboot succeeded); the firmware boot menu of this computer was {}.", if args.contains(&"/nofirmwaresync") { "not changed" } else { "given an entry for it" });
    for l in &secure {
        msg.push_str(&format!("\n{l}"));
    }
    Ok(msg)
}
