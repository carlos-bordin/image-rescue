//! Driver packages kept on the rescue stick, in `<stick>\drivers\saved\<computer>\`. The
//! rescue environment loads every .inf under `<stick>\drivers` when it starts, and "New
//! hardware" adds that folder's drivers to a restored Windows.
//!
//! - Before a restore (or clone) overwrites a disk in the rescue environment, the packages the
//!   Windows now on it has for this PC's storage and network controllers are saved: an image
//!   taken on other hardware may lack them (Intel RST/VMD, a vendor NVMe or network driver).
//! - "Save this PC's drivers": from the running Windows, the same kind of packages, so the
//!   stick has them when this PC later needs a restore.
//!
//! Microsoft's own packages are left out (every Windows and the rescue environment have them).

use crate::harvest::{tree_bytes, MAX_PACKAGE};
use crate::redeploy::{inf_matches, inf_values, pci_devices, read_inf, PciDevice};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct SavedPackage {
    /// DriverStore folder name, e.g. `iastorvd.inf_amd64_0123abcd`.
    pub name: String,
    pub devices: Vec<String>,
    pub bytes: u64,
    /// False: it was on the stick already.
    pub copied: bool,
}

#[derive(Clone, Debug, Default)]
pub struct SaveReport {
    pub dir: PathBuf,
    pub packages: Vec<SavedPackage>,
    pub notes: Vec<String>,
}

impl SaveReport {
    pub fn lines(&self) -> Vec<String> {
        let mut v = Vec::new();
        if self.packages.is_empty() {
            v.push("no driver packages for this PC's storage or network controllers to save (Windows' own drivers are not saved)".into());
        } else {
            let new = self.packages.iter().filter(|p| p.copied).count();
            v.push(format!(
                "{} driver package(s) for this PC in {} ({} newly copied, {})",
                self.packages.len(),
                self.dir.display(),
                new,
                crate::jobs::fmt_bytes(self.packages.iter().filter(|p| p.copied).map(|p| p.bytes).sum())
            ));
            for p in &self.packages {
                v.push(format!("  {} - {}{}", p.name, p.devices.join(", "), if p.copied { "" } else { " (already saved)" }));
            }
        }
        v.extend(self.notes.iter().map(|n| format!("note: {n}")));
        v
    }
}

/// Roots of the rescue stick: drives other than X: with the media marker in their root, not
/// CD/DVD drives (an ISO booted or mounted as a disc has the marker but cannot be written).
pub fn stick_roots() -> Vec<PathBuf> {
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    const DRIVE_CDROM: u32 = 5;
    crate::pe::drive_roots()
        .into_iter()
        .filter(|r| !r.to_string_lossy().eq_ignore_ascii_case("X:\\") && r.join(crate::pe::MEDIA_MARKER).is_file())
        .filter(|r| unsafe { GetDriveTypeW(crate::handle::wide(&r.to_string_lossy()).as_ptr()) } != DRIVE_CDROM)
        .collect()
}

/// `<stick>\drivers\saved\<name>` on the first rescue stick found.
pub fn stick_folder(name: &str) -> Option<PathBuf> {
    stick_roots().into_iter().next().map(|r| r.join("drivers").join("saved").join(safe_name(name)))
}

fn safe_name(s: &str) -> String {
    let t: String = s.trim().chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    if t.is_empty() {
        "unknown-pc".into()
    } else {
        t
    }
}

/// IDs worth matching against an INF: vendor-specific ones (`pci\ven_8086&dev_...`), never the
/// bare class codes every driver of the kind lists.
fn specific_ids(d: &PciDevice) -> Vec<String> {
    d.ids.iter().filter(|i| i.contains("ven_")).cloned().collect()
}

fn is_microsoft(inf: &str) -> bool {
    inf_values(inf, "provider").any(|v| {
        let v = v.trim_matches('"');
        v.contains("msft") || v.contains("microsoft")
    })
}

/// A package candidate: folder, devices it serves, size.
type Candidate = (PathBuf, Vec<String>, u64);

/// Packages in a DriverStore `FileRepository` folder that are not Microsoft's and list one of
/// `devices` (vendor-specific IDs).
fn matching_packages(repo: &Path, devices: &[PciDevice], notes: &mut Vec<String>) -> Vec<Candidate> {
    let ids: Vec<(String, Vec<String>)> = devices.iter().map(|d| (d.desc.clone(), specific_ids(d))).filter(|d| !d.1.is_empty()).collect();
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(repo) else { return out };
    for e in rd.flatten() {
        let folder = e.path();
        if !folder.is_dir() {
            continue;
        }
        let Ok(files) = std::fs::read_dir(&folder) else { continue };
        let mut serves: Vec<String> = Vec::new();
        for f in files.flatten() {
            let p = f.path();
            if !p.extension().is_some_and(|x| x.eq_ignore_ascii_case("inf")) {
                continue;
            }
            let Some(text) = read_inf(&p) else { continue };
            if is_microsoft(&text) {
                continue;
            }
            for (desc, i) in &ids {
                if inf_matches(&text, i) && !serves.contains(desc) {
                    serves.push(desc.clone());
                }
            }
        }
        if serves.is_empty() {
            continue;
        }
        let bytes = tree_bytes(&folder);
        if bytes > MAX_PACKAGE {
            notes.push(format!("{} ({}): package too large ({}), left out", serves.join(", "), folder.display(), crate::jobs::fmt_bytes(bytes)));
            continue;
        }
        out.push((folder, serves, bytes));
    }
    out
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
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

/// Copies each package folder into `dest` unless a complete copy is there already (a package
/// folder is written under a temporary name and renamed when complete).
fn save(pkgs: Vec<Candidate>, dest: &Path, notes: Vec<String>) -> Result<SaveReport, String> {
    let mut r = SaveReport { dir: dest.to_path_buf(), packages: Vec::new(), notes };
    for (folder, devices, bytes) in pkgs {
        let name = folder.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let to = dest.join(&name);
        let copied = !to.is_dir();
        if copied {
            let tmp = dest.join(format!("{name}.partial"));
            let _ = std::fs::remove_dir_all(&tmp);
            copy_dir(&folder, &tmp)
                .and_then(|_| std::fs::rename(&tmp, &to))
                .map_err(|e| format!("saving driver package {} to {}: {e}", folder.display(), dest.display()))?;
        }
        r.packages.push(SavedPackage { name, devices, bytes, copied });
    }
    Ok(r)
}

/// The Windows installations on disk `n` (volume root, computer name) that have a DriverStore.
/// Read-only.
pub fn windows_on_disk(n: u32) -> Vec<(String, String)> {
    crate::target::volumes_on_disk(n)
        .into_iter()
        .filter(|v| repo_of(Path::new(v)).is_dir())
        .map(|v| {
            let name = crate::wininfo::read(&v).map(|w| w.computer).filter(|c| !c.is_empty()).unwrap_or_else(|| format!("disk{n}"));
            (v, name)
        })
        .collect()
}

fn repo_of(root: &Path) -> PathBuf {
    root.join("Windows").join("System32").join("DriverStore").join("FileRepository")
}

/// Saves the packages the Windows at `root` (a volume root, read-only) has for this PC's
/// storage and network controllers into `dest`.
pub fn save_from_windows(root: &Path, dest: &Path) -> Result<SaveReport, String> {
    let mut notes = Vec::new();
    let pkgs = matching_packages(&repo_of(root), &pci_devices(&["01", "02"]), &mut notes);
    save(pkgs, dest, notes)
}

/// Saves the running Windows' packages for this PC's storage and network controllers into
/// `dest` (default: the rescue stick, `drivers\saved\<computer name>`).
pub fn save_this_pc(dest: Option<&Path>) -> Result<SaveReport, String> {
    if crate::pe::is_winpe() {
        return Err("in the rescue environment, choose the disk with this PC's Windows instead (its drivers are saved from there)".into());
    }
    let computer = std::env::var("COMPUTERNAME").unwrap_or_default();
    let dest = match dest {
        Some(d) => d.to_path_buf(),
        None => stick_folder(&computer).ok_or_else(no_stick)?,
    };
    let root = PathBuf::from(format!("{}\\", std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into())));
    save_from_windows(&root, &dest)
}

/// Saves, from every Windows on disk `n`, the packages for this PC's storage and network
/// controllers (default destination: the rescue stick, `drivers\saved\<that Windows' computer name>`).
/// Only reads disk `n`.
pub fn save_from_disk(n: u32, dest: Option<&Path>) -> Result<Vec<SaveReport>, String> {
    let wins = windows_on_disk(n);
    if wins.is_empty() {
        return Err(format!("no Windows with a driver store on disk {n}"));
    }
    let mut out = Vec::new();
    for (root, computer) in wins {
        let d = match dest {
            Some(d) => d.join(safe_name(&computer)),
            None => stick_folder(&computer).ok_or_else(no_stick)?,
        };
        out.push(save_from_windows(Path::new(&root), &d)?);
    }
    Ok(out)
}

fn no_stick() -> String {
    format!("no rescue stick found (a drive with {} in its root): plug it in, or choose a folder", crate::pe::MEDIA_MARKER)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(desc: &str, ids: &[&str]) -> PciDevice {
        PciDevice { desc: desc.into(), cc: "010400".into(), hw: Vec::new(), ids: ids.iter().map(|s| s.to_string()).collect() }
    }

    #[test]
    fn finds_vendor_packages_for_present_devices_only() {
        let dir = std::env::temp_dir().join(format!("savedrivers-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        let mk = |name: &str, inf: &str| {
            let f = repo.join(name);
            std::fs::create_dir_all(&f).unwrap();
            std::fs::write(f.join("x.inf"), inf).unwrap();
            std::fs::write(f.join("x.sys"), [0u8; 100]).unwrap();
        };
        mk("iastorvd.inf_amd64_1", "[Version]\nProvider=%INTEL%\n[Models]\n%D%=Inst, PCI\\VEN_8086&DEV_A77F&CC_0104\n");
        mk("stornvme.inf_amd64_2", "[Version]\nProvider=%MSFT%\n[Models]\n%D%=Inst, PCI\\CC_010802\n%E%=Inst, PCI\\VEN_8086&DEV_A77F\n");
        mk("other.inf_amd64_3", "[Version]\nProvider=Realtek\n[Models]\n%D%=Inst, PCI\\VEN_10EC&DEV_8168\n");
        mk("classonly.inf_amd64_4", "[Version]\nProvider=Acme\n[Models]\n%D%=Inst, PCI\\CC_0104\n");
        let devices = [dev("Intel RST VMD Controller", &["pci\\ven_8086&dev_a77f&cc_0104", "pci\\ven_8086&dev_a77f", "pci\\cc_0104"])];
        let mut notes = Vec::new();
        let found = matching_packages(&repo, &devices, &mut notes);
        let names: Vec<String> = found.iter().map(|f| f.0.file_name().unwrap().to_string_lossy().to_string()).collect();
        assert_eq!(names, vec!["iastorvd.inf_amd64_1"], "vendor package only; not Microsoft's, not other devices', not class-code-only");
        assert_eq!(found[0].1, vec!["Intel RST VMD Controller".to_string()]);

        let dest = dir.join("stick").join("saved").join("PC1");
        let r = save(found.clone(), &dest, notes.clone()).unwrap();
        assert!(r.packages[0].copied && dest.join("iastorvd.inf_amd64_1").join("x.sys").is_file());
        let r = save(found, &dest, notes).unwrap();
        assert!(!r.packages[0].copied, "already on the stick");
        assert!(!dest.join("iastorvd.inf_amd64_1.partial").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn names_are_safe_folder_names() {
        assert_eq!(safe_name("DESKTOP-AB12"), "DESKTOP-AB12");
        assert_eq!(safe_name("a b/c"), "a_b_c");
        assert_eq!(safe_name(""), "unknown-pc");
    }
}
