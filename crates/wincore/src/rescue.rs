//! Rescue ISO builder: WinPE from the user's installed ADK + our programs, as a bootable ISO
//! (BIOS and UEFI). Mirrors the ADK's copype.cmd + MakeWinPEMedia.cmd /ISO.
//!
//! Steps: find the ADK -> fresh work dir -> copy Media and winpe.wim -> mount the WIM (DISM)
//! -> add drivers (optional) -> inject ImageRescue.exe/cimg.exe and winpeshl.ini -> take the
//! boot manager for the chosen signer -> unmount /Commit (or /Discard on any failure) ->
//! put that boot manager into the media -> oscdimg.

use crate::jobs::{JobUi, Stage};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

const CANCELLED: &str = "cancelled by the user";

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
    let kits = reg_kits_root().ok_or(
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
        PathBuf::from(std::env::var("SystemRoot").unwrap_or("C:\\Windows".into())).join("System32\\dism.exe")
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
}

/// The rescue media folder (what goes on the ISO or the USB stick), in a work folder that is
/// deleted when this is dropped.
pub struct BuiltMedia {
    pub root: PathBuf,
    pub summary: Vec<String>,
    work: PathBuf,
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

fn run(exe: &Path, args: &[&str]) -> Result<String, String> {
    let o = crate::quiet(&mut Command::new(exe))
        .args(args)
        .output()
        .map_err(|e| format!("cannot run {}: {e}", exe.display()))?;
    let text = String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr);
    if o.status.success() {
        Ok(text)
    } else {
        let tail: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty() && !l.contains('%')).collect();
        let tail = tail[tail.len().saturating_sub(6)..].join("\n");
        Err(format!(
            "{} failed (exit code {}):\n{tail}",
            exe.file_name().unwrap_or_default().to_string_lossy(),
            o.status.code().unwrap_or(-1)
        ))
    }
}

/// Discards WIM mounts left under our build root by an earlier interrupted build, then
/// deletes the old work folders.
fn clean_stale(adk: &Adk, ui: &dyn JobUi) {
    let root = build_root();
    let root_s = root.to_string_lossy().to_ascii_lowercase();
    if let Ok(info) = run(&adk.dism, &["/English", "/Get-MountedWimInfo"]) {
        for l in info.lines() {
            if let Some(dir) = l.trim().strip_prefix("Mount Dir :") {
                let dir = dir.trim();
                if dir.to_ascii_lowercase().starts_with(&root_s) {
                    ui.message(&format!("discarding a leftover mount from an earlier build: {dir}"));
                    let _ = run(&adk.dism, &["/English", "/Unmount-Image", &format!("/MountDir:{dir}"), "/Discard"]);
                }
            }
        }
    }
    let _ = run(&adk.dism, &["/English", "/Cleanup-Wim"]);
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
fn pick_boot_manager(bootex: bool, adk: &Adk, mount: &Path) -> Result<(PathBuf, String), String> {
    let sysroot = PathBuf::from(std::env::var("SystemRoot").unwrap_or("C:\\Windows".into()));
    let cands: Vec<PathBuf> = if bootex {
        vec![mount.join("Windows\\Boot\\EFI_EX\\bootmgfw_EX.efi"), sysroot.join("Boot\\EFI_EX\\bootmgfw_EX.efi")]
    } else {
        vec![
            adk.pe.join("Media\\EFI\\Boot\\bootx64.efi"),
            mount.join("Windows\\Boot\\EFI\\bootmgfw.efi"),
            sysroot.join("Boot\\EFI\\bootmgfw.efi"),
        ]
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

/// Builds the rescue ISO. Needs administrator rights (DISM).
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
    let adk = find_adk()?;
    ui.message(&format!("ADK WinPE: {}", adk.pe.display()));
    clean_stale(&adk, ui);
    check_cancel()?;

    let work = build_root().join(format!("b{}", crate::jobs::unix_now()));
    let media = work.join("media");
    let mount = work.join("mount");
    let bins = work.join("bootbins");
    let result = (|| -> Result<Vec<String>, String> {
        step(1, "copying the WinPE boot files...");
        std::fs::create_dir_all(&mount).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(&bins).map_err(|e| e.to_string())?;
        copy_tree(&adk.pe.join("Media"), &media).map_err(|e| format!("copying Media: {e}"))?;
        std::fs::create_dir_all(media.join("sources")).map_err(|e| e.to_string())?;
        std::fs::copy(&adk.wim, media.join("sources").join("boot.wim")).map_err(|e| format!("copying winpe.wim: {e}"))?;
        for f in ["etfsboot.com", "efisys.bin", "efisys_EX.bin"] {
            std::fs::copy(adk.oscdimg.join(f), bins.join(f)).map_err(|e| format!("copying {f}: {e}"))?;
        }
        check_cancel()?;

        step(2, "mounting the WinPE image...");
        let wim = media.join("sources").join("boot.wim");
        let wim_arg = format!("/ImageFile:{}", wim.display());
        let mount_arg = format!("/MountDir:{}", mount.display());
        let info = run(&adk.dism, &["/English", "/Get-WimInfo", &format!("/WimFile:{}", wim.display()), "/Index:1"])?;
        let field = |k: &str| {
            info.lines()
                .find_map(|l| l.trim().strip_prefix(k).map(|v| v.trim().to_string()))
                .unwrap_or_default()
        };
        let pe_version = format!("{}.{}", field("Version :"), field("ServicePack Build :"));
        run(&adk.dism, &["/English", "/Mount-Image", &wim_arg, "/Index:1", &mount_arg])?;

        // From here on the WIM is mounted: every exit path must unmount.
        let inner = (|| -> Result<(PathBuf, Vec<String>), String> {
            check_cancel()?;
            let mut notes = Vec::new();
            // Optional components: BitLocker unlock in the rescue environment (manage-bde needs
            // WMI and SecureStartup). Not fatal: without them only unlocking is missing.
            step(3, "adding BitLocker support (WinPE-WMI, WinPE-SecureStartup)...");
            let ocs = adk.pe.join("WinPE_OCs");
            let mut added = Vec::new();
            for cab in ["WinPE-WMI.cab", "en-us\\WinPE-WMI_en-us.cab", "WinPE-SecureStartup.cab", "en-us\\WinPE-SecureStartup_en-us.cab"] {
                let f = ocs.join(cab);
                let r = if f.is_file() {
                    run(&adk.dism, &["/English", &format!("/Image:{}", mount.display()), "/Add-Package", &format!("/PackagePath:{}", f.display())]).map(|_| ())
                } else {
                    Err(format!("{} not found", f.display()))
                };
                match r {
                    Ok(()) => added.push(cab.rsplit('\\').next().unwrap_or(cab).trim_end_matches(".cab").to_string()),
                    Err(e) => {
                        notes.push(format!("BitLocker support not added ({cab}: {e}); BitLocker drives cannot be unlocked on this media"));
                        break;
                    }
                }
            }
            if added.len() == 4 {
                let ok = mount.join("Windows\\System32\\manage-bde.exe").is_file();
                notes.push(format!("optional components: {}{}", added.join(", "), if ok { "" } else { " (but manage-bde.exe is missing)" }));
            }
            check_cancel()?;
            if let Some(d) = &opts.drivers {
                step(3, &format!("adding drivers from {}...", d.display()));
                let out = run(
                    &adk.dism,
                    &["/English", &format!("/Image:{}", mount.display()), "/Add-Driver", &format!("/Driver:{}", d.display()), "/Recurse"],
                )?;
                let n = out.lines().filter(|l| l.trim_start().starts_with("Installing")).count();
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
                for n in hn {
                    ui.message(&format!("note: {n}"));
                }
                if pkgs.is_empty() {
                    notes.push("this PC's drivers: Windows PE already has all of them".into());
                } else {
                    let dir = work.join("pcdrivers");
                    let copied = crate::harvest::copy_packages(&pkgs, &dir)?;
                    let r = run(&adk.dism, &["/English", &format!("/Image:{}", mount.display()), "/Add-Driver", &format!("/Driver:{}", dir.display()), "/Recurse"]);
                    let names: Vec<String> = copied.iter().map(|p| format!("{} ({})", p.devices[0], p.inf)).collect();
                    match r {
                        Ok(_) => notes.push(format!("this PC's drivers added: {}", names.join(", "))),
                        // Not fatal: the media works without them on most PCs.
                        Err(e) => notes.push(format!("adding this PC's drivers failed ({}); the media is built without them: {e}", names.join(", "))),
                    }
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
            std::fs::write(sys32.join("winpeshl.ini"), WINPESHL).map_err(|e| e.to_string())?;
            let (src, ver) = pick_boot_manager(opts.bootex, &adk, &mount)?;
            let bm = bins.join("bootmgr-chosen.efi");
            std::fs::copy(&src, &bm).map_err(|e| format!("copying {}: {e}", src.display()))?;
            ui.message(&format!("UEFI boot manager: {} (version {ver})", src.display()));
            notes.push(format!("UEFI boot manager version {ver}, the newest of the ADK, WinPE and this PC"));
            check_cancel()?;
            Ok((bm, notes))
        })();
        step(5, if inner.is_ok() { "saving the WinPE image..." } else { "discarding the WinPE changes..." });
        let commit = if inner.is_ok() { "/Commit" } else { "/Discard" };
        let un = run(&adk.dism, &["/English", "/Unmount-Image", &mount_arg, commit]);
        let (bootmgr, notes) = inner?;
        un?;
        check_cancel()?;

        step(6, "preparing the boot files...");
        for d in [media.join("EFI\\Boot\\bootx64.efi"), media.join("EFI\\Microsoft\\Boot\\bootmgfw.efi"), media.join("bootmgr.efi")] {
            std::fs::copy(&bootmgr, &d).map_err(|e| format!("copying the boot manager to {}: {e}", d.display()))?;
        }
        // For "Create rescue USB...": writes the BIOS boot code into the stick's MBR.
        let bs = adk.oscdimg.parent().map(|d| d.join("BCDBoot\\bootsect.exe"));
        if let Some(bs) = bs.filter(|p| p.is_file()) {
            std::fs::copy(&bs, media.join("boot\\bootsect.exe")).map_err(|e| format!("copying bootsect.exe: {e}"))?;
        }
        std::fs::write(media.join(crate::pe::MEDIA_MARKER), MARKER_TEXT).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(media.join("drivers")).map_err(|e| e.to_string())?;
        std::fs::write(media.join("drivers").join("README.txt"), DRIVERS_README).map_err(|e| e.to_string())?;
        check_cancel()?;

        let mut summary = vec![
            format!("WinPE {pe_version} (x64) from {}", adk.wim.display()),
            format!(
                "UEFI boot manager signed by {}",
                if opts.bootex { "Windows UEFI CA 2023 (for PCs that trust the 2023 certificate)" } else { "Microsoft Windows Production PCA 2011 (works on most PCs)" }
            ),
        ];
        summary.extend(notes);
        Ok(summary)
    })();
    match result {
        Ok(summary) => Ok(BuiltMedia { root: media, summary, work }),
        Err(e) => {
            let _ = std::fs::remove_dir_all(&work);
            Err(e)
        }
    }
}

pub fn build_iso(opts: &RescueOptions, ui: &dyn JobUi) -> Result<RescueReport, String> {
    let t0 = Instant::now();
    let total = 8u64;
    if !opts.out.extension().is_some_and(|x| x.eq_ignore_ascii_case("iso")) {
        return Err("the output file name must end in .iso".into());
    }
    let built = build_media(opts, total, ui)?;
    let adk = find_adk()?;
    let media = &built.root;
    let bins = built.work.join("bootbins");
    ui.progress(Stage::Rescue, 7, total);
    ui.message("writing the ISO file...");
    if let Some(dir) = opts.out.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    if opts.out.exists() {
        std::fs::remove_file(&opts.out).map_err(|e| format!("cannot replace {}: {e}", opts.out.display()))?;
    }
    let efisys = if opts.bootex { "efisys_EX.bin" } else { "efisys.bin" };
    let bootdata = format!(
        "-bootdata:2#p0,e,b{}#pEF,e,b{}",
        bins.join("etfsboot.com").display(),
        bins.join(efisys).display()
    );
    let media_s = media.to_string_lossy().to_string();
    let out_s = opts.out.to_string_lossy().to_string();
    run(&adk.oscdimg.join("oscdimg.exe"), &[&bootdata, "-u1", "-udfver102", &media_s, &out_s])?;
    let iso_bytes = std::fs::metadata(&opts.out).map(|m| m.len()).unwrap_or(0);
    ui.progress(Stage::Rescue, total, total);
    let mut summary = built.summary.clone();
    summary.insert(2.min(summary.len()),"boots on UEFI and legacy BIOS; write it to a USB stick with \"Create rescue USB...\"".into());
    Ok(RescueReport { iso_bytes, seconds: t0.elapsed().as_secs_f64(), summary })
}
