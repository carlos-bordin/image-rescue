//! Facts about an offline Windows installation (a volume that is not the running system, or
//! its VSS snapshot), read from its registry hive files with `regf`: product, version, build,
//! edition, computer name. Used for the image metadata, the restore target summary and the
//! image list.

use crate::regf::Hive;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WindowsInfo {
    /// "Windows 11 Pro" (corrected: Windows 11 still writes "Windows 10" in ProductName).
    pub product: String,
    /// "24H2" (DisplayVersion, else ReleaseId).
    pub version: String,
    /// "26100.2894" (CurrentBuild.UBR).
    pub build: String,
    /// "Professional" (EditionID).
    pub edition: String,
    /// Computer name of the installation ("" if unknown).
    pub computer: String,
}

impl WindowsInfo {
    /// "Windows 11 Pro 24H2 (build 26100.2894), computer DESKTOP-ABC".
    pub fn describe(&self) -> String {
        let mut s = self.product.clone();
        if !self.version.is_empty() {
            s.push(' ');
            s.push_str(&self.version);
        }
        if !self.build.is_empty() {
            s.push_str(&format!(" (build {})", self.build));
        }
        if !self.computer.is_empty() {
            s.push_str(&format!(", computer {}", self.computer));
        }
        s
    }

    /// Major build number (26100), 0 if unknown.
    pub fn build_number(&self) -> u32 {
        self.build.split('.').next().and_then(|b| b.parse().ok()).unwrap_or(0)
    }
}

fn product_name(raw: &str, build: u32) -> String {
    if build >= 22000 && raw.starts_with("Windows 10") {
        raw.replacen("Windows 10", "Windows 11", 1)
    } else {
        raw.to_string()
    }
}

/// Reads the Windows on the volume at `root` (`E:`, `\\?\Volume{..}` or a snapshot device path,
/// without trailing backslash). None if there is no Windows there or its hives cannot be read
/// (e.g. the running system's own hives, which are locked).
pub fn read(root: &str) -> Option<WindowsInfo> {
    let root = root.trim_end_matches('\\');
    let config = PathBuf::from(format!("{root}\\Windows\\System32\\config"));
    read_config(&config)
}

fn read_config(config: &Path) -> Option<WindowsInfo> {
    let sw = Hive::open(&config.join("SOFTWARE")).ok()?;
    let cv = "Microsoft\\Windows NT\\CurrentVersion";
    let cur = sw.string(cv, "CurrentBuild").or_else(|| sw.string(cv, "CurrentBuildNumber")).unwrap_or_default();
    let build_no: u32 = cur.parse().unwrap_or(0);
    let build = match sw.dword(cv, "UBR") {
        Some(u) if !cur.is_empty() => format!("{cur}.{u}"),
        _ => cur,
    };
    let mut info = WindowsInfo {
        product: product_name(&sw.string(cv, "ProductName").unwrap_or_else(|| "Windows".into()), build_no),
        version: sw.string(cv, "DisplayVersion").or_else(|| sw.string(cv, "ReleaseId")).unwrap_or_default(),
        build,
        edition: sw.string(cv, "EditionID").unwrap_or_default(),
        computer: String::new(),
    };
    if let Ok(sys) = Hive::open(&config.join("SYSTEM")) {
        let set = sys.dword("Select", "Current").unwrap_or(1);
        info.computer = sys
            .string(&format!("ControlSet{set:03}\\Control\\ComputerName\\ComputerName"), "ComputerName")
            .unwrap_or_default();
    }
    Some(info)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_11_name_fix() {
        assert_eq!(product_name("Windows 10 Pro", 26100), "Windows 11 Pro");
        assert_eq!(product_name("Windows 10 Pro", 19045), "Windows 10 Pro");
        assert_eq!(product_name("Windows Server 2022 Standard", 20348), "Windows Server 2022 Standard");
    }

    #[test]
    fn describe_line() {
        let w = WindowsInfo {
            product: "Windows 11 Pro".into(),
            version: "24H2".into(),
            build: "26100.2894".into(),
            edition: "Professional".into(),
            computer: "PC1".into(),
        };
        assert_eq!(w.describe(), "Windows 11 Pro 24H2 (build 26100.2894), computer PC1");
        assert_eq!(w.build_number(), 26100);
    }

    /// The running system's SOFTWARE hive is locked; `reg save` gives a readable copy.
    #[test]
    fn reads_this_pc_from_saved_hives() {
        let dir = std::env::temp_dir().join(format!("wininfo-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let f = dir.join("SOFTWARE");
        let ok = std::process::Command::new("reg.exe")
            .args(["save", "HKLM\\SOFTWARE\\Microsoft\\Windows NT", &dir.join("nt.hiv").to_string_lossy(), "/y"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !ok {
            eprintln!("skipped: reg save needs an elevated shell");
            return;
        }
        // Rebuild the expected path layout: the hive root must hold Microsoft\Windows NT, so
        // read the saved subtree directly instead.
        let h = Hive::open(&dir.join("nt.hiv")).unwrap();
        let build = h.string("CurrentVersion", "CurrentBuild").unwrap();
        assert!(build.parse::<u32>().unwrap() >= 10240);
        assert!(h.string("CurrentVersion", "ProductName").unwrap().starts_with("Windows"));
        let _ = std::fs::remove_file(&f);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
