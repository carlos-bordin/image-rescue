//! Image Rescue GUI: disk list, backup, verify, restore (with confirmation), test virtual disks.
//! All disk work goes through `wincore::jobs` (same safety sequence as the CLI).
#![windows_subsystem = "windows"]

mod dialogs;
mod w;

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use w::*;
use wincore::disk::DiskInfo;
use wincore::jobs::{fmt_bytes, fmt_dur, JobUi, Stage};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::{COLOR_BTNFACE, HBRUSH, HFONT};
use windows_sys::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED};
use windows_sys::Win32::UI::Controls::{NMHDR, InitCommonControlsEx, ICC_LISTVIEW_CLASSES, ICC_PROGRESS_CLASS, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX, PBM_SETPOS};
use windows_sys::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub const APP_TITLE: &str = "Image Rescue";

const ID_LIST: i32 = 100;
const ID_REFRESH: i32 = 101;
const ID_BACKUP: i32 = 102;
const ID_VERIFY: i32 = 103;
const ID_RESTORE: i32 = 104;
const ID_NEWVHD: i32 = 105;
const ID_DETACH: i32 = 106;
const ID_CANCEL: i32 = 107;
const ID_PRESET: i32 = 108;
/// "Create rescue ISO..." on Windows, "Command prompt" in WinPE.
const ID_TOOL: i32 = 109;
const ID_APPLY: i32 = 110;
const ID_IMPORT: i32 = 111;
const ID_BROWSE: i32 = 112;
const ID_CLONE: i32 = 113;
const ID_REPAIR: i32 = 114;
const ID_USB: i32 = 115;
const ID_HW: i32 = 116;
const ID_NET: i32 = 117;
const ID_SAVEDRV: i32 = 118;

const WM_JOB_PROGRESS: u32 = WM_APP + 1;
const WM_JOB_MESSAGE: u32 = WM_APP + 2;
const WM_JOB_DONE: u32 = WM_APP + 3;

#[derive(Clone, Copy, PartialEq, Eq)]
enum JobKind {
    Backup,
    Verify,
    Restore,
    Rescue,
    Drivers,
    Apply,
    Import,
    Browse,
    Clone,
    Repair,
    Usb,
    SaveDrivers,
}

struct DiskRow {
    info: DiskInfo,
    status: String,
    restorable: bool,
}

struct Ctl {
    title: HWND,
    list: HWND,
    refresh: HWND,
    backup: HWND,
    clone: HWND,
    repair: HWND,
    hw: HWND,
    usb: HWND,
    net: HWND,
    savedrv: HWND,
    verify: HWND,
    restore: HWND,
    apply: HWND,
    import: HWND,
    browse: HWND,
    newvhd: HWND,
    detach: HWND,
    tool: HWND,
    preset_label: HWND,
    preset: HWND,
    bar: HWND,
    cancel: HWND,
    status: HWND,
    log: HWND,
}

struct Running {
    kind: JobKind,
    cancel: Arc<AtomicBool>,
    stage: Option<Stage>,
    stage_start: Instant,
    close_after: bool,
}

struct App {
    hwnd: HWND,
    c: Ctl,
    disks: Vec<DiskRow>,
    job: Option<Running>,
    scale: f32,
    font: HFONT,
    mono: HFONT,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Runs `f` on the app state if it is not already borrowed (re-entrancy from modal loops).
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| a.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

pub fn log_line(text: &str) {
    with_app(|a| append_line(a.c.log, text));
}

// ---------------------------------------------------------------- job bridge

/// JobUi implementation that posts to the main window (called on the worker thread).
struct GuiUi {
    hwnd: isize,
    cancel: Arc<AtomicBool>,
    last: Mutex<(Option<Stage>, Instant)>,
}

impl JobUi for GuiUi {
    fn progress(&self, stage: Stage, done: u64, total: u64) {
        {
            let mut l = self.last.lock().unwrap();
            if l.0 == Some(stage) && l.1.elapsed().as_millis() < 150 && done != total {
                return;
            }
            *l = (Some(stage), Instant::now());
        }
        let b = Box::new((stage, done, total));
        unsafe { PostMessageW(self.hwnd as HWND, WM_JOB_PROGRESS, 0, Box::into_raw(b) as isize) };
    }
    fn message(&self, text: &str) {
        let b = Box::new(text.to_string());
        unsafe { PostMessageW(self.hwnd as HWND, WM_JOB_MESSAGE, 0, Box::into_raw(b) as isize) };
    }
    fn cancel_flag(&self) -> Arc<AtomicBool> {
        self.cancel.clone()
    }
}

type JobFn = Box<dyn FnOnce(&GuiUi) -> Result<String, String> + Send>;

fn start_job(kind: JobKind, what: &str, f: JobFn) {
    let Some((hwnd, cancel)) = with_app(|a| {
        if a.job.is_some() {
            return None;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        // Waiting for a lost network folder stops on Cancel too.
        imgcore::retry::set_cancel(cancel.clone());
        a.job = Some(Running { kind, cancel: cancel.clone(), stage: None, stage_start: Instant::now(), close_after: false });
        append_line(a.c.log, "");
        append_line(a.c.log, &format!("=== {what}"));
        set_text(a.c.status, what);
        send(a.c.bar, PBM_SETPOS, 0, 0);
        Some((a.hwnd as isize, cancel))
    })
    .flatten() else {
        return;
    };
    update_buttons();
    std::thread::spawn(move || {
        unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) };
        let ui = GuiUi { hwnd, cancel, last: Mutex::new((None, Instant::now())) };
        let r = f(&ui);
        unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
        let b = Box::new((kind, r));
        unsafe { PostMessageW(hwnd as HWND, WM_JOB_DONE, 0, Box::into_raw(b) as isize) };
    });
}

fn on_progress(stage: Stage, done: u64, total: u64) {
    with_app(|a| {
        let Some(j) = &mut a.job else { return };
        if j.stage != Some(stage) {
            j.stage = Some(stage);
            j.stage_start = Instant::now();
        }
        let pos = if total > 0 { (done as u128 * 1000 / total as u128) as usize } else { 0 };
        send(a.c.bar, PBM_SETPOS, pos, 0);
        let el = j.stage_start.elapsed().as_secs_f64().max(0.001);
        let text = match stage {
            Stage::Plan => "Planning (taking a VSS snapshot, reading the NTFS bitmaps)...".to_string(),
            Stage::Grow => "Extending the partition...".to_string(),
            Stage::Apply => format!("Applying the Windows image: {:.1}%   elapsed {}", done as f64 / 10.0, fmt_dur(j.stage_start.elapsed().as_secs_f64())),
            Stage::Rescue => format!("Building the rescue ISO: step {} of {}...", (done + 1).min(total), total),
            _ => {
                let rate = done as f64 / el;
                let eta = if done > 0 && total > done { fmt_dur((total - done) as f64 / rate) } else { "calculating...".into() };
                format!(
                    "{}: {:.1}%   {} of {}   {}/s   elapsed {}   remaining {}",
                    match stage {
                        Stage::Backup => "Backing up",
                        Stage::Verify => "Verifying",
                        _ => "Restoring",
                    },
                    done as f64 * 100.0 / total.max(1) as f64,
                    fmt_bytes(done),
                    fmt_bytes(total),
                    fmt_bytes(rate as u64),
                    fmt_dur(el),
                    eta
                )
            }
        };
        set_text(a.c.status, &text);
    });
}

fn on_done(kind: JobKind, r: Result<String, String>) {
    let offer = HW_OFFER.lock().unwrap().take();
    let (hwnd, close) = with_app(|a| {
        let close = a.job.as_ref().map(|j| j.close_after).unwrap_or(false);
        a.job = None;
        send(a.c.bar, PBM_SETPOS, if r.is_ok() { 1000 } else { 0 }, 0);
        match &r {
            Ok(s) => {
                append_line(a.c.log, &format!("DONE: {s}"));
                set_text(a.c.status, &format!("Done: {}", s.lines().next().unwrap_or("")));
            }
            Err(e) => {
                append_line(a.c.log, &format!("FAILED: {e}"));
                set_text(a.c.status, &format!("Failed: {}", e.lines().next().unwrap_or("")));
            }
        }
        (a.hwnd, close)
    })
    .unwrap_or((null_hwnd(), false));
    update_buttons();
    if close {
        unsafe { DestroyWindow(hwnd) };
        return;
    }
    if matches!(kind, JobKind::Restore | JobKind::Drivers | JobKind::Apply | JobKind::Clone | JobKind::Repair | JobKind::Usb) {
        refresh_disks();
    }
    if kind == JobKind::Drivers {
        return; // the log has the details
    }
    match (r, offer) {
        (Ok(s), Some(n)) if matches!(kind, JobKind::Restore | JobKind::Clone) => {
            let q = format!(
                "{s}\n\nOpen \"New hardware\" for disk {n} now? It makes that Windows start on this PC's storage controllers \
                 and adds the drivers from the rescue stick's drivers folder (including those saved from the disk before it was overwritten)."
            );
            if confirm(hwnd, &q) {
                open_hw(hwnd, n);
            }
        }
        (Ok(s), _) => info(hwnd, &s),
        (Err(e), _) => error(hwnd, &e),
    }
}

/// Restore / clone ended with boot warnings for disk n: offer "New hardware" (set on the worker thread).
static HW_OFFER: Mutex<Option<u32>> = Mutex::new(None);

fn act_savedrv(hwnd: HWND) {
    let disk = if wincore::pe::is_winpe() {
        let Some(d) = selected_disk() else { return };
        Some(d.number)
    } else {
        None
    };
    let Some(stick) = wincore::savedrivers::stick_roots().into_iter().next() else {
        error(hwnd, &format!("No rescue stick found (a drive with {} in its root). Plug in the rescue stick, then try again.", wincore::pe::MEDIA_MARKER));
        return;
    };
    let msg = match disk {
        Some(n) => format!(
            "Save the drivers that the Windows on disk {n} has for this PC's storage and network controllers to the rescue stick ({}drivers\\saved)?\n\n\
             Disk {n} is only read. The rescue environment loads these drivers when it starts, and \"New hardware\" adds them to a restored Windows.",
            stick.display()
        ),
        None => format!(
            "Save this PC's storage and network drivers to the rescue stick ({}drivers\\saved\\{})?\n\n\
             Windows' own drivers are not copied (the rescue environment has them). With these on the stick the rescue environment sees this PC's \
             disks and network, and \"New hardware\" can add them to a restored Windows.",
            stick.display(),
            std::env::var("COMPUTERNAME").unwrap_or_default()
        ),
    };
    if !confirm(hwnd, &msg) {
        return;
    }
    start_job(
        JobKind::SaveDrivers,
        "Save drivers to the rescue stick",
        Box::new(move |ui| {
            let reports = match disk {
                Some(n) => wincore::savedrivers::save_from_disk(n, None)?,
                None => vec![wincore::savedrivers::save_this_pc(None)?],
            };
            let lines: Vec<String> = reports.iter().flat_map(|r| r.lines()).collect();
            for l in &lines {
                ui.message(l);
            }
            Ok(lines.join("\n"))
        }),
    );
}

// ---------------------------------------------------------------- disks

/// Status text and whether the disk may be offered as a restore target. Physical disks only
/// in the rescue environment (WinPE); on a running Windows only virtual disks.
fn disk_status(d: &DiskInfo, protected: &std::collections::BTreeMap<u32, Vec<String>>) -> (String, bool) {
    if let Some(why) = protected.get(&d.number) {
        return (format!("Protected: holds the {}", why.join(", ")), false);
    }
    if d.bus_type == wincore::target::BUS_FILE_BACKED_VIRTUAL {
        ("Virtual disk (VHD/VHDX): can be a restore target".into(), true)
    } else if wincore::pe::is_winpe() {
        ("Can be a restore target (everything on it would be overwritten)".into(), true)
    } else {
        ("Physical disk: backup only here (restore it from the rescue USB)".into(), false)
    }
}

fn refresh_disks() {
    let exe = std::env::current_exe().unwrap_or_default();
    let (prot, _) = wincore::target::protected_disks(&exe);
    let rows: Vec<DiskRow> = wincore::disk::list_disks()
        .into_iter()
        .map(|info| {
            let (status, restorable) = disk_status(&info, &prot);
            DiskRow { info, status, restorable }
        })
        .collect();
    with_app(|a| {
        lv_clear(a.c.list);
        for r in &rows {
            let d = &r.info;
            let parts: Vec<String> = d.partitions.iter().map(|p| fmt_bytes(p.len)).collect();
            lv_add(
                a.c.list,
                &[
                    format!("{}", d.number),
                    format!("{} {}", d.vendor, d.model).trim().to_string(),
                    d.bus_name().to_string(),
                    fmt_bytes(d.size),
                    if d.partitions.is_empty() { format!("empty, {} B sectors", d.sector_size) } else { format!("{:?}, {} B sectors", d.style, d.sector_size) },
                    if parts.is_empty() { "none".into() } else { format!("{}: {}", parts.len(), parts.join(", ")) },
                    r.status.clone(),
                ],
            );
        }
        a.disks = rows;
    });
    update_buttons();
}

fn selected_disk() -> Option<DiskInfo> {
    with_app(|a| lv_selected(a.c.list).and_then(|i| a.disks.get(i)).map(|r| r.info.clone())).flatten()
}

fn update_buttons() {
    with_app(|a| {
        let busy = a.job.is_some();
        let sel = lv_selected(a.c.list).and_then(|i| a.disks.get(i));
        let virt = sel.map(|r| r.restorable).unwrap_or(false);
        enable(a.c.refresh, !busy);
        enable(a.c.backup, !busy && sel.is_some());
        enable(a.c.clone, !busy && sel.is_some());
        enable(a.c.verify, !busy);
        enable(a.c.restore, !busy && virt);
        enable(a.c.apply, !busy && virt);
        enable(a.c.repair, !busy && virt);
        enable(a.c.hw, !busy && virt);
        enable(a.c.import, !busy);
        enable(a.c.browse, !busy);
        enable(a.c.newvhd, !busy);
        enable(a.c.detach, !busy);
        enable(a.c.tool, !busy);
        enable(a.c.usb, !busy);
        enable(a.c.net, !busy);
        // Rescue environment: from the Windows on the chosen disk; otherwise this PC.
        enable(a.c.savedrv, !busy && (!wincore::pe::is_winpe() || sel.is_some()));
        enable(a.c.preset, !busy);
        enable(a.c.cancel, busy);
    });
}

// ---------------------------------------------------------------- actions

const IMG_FILTER: &[(&str, &str)] = &[("Disk images (*.cimg)", "*.cimg"), ("All files", "*.*")];
const BACKUP_FILTER: &[(&str, &str)] =
    &[("Disk images (*.cimg)", "*.cimg"), ("Macrium Reflect images (*.mrimg)", "*.mrimg"), ("All files", "*.*")];
fn act_backup(hwnd: HWND) {
    let Some(d) = selected_disk() else { return };
    // Locked BitLocker partitions: ask for the recovery key first (rescue environment, or a
    // drive Windows did not unlock).
    if !dialogs::unlock_bitlocker(hwnd, d.number) {
        log_line("backup cancelled: a BitLocker partition is still locked");
        return;
    }
    let preset = with_app(|a| combo_sel(a.c.preset)).unwrap_or(2);
    let presets = [wincore::jobs::Preset::Fast, wincore::jobs::Preset::Balanced, wincore::jobs::Preset::Max, wincore::jobs::Preset::Ultra];
    let names = ["Fast", "Balanced", "Maximum", "Ultra"];
    let suggested = format!("disk{}-{}.cimg", d.number, date_stamp());
    let Some((mut out, kind)) = file_dialog_ex(hwnd, true, "Save the disk image as (.cimg, or .mrimg for Macrium Reflect)", BACKUP_FILTER, "cimg", &suggested)
    else {
        return;
    };
    // Type "Macrium Reflect images" chosen: the prefilled name still ends in .cimg.
    if kind == 2 && !wincore::jobs::is_mrimg(&out) {
        out.set_extension("mrimg");
        if out.exists() && !confirm(hwnd, &format!("{} already exists. Replace it?", out.display())) {
            return;
        }
    }
    let mr = wincore::jobs::is_mrimg(&out);
    // Macrium has two levels: the Fast preset maps to Medium, the others to High.
    let mr_compression: u8 = if preset == 0 { 1 } else { 2 };
    let pe = wincore::pe::is_winpe();
    let check = wincore::jobs::check_backup_for(d.number, &out, mr_compression);
    if !check.refusals.is_empty() {
        error(hwnd, &format!("The image cannot be saved there:\n\n{}", check.refusals.join("\n\n")));
        return;
    }
    let mut msg = format!(
        "Back up disk {} ({} {}, {}) to\n{}\n\nFormat: {}. Compression: {}. The disk is only read{}. \
         The image is verified afterwards.\n\nIn use on the disk: {}. Free at the destination: {}.",
        d.number, d.vendor, d.model, fmt_bytes(d.size), out.display(),
        if mr { "Macrium Reflect image (.mrimg)" } else { "Image Rescue image (.cimg)" },
        if mr { (if mr_compression == 1 { "Medium" } else { "High" }).to_string() } else { names[preset.min(3)].to_string() },
        if pe { "" } else { " (a VSS snapshot is used for NTFS volumes)" },
        fmt_bytes(check.used),
        check.free.map(fmt_bytes).unwrap_or_else(|| "unknown".into())
    );
    for w in &check.warnings {
        msg.push_str(&format!("\n\nWARNING: {w}"));
    }
    if !confirm(hwnd, &msg) {
        return;
    }
    let p = presets[preset.min(3)];
    let n = d.number;
    start_job(
        JobKind::Backup,
        &format!("Back up disk {n} to {}", out.display()),
        Box::new(move |ui| {
            let r = wincore::jobs::backup(n, &out, &wincore::jobs::BackupOptions { preset: p, snapshot: !pe, verify: true, mr_compression }, ui)?;
            let mut s = format!(
                "Backup finished and verified: {} of data stored in {} ({:.2}x) in {}.\n{}",
                fmt_bytes(r.data_bytes),
                fmt_bytes(r.file_bytes),
                r.data_bytes as f64 / r.file_bytes.max(1) as f64,
                fmt_dur(r.seconds),
                out.display()
            );
            // Warnings that change what the image is (e.g. BitLocker stored decrypted) belong in the result box.
            for w in r.plan_lines.iter().filter(|l| l.contains("BitLocker") && l.starts_with("warning:")) {
                s.push_str("\n\n");
                s.push_str(w.trim_start_matches("warning: "));
            }
            Ok(s)
        }),
    );
}

fn act_usb(hwnd: HWND) {
    // Only USB sticks/drives and memory cards (and test virtual disks) are offered.
    let targets: Vec<(u32, String)> = with_app(|a| {
        a.disks
            .iter()
            .filter(|r| [7, 12, 13, wincore::target::BUS_FILE_BACKED_VIRTUAL].contains(&r.info.bus_type))
            .map(|r| {
                let d = &r.info;
                (d.number, format!("Disk {} - {} {} [{}], {}", d.number, d.vendor, d.model, d.bus_name(), fmt_bytes(d.size)))
            })
            .collect()
    })
    .unwrap_or_default();
    if targets.is_empty() {
        info(hwnd, "No USB stick found. Plug one in and click Refresh.");
        return;
    }
    let iso = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join("ImageRescue-rescue.iso"))).filter(|p| p.is_file());
    let Some(prep) = dialogs::rescue_usb(hwnd, iso, targets) else {
        log_line("rescue USB cancelled; nothing was written");
        return;
    };
    let n = prep.check.disk.number;
    start_job(JobKind::Usb, &format!("Create rescue USB on disk {n}"), Box::new(move |ui| wincore::usb::write_usb(&prep, ui)));
}

fn act_repair(_hwnd: HWND) {
    let Some(d) = selected_disk() else { return };
    let Some(prep) = dialogs::repair_boot(_hwnd, d.number) else {
        log_line("boot repair cancelled; nothing was written");
        return;
    };
    let n = d.number;
    start_job(JobKind::Repair, &format!("Repair boot files on disk {n}"), Box::new(move |ui| wincore::wim::repair_boot(&prep, ui)));
}

fn act_hw(hwnd: HWND) {
    let Some(d) = selected_disk() else { return };
    open_hw(hwnd, d.number);
}

/// "New hardware" for disk `n`.
fn open_hw(hwnd: HWND, n: u32) {
    let Some(prep) = dialogs::new_hardware(hwnd, n) else {
        log_line("prepare for new hardware cancelled; nothing was written");
        return;
    };
    start_job(JobKind::Repair, &format!("Prepare Windows on disk {n} for this PC"), Box::new(move |ui| wincore::redeploy::prepare_for_hardware(&prep, ui)));
}

fn act_clone(hwnd: HWND) {
    let Some(src) = selected_disk() else { return };
    // Every other disk is offered; allowed targets (virtual disks here, any free disk in the
    // rescue environment) first. Refused ones show why in the summary.
    let mut targets: Vec<(u32, String, bool)> = with_app(|a| {
        a.disks
            .iter()
            .filter(|r| r.info.number != src.number)
            .map(|r| {
                let d = &r.info;
                (d.number, format!("Disk {} - {} {} [{}], {}", d.number, d.vendor, d.model, d.bus_name(), fmt_bytes(d.size)), r.restorable)
            })
            .collect()
    })
    .unwrap_or_default();
    targets.sort_by_key(|t| (!t.2, t.0));
    if targets.is_empty() {
        info(hwnd, "There is no other disk to clone onto. Attach the target disk (or create a test virtual disk) first.");
        return;
    }
    let (prep, snapshot, readback) = match dialogs::confirm_clone(hwnd, src.number, targets.into_iter().map(|t| (t.0, t.1)).collect()) {
        Some(dialogs::CloneChoice::Clone(p, s, r)) => (p, s, r),
        Some(dialogs::CloneChoice::Shrink(t)) => {
            shrink_job(hwnd, wincore::shrink::ShrinkSource::Disk(src.number), t);
            return;
        }
        None => {
            log_line("clone cancelled at the confirmation screen; nothing was written");
            return;
        }
    };
    let (s, n) = (src.number, prep.check.disk.number);
    start_job(
        JobKind::Clone,
        &format!("Clone disk {s} to disk {n}"),
        Box::new(move |ui| {
            let r = wincore::jobs::clone_disk(&prep, snapshot, false, readback, ui)?;
            if !r.boot.is_empty() {
                *HW_OFFER.lock().unwrap() = Some(n);
            }
            let mut m = format!(
                "Clone finished: {} copied from disk {s} to disk {n} in {}.",
                fmt_bytes(r.data_bytes + r.zero_bytes),
                fmt_dur(r.seconds)
            );
            m.push_str(&readback_line(&r));
            if let Some(g) = r.grow {
                m.push_str(&format!("\nGrow: {g}"));
            }
            Ok(m)
        }),
    );
}

fn act_browse(hwnd: HWND) {
    let Some(img) = dialogs::pick_image(hwnd, "Choose an image to browse", false) else { return };
    let (size, data) = match imgcore::Image::open(&img) {
        Ok(i) => (i.header.disk_size, i.footer.used_bytes),
        Err(e) => {
            error(hwnd, &format!("Cannot open {}:\n{e}", img.display()));
            return;
        }
    };
    let stem = img.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "image".into());
    let Some(out) = file_dialog(hwnd, true, "Save the browsable virtual disk as", &[("Virtual disks (*.vhdx)", "*.vhdx")], "vhdx", &format!("{stem}-browse.vhdx"))
    else {
        return;
    };
    let msg = format!(
        "Browse {}\n\nThe image is restored into a new virtual disk file\n{}\n(a {} disk; the file grows to about {}, so that much free space is needed there), \
         then attached read-only and opened in Explorer. Copy out any files you need.\n\n\
         When done: \"Detach test virtual disk...\" and pick that file, then delete it. \
         The file can also be booted in Hyper-V (detach it first).",
        img.display(),
        out.display(),
        fmt_bytes(size),
        fmt_bytes(data)
    );
    if !confirm(hwnd, &msg) {
        return;
    }
    let pe = wincore::pe::is_winpe();
    start_job(
        JobKind::Browse,
        &format!("Browse {} via {}", img.display(), out.display()),
        Box::new(move |ui| {
            let r = wincore::jobs::export_vhdx(&img, &out, true, ui)?;
            if !pe {
                for c in &r.letters {
                    let _ = std::process::Command::new("explorer.exe").arg(format!("{c}:\\")).spawn();
                }
            }
            Ok(format!(
                "The image is attached read-only as disk {}{}.\n\nClose it with \"Detach test virtual disk...\" ({}) and delete the file when done.",
                r.disk,
                if r.letters.is_empty() { String::new() } else { format!(", volumes {}", r.letters.iter().map(|c| format!("{c}:")).collect::<Vec<_>>().join(" ")) },
                out.display()
            ))
        }),
    );
}

const MRIMG_FILTER: &[(&str, &str)] =&[("Macrium Reflect images (*.mrimg)", "*.mrimg"), ("All files", "*.*")];

fn act_import(hwnd: HWND) {
    let Some(input) = file_dialog(hwnd, false, "Choose a Macrium Reflect image (.mrimg)", MRIMG_FILTER, "mrimg", "") else { return };
    let img = match imgcore::mrimg::MrImage::open(&input) {
        Ok(i) => i,
        Err(e) => {
            info(hwnd, &format!("This Macrium image cannot be imported:\n\n{e}\n\nFallback: restore it with Macrium into a test virtual disk, then back that disk up here (see MACRIUM-IMPORT.md in the kit)."));
            return;
        }
    };
    let preset = with_app(|a| combo_sel(a.c.preset)).unwrap_or(2);
    let presets = [wincore::jobs::Preset::Fast, wincore::jobs::Preset::Balanced, wincore::jobs::Preset::Max, wincore::jobs::Preset::Ultra];
    let stem = input.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "macrium".into());
    let Some(out) = file_dialog(hwnd, true, "Save the converted image as", IMG_FILTER, "cimg", &format!("{stem}.cimg")) else { return };
    let mut msg = format!("Convert this Macrium image into an Image Rescue image?\n\n{}\n\n", wincore::jobs::mrimg_summary(&img).join("\n"));
    msg.push_str(&format!(
        "Output: {}\nNeeds up to {} of free space. The Macrium file is only read; every block is checked against its MD5, and the new image is verified afterwards. Then restore it with \"Restore image to disk...\".",
        out.display(),
        fmt_bytes(img.stored_bytes())
    ));
    if !confirm(hwnd, &msg) {
        return;
    }
    let p = presets[preset.min(3)];
    start_job(
        JobKind::Import,
        &format!("Import {} to {}", input.display(), out.display()),
        Box::new(move |ui| {
            let r = wincore::jobs::import_mrimg(&input, &out, p, true, ui)?;
            Ok(format!(
                "Import finished and verified: {} of data stored in {} ({:.2}x) in {}.\n{}",
                fmt_bytes(r.data_bytes),
                fmt_bytes(r.file_bytes),
                r.data_bytes as f64 / r.file_bytes.max(1) as f64,
                fmt_dur(r.seconds),
                out.display()
            ))
        }),
    );
}

fn act_verify(hwnd: HWND) {
    let Some(img) = dialogs::pick_image(hwnd, "Choose an image to verify", false) else { return };
    start_job(
        JobKind::Verify,
        &format!("Verify {}", img.display()),
        Box::new(move |ui| {
            wincore::jobs::verify(&img, ui)?;
            Ok(format!("The image is intact: {}", img.display()))
        }),
    );
}

/// Restore / clone onto a disk smaller than the source's layout: shows the shrink plan and runs it.
fn shrink_job(hwnd: HWND, src: wincore::shrink::ShrinkSource, n: u32) {
    let clone = matches!(src, wincore::shrink::ShrinkSource::Disk(_));
    let what = match &src {
        wincore::shrink::ShrinkSource::Disk(s) => format!("Clone disk {s}"),
        wincore::shrink::ShrinkSource::Image(p) | wincore::shrink::ShrinkSource::Mrimg(p) => format!("Restore {}", p.display()),
    };
    let Some((prep, readback)) = dialogs::shrink_restore(hwnd, src, n) else {
        log_line(&format!("{} cancelled at the confirmation screen; nothing was written", if clone { "clone" } else { "restore" }));
        return;
    };
    start_job(
        if clone { JobKind::Clone } else { JobKind::Restore },
        &format!("{what} to disk {n} (shrunk)"),
        Box::new(move |ui| {
            let (r, msg) = wincore::shrink::restore_shrink(&prep, readback, ui)?;
            if !r.boot.is_empty() {
                *HW_OFFER.lock().unwrap() = Some(n);
            }
            let msg = msg[..1].to_uppercase() + &msg[1..];
            let mut s = format!(
                "{} finished: {} written to disk {n} in {}.\n{msg}.",
                if clone { "Clone" } else { "Restore" },
                fmt_bytes(r.data_bytes + r.zero_bytes),
                fmt_dur(r.seconds)
            );
            if let Some(g) = &r.grow {
                s.push_str(&format!("\nGrow: {g}"));
            }
            s.push_str(&readback_line(&r));
            Ok(s)
        }),
    );
}

fn act_restore(hwnd: HWND) {
    let Some(d) = selected_disk() else { return };
    let Some(img) = dialogs::pick_image(hwnd, "Choose the image to restore", true) else { return };
    if img.extension().is_some_and(|e| e.eq_ignore_ascii_case("mrimg")) {
        // Macrium image: written straight onto the disk, no conversion to .cimg.
        let src = wincore::shrink::ShrinkSource::Mrimg(img.clone());
        if wincore::shrink::needs_shrink_src(&src, d.number) {
            shrink_job(hwnd, src, d.number);
            return;
        }
        let Some((prep, verify_first, readback)) = dialogs::confirm_mrimg_restore(hwnd, &img, d.number) else {
            log_line("restore cancelled at the confirmation screen; nothing was written");
            return;
        };
        let n = d.number;
        start_job(
            JobKind::Restore,
            &format!("Restore Macrium image {} to disk {n}", img.display()),
            Box::new(move |ui| {
                let r = wincore::jobs::restore_mrimg(&prep, verify_first, false, readback, ui)?;
                if !r.boot.is_empty() {
                    *HW_OFFER.lock().unwrap() = Some(n);
                }
                let mut s = format!("Restore finished: {} restored to disk {n} in {}.", fmt_bytes(r.data_bytes + r.zero_bytes), fmt_dur(r.seconds));
                s.push_str(&readback_line(&r));
                if let Some(g) = r.grow {
                    s.push_str(&format!("\nGrow: {g}"));
                }
                Ok(s)
            }),
        );
        return;
    }
    if wincore::shrink::needs_shrink(&img, d.number) {
        // The layout does not fit: offer shrink on restore instead of a refused summary.
        shrink_job(hwnd, wincore::shrink::ShrinkSource::Image(img), d.number);
        return;
    }
    let Some((prep, verify_first, readback)) = dialogs::confirm_restore(hwnd, &img, d.number) else {
        log_line("restore cancelled at the confirmation screen; nothing was written");
        return;
    };
    let n = d.number;
    start_job(
        JobKind::Restore,
        &format!("Restore {} to disk {n}", img.display()),
        Box::new(move |ui| {
            let r = wincore::jobs::restore_to_disk(&prep, verify_first, false, readback, ui)?;
            if !r.boot.is_empty() {
                *HW_OFFER.lock().unwrap() = Some(n);
            }
            let mut s = format!(
                "Restore finished: {} restored to disk {n} in {}.",
                fmt_bytes(r.data_bytes + r.zero_bytes),
                fmt_dur(r.seconds)
            );
            if let Some(g) = &r.grow {
                s.push_str(&format!("\nGrow: {g}"));
            }
            s.push_str(&readback_line(&r));
            s.push_str(&format!("\nA log was written to {}.restore.log", prep.image_path.display()));
            Ok(s)
        }),
    );
}

fn act_apply(hwnd: HWND) {
    let Some(d) = selected_disk() else { return };
    let Some(prep) = dialogs::apply_wim(hwnd, d.number) else {
        log_line("apply cancelled at the confirmation screen; nothing was written");
        return;
    };
    let n = d.number;
    start_job(
        JobKind::Apply,
        &format!("Apply {} (index {}) to disk {n}", prep.wim.display(), prep.image.index),
        Box::new(move |ui| wincore::wim::apply_to_disk(&prep, ui)),
    );
}

fn act_newvhd(hwnd: HWND) {
    let Some(n) = dialogs::new_test_disk(hwnd) else { return };
    refresh_disks();
    with_app(|a| {
        if let Some(i) = a.disks.iter().position(|r| r.info.number == n) {
            let mut it: windows_sys::Win32::UI::Controls::LVITEMW = unsafe { std::mem::zeroed() };
            it.stateMask = windows_sys::Win32::UI::Controls::LVIS_SELECTED | windows_sys::Win32::UI::Controls::LVIS_FOCUSED;
            it.state = it.stateMask;
            send(a.c.list, windows_sys::Win32::UI::Controls::LVM_SETITEMSTATE, i, &it as *const _ as isize);
        }
    });
    update_buttons();
}

fn act_detach(hwnd: HWND) {
    let Some(p) = file_dialog(hwnd, false, "Choose the test virtual disk to detach", &[("Virtual disks (*.vhdx)", "*.vhdx")], "vhdx", "") else { return };
    match wincore::vhd::detach(&p) {
        Ok(()) => {
            log_line(&format!("detached {}", p.display()));
            refresh_disks();
            info(hwnd, &format!("Detached {}.\nIt can now be used by a Hyper-V virtual machine.", p.display()));
        }
        Err(e) => error(hwnd, &format!("Could not detach {}:\n{e}", p.display())),
    }
}

fn act_cancel(hwnd: HWND) {
    let kind = with_app(|a| a.job.as_ref().map(|j| j.kind)).flatten();
    let Some(kind) = kind else { return };
    if kind == JobKind::Verify {
        info(hwnd, "Verification cannot be interrupted; it finishes on its own (it only reads).");
        return;
    }
    if kind == JobKind::Drivers {
        return;
    }
    let msg = if kind == JobKind::Usb {
        "Stop the rescue USB?\n\nWhile the rescue media is still being built, nothing has been written to the stick yet. Once writing started, the stick is left incomplete until it is written again."
    } else if kind == JobKind::Clone {
        "Cancel the clone?\n\nThe target disk will be left incomplete and unusable until it is cloned or restored again."
    } else if kind == JobKind::Restore {
        "Cancel the restore?\n\nThe target disk will be left incomplete and unusable until it is restored again."
    } else if kind == JobKind::Rescue {
        "Stop building the rescue ISO?"
    } else if kind == JobKind::Apply {
        "Cancel applying the image?\n\nThe target disk will be left incomplete and will not boot."
    } else {
        if kind == JobKind::Import { "Cancel the import? The unfinished image file is deleted." } else { "Cancel the backup? The unfinished image file is deleted." }
    };
    if confirm(hwnd, msg) {
        with_app(|a| {
            if let Some(j) = &a.job {
                j.cancel.store(true, Ordering::Relaxed);
                append_line(a.c.log, "cancelling...");
            }
        });
    }
}

fn act_tool(hwnd: HWND) {
    if wincore::pe::is_winpe() {
        let r = std::process::Command::new("cmd.exe").args(["/c", "start", "Command prompt", "cmd.exe", "/k", "cd /d X:\\"]).spawn();
        if let Err(e) = r {
            error(hwnd, &format!("Cannot start the command prompt: {e}"));
        }
        return;
    }
    let Some(opts) = dialogs::rescue_iso(hwnd) else { return };
    start_job(
        JobKind::Rescue,
        &format!("Create rescue ISO {}", opts.out.display()),
        Box::new(move |ui| {
            let r = wincore::rescue::build_iso(&opts, ui)?;
            Ok(format!(
                "Rescue ISO created: {} ({}) in {}.\n\n{}\n\nWrite it to a USB stick with \"Create rescue USB...\".",
                opts.out.display(),
                fmt_bytes(r.iso_bytes),
                fmt_dur(r.seconds),
                r.summary.join("\n")
            ))
        }),
    );
}

fn start_driver_load() {
    start_job(
        JobKind::Drivers,
        "Loading drivers from the drivers folder (if any)",
        Box::new(|ui| {
            let lines = wincore::pe::load_drivers();
            for l in &lines {
                ui.message(l);
            }
            Ok(format!("{} driver(s) processed", lines.len()))
        }),
    );
}

fn date_stamp() -> String {
    let st = unsafe {
        let mut t: windows_sys::Win32::Foundation::SYSTEMTIME = std::mem::zeroed();
        windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut t);
        t
    };
    format!("{:04}{:02}{:02}-{:02}{:02}", st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute)
}

// ---------------------------------------------------------------- window

fn layout(a: &App) {
    let mut rc: RECT = unsafe { std::mem::zeroed() };
    unsafe { GetClientRect(a.hwnd, &mut rc) };
    let s = a.scale;
    let px = |v: f32| (v * s) as i32;
    let (w, h) = (rc.right, rc.bottom);
    let m = px(10.0);
    let bh = px(28.0);
    place(a.c.title, m, m, w - 2 * m, px(20.0));
    let list_top = m + px(24.0);
    let list_h = ((h as f32) * 0.36) as i32;
    place(a.c.list, m, list_top, w - 2 * m, list_h);
    let y1 = list_top + list_h + px(8.0);
    let cw = px(110.0);
    place(a.c.preset, w - m - cw, y1 + px(2.0), cw, px(200.0));
    place(a.c.preset_label, w - m - cw - px(90.0), y1 + px(6.0), px(86.0), px(20.0));
    // Disk actions, then image files and tools; each group wraps to the window width (the
    // rescue environment may run at 1024 x 768). The first line leaves room for the preset.
    let mut y = y1;
    for (group, right) in [
        (
            vec![(a.c.refresh, 80.0), (a.c.backup, 120.0), (a.c.clone, 110.0), (a.c.restore, 165.0), (a.c.apply, 160.0), (a.c.repair, 120.0), (a.c.hw, 130.0)],
            w - m - cw - px(98.0),
        ),
        (
            vec![(a.c.verify, 110.0), (a.c.browse, 120.0), (a.c.import, 170.0), (a.c.newvhd, 150.0), (a.c.detach, 160.0), (a.c.tool, 140.0), (a.c.usb, 150.0), (a.c.net, 130.0), (a.c.savedrv, 150.0)],
            w - m,
        ),
    ] {
        let mut x = m;
        for (b, bw) in group {
            if x > m && x + px(bw) > right.max(w / 2) {
                x = m;
                y += bh + px(6.0);
            }
            place(b, x, y, px(bw), bh);
            x += px(bw) + px(6.0);
        }
        y += bh + px(6.0);
    }
    y += px(4.0);
    let cbw = px(90.0);
    place(a.c.bar, m, y, w - 3 * m - cbw, px(22.0));
    place(a.c.cancel, w - m - cbw, y - px(3.0), cbw, bh);
    y += px(28.0);
    place(a.c.status, m, y, w - 2 * m, px(20.0));
    y += px(24.0);
    place(a.c.log, m, y, w - 2 * m, h - y - m);
}

fn create_controls(hwnd: HWND) {
    let scale = dpi_scale(hwnd);
    let font = ui_font(scale);
    let mono = mono_font(scale);
    let c = Ctl {
        title: label(hwnd, "Disks on this computer (select one, then choose an action):"),
        list: lv_create(hwnd, ID_LIST),
        refresh: button(hwnd, "Refresh", ID_REFRESH),
        backup: button(hwnd, "Back up disk...", ID_BACKUP),
        clone: button(hwnd, "Clone disk...", ID_CLONE),
        repair: button(hwnd, "Repair boot...", ID_REPAIR),
        hw: button(hwnd, "New hardware...", ID_HW),
        verify: button(hwnd, "Verify image...", ID_VERIFY),
        restore: button(hwnd, "Restore image to disk...", ID_RESTORE),
        apply: button(hwnd, "Apply Windows image...", ID_APPLY),
        browse: button(hwnd, "Browse image...", ID_BROWSE),
        import: button(hwnd, "Import Macrium image...", ID_IMPORT),
        newvhd: button(hwnd, "New test virtual disk...", ID_NEWVHD),
        detach: button(hwnd, "Detach test virtual disk...", ID_DETACH),
        usb: button(hwnd, "Create rescue USB...", ID_USB),
        net: button(hwnd, "Network folder...", ID_NET),
        savedrv: button(hwnd, "Save drivers to stick", ID_SAVEDRV),
        tool: button(hwnd, if wincore::pe::is_winpe() { "Command prompt" } else { "Create rescue ISO..." }, ID_TOOL),
        preset_label: label(hwnd, "Compression:"),
        preset: combo(hwnd, ID_PRESET),
        bar: progress_bar(hwnd),
        cancel: button(hwnd, "Cancel", ID_CANCEL),
        status: label(hwnd, "Ready."),
        log: edit(hwnd, "", 0, true),
    };
    let px = |v: f32| (v * scale) as i32;
    lv_columns(c.list, &[("Disk", px(45.0)), ("Model", px(190.0)), ("Bus", px(110.0)), ("Size", px(85.0)), ("Layout", px(130.0)), ("Partitions", px(230.0)), ("Status", px(420.0))]);
    combo_set(c.preset, &["Fast".into(), "Balanced".into(), "Maximum".into(), "Ultra".into()], 2);
    set_font_all(hwnd, font);
    send(c.log, WM_SETFONT, mono as usize, 1);
    if wincore::pe::is_winpe() {
        append_line(c.log, "Image Rescue - development build, rescue environment (Windows PE). Restores onto real disks are allowed here; the disk number must be typed to confirm. Closing this window restarts the computer.");
    } else {
        append_line(c.log, "Image Rescue - development build. On a running Windows, restores are only allowed onto virtual disks (VHD/VHDX); restore real disks from the rescue USB.");
    }
    APP.with(|a| *a.borrow_mut() = Some(App { hwnd, c, disks: Vec::new(), job: None, scale, font, mono }));
    with_app(|a| layout(a));
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            create_controls(hwnd);
            PostMessageW(hwnd, WM_APP + 10, 0, 0);
            0
        }
        m if m == WM_APP + 10 => {
            refresh_disks();
            if wincore::pe::is_winpe() {
                start_driver_load();
            }
            0
        }
        WM_SIZE => {
            with_app(|a| layout(a));
            0
        }
        WM_GETMINMAXINFO => {
            let mm = &mut *(lp as *mut MINMAXINFO);
            mm.ptMinTrackSize = POINT { x: 760, y: 520 };
            0
        }
        WM_DPICHANGED => {
            let r = &*(lp as *const RECT);
            SetWindowPos(hwnd, null_hwnd(), r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
            with_app(|a| {
                a.scale = dpi_scale(hwnd);
                a.font = ui_font(a.scale);
                a.mono = mono_font(a.scale);
                set_font_all(hwnd, a.font);
                send(a.c.log, WM_SETFONT, a.mono as usize, 1);
                layout(a);
            });
            0
        }
        WM_NOTIFY => {
            let nm = &*(lp as *const NMHDR);
            if nm.idFrom == ID_LIST as usize {
                update_buttons();
            }
            0
        }
        WM_COMMAND => {
            let id = (wp & 0xFFFF) as i32;
            match id {
                ID_REFRESH => refresh_disks(),
                ID_BACKUP => act_backup(hwnd),
                ID_CLONE => act_clone(hwnd),
                ID_REPAIR => act_repair(hwnd),
                ID_HW => act_hw(hwnd),
                ID_USB => act_usb(hwnd),
        ID_NET => dialogs::network_folder(hwnd),
                ID_SAVEDRV => act_savedrv(hwnd),
                ID_VERIFY => act_verify(hwnd),
                ID_RESTORE => act_restore(hwnd),
                ID_NEWVHD => act_newvhd(hwnd),
                ID_DETACH => act_detach(hwnd),
                ID_APPLY => act_apply(hwnd),
                ID_IMPORT => act_import(hwnd),
                ID_BROWSE => act_browse(hwnd),
                ID_TOOL => act_tool(hwnd),
                ID_CANCEL => act_cancel(hwnd),
                _ => {}
            }
            0
        }
        WM_JOB_PROGRESS | WM_JOB_MESSAGE | WM_JOB_DONE => {
            // If the state is busy (a modal box is up), try again shortly instead of dropping it.
            let busy = APP.with(|a| a.try_borrow_mut().is_err());
            if busy {
                PostMessageW(hwnd, msg, wp, lp);
                return 0;
            }
            match msg {
                WM_JOB_PROGRESS => {
                    let b = Box::from_raw(lp as *mut (Stage, u64, u64));
                    on_progress(b.0, b.1, b.2);
                }
                WM_JOB_MESSAGE => {
                    let b = Box::from_raw(lp as *mut String);
                    log_line(&b);
                }
                _ => {
                    let b = Box::from_raw(lp as *mut (JobKind, Result<String, String>));
                    on_done(b.0, b.1);
                }
            }
            0
        }
        WM_CLOSE => {
            let kind = with_app(|a| a.job.as_ref().map(|j| j.kind)).flatten();
            match kind {
                None => {
                    if !wincore::pe::is_winpe() || confirm(hwnd, "Close Image Rescue?\n\nThis restarts the computer.") {
                        DestroyWindow(hwnd);
                    }
                }
                Some(JobKind::Verify) | Some(JobKind::Drivers) => info(hwnd, "Please wait for the current task to finish."),
                Some(k) => {
                    let msg = if k == JobKind::Restore {
                        "A restore is running. Stop it and close?\n\nThe target disk will be left incomplete."
                    } else if k == JobKind::Apply {
                        "A Windows image is being applied. Stop it and close?\n\nThe target disk will be left incomplete."
                    } else if k == JobKind::Usb || k == JobKind::Clone || k == JobKind::Repair {
                        "A disk is being written. Stop it and close?\n\nThe disk will be left incomplete."
                    } else if k == JobKind::Rescue {
                        "The rescue ISO is being built. Stop it and close?"
                    } else {
                        "A backup is running. Stop it and close? The unfinished image is deleted."
                    };
                    if confirm(hwnd, msg) {
                        with_app(|a| {
                            if let Some(j) = &mut a.job {
                                j.cancel.store(true, Ordering::Relaxed);
                                j.close_after = true;
                            }
                        });
                    }
                }
            }
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// A panic ends the program (panic = "abort"); in the rescue environment that also restarts the
/// PC. Keep the reason: a file in %TEMP% and the log folder, and a message box before the end.
fn crash_hook() {
    std::panic::set_hook(Box::new(|info| {
        let msg = format!("Image Rescue stopped because of a program error:\n{info}\n\nPlease report this text.");
        let file = std::env::temp_dir().join("ImageRescue-crash.txt");
        let _ = std::fs::write(&file, &msg);
        if let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.to_path_buf())) {
            let _ = std::fs::write(dir.join("ImageRescue-crash.txt"), &msg);
        }
        let t = wide(&format!("{msg}\n\n(saved as {})", file.display()));
        let c = wide("Image Rescue - program error");
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW(std::ptr::null_mut(), t.as_ptr(), c.as_ptr(), 0x10 | 0x1000) };
    }));
}

fn main() {
    crash_hook();
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let icc = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_LISTVIEW_CLASSES | ICC_PROGRESS_CLASS | ICC_STANDARD_CLASSES,
        };
        InitCommonControlsEx(&icc);
        let class = wide("ImageRescueMain");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance(),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: (COLOR_BTNFACE + 1) as usize as HBRUSH,
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassExW(&wc);
        dialogs::register();
        let title = wide(&if wincore::pe::is_winpe() { format!("{APP_TITLE} (rescue environment)") } else { APP_TITLE.to_string() });
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1280,
            800,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance(),
            std::ptr::null(),
        );
        // "Network/drive lost, retrying" notes from image file I/O go to the log.
        let h = hwnd as isize;
        imgcore::retry::set_notifier(Arc::new(move |t: &str| {
            let b = Box::new(format!("warning: {t}"));
            PostMessageW(h as HWND, WM_JOB_MESSAGE, 0, Box::into_raw(b) as isize);
        }));
        // Size for the monitor's DPI.
        let s = dpi_scale(hwnd);
        let mut work: RECT = std::mem::zeroed();
        SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut work as *mut RECT as *mut _, 0);
        let (ww, wh) = ((1400.0 * s) as i32, (760.0 * s) as i32);
        if ww > work.right - work.left || wh > work.bottom - work.top {
            // Small screen (the rescue environment often runs at 1024 x 768): use all of it.
            ShowWindow(hwnd, SW_MAXIMIZE);
        } else {
            SetWindowPos(hwnd, null_hwnd(), 0, 0, ww, wh, SWP_NOMOVE | SWP_NOZORDER);
        }
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            if IsDialogMessageW(hwnd, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
    let _ = PathBuf::new();
}

/// Result-box line for a restore/clone read-back.
fn readback_line(r: &wincore::jobs::RestoreOutcome) -> String {
    r.delta.map(|d| format!("\nOnly what differed was written ({}).", wincore::jobs::delta_result(d))).unwrap_or_default()
        + &(match r.readback {
        Some(c) => format!("\nRead back from the disk and compared: {} identical.", fmt_bytes(c)),
        None => "\n(The disk was not read back.)".to_string(),
    })
    + &r.bootrefs.as_ref().map(|b| format!("\nBoot entries: {b}")).unwrap_or_default()
    // Rescue environment: may the restored Windows fail to start on this PC?
    + &r.boot.iter().chain(&r.secure_boot).map(|l| format!("\n\nWARNING: {l}")).collect::<String>()
}
