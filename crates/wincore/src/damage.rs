//! Unreadable areas of a disk: what they hold, in words, and the disk's own health report.

use crate::analyze::{detect_fs, jstr};
use crate::disk::DiskInfo;
use crate::handle::*;
use crate::jobs::{fmt_bytes, fmt_dur, JobUi};
use imgcore::json::Value;
use imgcore::ntfsmap::{files_at, Hit, Kind, Report};
use imgcore::{Damage, Phase};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Ioctl::*;

/// Longest time spent on damaged places when nobody decides (owner, 2026-12-21).
pub const LIMIT: Duration = Duration::from_secs(2 * 3600);

/// Names kept in an image's metadata, per partition.
const META_NAMES: usize = 2000;

/// What is lost in one partition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartDamage {
    /// 0 = outside the partitions.
    pub partition: u32,
    pub fs: String,
    pub lost: u64,
    /// None = this file system's tables cannot be looked up.
    pub report: Option<Report>,
    /// Damaged files not in `report` (shortened list).
    pub more: u64,
}

/// Looks up what lies in the unreadable ranges `lost` (disk offset, length). `parts` = number,
/// offset, length; `read` reads the finished copy by partition number and offset inside it.
pub fn find(
    parts: &[(u32, u64, u64)],
    lost: &[(u64, u64)],
    read: &mut dyn FnMut(u32, u64, &mut [u8]) -> imgcore::Result<()>,
    stop: &dyn Fn() -> bool,
) -> Vec<PartDamage> {
    let mut out = Vec::new();
    let mut inside = 0u64;
    for &(number, off, len) in parts {
        let holes: Vec<(u64, u64)> = lost
            .iter()
            .filter_map(|&(o, l)| {
                let (a, b) = (o.max(off), (o + l).min(off + len));
                (a < b).then(|| (a - off, b - a))
            })
            .collect();
        if holes.is_empty() {
            continue;
        }
        let bytes: u64 = holes.iter().map(|h| h.1).sum();
        inside += bytes;
        let mut volume = |o: u64, b: &mut [u8]| -> imgcore::Result<()> {
            read(number, o, b)?;
            // The boot sector itself is lost: NTFS keeps a copy at the end.
            if o == 0 && b.len() >= 512 && b[..512].iter().all(|&x| x == 0) && len >= 512 {
                read(number, len - 512, &mut b[..512])?;
            }
            Ok(())
        };
        let mut boot = vec![0u8; 512];
        let fs = if volume(0, &mut boot).is_ok() { detect_fs(&boot) } else { "unknown" };
        let report = if fs == "NTFS" { files_at(&mut volume, &holes, &mut |_, _| !stop()).ok() } else { None };
        out.push(PartDamage { partition: number, fs: fs.into(), lost: bytes, report, more: 0 });
    }
    let outside = lost.iter().map(|l| l.1).sum::<u64>().saturating_sub(inside);
    if outside > 0 {
        out.insert(0, PartDamage { partition: 0, fs: String::new(), lost: outside, report: None, more: 0 });
    }
    out
}

/// The damage in words, most important first; at most `max` names per kind and partition.
pub fn lines(d: &[PartDamage], max: usize) -> Vec<String> {
    let mut v = Vec::new();
    let mut windows = false;
    let mut ntfs = false;
    for p in d {
        if p.partition == 0 {
            v.push(format!("{} outside the partitions (partition table area) could not be read", fmt_bytes(p.lost)));
            continue;
        }
        let Some(r) = &p.report else {
            let fs = if p.fs == "unknown" { "unknown file system" } else { &p.fs };
            v.push(format!("partition {} ({fs}): {} could not be read; which files this damages is not known", p.partition, fmt_bytes(p.lost)));
            continue;
        };
        ntfs = true;
        let before = v.len();
        let mut names = |kind: Kind, what: &str, more: u64| {
            let all: Vec<&Hit> = r.hits.iter().filter(|h| h.kind == kind).collect();
            if all.is_empty() {
                if more > 0 {
                    v.push(format!("partition {}: {more} more damaged files or folders are not listed here", p.partition));
                }
                return false;
            }
            let shown: Vec<String> = all.iter().take(max).map(|h| if kind == Kind::Gone { h.path.clone() } else { format!("{} ({} lost)", h.path, fmt_bytes(h.lost)) }).collect();
            let rest = (all.len() - shown.len()) as u64 + more;
            v.push(format!(
                "partition {}: {what}: {}{}",
                p.partition,
                shown.join("; "),
                if rest > 0 { format!("; and {rest} more") } else { String::new() }
            ));
            true
        };
        names(Kind::Table, "tables of the file system are damaged", 0);
        windows |= names(Kind::Windows, "Windows files are damaged", 0);
        names(Kind::File, "files are damaged", p.more);
        names(Kind::Gone, "files or folders are lost completely (their entry in the file table cannot be read)", 0);
        names(Kind::Folder, "folders whose list of files is damaged", 0);
        if r.lost_records > 0 {
            v.push(format!("partition {}: up to {} more files or folders are lost together with their names", p.partition, r.lost_records));
        }
        if r.elsewhere > 0 {
            v.push(format!("partition {}: {} of the unreadable data belongs to no file that is known", p.partition, fmt_bytes(r.elsewhere)));
        } else if v.len() == before {
            v.push(format!("partition {}: no file is damaged", p.partition));
        }
    }
    if ntfs {
        v.push(format!(
            "On the restored copy (not on the old disk), run \"chkdsk X: /f\" for each of these partitions{}",
            if windows { ", then \"sfc /scannow\" in Windows" } else { "" }
        ));
    }
    v
}

const KINDS: [(Kind, &str); 5] = [(Kind::Table, "table"), (Kind::Windows, "windows"), (Kind::File, "file"), (Kind::Folder, "folder"), (Kind::Gone, "gone")];

/// `,"unreadable":[[offset,length],...],"damage":[...]` for an image's metadata.
pub fn to_json(lost: &[(u64, u64)], d: &[PartDamage]) -> String {
    let ranges: Vec<String> = lost.iter().map(|(o, l)| format!("[{o},{l}]")).collect();
    let parts: Vec<String> = d
        .iter()
        .map(|p| {
            let mut s = format!("{{\"partition\":{},\"fs\":{},\"lost\":{}", p.partition, jstr(&p.fs), p.lost);
            if let Some(r) = &p.report {
                let files: Vec<String> = r
                    .hits
                    .iter()
                    .take(META_NAMES)
                    .map(|h| format!("[{},{},{}]", jstr(KINDS.iter().find(|k| k.0 == h.kind).unwrap().1), jstr(&h.path), h.lost))
                    .collect();
                s += &format!(
                    ",\"lost_records\":{},\"elsewhere\":{},\"more\":{},\"files\":[{}]",
                    r.lost_records,
                    r.elsewhere,
                    r.hits.len().saturating_sub(META_NAMES),
                    files.join(",")
                );
            }
            s + "}"
        })
        .collect();
    format!(",\"unreadable\":[{}],\"damage\":[{}]", ranges.join(","), parts.join(","))
}

/// `,"repaired":[...]` for an image's metadata: tables taken from their spare copies.
pub fn mended_json(d: &Damage) -> String {
    let m: Vec<String> = d.mended().iter().map(|w| jstr(w)).collect();
    if m.is_empty() { String::new() } else { format!(",\"repaired\":[{}]", m.join(",")) }
}

pub fn mended_from(meta: &Value) -> Option<String> {
    let l: Vec<&str> = meta.get("repaired")?.arr().iter().filter_map(|v| v.str()).collect();
    (!l.is_empty()).then(|| l.join(", "))
}

pub fn from_meta(meta: &Value) -> Vec<PartDamage> {
    let list = meta.get("damage").map(|d| d.arr()).unwrap_or(&[]);
    list.iter()
        .filter_map(|p| {
            let n = |k: &str| p.get(k).and_then(|v| v.u64()).unwrap_or(0);
            let report = p.get("files").map(|f| Report {
                lost_records: n("lost_records"),
                elsewhere: n("elsewhere"),
                hits: f
                    .arr()
                    .iter()
                    .filter_map(|h| {
                        let h = h.arr();
                        let kind = KINDS.iter().find(|k| Some(k.1) == h.first().and_then(|v| v.str()))?.0;
                        Some(Hit { kind, path: h.get(1)?.str()?.to_string(), lost: h.get(2)?.u64()? })
                    })
                    .collect(),
            });
            Some(PartDamage { partition: p.get("partition")?.u64()? as u32, fs: p.get("fs")?.str()?.to_string(), lost: n("lost"), report, more: n("more") })
        })
        .collect()
}

/// Ends the watching when the job is over, also after a panic.
struct Over<'a>(&'a AtomicBool);
impl Drop for Over<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Runs `job`, which reads a disk with `d`, and meanwhile tells the user about trouble with it.
/// Returns the job's result and what was said (for the log).
pub fn watched<R>(d: &Arc<Damage>, ui: &dyn JobUi, job: impl FnOnce() -> R) -> (R, Vec<String>) {
    let over = AtomicBool::new(false);
    std::thread::scope(|sc| {
        let watcher = sc.spawn(|| {
            let mut said = Vec::new();
            let mut say = |t: String| {
                ui.message(&t);
                said.push(t);
            };
            let (mut phase, mut warned) = (Phase::Healthy, false);
            let mut shown = Instant::now();
            let mut showing = false;
            loop {
                let last = over.load(Ordering::Relaxed);
                let mut st = d.status();
                if last {
                    st.phase = Phase::Done;
                }
                if st.errors > 0 && !warned {
                    warned = true;
                    say(if st.in_place {
                        "WARNING: the disk has unreadable areas and may be failing. A Macrium image is written in disk order, so they are tried as they come; an Image Rescue backup (.cimg) saves the healthy areas first".into()
                    } else {
                        "WARNING: the disk has unreadable areas and may be failing. Everything that reads well is saved first; the damaged areas come last".into()
                    });
                }
                if st.phase != phase {
                    if st.phase == Phase::Gone {
                        say("WARNING: the disk does not answer any more. Connect it again (if it is BitLocker-encrypted, unlock it too): the job then goes on by itself".into());
                    } else if phase == Phase::Gone {
                        // After waiting: it is back, or the job ends without it.
                        say(if st.phase == Phase::Done { "finishing without the disk".into() } else { "the disk is back; going on".into() });
                    }
                    if st.phase == Phase::Damaged && !st.in_place {
                        say(format!(
                            "{:.2}% is saved. Now the damaged areas ({}) are tried, {}",
                            percent(st.saved, st.total),
                            fmt_bytes(st.total.saturating_sub(st.saved)),
                            st.left.map_or("without a time limit".into(), |l| format!("for at most {}", fmt_dur(l.as_secs_f64())))
                        ));
                    }
                    phase = st.phase;
                }
                let trouble = warned || phase == Phase::Gone || st.waiting > Duration::from_secs(10);
                // Once more when it is over, so that the usual progress comes back.
                if (trouble && shown.elapsed() >= Duration::from_millis(500)) || (showing && (last || !trouble)) {
                    shown = Instant::now();
                    showing = trouble && !last;
                    ui.damage(&st, d);
                }
                if last {
                    return said;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        let r = {
            let _over = Over(&over);
            job()
        };
        (r, watcher.join().unwrap_or_default())
    })
}

/// What the copy got from spare copies because the original could not be read.
pub fn mended_line(d: &Damage) -> Option<String> {
    let m = d.mended();
    (!m.is_empty()).then(|| format!("Unreadable on the disk, but repaired in the copy from a spare: {}. The disk may be failing: stop using it", m.join(", ")))
}

pub fn percent(saved: u64, total: u64) -> f64 {
    // Never rounded up to 100.
    (saved as f64 * 10000.0 / total.max(1) as f64).floor() / 100.0
}

/// One line for the progress display while a damaged disk is read.
pub fn status_text(st: &imgcore::DamageStatus) -> String {
    let wait = if st.waiting > Duration::from_secs(10) { format!("\nThe disk has not answered for {}", fmt_dur(st.waiting.as_secs_f64())) } else { String::new() };
    match st.phase {
        Phase::Gone => format!(
            "The disk does not answer. Connect it again; the job then goes on by itself.{}",
            if st.healthy_saved { "\nEverything that reads well is saved already." } else { "" }
        ),
        Phase::Healthy => format!("Reading the disk...{wait}"),
        Phase::Done => "Everything readable is saved. Finding out which files are damaged...".into(),
        _ if st.in_place => format!("Reading a disk with damaged areas: {} failed reads so far{wait}", st.errors),
        Phase::Good => format!(
            "Saving the healthy areas first: {:.2}%   {} of {}\n{} failed reads so far{wait}",
            percent(st.saved, st.total),
            fmt_bytes(st.saved),
            fmt_bytes(st.total),
            st.errors
        ),
        Phase::Damaged => format!(
            "Trying the damaged areas: {} left, {:.2}% is saved\n{}{wait}",
            fmt_bytes(st.total.saturating_sub(st.saved)),
            percent(st.saved, st.total),
            st.left.map_or("No time limit".into(), |l| format!("At most {} more", fmt_dur(l.as_secs_f64())))
        ),
    }
}

// ---------------------------------------------------------------- the disk's own report

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Health {
    /// The disk (or its USB adapter) reports nothing. Never shown as "healthy".
    Unknown,
    NoProblem,
    Problems(Vec<String>),
}

impl Health {
    pub fn text(&self) -> String {
        match self {
            Health::Unknown => "not reported by the disk or its adapter".into(),
            Health::NoProblem => "the disk reports no problem".into(),
            Health::Problems(p) => format!("PROBLEMS reported: {}", p.join("; ")),
        }
    }
}

/// Asks the disk about its condition (only reads). A disk that takes long is not waited for.
pub fn health(disk: &DiskInfo) -> Health {
    let (tx, rx) = std::sync::mpsc::channel();
    let d = disk.clone();
    std::thread::spawn(move || tx.send(ask_health(&d)));
    rx.recv_timeout(Duration::from_secs(4)).unwrap_or(Health::Unknown)
}

/// The numbers behind `health`, for the session log.
pub(crate) fn raw_health(disk: &DiskInfo) -> String {
    let (tx, rx) = std::sync::mpsc::channel();
    let d = disk.clone();
    std::thread::spawn(move || tx.send(raw_numbers(&d).unwrap_or_else(|e| format!("not reported ({e})"))));
    rx.recv_timeout(Duration::from_secs(4)).unwrap_or_else(|_| "no answer within 4 s".into())
}

fn raw_numbers(disk: &DiskInfo) -> io::Result<String> {
    if disk.bus_type == crate::target::BUS_FILE_BACKED_VIRTUAL {
        return Ok("virtual".into());
    }
    let h = open(&crate::disk::disk_path(disk.number), GENERIC_READ, 0)?;
    if disk.bus_type == 17 {
        let l = nvme_log(&h)?;
        let n = |at: usize| u128::from_le_bytes(l[at..at + 16].try_into().unwrap());
        // Units of 1000 x 512 bytes.
        let gb = |at| n(at) * 512 / 1_000_000;
        return Ok(format!(
            "critical={:#04x} temp={}C spare={}% used={}% read={}GB written={}GB cycles={} hours={} unsafe_off={} media_errors={} log_entries={}",
            l[0],
            u16::from_le_bytes([l[1], l[2]]) as i32 - 273,
            l[3],
            l[5],
            gb(32),
            gb(48),
            n(112),
            n(128),
            n(144),
            n(160),
            n(176)
        ));
    }
    let mut b = vec![0u8; 516];
    ioctl(&h, IOCTL_STORAGE_PREDICT_FAILURE, &[], &mut b)?;
    let mut s = format!("predict_failure={}", (b[..4] != [0; 4]) as u8);
    for a in b[6..366].chunks(12).filter(|a| [5, 9, 187, 188, 190, 194, 196, 197, 198, 199].contains(&a[0])) {
        s.push_str(&format!(" a{}={}/{}", a[0], a[3], u32::from_le_bytes(a[5..9].try_into().unwrap())));
    }
    Ok(s)
}

const IOCTL_STORAGE_PREDICT_FAILURE: u32 = 0x002D_1100;

fn ask_health(disk: &DiskInfo) -> Health {
    let Ok(h) = open(&crate::disk::disk_path(disk.number), GENERIC_READ, 0) else { return Health::Unknown };
    match disk.bus_type {
        17 => nvme_log(&h).map_or(Health::Unknown, |l| nvme_health(&l)),
        crate::target::BUS_FILE_BACKED_VIRTUAL => Health::Unknown,
        _ => {
            let mut b = vec![0u8; 516];
            match ioctl(&h, IOCTL_STORAGE_PREDICT_FAILURE, &[], &mut b) {
                Ok(n) if n >= 4 => ata_health(&b),
                _ => Health::Unknown,
            }
        }
    }
}

/// NVMe log page 2 (SMART / health), 512 bytes.
fn nvme_log(h: &Handle) -> io::Result<Vec<u8>> {
    const HEAD: usize = 8; // property id + query type, or version + size
    const PROTOCOL: usize = 40;
    let mut b = vec![0u8; HEAD + PROTOCOL + 512];
    // StorageDeviceProtocolSpecificProperty, standard query; NVMe, log page, page 2, from 0.
    for (i, v) in [50u32, 0, 3, 2, 2, 0, PROTOCOL as u32, 512].into_iter().enumerate() {
        b[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes());
    }
    let input = b.clone();
    let n = ioctl(h, IOCTL_STORAGE_QUERY_PROPERTY, &input, &mut b)?;
    let at = HEAD + u32::from_le_bytes(b[24..28].try_into().unwrap()) as usize;
    b.get(at..at + 512).filter(|_| n >= at + 512).map(|l| l.to_vec()).ok_or_else(|| io::ErrorKind::InvalidData.into())
}

fn nvme_health(l: &[u8]) -> Health {
    // An all-zero answer is not a report (a temperature is always there).
    if l[1] == 0 && l[2] == 0 {
        return Health::Unknown;
    }
    let mut p = Vec::new();
    for (bit, text) in [(0, "its spare area is used up"), (2, "it is no longer reliable"), (3, "it only allows reading now"), (4, "its cache protection failed")] {
        if l[0] & 1 << bit != 0 {
            p.push(text.to_string());
        }
    }
    let errors = u128::from_le_bytes(l[160..176].try_into().unwrap());
    if errors > 0 {
        p.push(format!("{errors} times data could not be read or written correctly"));
    }
    if l[5] >= 100 {
        p.push(format!("{} % of its planned life is used", l[5]));
    }
    if p.is_empty() { Health::NoProblem } else { Health::Problems(p) }
}

/// `STORAGE_PREDICT_FAILURE`: a flag, then the SMART data sector of ATA disks.
fn ata_health(b: &[u8]) -> Health {
    let mut p = Vec::new();
    if b[..4] != [0; 4] {
        p.push("it expects to fail soon".to_string());
    }
    let smart = &b[4..];
    // Its bytes add up to 0; other devices put anything here.
    let real = smart.len() >= 512 && smart.iter().any(|&x| x != 0) && smart[..512].iter().fold(0u8, |a, &x| a.wrapping_add(x)) == 0;
    if real {
        for a in smart[2..362].chunks(12) {
            let raw = u32::from_le_bytes(a[5..9].try_into().unwrap());
            // Seagate counts reads in the upper bytes of some values; these four are plain counts.
            let what = match a[0] {
                5 => "bad sectors replaced",
                187 => "read errors that could not be corrected",
                197 => "sectors that may be unreadable",
                198 => "unreadable sectors",
                _ => continue,
            };
            if raw > 0 {
                p.push(format!("{raw} {what}"));
            }
        }
    }
    match (p.is_empty(), real) {
        (false, _) => Health::Problems(p),
        (true, true) => Health::NoProblem,
        (true, false) => Health::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_reports() {
        let mut l = vec![0u8; 512];
        assert_eq!(nvme_health(&l), Health::Unknown);
        l[1] = 0x35;
        l[2] = 1;
        assert_eq!(nvme_health(&l), Health::NoProblem);
        l[0] = 4;
        l[160] = 7;
        assert!(nvme_health(&l).text().contains("no longer reliable; 7 times"));

        let mut b = vec![0u8; 516];
        assert_eq!(ata_health(&b), Health::Unknown);
        b[4 + 2] = 197;
        b[4 + 2 + 5] = 8;
        assert_eq!(ata_health(&b), Health::Unknown, "a wrong checksum is not a report");
        let sum = b[4..515].iter().fold(0u8, |a, &x| a.wrapping_add(x));
        b[515] = 0u8.wrapping_sub(sum);
        assert_eq!(ata_health(&b), Health::Problems(vec!["8 sectors that may be unreadable".into()]));
        b[0] = 1;
        assert!(ata_health(&b).text().contains("fail soon"));
    }

    #[test]
    fn files_whose_names_were_not_kept_are_counted() {
        let hits = vec![Hit { kind: Kind::Windows, path: "Windows\\a.dll".into(), lost: 4096 }];
        let d = [PartDamage { partition: 3, fs: "NTFS".into(), lost: 4096, report: Some(Report { hits, lost_records: 0, elsewhere: 0 }), more: 5 }];
        let l = lines(&d, 5).join("\n");
        assert!(l.contains("Windows\\a.dll") && l.contains("5 more damaged"), "{l}");
    }

    #[test]
    fn damage_survives_the_metadata() {
        let hit = |kind, path: &str| Hit { kind, path: path.into(), lost: 4096 };
        let d = vec![
            PartDamage { partition: 0, fs: String::new(), lost: 512, report: None, more: 0 },
            PartDamage { partition: 1, fs: "FAT32".into(), lost: 4096, report: None, more: 0 },
            PartDamage {
                partition: 3,
                fs: "NTFS".into(),
                lost: 16384,
                report: Some(Report { hits: vec![hit(Kind::Windows, "Windows\\a.dll"), hit(Kind::File, "Users\\\"é\"\\b.txt")], lost_records: 4, elsewhere: 4096 }),
                more: 0,
            },
        ];
        let j = format!("{{\"schema\":1{}}}", to_json(&[(5, 6), (70, 8)], &d));
        let v = Value::parse(&j).unwrap();
        assert_eq!(from_meta(&v), d);
        let t = lines(&d, 1).join("\n");
        for part in ["partition table area", "partition 1 (FAT32)", "Windows files are damaged: Windows\\a.dll (4.00 KiB lost)", "b.txt", "up to 4 more files", "sfc /scannow"] {
            assert!(t.contains(part), "{part} in {t}");
        }
        assert_eq!(from_meta(&Value::parse("{}").unwrap()), vec![]);
    }

    #[test]
    fn never_rounded_up_to_everything() {
        assert_eq!(format!("{:.2}", percent(999_999, 1_000_000)), "99.99");
        assert_eq!(percent(5, 5), 100.0);
    }
}
