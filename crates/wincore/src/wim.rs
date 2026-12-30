//! Apply a Windows image file (.wim / .esd) onto a whole disk: new GPT (EFI system, MSR,
//! Windows), format, `dism /Apply-Image`, then `bcdboot` to make it bootable (UEFI).
//!
//! The disk goes through the same guard as a restore: `check_target` (protected disks,
//! virtual-only unless allowed), the user's confirmation, a fresh re-check that must match,
//! then `DiskTarget::open` (lock + dismount + identity check on the write handle).

use crate::disk::{query_disk, DiskInfo, Style};
use crate::handle::wide;
use crate::{console_text, system32};
use crate::jobs::{fmt_bytes, JobUi, Stage};
use imgcore::BlockSource;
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
    /// Expanded size of the files, bytes. None: DISM gave none that can be read.
    pub size: Option<u64>,
}

impl WimImage {
    pub fn size_text(&self) -> String {
        self.size.map_or_else(|| "size unknown".into(), fmt_bytes)
    }
}

/// Runs a program of Windows' own.
pub(crate) fn run(exe: &str, args: &[&str]) -> Result<String, String> {
    run_at(&system32(exe), args)
}

/// Runs a console program and returns its output; when it fails, the last lines of it.
pub(crate) fn run_at(exe: &Path, args: &[&str]) -> Result<String, String> {
    let name = exe.file_name().unwrap_or_default().to_string_lossy();
    let o = crate::trace::output(crate::quiet(&mut Command::new(exe)).args(args)).map_err(|e| format!("cannot run {name}: {e}"))?;
    let text = console_text(&o.stdout) + &console_text(&o.stderr);
    if o.status.success() {
        return Ok(text);
    }
    Err(format!("{name} failed (exit code {}):\n{}", o.status.code().unwrap_or(-1), last_lines(&text)))
}

/// The end of a console program's output, without its progress lines.
pub(crate) fn last_lines(text: &str) -> String {
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.contains('%')).collect();
    lines[lines.len().saturating_sub(6)..].join("\n")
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
    let v = parse_images(&out)?;
    if v.is_empty() {
        return Err(format!("no images found in {}", wim.display()));
    }
    Ok(v)
}

/// The images in the answer of `dism /Get-WimInfo`.
fn parse_images(out: &str) -> Result<Vec<WimImage>, String> {
    let mut v: Vec<WimImage> = Vec::new();
    for l in out.lines() {
        let l = l.trim();
        let val = |k: &str| l.strip_prefix(k).map(|s| s.trim().to_string());
        if let Some(i) = val("Index :") {
            let index = i.parse().map_err(|_| format!("DISM names an image number that cannot be read: {i}"))?;
            v.push(WimImage { index, name: String::new(), description: String::new(), size: None });
        } else if let Some(last) = v.last_mut() {
            if let Some(n) = val("Name :") {
                last.name = n;
            } else if let Some(d) = val("Description :") {
                last.description = d;
            } else if let Some(s) = val("Size :") {
                last.size = parse_size(&s);
            }
        }
    }
    Ok(v)
}

/// "15,876,345,678 bytes"; the separators differ by region. Anything else, and 0, is no size.
fn parse_size(s: &str) -> Option<u64> {
    let n = s.strip_suffix("bytes")?.trim();
    if !n.chars().all(|c| c.is_ascii_digit() || matches!(c, ',' | '.' | '\'' | '\u{2019}') || c.is_whitespace()) {
        return None;
    }
    n.chars().filter(char::is_ascii_digit).collect::<String>().parse().ok().filter(|n| *n > 0)
}

/// Room the Windows partition needs for `image`; an error when that is not known.
fn room_for(image: &WimImage) -> Result<u64, String> {
    let size = image.size.ok_or("DISM does not say how large this image is, so it cannot be checked whether it fits on the disk")?;
    Ok(size.saturating_add(size / 10).saturating_add(1 << 30))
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
                d.contents()
            ),
            format!(
                "Image: {} (index {}), {} of files, from {}",
                self.image.name,
                self.image.index,
                self.image.size_text(),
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
    prepare_apply_image(wim, image, disk, allow_physical)
}

/// `prepare_apply` for an entry of `list_images` (reading that list can take long).
pub fn prepare_apply_image(wim: &Path, image: WimImage, disk: u32, allow_physical: bool) -> Result<ApplyPrep, String> {
    let d0 = query_disk(disk).map_err(|e| format!("cannot read disk {disk}: {e}"))?;
    let mut fits = |size: u64| -> Result<Vec<String>, String> {
        let need = room_for(&image)?;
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

/// Takes the letter away that Windows gave a volume by itself.
fn remove_letter(volume: &str) {
    if let Some(l) = existing_letter(volume) {
        let mp = wide(&format!("{l}:\\"));
        unsafe { windows_sys::Win32::Storage::FileSystem::DeleteVolumeMountPointW(mp.as_ptr()) };
    }
}

/// Runs `dism /Apply-Image`, reporting its percentage; kills it on cancel.
fn dism_apply(wim: &Path, index: u32, dir: &str, ui: &dyn JobUi) -> Result<(), String> {
    let t = std::time::Instant::now();
    let mut cmd = Command::new(system32("dism.exe"));
    let mut child = crate::quiet(&mut cmd)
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
        let mut s = Vec::new();
        let _ = errp.read_to_end(&mut s);
        s
    });
    let mut all = Vec::new();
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
        let chunk = String::from_utf8_lossy(&buf[..n]);
        all.extend_from_slice(&buf[..n]);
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
    crate::trace::command(&cmd, status.code(), t.elapsed(), if status.success() { "" } else { "?" }, &[&all]);
    if ui.cancelled() {
        return Err(CANCELLED.into());
    }
    if !status.success() {
        let text = console_text(&all) + &console_text(&err_reader.join().unwrap_or_default());
        return Err(format!("applying the image failed (dism exit code {}):\n{}", status.code().unwrap_or(-1), last_lines(&text)));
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
    if !now.same_device(&fresh.check.disk) || offs != vec![esp_off, fresh.layout[1].0, win_off] {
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
    remove_letter(&esp_vol);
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

/// A confirmed boot repair: rebuild the boot files of the Windows on `disk` with bcdboot
/// (Macrium's "Fix Windows boot problems"). GPT (UEFI): only the EFI system partition's files
/// change; the partition is briefly marked as basic data so it can get a drive letter, then marked
/// back. MBR (BIOS): the files on the system partition, the boot code, the active mark.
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

/// Read-only: finds the system partition and the Windows partition on `disk` and runs the
/// same target gates as a restore (protected disks, virtual disks only on the desktop).
pub fn prepare_boot_repair(disk: u32, allow_physical: bool) -> Result<BootRepairPrep, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let d = query_disk(disk).map_err(|e| format!("cannot open disk {disk}: {e}"))?;
    let mut check = check_target(disk, &exe, d.sector_size, &mut |_| Ok(Vec::new()), &CheckOptions { allow_physical })
        .map_err(|e| format!("cannot check disk {disk}: {e}"))?;
    let mut problems = Vec::new();
    let mut notes = Vec::new();
    let d = &check.disk;
    let bios = d.style == Style::Mbr;
    if !bios && d.style != Style::Gpt {
        problems.push("the disk has no partition table".into());
    }
    let mut esp = None;
    if !bios {
        let esps: Vec<u64> = d.partitions.iter().filter(|p| p.type_guid.eq_ignore_ascii_case(ESP_TYPE_STR)).map(|p| p.offset).collect();
        match esps[..] {
            [one] => esp = Some(one),
            // A refused disk is not looked into any further (see below).
            [] if !check.refusals.is_empty() => problems.push("no EFI system partition on this disk".into()),
            [] => match choose_left_esp(&look_for_left_esp(d)) {
                Ok((number, offset)) => {
                    esp = Some(offset);
                    notes.push(format!(
                        "partition {number} holds the Windows boot files but has the type of a data partition: an earlier \"Rebuild boot files\" \
                         was probably interrupted. It becomes the EFI system partition again."
                    ));
                }
                Err(e) => problems.push(e),
            },
            _ => problems.push("more than one EFI system partition on this disk".into()),
        }
    }
    let mut windows = None;
    // A refused disk (e.g. this computer's own) is not probed: no temporary drive letters there.
    if check.refusals.is_empty() {
        let (wins, closed) = find_windows(d);
        notes.extend(unseen_note(&closed));
        match wins[..] {
            [one] => windows = Some(one),
            [] => problems.push("no partition with a Windows folder (Windows\\System32\\config\\SYSTEM) on this disk".into()),
            _ => problems.push("more than one Windows installation on this disk; repair it with bcdboot by hand".into()),
        }
        if bios {
            // The active partition holds the boot files ("System Reserved"), if it is a file system
            // bcdboot can write (NTFS / FAT); otherwise the Windows partition becomes the system one.
            let fs_ok = |off: &u64| d.partitions.iter().any(|p| p.offset == *off && matches!(p.mbr_type, 0x07 | 0x06 | 0x0B | 0x0C | 0x0E));
            esp = crate::target::mbr_active(disk).ok().flatten().filter(fs_ok).or(windows);
        }
    }
    check.warnings.extend(notes);
    Ok(BootRepairPrep { check, allow_physical, esp, bios, windows, problems })
}

/// What a data partition is, seen from a disk without an EFI system partition.
#[derive(Debug)]
enum Look {
    /// FAT with the Windows boot manager where an EFI system partition has it.
    BootFiles,
    Other,
    Unknown(String),
}

/// `repair_boot` marks the EFI system partition as a data partition for a moment. After a power
/// cut it stays that way: looks into the data partitions of `d` for it (read-only; FAT ones get a
/// temporary drive letter).
fn look_for_left_esp(d: &DiskInfo) -> Vec<(u32, u64, Look)> {
    let mut raw = crate::disk::RawDisk::open_disk(d.number).map_err(|e| e.to_string());
    let mut look = |offset: u64| -> Result<Look, String> {
        let raw = raw.as_mut().map_err(|e| e.clone())?;
        let mut boot = vec![0u8; 512.max(d.sector_size as usize)];
        raw.read_at(offset, &mut boot).map_err(|e| e.to_string())?;
        if !matches!(crate::analyze::detect_fs(&boot), "FAT32" | "FAT") {
            return Ok(Look::Other);
        }
        let vol = volume_at(d.number, offset).ok_or("Windows shows no volume for it")?;
        let l = TempLetter::mount(&vol)?;
        // Any other error than "not there" leaves the question open.
        let there = |p: &str| Path::new(&format!("{}{p}", l.root())).try_exists().map_err(|e| e.to_string());
        // Setup and rescue media have a `sources` folder; they are no EFI system partition.
        let esp = there("EFI\\Microsoft\\Boot\\bootmgfw.efi")? && !there("sources\\boot.wim")?;
        Ok(if esp { Look::BootFiles } else { Look::Other })
    };
    d.partitions
        .iter()
        .filter(|p| p.type_guid.eq_ignore_ascii_case(DATA_TYPE_STR))
        .map(|p| (p.number, p.offset, look(p.offset).unwrap_or_else(Look::Unknown)))
        .collect()
}

/// The one partition (number, offset) that can only be the EFI system partition an interrupted
/// repair left behind; an error when there is none or when it is not clear.
fn choose_left_esp(looks: &[(u32, u64, Look)]) -> Result<(u32, u64), String> {
    let found: Vec<(u32, u64)> = looks.iter().filter(|l| matches!(l.2, Look::BootFiles)).map(|l| (l.0, l.1)).collect();
    let unknown: Vec<String> = looks
        .iter()
        .filter_map(|l| match &l.2 {
            Look::Unknown(e) => Some(format!("partition {} could not be opened: {e}", l.0)),
            _ => None,
        })
        .collect();
    match found[..] {
        [one] if unknown.is_empty() => Ok(one),
        _ if !unknown.is_empty() => Err(format!("no EFI system partition on this disk, and it is not clear whether one was left as a data partition: {}", unknown.join("; "))),
        [] => Err("no EFI system partition on this disk, and no FAT partition with the Windows boot files that could be one".into()),
        _ => Err(format!(
            "no EFI system partition on this disk, and it is not clear which one was: partitions {} all hold Windows boot files. Set the type of the right one with diskpart",
            found.iter().map(|f| f.0.to_string()).collect::<Vec<_>>().join(", ")
        )),
    }
}

/// For the summary: partitions that could not be looked into may hold another Windows.
pub(crate) fn unseen_note(closed: &[String]) -> Option<String> {
    (!closed.is_empty()).then(|| format!("not every partition could be searched for Windows ({}). If a Windows is there, it is not seen here.", closed.join("; ")))
}

/// Offsets of the partitions (GPT basic data, MBR NTFS) holding a Windows installation
/// (`Windows\System32\config\SYSTEM`), and what kept a partition from being looked into. Gives
/// them temporary drive letters for a moment.
pub(crate) fn find_windows(d: &DiskInfo) -> (Vec<u64>, Vec<String>) {
    let mut wins = Vec::new();
    let mut closed = Vec::new();
    for p in d.partitions.iter().filter(|p| p.type_guid.eq_ignore_ascii_case(DATA_TYPE_STR) || p.mbr_type == 0x07) {
        let mounted = volume_at(d.number, p.offset).ok_or_else(|| "Windows shows no volume for it".to_string()).and_then(|vol| TempLetter::mount(&vol));
        let l = match mounted {
            Ok(l) => l,
            Err(e) => {
                closed.push(format!("partition {} could not be opened: {e}", p.number));
                continue;
            }
        };
        if Path::new(&format!("{}Windows\\System32\\config\\SYSTEM", l.root())).is_file() {
            wins.push(p.offset);
        }
    }
    let locked = crate::bitlocker::partitions(d.number).into_iter().filter(|p| !p.unlocked);
    closed.extend(locked.map(|p| format!("partition {} is locked by BitLocker", p.number)));
    (wins, closed)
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

/// Puts the type of the EFI system partition back with `set`, however the repair (`done`) ended;
/// twice if need be. An error of it is never lost: the disk may not start then.
fn type_back<T>(done: Result<T, String>, mut set: impl FnMut() -> Result<(), String>) -> Result<T, String> {
    let Err(e) = set().or_else(|_| {
        std::thread::sleep(std::time::Duration::from_millis(500));
        set()
    }) else {
        return done;
    };
    let left = format!(
        "the EFI system partition could not be marked as one again: {e}\nIt has the type of a data partition now, and this disk may not start. \
         Run \"Rebuild boot files\" for this disk once more."
    );
    Err(match done {
        Ok(_) => format!("The boot files were rebuilt, but {left}"),
        Err(d) => format!("{d}\nAlso, {left}"),
    })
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
    let mut esp_vol = None;
    let done = rebuild_uefi(d, esp, win, &mut esp_vol, ui);
    // Windows may have given the partition a letter of its own meanwhile.
    if let Some(v) = &esp_vol {
        remove_letter(v);
    }
    ui.message("marking the partition as the EFI system partition again...");
    let msg = type_back(done, || set_gpt_type(d, esp, ESP_TYPE))?;
    ui.progress(Stage::Apply, 3, 3);
    Ok(msg)
}

/// bcdboot onto the EFI system partition at `esp`, which must have the data type now. Leaves its
/// volume in `found`.
fn rebuild_uefi(d: &DiskInfo, esp: u64, win: u64, found: &mut Option<String>, ui: &dyn JobUi) -> Result<String, String> {
    let n = d.number;
    let esp_vol = found.insert(volume_at(n, esp).ok_or("the EFI system partition did not appear as a volume")?).clone();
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
    let mut msg = format!("Boot files rebuilt on disk {n} (bcdboot succeeded); the firmware boot menu of this computer was {}.", if args.contains(&"/nofirmwaresync") { "not changed" } else { "given an entry for it" });
    for l in &secure {
        msg.push_str(&format!("\n{l}"));
    }
    Ok(msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unknown() -> Look {
        Look::Unknown("access denied".into())
    }

    #[test]
    fn an_image_without_a_readable_size_is_refused() {
        let list = |size: &str| parse_images(&format!("Index : 2\r\nName : Windows 11 Pro\r\nDescription : x\r\n{size}\r\n")).unwrap().remove(0);
        for (text, size) in [("Size : 15,876,345,678 bytes", 15_876_345_678), ("Size : 15.876.345.678 bytes", 15_876_345_678), ("Size : 12 345 bytes", 12_345)] {
            let i = list(text);
            assert_eq!((i.index, i.name.as_str(), i.size), (2, "Windows 11 Pro", Some(size)), "{text}");
            assert_eq!(room_for(&i), Ok(size + size / 10 + (1 << 30)));
        }
        for text in ["", "Size : <undefined>", "Size : 14,7 GB", "Size : 0 bytes", "Size :  bytes", "Size : 99999999999999999999999 bytes"] {
            let i = list(text);
            assert_eq!(i.size, None, "{text}");
            assert!(room_for(&i).unwrap_err().contains("how large"), "{text}");
        }
        assert!(parse_images("Index : x\r\nName : a").is_err());
    }

    #[test]
    fn the_efi_partition_an_interrupted_repair_left_is_found() {
        assert_eq!(choose_left_esp(&[(1, 1 << 20, Look::BootFiles), (3, 9 << 20, Look::Other)]), Ok((1, 1 << 20)));
    }

    #[test]
    fn an_unclear_efi_partition_is_refused_with_the_reason() {
        let none = choose_left_esp(&[(3, 9, Look::Other)]).unwrap_err();
        assert!(none.contains("no FAT partition with the Windows boot files"), "{none}");
        let two = choose_left_esp(&[(1, 5, Look::BootFiles), (4, 9, Look::BootFiles)]).unwrap_err();
        assert!(two.contains("partitions 1, 4"), "{two}");
        for looks in [vec![(2, 5, unknown())], vec![(1, 1, Look::BootFiles), (2, 5, unknown())]] {
            let e = choose_left_esp(&looks).unwrap_err();
            assert!(e.contains("partition 2 could not be opened: access denied"), "{e}");
        }
    }

    #[test]
    fn a_type_that_cannot_be_set_back_is_reported() {
        assert_eq!(type_back(Ok(7), || Ok(())), Ok(7));
        assert_eq!(type_back::<()>(Err("bcdboot failed".into()), || Ok(())), Err("bcdboot failed".into()));
        let mut tries = 0;
        assert_eq!(type_back(Ok(7), || { tries += 1; if tries < 2 { Err("busy".into()) } else { Ok(()) } }), Ok(7));
        let e = type_back(Ok(7), || Err("busy".into())).unwrap_err();
        assert!(e.contains("could not be marked as one again: busy"), "{e}");
        let e = type_back::<()>(Err("bcdboot failed".into()), || Err("busy".into())).unwrap_err();
        assert!(e.starts_with("bcdboot failed") && e.contains("again: busy"), "{e}");
    }

    #[test]
    fn partitions_that_could_not_be_searched_are_named() {
        assert_eq!(unseen_note(&[]), None);
        assert!(unseen_note(&["partition 4 is locked by BitLocker".into()]).unwrap().contains("partition 4 is locked"));
    }
}
