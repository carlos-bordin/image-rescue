//! Rescue ISO builder: WinPE from the user's installed ADK + our programs, as a bootable ISO
//! (BIOS and UEFI). Mirrors the ADK's copype.cmd + MakeWinPEMedia.cmd /ISO.
//!
//! Steps: find the ADK -> fresh work dir -> copy Media and winpe.wim -> mount the WIM (DISM)
//! -> add drivers (optional) -> inject ImageRescue.exe/cimg.exe and winpeshl.ini -> take the
//! boot manager for the chosen signer -> unmount /Commit (or /Discard on any failure) ->
//! put that boot manager into the media -> oscdimg.
//!
//! Without the ADK (or with `winre`), USB media are built from this PC's own Windows Recovery
//! Environment instead: Winre.wim is copied read-only (backup semantics, the recovery
//! partition gets no drive letter and WinRE stays registered as it is), its winpeshl.ini is
//! replaced by ours, and the boot files come from `%SystemRoot%\Boot` (the DVD BCD templates
//! there are the ADK's). An ISO still needs the ADK (oscdimg).

use crate::jobs::{JobUi, Stage, CANCELLED};
use crate::wim::run_at as run;
use crate::{console_text, system32};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

pub struct Adk {
    /// `...\Windows Preinstallation Environment\amd64`
    pub pe: PathBuf,
    pub wim: PathBuf,
    pub oscdimg: PathBuf,
    pub dism: PathBuf,
}

fn reg_kits_root() -> Option<PathBuf> {
    use crate::handle::wide;
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
    let key = wide("SOFTWARE\\WOW6432Node\\Microsoft\\Windows Kits\\Installed Roots");
    let val = wide("KitsRoot10");
    let mut buf = [0u16; 520];
    let mut len = (buf.len() * 2) as u32;
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            val.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr() as *mut _,
            &mut len,
        )
    };
    if rc != 0 {
        return None;
    }
    let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
    Some(PathBuf::from(String::from_utf16_lossy(&buf[..n])))
}

/// Locates the Windows ADK (Deployment Tools) and the WinPE add-on, x64.
pub fn find_adk() -> Result<Adk, String> {
    // Test hook: behave as on a PC without the ADK (WinRE-based USB media).
    let kits = reg_kits_root().filter(|_| std::env::var_os("IMAGERESCUE_TEST_NO_ADK").is_none()).ok_or(
        "The Windows ADK is not installed. Install the Windows ADK (Deployment Tools) and the \
         Windows PE add-on, version 10.1.26100, from Microsoft, then try again.",
    )?;
    let adk = kits.join("Assessment and Deployment Kit");
    let pe = adk.join("Windows Preinstallation Environment").join("amd64");
    let wim = pe.join("en-us").join("winpe.wim");
    let oscdimg = adk.join("Deployment Tools").join("amd64").join("Oscdimg");
    let adk_dism = adk.join("Deployment Tools").join("amd64").join("DISM").join("dism.exe");
    let dism = if adk_dism.is_file() {
        adk_dism
    } else {
        system32("dism.exe")
    };
    if !wim.is_file() || !pe.join("Media").is_dir() {
        return Err(format!(
            "The Windows PE add-on for the ADK is not installed (missing {}). Install it from Microsoft, then try again.",
            wim.display()
        ));
    }
    for f in ["oscdimg.exe", "etfsboot.com", "efisys.bin", "efisys_EX.bin"] {
        if !oscdimg.join(f).is_file() {
            return Err(format!("The ADK Deployment Tools are incomplete (missing {}).", oscdimg.join(f).display()));
        }
    }
    Ok(Adk { pe, wim, oscdimg, dism })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RescueOptions {
    pub out: PathBuf,
    /// Boot files signed with "Windows UEFI CA 2023" instead of the 2011 CA.
    pub bootex: bool,
    /// Folder of drivers (.inf, searched recursively) added to the WinPE image.
    pub drivers: Option<PathBuf>,
    /// Also add this PC's storage / network / USB controller drivers that WinPE lacks
    /// (`harvest`), as Macrium does.
    pub this_pc: bool,
    /// Folder holding ImageRescue.exe (and optionally cimg.exe) to put on the media.
    pub exe_dir: PathBuf,
    /// Build from this PC's WinRE even if the ADK is installed (it is used anyway when the ADK
    /// is missing). USB only.
    pub winre: bool,
}

/// Where this PC's Winre.wim is: the location `reagentc /info` reports (read only; its
/// output is localized, the GLOBALROOT path is not), else `System32\Recovery` (WinRE off).
pub fn winre_wim() -> Result<PathBuf, String> {
    if let Ok(o) = crate::quiet(&mut Command::new(system32("reagentc.exe"))).arg("/info").output() {
        let text = console_text(&o.stdout);
        if let Some(i) = text.find("\\\\?\\GLOBALROOT\\") {
            let dir: String = text[i..].chars().take_while(|c| !c.is_whitespace()).collect();
            return Ok(PathBuf::from(dir).join("Winre.wim"));
        }
    }
    let off = system32("Recovery\\Winre.wim");
    if std::fs::metadata(&off).is_ok() {
        return Ok(off);
    }
    Err("this PC has no Windows Recovery Environment (Winre.wim) and the Windows ADK is not installed. Install the Windows ADK and its Windows PE add-on, then try again".into())
}

/// Opens `p` for reading with backup semantics (Winre.wim is readable by SYSTEM only).
fn open_backup(p: &Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    crate::ntfs::enable_backup_privilege();
    std::fs::OpenOptions::new().read(true).custom_flags(0x0200_0000).open(p)
}

/// Writes `p` (replacing it) with restore semantics: WinRE's own winpeshl.ini belongs to
/// TrustedInstaller.
fn write_restore(p: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::windows::fs::OpenOptionsExt;
    crate::ntfs::enable_privilege("SeRestorePrivilege");
    crate::ntfs::enable_backup_privilege();
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).custom_flags(0x0200_0000).open(p)?;
    f.write_all(data)
}

pub(crate) fn winre_size() -> Result<u64, String> {
    let p = winre_wim()?;
    open_backup(&p).and_then(|f| f.metadata()).map(|m| m.len()).map_err(|e| format!("cannot read {}: {e}", p.display()))
}

/// Copies the boot files of a WinPE media folder from `%SystemRoot%\Boot` into `media`.
fn windows_boot_files(media: &Path) -> std::io::Result<()> {
    let boot = PathBuf::from(std::env::var("SystemRoot").unwrap_or("C:\\Windows".into())).join("Boot");
    let copy = |from: PathBuf, to: PathBuf| -> std::io::Result<()> {
        if let Some(d) = to.parent() {
            std::fs::create_dir_all(d)?;
        }
        std::fs::copy(&from, &to).map(|_| ()).map_err(|e| std::io::Error::new(e.kind(), format!("{}: {e}", from.display())))
    };
    // Language folders: only the .mui files of the boot manager.
    let muis = |from: &Path, to: &Path| -> std::io::Result<()> {
        for e in std::fs::read_dir(from)?.flatten() {
            if e.file_type()?.is_dir() && e.file_name().to_string_lossy().contains('-') {
                for f in std::fs::read_dir(e.path())?.flatten() {
                    if f.file_name().to_string_lossy().to_ascii_lowercase().ends_with(".mui") {
                        copy(f.path(), to.join(e.file_name()).join(f.file_name()))?;
                    }
                }
            }
        }
        Ok(())
    };
    copy(boot.join("PCAT\\bootmgr"), media.join("bootmgr"))?;
    copy(boot.join("EFI\\bootmgr.efi"), media.join("bootmgr.efi"))?;
    let b = media.join("Boot");
    copy(boot.join("DVD\\PCAT\\BCD"), b.join("BCD"))?;
    copy(boot.join("DVD\\PCAT\\boot.sdi"), b.join("boot.sdi"))?;
    let _ = copy(boot.join("PCAT\\memtest.exe"), b.join("memtest.exe"));
    copy_tree(&boot.join("Fonts"), &b.join("Fonts"))?;
    copy_tree(&boot.join("Resources"), &b.join("Resources"))?;
    muis(&boot.join("PCAT"), &b)?;
    let e = media.join("EFI\\Microsoft\\Boot");
    copy(boot.join("DVD\\EFI\\BCD"), e.join("BCD"))?;
    let _ = copy(boot.join("EFI\\memtest.efi"), e.join("memtest.efi"));
    let _ = copy(boot.join("EFI\\boot.stl"), e.join("boot.stl"));
    copy_tree(&boot.join("Fonts"), &e.join("Fonts"))?;
    copy_tree(&boot.join("Resources"), &e.join("Resources"))?;
    muis(&boot.join("EFI"), &e)?;
    std::fs::create_dir_all(media.join("EFI\\Boot"))?;
    Ok(())
}

/// The rescue media folder (what goes on the ISO or the USB stick), in a work folder that is
/// deleted when this is dropped.
pub struct BuiltMedia {
    pub root: PathBuf,
    pub summary: Vec<String>,
    work: PathBuf,
    _lock: std::fs::File,
}

impl Drop for BuiltMedia {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.work);
    }
}

pub struct RescueReport {
    pub iso_bytes: u64,
    pub seconds: f64,
    pub summary: Vec<String>,
}

/// `C:\ProgramData\ImageRescue\pebuild`: no spaces (oscdimg's -bootdata switch), machine-wide.
pub(crate) fn build_root() -> PathBuf {
    PathBuf::from(std::env::var("ProgramData").unwrap_or("C:\\ProgramData".into()))
        .join("ImageRescue")
        .join("pebuild")
}

/// The CA in the boot manager's own signature.
fn signer(p: &Path) -> String {
    use crate::secboot::{check, Firmware, SigDb};
    let fw = Firmware { secure_boot_on: false, db: SigDb::default(), dbx: SigDb::default() };
    std::fs::read(p).map(|b| check(&b, &fw).signer_ca).ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "an unknown CA".into())
}

/// Held while media is built and used: `clean_stale` deletes everything under the build root.
fn build_lock() -> Result<std::fs::File, String> {
    use std::os::windows::fs::OpenOptionsExt;
    let p = build_root().with_extension("lock");
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("cannot create {}: {e}", d.display()))?;
    }
    std::fs::OpenOptions::new().write(true).create(true).truncate(false).share_mode(0).open(&p).map_err(|e| {
        if e.raw_os_error() == Some(32) {
            "another Image Rescue program is building or writing rescue media; wait until it has finished".to_string()
        } else {
            format!("cannot open {}: {e}", p.display())
        }
    })
}

/// Discards WIM mounts left under our build root by an earlier interrupted build, then
/// deletes the old work folders.
fn clean_stale(dism: &Path, ui: &dyn JobUi) {
    let root = build_root();
    let root_s = root.to_string_lossy().to_ascii_lowercase();
    if let Ok(info) = run(dism, &["/English", "/Get-MountedWimInfo"]) {
        for l in info.lines() {
            if let Some(dir) = l.trim().strip_prefix("Mount Dir :") {
                let dir = dir.trim();
                if dir.to_ascii_lowercase().starts_with(&root_s) {
                    ui.message(&format!("discarding a leftover mount from an earlier build: {dir}"));
                    let _ = run(dism, &["/English", "/Unmount-Image", &format!("/MountDir:{dir}"), "/Discard"]);
                }
            }
        }
    }
    let _ = run(dism, &["/English", "/Cleanup-Wim"]);
    if let Ok(rd) = std::fs::read_dir(&root) {
        for e in rd.flatten() {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

fn copy_tree(src: &Path, dst: &Path) -> std::io::Result<u64> {
    std::fs::create_dir_all(dst)?;
    let mut n = 0;
    for e in std::fs::read_dir(src)? {
        let e = e?;
        let to = dst.join(e.file_name());
        if e.file_type()?.is_dir() {
            n += copy_tree(&e.path(), &to)?;
        } else {
            n += std::fs::copy(e.path(), &to)?;
        }
    }
    Ok(n)
}

/// File version (a.b.c.d packed for comparison) of a PE file, or None.
fn file_version(path: &Path) -> Option<(u16, u16, u16, u16)> {
    use windows_sys::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW, VS_FIXEDFILEINFO};
    let w = crate::handle::wide(&path.to_string_lossy());
    let n = unsafe { GetFileVersionInfoSizeW(w.as_ptr(), std::ptr::null_mut()) };
    if n == 0 {
        return None;
    }
    let mut buf = vec![0u8; n as usize];
    if unsafe { GetFileVersionInfoW(w.as_ptr(), 0, n, buf.as_mut_ptr() as *mut _) } == 0 {
        return None;
    }
    let root = crate::handle::wide("\\");
    let mut p: *mut std::ffi::c_void = std::ptr::null_mut();
    let mut len = 0u32;
    if unsafe { VerQueryValueW(buf.as_ptr() as *const _, root.as_ptr(), &mut p, &mut len) } == 0 || p.is_null() {
        return None;
    }
    let fi = unsafe { &*(p as *const VS_FIXEDFILEINFO) };
    Some((
        (fi.dwFileVersionMS >> 16) as u16,
        (fi.dwFileVersionMS & 0xFFFF) as u16,
        (fi.dwFileVersionLS >> 16) as u16,
        (fi.dwFileVersionLS & 0xFFFF) as u16,
    ))
}

/// The newest UEFI boot manager of the chosen signing family. Older boot managers get revoked
/// (Secure Boot DBX / SVN updates, e.g. BlackLotus), so the WinPE image's own copy is often
/// too old. Candidates, all Microsoft-signed:
/// - 2011 family (PCA 2011): ADK Media `EFI\Boot\bootx64.efi`, WinPE `Boot\EFI\bootmgfw.efi`,
///   this PC's `%SystemRoot%\Boot\EFI\bootmgfw.efi` (kept current by Windows Update).
/// - 2023 family (UEFI CA 2023): WinPE and this PC's `Boot\EFI_EX\bootmgfw_EX.efi`.
fn pick_boot_manager(bootex: bool, adk: Option<&Adk>, mount: &Path) -> Result<(PathBuf, String), String> {
    let sysroot = PathBuf::from(std::env::var("SystemRoot").unwrap_or("C:\\Windows".into()));
    let cands: Vec<PathBuf> = if bootex {
        vec![mount.join("Windows\\Boot\\EFI_EX\\bootmgfw_EX.efi"), sysroot.join("Boot\\EFI_EX\\bootmgfw_EX.efi")]
    } else {
        adk.map(|a| a.pe.join("Media\\EFI\\Boot\\bootx64.efi"))
            .into_iter()
            .chain([mount.join("Windows\\Boot\\EFI\\bootmgfw.efi"), sysroot.join("Boot\\EFI\\bootmgfw.efi")])
            .collect()
    };
    cands
        .into_iter()
        .filter_map(|p| file_version(&p).map(|v| (v, p)))
        // Compare build.revision only: some boot managers carry 6.2 as major.minor, others 10.0.
        .max_by_key(|(v, _)| (v.2, v.3))
        .map(|((_, _, c, d), p)| (p, format!("10.0.{c}.{d}")))
        .ok_or_else(|| "no UEFI boot manager found (ADK, WinPE image or this PC)".to_string())
}

const WINPESHL: &str = "[LaunchApps]\r\n%SYSTEMROOT%\\System32\\wpeinit.exe\r\n%SYSTEMROOT%\\System32\\ImageRescue.exe\r\n";

const MARKER_TEXT: &str = "This drive is Image Rescue rescue media. Image Rescue never restores onto a disk that holds this file.\r\n\
Put extra drivers (.inf with their files) in the drivers folder; they are loaded at start.\r\n";

const DRIVERS_README: &str = "Drivers placed here (each .inf with its files, subfolders allowed) are loaded with drvload when the rescue environment starts.\r\n";

/// Starts a line of the summary that the result must repeat: something is missing on the media.
const WARNING: &str = "WARNING: ";

/// The lines of a media summary that say something is missing.
pub(crate) fn warnings(summary: &[String]) -> impl Iterator<Item = &String> {
    summary.iter().filter(|l| l.starts_with(WARNING))
}

/// Adds the driver packages (`names[i]` in `folders[i]`, all below `all`) with `add`: together, and when
/// that fails one by one, so that a faulty one does not cost the others. Not fatal: the media works
/// without them on most PCs.
fn add_drivers(all: &Path, names: &[String], folders: &[PathBuf], add: &dyn Fn(&Path) -> Result<(), String>, cancelled: &dyn Fn() -> bool) -> Vec<String> {
    if add(all).is_ok() {
        return vec![format!("this PC's drivers added: {}", names.join(", "))];
    }
    let (mut added, mut failed) = (Vec::new(), Vec::new());
    for (name, folder) in names.iter().zip(folders).take_while(|_| !cancelled()) {
        match add(folder) {
            Ok(()) => added.push(name.as_str()),
            Err(e) => failed.push(format!("{WARNING}a driver of this PC is not on the media: {name}: {e}")),
        }
    }
    if !added.is_empty() {
        failed.insert(0, format!("this PC's drivers added: {}", added.join(", ")));
    }
    failed
}

/// Builds the rescue media folder (steps 0-6 of the ISO build: WinPE + our programs + boot
/// files). `opts.out` is not used. Progress: `Stage::Rescue`, `total` steps.
pub fn build_media(opts: &RescueOptions, total: u64, ui: &dyn JobUi) -> Result<BuiltMedia, String> {
    let step = |n: u64, what: &str| {
        ui.progress(Stage::Rescue, n, total);
        ui.message(what);
    };
    let check_cancel = || if ui.cancelled() { Err(CANCELLED.to_string()) } else { Ok(()) };

    let gui = opts.exe_dir.join("ImageRescue.exe");
    if !gui.is_file() {
        return Err(format!("{} not found: it must be next to this program.", gui.display()));
    }
    if let Some(d) = &opts.drivers {
        if !d.is_dir() {
            return Err(format!("driver folder not found: {}", d.display()));
        }
    }

    step(0, "locating the Windows ADK...");
    // No ADK (or asked for): this PC's Windows Recovery Environment is the base.
    let adk = if opts.winre { None } else { find_adk().ok() };
    let winre = match &adk {
        Some(a) => {
            ui.message(&format!("ADK WinPE: {}", a.pe.display()));
            None
        }
        None => {
            let w = winre_wim()?;
            ui.message(&format!("{}: building from this PC's Windows Recovery Environment, {}", if opts.winre { "asked for" } else { "no Windows ADK" }, w.display()));
            Some(w)
        }
    };
    let dism = adk.as_ref().map(|a| a.dism.clone()).unwrap_or_else(|| system32("dism.exe"));
    let base_wim = adk.as_ref().map(|a| a.wim.clone()).or(winre.clone()).unwrap();
    let lock = build_lock()?;
    clean_stale(&dism, ui);
    check_cancel()?;

    let work = build_root().join(format!("b{}", crate::jobs::unix_now()));
    let media = work.join("media");
    let mount = work.join("mount");
    let bins = work.join("bootbins");
    let result = (|| -> Result<Vec<String>, String> {
        step(1, "copying the WinPE boot files...");
        std::fs::create_dir_all(&mount).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(&bins).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(media.join("sources")).map_err(|e| e.to_string())?;
        match &adk {
            Some(adk) => {
                copy_tree(&adk.pe.join("Media"), &media).map_err(|e| format!("copying Media: {e}"))?;
                std::fs::copy(&adk.wim, media.join("sources").join("boot.wim")).map_err(|e| format!("copying winpe.wim: {e}"))?;
                for f in ["etfsboot.com", "efisys.bin", "efisys_EX.bin"] {
                    std::fs::copy(adk.oscdimg.join(f), bins.join(f)).map_err(|e| format!("copying {f}: {e}"))?;
                }
            }
            None => {
                windows_boot_files(&media).map_err(|e| format!("copying this Windows' boot files: {e}"))?;
                let w = winre.as_ref().unwrap();
                let mut from = open_backup(w).map_err(|e| format!("cannot read {}: {e}", w.display()))?;
                let mut to = std::fs::File::create(media.join("sources").join("boot.wim")).map_err(|e| e.to_string())?;
                std::io::copy(&mut from, &mut to).map_err(|e| format!("copying {}: {e}", w.display()))?;
            }
        }
        check_cancel()?;

        step(2, "mounting the WinPE image...");
        let wim = media.join("sources").join("boot.wim");
        let wim_arg = format!("/ImageFile:{}", wim.display());
        let mount_arg = format!("/MountDir:{}", mount.display());
        let info = run(&dism, &["/English", "/Get-WimInfo", &format!("/WimFile:{}", wim.display()), "/Index:1"])?;
        let field = |k: &str| {
            info.lines()
                .find_map(|l| l.trim().strip_prefix(k).map(|v| v.trim().to_string()))
                .unwrap_or_default()
        };
        let pe_version = format!("{}.{}", field("Version :"), field("ServicePack Build :"));
        run(&dism, &["/English", "/Mount-Image", &wim_arg, "/Index:1", &mount_arg])?;

        // From here on the WIM is mounted: every exit path must unmount.
        let inner = (|| -> Result<(PathBuf, Vec<String>), String> {
            check_cancel()?;
            let mut notes = Vec::new();
            // Optional components: BitLocker unlock in the rescue environment (manage-bde needs
            // WMI and SecureStartup). Not fatal: without them only unlocking is missing.
            let ocs = adk.as_ref().map(|a| a.pe.join("WinPE_OCs")).unwrap_or_default();
            let mut added = Vec::new();
            if adk.is_some() {
                step(3, "adding BitLocker support (WinPE-WMI, WinPE-SecureStartup)...");
            } else {
                // WinRE has them already.
                let ok = mount.join("Windows\\System32\\manage-bde.exe").is_file();
                notes.push(if ok {
                    "BitLocker unlock: available (WinRE has it)".into()
                } else {
                    format!("{WARNING}BitLocker drives cannot be unlocked on this media (manage-bde.exe is not in this WinRE)")
                });
            }
            for cab in ["WinPE-WMI.cab", "en-us\\WinPE-WMI_en-us.cab", "WinPE-SecureStartup.cab", "en-us\\WinPE-SecureStartup_en-us.cab"] {
                let f = ocs.join(cab);
                if adk.is_none() {
                    break;
                }
                let r = if f.is_file() {
                    run(&dism, &["/English", &format!("/Image:{}", mount.display()), "/Add-Package", &format!("/PackagePath:{}", f.display())]).map(|_| ())
                } else {
                    Err(format!("{} not found", f.display()))
                };
                match r {
                    Ok(()) => added.push(cab.rsplit('\\').next().unwrap_or(cab).trim_end_matches(".cab").to_string()),
                    Err(e) => {
                        notes.push(format!("{WARNING}BitLocker support not added ({cab}: {e}); BitLocker drives cannot be unlocked on this media"));
                        break;
                    }
                }
            }
            if added.len() == 4 {
                let ok = mount.join("Windows\\System32\\manage-bde.exe").is_file();
                notes.push(format!("optional components: {}", added.join(", ")));
                if !ok {
                    notes.push(format!("{WARNING}BitLocker drives cannot be unlocked on this media (manage-bde.exe is missing)"));
                }
            }
            check_cancel()?;
            if let Some(d) = &opts.drivers {
                step(3, &format!("adding drivers from {}...", d.display()));
                let out = run(
                    &dism,
                    &["/English", &format!("/Image:{}", mount.display()), "/Add-Driver", &format!("/Driver:{}", d.display()), "/Recurse"],
                )?;
                let n = out.lines().filter(|l| l.contains("successfully installed")).count();
                notes.push(format!("drivers added at build time: {n} from {}", d.display()));
            }
            check_cancel()?;
            if opts.this_pc {
                step(3, "adding this PC's storage and network drivers...");
                let infs = mount.join("Windows").join("INF");
                // Inbox INFs keep their names; oemN.inf names are per-install counters (WinPE's
                // own oem0.. from the drivers folder are different drivers), never skipped by name.
                let (pkgs, hn) = crate::harvest::this_pc_packages(&|inf| {
                    !inf.to_ascii_lowercase().starts_with("oem") && infs.join(inf).is_file()
                });
                notes.extend(hn.iter().map(|n| format!("{WARNING}a driver of this PC is not on the media: {n}")));
                if pkgs.is_empty() && !hn.is_empty() {
                    // Said above.
                } else if pkgs.is_empty() {
                    notes.push("this PC's drivers: Windows PE already has all of them".into());
                } else {
                    let dir = work.join("pcdrivers");
                    crate::harvest::copy_packages(&pkgs, &dir)?;
                    let add = |d: &Path| run(&dism, &["/English", &format!("/Image:{}", mount.display()), "/Add-Driver", &format!("/Driver:{}", d.display()), "/Recurse"]).map(|_| ());
                    let names: Vec<String> = pkgs.iter().map(|p| format!("{} ({})", p.devices[0], p.inf)).collect();
                    let folders: Vec<PathBuf> = pkgs.iter().enumerate().map(|(k, p)| crate::harvest::package_dir(p, k, &dir)).collect();
                    notes.extend(add_drivers(&dir, &names, &folders, &add, &|| ui.cancelled()));
                }
            }
            check_cancel()?;
            step(4, "adding Image Rescue to the image...");
            let sys32 = mount.join("Windows").join("System32");
            std::fs::copy(&gui, sys32.join("ImageRescue.exe")).map_err(|e| format!("copying ImageRescue.exe: {e}"))?;
            let cli = opts.exe_dir.join("cimg.exe");
            if cli.is_file() {
                std::fs::copy(&cli, sys32.join("cimg.exe")).map_err(|e| format!("copying cimg.exe: {e}"))?;
            }
            write_restore(&sys32.join("winpeshl.ini"), WINPESHL.as_bytes()).map_err(|e| format!("writing winpeshl.ini: {e}"))?;
            if adk.is_none() {
                // For the stick's BIOS boot code (usb.rs runs media\boot\bootsect.exe).
                let bs = mount.join("Windows\\System32\\bootsect.exe");
                if bs.is_file() {
                    std::fs::copy(&bs, media.join("Boot\\bootsect.exe")).map_err(|e| format!("copying bootsect.exe: {e}"))?;
                }
            }
            let (src, ver) = pick_boot_manager(opts.bootex, adk.as_ref(), &mount)?;
            let bm = bins.join("bootmgr-chosen.efi");
            std::fs::copy(&src, &bm).map_err(|e| format!("copying {}: {e}", src.display()))?;
            ui.message(&format!("UEFI boot manager: {} (version {ver})", src.display()));
            notes.push(format!("UEFI boot manager version {ver}, the newest of the ADK, WinPE and this PC"));
            check_cancel()?;
            Ok((bm, notes))
        })();
        step(5, if inner.is_ok() { "saving the WinPE image..." } else { "discarding the WinPE changes..." });
        let commit = if inner.is_ok() { "/Commit" } else { "/Discard" };
        let un = run(&dism, &["/English", "/Unmount-Image", &mount_arg, commit]);
        if un.is_err() && inner.is_ok() {
            // It is still mounted then, and its folder could not be deleted.
            let _ = run(&dism, &["/English", "/Unmount-Image", &mount_arg, "/Discard"]);
        }
        let (bootmgr, notes) = inner?;
        un?;
        check_cancel()?;

        step(6, "preparing the boot files...");
        for d in [media.join("EFI\\Boot\\bootx64.efi"), media.join("EFI\\Microsoft\\Boot\\bootmgfw.efi"), media.join("bootmgr.efi")] {
            std::fs::copy(&bootmgr, &d).map_err(|e| format!("copying the boot manager to {}: {e}", d.display()))?;
        }
        // For "Create or update rescue USB...": writes the BIOS boot code into the stick's MBR.
        let bs = adk.as_ref().and_then(|a| a.oscdimg.parent().map(|d| d.join("BCDBoot\\bootsect.exe")));
        if let Some(bs) = bs.filter(|p| p.is_file()) {
            std::fs::copy(&bs, media.join("boot\\bootsect.exe")).map_err(|e| format!("copying bootsect.exe: {e}"))?;
        }
        std::fs::write(media.join(crate::pe::MEDIA_MARKER), MARKER_TEXT).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(media.join("drivers")).map_err(|e| e.to_string())?;
        std::fs::write(media.join("drivers").join("README.txt"), DRIVERS_README).map_err(|e| e.to_string())?;
        check_cancel()?;

        let mut summary = vec![
            format!("{} {pe_version} (x64) from {}", if adk.is_some() { "WinPE" } else { "Windows Recovery Environment" }, base_wim.display()),
            format!("UEFI boot manager signed by {}", signer(&bootmgr)),
        ];
        summary.extend(notes);
        Ok(summary)
    })();
    match result {
        Ok(summary) => Ok(BuiltMedia { root: media, summary, work, _lock: lock }),
        Err(e) => {
            let _ = std::fs::remove_dir_all(&work);
            Err(e)
        }
    }
}

/// Lets `write` make the file under another name and gives it the name `out` only then: an older
/// file of that name survives when it fails (drive full).
fn replace_when_done(out: &Path, write: impl FnOnce(&Path) -> Result<(), String>) -> Result<(), String> {
    let tmp = crate::jobs::partial_path(out);
    let _ = std::fs::remove_file(&tmp);
    write(&tmp).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })?;
    std::fs::rename(&tmp, out).map_err(|e| format!("cannot replace {}: {e}. The new file is complete: {}", out.display(), tmp.display()))
}

/// Builds the rescue ISO. Needs administrator rights (DISM).
pub fn build_iso(opts: &RescueOptions, ui: &dyn JobUi) -> Result<RescueReport, String> {
    let t0 = Instant::now();
    let total = 8u64;
    if !opts.out.extension().is_some_and(|x| x.eq_ignore_ascii_case("iso")) {
        return Err("the output file name must end in .iso".into());
    }
    // An ISO needs oscdimg from the ADK (a WinRE base is for USB sticks only).
    let adk = find_adk()?;
    let built = build_media(opts, total, ui)?;
    let media = &built.root;
    let bins = built.work.join("bootbins");
    ui.progress(Stage::Rescue, 7, total);
    ui.message("writing the ISO file...");
    if let Some(dir) = opts.out.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    let efisys = if opts.bootex { "efisys_EX.bin" } else { "efisys.bin" };
    let bootdata = format!(
        "-bootdata:2#p0,e,b{}#pEF,e,b{}",
        bins.join("etfsboot.com").display(),
        bins.join(efisys).display()
    );
    let media_s = media.to_string_lossy().to_string();
    replace_when_done(&opts.out, |tmp| {
        run(&adk.oscdimg.join("oscdimg.exe"), &[&bootdata, "-u1", "-udfver102", &media_s, &tmp.to_string_lossy()]).map(|_| ())
    })?;
    let iso_bytes = std::fs::metadata(&opts.out).map(|m| m.len()).unwrap_or(0);
    ui.progress(Stage::Rescue, total, total);
    let mut summary = built.summary.clone();
    summary.insert(2.min(summary.len()),"boots on UEFI and legacy BIOS; write it to a USB stick with \"Create or update rescue USB...\"".into());
    Ok(RescueReport { iso_bytes, seconds: t0.elapsed().as_secs_f64(), summary })
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    #[test]
    fn a_faulty_driver_is_a_warning_and_does_not_cost_the_others() {
        let names = ["disk (a.inf)".to_string(), "net (b.inf)".to_string()];
        let dirs = [PathBuf::from("all/a"), PathBuf::from("all/b")];
        let add = |d: &Path| if d.ends_with("a") { Ok(()) } else { Err("bad package".to_string()) };
        let v = super::add_drivers(Path::new("all"), &names, &dirs, &add, &|| false);
        assert!(v[0].contains("disk (a.inf)") && !v[0].contains("b.inf"), "{v:?}");
        let w: Vec<_> = super::warnings(&v).collect();
        assert!(w.len() == 1 && w[0].contains("net (b.inf)"), "{v:?}");
        let v = super::add_drivers(Path::new("all"), &names, &dirs, &|_| Ok(()), &|| false);
        assert!(v.len() == 1 && super::warnings(&v).count() == 0, "{v:?}");
    }

    #[test]
    fn the_old_iso_stays_when_the_new_one_fails() {
        let dir = std::env::temp_dir().join(format!("ir-iso-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("rescue.iso");
        std::fs::write(&out, b"old").unwrap();
        let half = |tmp: &Path| std::fs::write(tmp, b"ne").map_err(|e| e.to_string());
        let full = |tmp: &Path| half(tmp).and(Err("the drive is full".to_string()));
        assert_eq!(super::replace_when_done(&out, full), Err("the drive is full".into()));
        assert_eq!(std::fs::read(&out).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "nothing half-written stays");
        super::replace_when_done(&out, half).unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"ne");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A second program does not delete the media the first one is still building.
    #[test]
    fn only_one_program_builds_rescue_media() {
        let first = super::build_lock().unwrap();
        assert!(super::build_lock().unwrap_err().contains("another Image Rescue program"));
        drop(first);
        super::build_lock().unwrap();
    }
}
