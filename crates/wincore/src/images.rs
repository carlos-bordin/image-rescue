//! Finding image files on the attached drives (DESIGN 4: "the restore tool discovers image
//! drives itself") and describing them from their metadata: when taken, which disk, which
//! Windows. Read-only.

use imgcore::json::Value;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default)]
pub struct ImageEntry {
    pub path: PathBuf,
    /// Macrium Reflect image (else `.cimg`).
    pub mrimg: bool,
    pub file_bytes: u64,
    /// When the image was taken (metadata, else the file's modification time).
    pub taken_unix: u64,
    /// "Samsung SSD 970 (476.94 GiB)".
    pub source: String,
    /// "Windows 11 Pro 24H2 (build 26100.2894), computer PC1" or "".
    pub windows: String,
    /// What to know about its files before a restore ("" = nothing).
    pub note: String,
    /// Reason the file could not be read ("" = fine).
    pub problem: String,
}

fn mtime_unix(p: &Path) -> u64 {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Describes one image file (opens it, reads the metadata; nothing is decoded).
pub fn describe(path: &Path) -> ImageEntry {
    let mut e = ImageEntry {
        path: path.to_path_buf(),
        mrimg: path.extension().is_some_and(|x| x.eq_ignore_ascii_case("mrimg")),
        file_bytes: std::fs::metadata(path).map(|m| m.len()).unwrap_or(0),
        taken_unix: mtime_unix(path),
        ..Default::default()
    };
    if e.mrimg {
        match imgcore::mrimg::MrImage::open(path) {
            Ok(m) => e.source = format!("{} ({}), Macrium Reflect {}", m.disk_model, crate::jobs::fmt_bytes(m.disk_size), m.reflect),
            Err(x) => e.problem = x.to_string(),
        }
        return e;
    }
    let img = match imgcore::Image::open(path) {
        Ok(i) => i,
        Err(x) if imgcore::Image::may_recover(path) => {
            e.note = format!("Damaged ({x}). It may still be restorable: choose it for a restore to find out");
            e.source = "damaged".into();
            return e;
        }
        Err(x) => {
            e.problem = x.to_string();
            return e;
        }
    };
    let meta = img.meta_json().ok().and_then(|t| Value::parse(&t)).unwrap_or(Value::Null);
    if let Some(t) = meta.get("created_unix").and_then(Value::u64) {
        e.taken_unix = t;
    }
    let sd = meta.get("source_disk");
    let model = sd.and_then(|d| d.get("model")).and_then(Value::str).unwrap_or("").trim().to_string();
    e.source = if model.is_empty() {
        crate::jobs::fmt_bytes(img.header.disk_size)
    } else {
        format!("{model} ({})", crate::jobs::fmt_bytes(img.header.disk_size))
    };
    if meta.get("imported_from").is_some() {
        e.source.push_str(", imported from Macrium");
    }
    e.windows = windows_line(&meta);
    e.note = consistency_line(&meta);
    let lost = meta.get("unreadable").map_or(0, |l| l.arr().len());
    if lost > 0 {
        let files: u64 = crate::damage::from_meta(&meta).iter().filter_map(|p| Some(p.report.as_ref()?.hits.len() as u64 + p.more)).sum();
        e.note = format!(
            "Made from a damaged disk: {lost} area(s) could not be read{}. {}",
            if files > 0 { format!(", {files} files or folders are damaged") } else { String::new() },
            e.note
        )
        .trim_end()
        .to_string();
    }
    e
}

/// Says when an image was taken without the help of the programs that were running.
pub fn consistency_line(meta: &Value) -> String {
    if meta.get("consistency").and_then(Value::str) == Some("crash") {
        return "Crash-consistent: its files are as after a power cut (the programs that were running did not prepare them)".into();
    }
    let warned = |t: &str| meta.get("warnings").map(|w| w.arr()).unwrap_or_default().iter().any(|w| w.str().is_some_and(|w| w.contains(t)));
    // FAT volumes are read live too, but watched for changes.
    if meta.get("consistency").and_then(Value::str) == Some("live") && (warned("may be damaged") || warned("snapshots are off")) {
        return "Copied without a snapshot while the disk was in use: files that changed during the backup may be damaged".into();
    }
    let failed: Vec<&str> = meta.get("writers_failed").map(|w| w.arr()).unwrap_or_default().iter().filter_map(Value::str).collect();
    if failed.is_empty() {
        String::new()
    } else {
        format!("The data of these programs is as after a power cut: {}", failed.join("; "))
    }
}

/// The Windows recorded in an image's metadata (the first one found), "" if none.
pub fn windows_line(meta: &Value) -> String {
    let Some(w) = meta.get("windows").map(|w| w.arr()).and_then(|a| a.first()) else { return String::new() };
    let f = |k: &str| w.get(k).and_then(Value::str).unwrap_or("").to_string();
    crate::wininfo::WindowsInfo { product: f("product"), version: f("version"), build: f("build"), edition: f("edition"), computer: f("computer") }
        .describe()
}

const SKIP_DIRS: &[&str] = &[
    "windows",
    "program files",
    "program files (x86)",
    "programdata",
    "$recycle.bin",
    "system volume information",
    "recovery",
    "$winreagent",
    "appdata",
    "node_modules",
    ".git",
    "sources",
    "boot",
    "efi",
];

/// Folders looked at per drive (keeps the search to seconds on big data drives).
const DIR_BUDGET: usize = 4000;
const MAX_DEPTH: u32 = 3;

fn scan(dir: &Path, depth: u32, budget: &mut usize, out: &mut Vec<PathBuf>) {
    if *budget == 0 {
        return;
    }
    *budget -= 1;
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut subdirs = Vec::new();
    for e in rd.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        let p = e.path();
        if ft.is_dir() {
            let name = e.file_name().to_string_lossy().to_ascii_lowercase();
            if depth < MAX_DEPTH && !SKIP_DIRS.contains(&name.as_str()) {
                subdirs.push(p);
            }
        } else if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("cimg") || x.eq_ignore_ascii_case("mrimg")) {
            out.push(p);
        }
    }
    for d in subdirs {
        scan(&d, depth + 1, budget, out);
    }
}

/// Every `.cimg` / `.mrimg` found up to 3 folder levels deep on every drive letter (local,
/// USB and mapped network drives; not CD/DVD drives, not WinPE's own X:). Newest first.
pub fn find_images() -> Vec<ImageEntry> {
    let pe = crate::pe::is_winpe();
    let mut paths = Vec::new();
    for root in crate::pe::drive_roots() {
        let r = root.to_string_lossy().to_string();
        let w = crate::handle::wide(&r);
        let ty = unsafe { windows_sys::Win32::Storage::FileSystem::GetDriveTypeW(w.as_ptr()) };
        // 2 removable, 3 fixed, 4 network; 5 CD-ROM and 6 RAM disk (WinPE's X:) are skipped.
        if !matches!(ty, 2..=4) || (pe && r.starts_with('X')) {
            continue;
        }
        let mut budget = DIR_BUDGET;
        scan(&root, 0, &mut budget, &mut paths);
    }
    let mut v: Vec<ImageEntry> = paths.iter().map(|p| describe(p)).collect();
    v.sort_by_key(|e| std::cmp::Reverse(e.taken_unix));
    v
}

/// Local date and time of a unix timestamp, "2026-12-13 14:05".
pub fn fmt_time(unix: u64) -> String {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    // An impossible time from a file: Windows refuses it below.
    let t = unix.saturating_mul(10_000_000).saturating_add(116_444_736_000_000_000);
    let ft = FILETIME { dwLowDateTime: t as u32, dwHighDateTime: (t >> 32) as u32 };
    let mut st: SYSTEMTIME = unsafe { std::mem::zeroed() };
    let mut lt: SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe {
        if FileTimeToSystemTime(&ft, &mut st) == 0 {
            return String::new();
        }
        if SystemTimeToTzSpecificLocalTime(std::ptr::null(), &st, &mut lt) == 0 {
            lt = st;
        }
    }
    format!("{:04}-{:02}-{:02} {:02}:{:02}", lt.wYear, lt.wMonth, lt.wDay, lt.wHour, lt.wMinute)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_impossible_date_is_shown_as_none() {
        assert!(fmt_time(1_796_000_000).starts_with("2026-"));
        for t in [u64::MAX, u64::MAX / 10_000_000, 1 << 61] {
            assert_eq!(fmt_time(t), "", "{t}");
        }
    }

    #[test]
    fn an_image_says_when_its_files_may_be_worse() {
        let note = |t: &str| consistency_line(&Value::parse(t).unwrap());
        assert_eq!(note("{}"), "");
        assert_eq!(note(r#"{"consistency":"application","writers_failed":[]}"#), "");
        assert!(note(r#"{"consistency":"crash"}"#).starts_with("Crash-consistent"));
        assert!(note(r#"{"consistency":"application","writers_failed":["SqlWriter (x)"]}"#).contains("SqlWriter (x)"));
        assert_eq!(note(r#"{"consistency":"live","warnings":["partition 1 (FAT32): it is read live"]}"#), "");
        assert!(note(r#"{"consistency":"live","warnings":["files that change may be damaged in it"]}"#).contains("without a snapshot"));
        assert_eq!(note(r#"{"consistency":"offline","warnings":["snapshots are off: x"]}"#), "");
    }
}
