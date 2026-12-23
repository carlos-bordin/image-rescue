//! Image Rescue GUI: a sidebar of tasks (see `PAGES`) and a "Progress and log" page for the running job. All disk work goes through `wincore::jobs` (same
//! safety sequence as the CLI).
#![windows_subsystem = "windows"]

mod actions;
mod ask;
#[cfg(feature = "demo")]
mod demo;
mod dialogs;
mod theme;
mod w;

use actions::*;
use ask::{ask, Ask};
use imgcore::Phase;
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use theme::{set_role, Role};
use w::*;
use wincore::disk::DiskInfo;
use wincore::diskview::PartView;
use wincore::images::ImageEntry;
use wincore::jobs::{fmt_bytes, fmt_dur, JobUi, Stage};
use wincore::trace;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::{InvalidateRect, HDC};
use windows_sys::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED};
use windows_sys::Win32::UI::Controls::{
    InitCommonControlsEx, DRAWITEMSTRUCT, ICC_LISTVIEW_CLASSES, ICC_PROGRESS_CLASS, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX, LVN_ITEMCHANGED, NMHDR, PBM_SETPOS,
};
use windows_sys::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{IsWindowEnabled, SetFocus, VK_F5};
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
/// "Create rescue ISO file..." on Windows, "Command prompt" in WinPE.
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
const ID_FORMAT: i32 = 119;
const ID_CHOOSE: i32 = 120;
const ID_IMAGES: i32 = 121;
const ID_RESCAN: i32 = 122;
const ID_ADDFILE: i32 = 123;
const ID_IMG_RESTORE: i32 = 124;
/// Sidebar buttons: ID_NAV + page index.
const ID_NAV: i32 = 200;

const WM_JOB_PROGRESS: u32 = WM_APP + 1;
const WM_JOB_MESSAGE: u32 = WM_APP + 2;
const WM_JOB_DONE: u32 = WM_APP + 3;
const WM_JOB_DAMAGE: u32 = WM_APP + 9;
const WM_IMAGES: u32 = WM_APP + 4;
const WM_STARTED: u32 = WM_APP + 10;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Page {
    Backup,
    Restore,
    Images,
    Clone,
    Repair,
    Install,
    Media,
    Tools,
    Activity,
}

/// Sidebar, top to bottom (same order as `Page`).
const PAGES: [(Page, &str); 9] = [
    (Page::Backup, "Back up a disk"),
    (Page::Restore, "Restore a backup"),
    (Page::Images, "Backup files"),
    (Page::Clone, "Clone a disk"),
    (Page::Repair, "Fix Windows startup"),
    (Page::Install, "Install Windows"),
    (Page::Media, "Rescue USB stick"),
    (Page::Tools, "Other tools"),
    (Page::Activity, ACTIVITY),
];
const ACTIVITY: &str = "Progress and log";

/// Sidebar headings, and the page each one stands above.
const GROUPS: [(Page, &str); 3] = [(Page::Backup, "BACKUPS"), (Page::Clone, "DISKS"), (Page::Media, "TOOLS")];

/// Title and one or two explaining lines.
fn page_text(p: Page, pe: bool) -> (&'static str, &'static str) {
    match p {
        Page::Backup => ("Back up a disk", "Saves everything on a disk into one compressed file. The disk is only read, and the file is checked for damage afterwards."),
        Page::Restore if pe => ("Restore a backup", "Puts a disk back as it was when the backup was made. Everything now on the chosen disk is erased."),
        Page::Restore => (
            "Restore a backup",
            "While Windows is running, you can only restore onto a virtual disk. To restore onto a real disk, start the PC from the rescue USB stick.",
        ),
        Page::Images => ("Backup files", "The backups found on this PC's drives and connected network folders, newest first. Choose one, then what to do with it."),
        Page::Clone if pe => ("Clone a disk", "Copies everything from one disk straight onto another, without a backup file. The disk you copy onto is erased."),
        Page::Clone => (
            "Clone a disk",
            "Copies everything from one disk straight onto another, which is erased. While Windows is running, you can only copy onto a virtual disk; for a real one, start the PC from the rescue USB stick.",
        ),
        Page::Repair if pe => ("Fix Windows startup", "For a Windows that does not start any more. You see what will change before anything is written."),
        Page::Repair => (
            "Fix Windows startup",
            "For a Windows that does not start any more. While Windows is running, only virtual disks can be fixed; for a real disk, start the PC from the rescue USB stick.",
        ),
        Page::Install if pe => ("Install Windows", "Puts a fresh Windows from a .wim or .esd file onto a disk and makes it start. Everything now on that disk is erased."),
        Page::Install => (
            "Install Windows",
            "Puts a fresh Windows from a .wim or .esd file onto a disk, which is erased. While Windows is running, only a virtual disk can be used; for a real one, start the PC from the rescue USB stick.",
        ),
        Page::Media => ("Rescue USB stick", "Starts the PC when its own Windows does not, to restore or fix its disks. Make one before you need it."),
        Page::Tools if pe => ("Other tools", "Network folders, the command prompt and virtual disks."),
        Page::Tools => ("Other tools", "Network folders and virtual disks."),
        Page::Activity => (ACTIVITY, ""),
    }
}

/// Heading above the disk list.
fn disk_step(p: Page) -> &'static str {
    match p {
        Page::Backup => "1.  Choose the disk to back up",
        Page::Restore => "2.  Choose the disk to restore onto (it will be erased)",
        Page::Clone => "Choose the disk to copy from",
        Page::Repair => "Choose the disk with the Windows to fix",
        Page::Install => "Choose the disk to install onto (it will be erased)",
        _ => "",
    }
}

/// Pages that only read the chosen disk: every disk can be used there.
fn only_reads(p: Page) -> bool {
    matches!(p, Page::Backup | Page::Clone)
}

/// Which set of pages to show. The demo build can show the rescue environment's.
fn rescue_view() -> bool {
    #[cfg(feature = "demo")]
    if std::env::var_os("IR_PE").is_some() {
        return true;
    }
    wincore::pe::is_winpe()
}

/// The line beside a page's main button: what happens next, or why the button is grey.
fn hint(a: &App, page: Page, rows: &[DiskRow], sel: Option<&DiskRow>) -> String {
    if a.job.is_some() {
        return format!("Another task is running (see \"{ACTIVITY}\").");
    }
    if page == Page::Images {
        let e = lv_selected(a.c.images).and_then(|i| a.images.get(i));
        return match e {
            None => String::new(),
            Some(e) if !e.problem.is_empty() => "This file cannot be read, so nothing can be done with it.".into(),
            Some(e) if e.mrimg => "Macrium Reflect backup. To view the files inside, convert it to .cimg first.".into(),
            Some(_) => String::new(),
        };
    }
    if page == Page::Restore && a.image.is_none() {
        return "First choose a backup (step 1).".into();
    }
    let Some(r) = sel else { return "First choose a disk in the list.".into() };
    let n = r.info.number;
    if page == Page::Repair && !r.restorable && rescue_view() {
        return format!("Disk {n} cannot be changed (its card says why). Only \"Copy drivers to rescue USB\" works with it.");
    }
    if !only_reads(page) && !r.restorable {
        return format!("Disk {n} cannot be used here. The last line on its card says why.");
    }
    match page {
        Page::Backup => "Next: choose where to save the file. Nothing starts before you confirm.".into(),
        Page::Clone if clone_target(rows, n) => "Next: choose the disk to copy onto. Nothing is written before you confirm.".into(),
        Page::Clone if rescue_view() => "There is no other disk to copy onto. Connect one, then click \"Reload disks\".".into(),
        Page::Clone => "There is no virtual disk to copy onto. Create one under \"Other tools\", or start the PC from the rescue USB stick.".into(),
        Page::Install => "Next: choose the Windows file (.wim or .esd). Nothing is written before you confirm.".into(),
        Page::Restore => "Next: a summary of what will be erased. Nothing is written before you confirm.".into(),
        _ => String::new(),
    }
}

/// Is there a disk that disk `n` could be cloned onto?
fn clone_target(rows: &[DiskRow], n: u32) -> bool {
    rows.iter().any(|r| r.restorable && r.info.number != n)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobKind {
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

/// Loading drivers is over quickly and has no way to stop early.
pub fn can_stop(k: JobKind) -> bool {
    k != JobKind::Drivers
}

pub struct DiskRow {
    info: DiskInfo,
    parts: Vec<PartView>,
    /// Why the disk cannot be written to, or what it can be used for.
    status: String,
    restorable: bool,
    /// Holds the running Windows.
    system: bool,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    // Apart from APP: the disk list paints itself while APP may be in use.
    static DISKS: RefCell<Rc<Vec<DiskRow>>> = RefCell::new(Rc::new(Vec::new()));
    static PAGE: Cell<Page> = const { Cell::new(Page::Backup) };
}

pub fn disks() -> Rc<Vec<DiskRow>> {
    DISKS.with(|d| d.borrow().clone())
}

struct Ctl {
    brand: HWND,
    place: HWND,
    groups: Vec<HWND>,
    nav: Vec<HWND>,
    title: HWND,
    subtitle: HWND,
    list: HWND,
    refresh: HWND,
    hint: HWND,
    // Back up
    options_label: HWND,
    format_label: HWND,
    format: HWND,
    preset_label: HWND,
    preset: HWND,
    preset_note: HWND,
    backup: HWND,
    clone: HWND,
    // Restore
    image_label: HWND,
    image: HWND,
    choose: HWND,
    disk_label: HWND,
    restore: HWND,
    apply: HWND,
    // Images
    images_note: HWND,
    images: HWND,
    img_restore: HWND,
    browse: HWND,
    verify: HWND,
    import: HWND,
    add_file: HWND,
    rescan: HWND,
    // Repair
    repair: HWND,
    repair_note: HWND,
    hw: HWND,
    hw_note: HWND,
    // Rescue media and tools: button + explanation
    usb: HWND,
    usb_note: HWND,
    tool: HWND,
    tool_note: HWND,
    savedrv: HWND,
    savedrv_note: HWND,
    net: HWND,
    net_note: HWND,
    newvhd: HWND,
    newvhd_note: HWND,
    detach: HWND,
    detach_note: HWND,
    // Activity
    headline: HWND,
    bar: HWND,
    cancel: HWND,
    detail: HWND,
    result: HWND,
    log_label: HWND,
    log: HWND,
}

struct Running {
    kind: JobKind,
    cancel: Arc<AtomicBool>,
    stage: Option<Stage>,
    stage_start: Instant,
    close_after: bool,
    /// Set while a disk with bad sectors (or one that does not answer) is read.
    damage: Option<(imgcore::DamageStatus, Arc<imgcore::Damage>)>,
    /// The user was asked whether to go on with the damaged areas.
    asked: bool,
}

struct App {
    hwnd: HWND,
    c: Ctl,
    job: Option<Running>,
    scale: f32,
    /// Image chosen on the Restore page.
    image: Option<ImageEntry>,
    images: Vec<ImageEntry>,
    images_loaded: bool,
    images_loading: bool,
    /// The last job ended and has a result to show.
    has_result: bool,
}

/// Runs `f` on the app state if it is not already borrowed (re-entrancy from modal loops).
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| a.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

pub fn log_line(text: &str) {
    trace::line("ui", text);
    show_line(text);
}

fn show_line(text: &str) {
    with_app(|a| append_line(a.c.log, text));
}

/// Sets the text only if it differs (no flicker on every progress step).
fn update_text(h: HWND, s: &str) {
    if get_text(h) != s {
        set_text(h, s);
    }
}

fn nav_note(a: &App, note: &str) {
    update_text(a.c.nav[Page::Activity as usize], &if note.is_empty() { ACTIVITY.to_string() } else { format!("{ACTIVITY}\t{note}") });
}

// ---------------------------------------------------------------- job bridge

/// JobUi implementation that posts to the main window (called on the worker thread).
struct GuiUi {
    hwnd: isize,
    cancel: Arc<AtomicBool>,
    last: Mutex<(Option<Stage>, Instant)>,
    job: Arc<trace::Job>,
}

impl JobUi for GuiUi {
    fn progress(&self, stage: Stage, done: u64, total: u64) {
        self.job.progress(stage, done, total);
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
        trace::line("msg", text);
        let b = Box::new(text.to_string());
        unsafe { PostMessageW(self.hwnd as HWND, WM_JOB_MESSAGE, 0, Box::into_raw(b) as isize) };
    }
    fn cancel_flag(&self) -> Arc<AtomicBool> {
        self.cancel.clone()
    }
    fn damage(&self, status: &imgcore::DamageStatus, damage: &Arc<imgcore::Damage>) {
        self.job.damage(status);
        let b = Box::new((status.clone(), damage.clone()));
        unsafe { PostMessageW(self.hwnd as HWND, WM_JOB_DAMAGE, 0, Box::into_raw(b) as isize) };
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
        a.job = Some(Running { kind, cancel: cancel.clone(), stage: None, stage_start: Instant::now(), close_after: false, damage: None, asked: false });
        a.has_result = false;
        append_line(a.c.log, "");
        append_line(a.c.log, &format!("=== {what}"));
        set_role(a.c.headline, Role::Plain);
        set_text(a.c.headline, what);
        set_text(a.c.detail, "Starting...");
        nav_note(a, "...");
        send(a.c.bar, PBM_SETPOS, 0, 0);
        Some((a.hwnd as isize, cancel))
    })
    .flatten() else {
        return;
    };
    if kind != JobKind::Drivers {
        set_page(Page::Activity);
    }
    update_buttons();
    let what = what.to_string();
    std::thread::spawn(move || {
        unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) };
        let job = Arc::new(trace::Job::start(&format!("{kind:?} \"{what}\"")));
        let ui = GuiUi { hwnd, cancel, last: Mutex::new((None, Instant::now())), job: job.clone() };
        let r = f(&ui);
        unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
        job.end(&r, ui.cancelled());
        let b = Box::new((kind, r));
        unsafe { PostMessageW(hwnd as HWND, WM_JOB_DONE, 0, Box::into_raw(b) as isize) };
        job.after();
    });
}

/// Progress line for a stage: (what is happening, percent if known).
fn progress_text(stage: Stage, done: u64, total: u64, el: f64) -> (String, Option<f64>) {
    let pct = done as f64 * 100.0 / total.max(1) as f64;
    match stage {
        Stage::Plan if total > 1 => (format!("The snapshot did not work. Trying again in {} s...", total.saturating_sub(done)), None),
        Stage::Plan => ("Preparing: finding out which parts of the disk are in use...".into(), None),
        Stage::Grow => ("Making the partition larger...".into(), None),
        Stage::Apply => (format!("Installing Windows: {:.1}%\nElapsed {}", done as f64 / 10.0, fmt_dur(el)), Some(done as f64 / 10.0)),
        Stage::Rescue => (format!("Building the rescue system: step {} of {}...", (done + 1).min(total), total), Some(pct)),
        _ => {
            let rate = done as f64 / el.max(0.001);
            let eta = if done > 0 && total > done { fmt_dur((total - done) as f64 / rate) } else { "calculating...".into() };
            let what = match stage {
                Stage::Backup => "Backing up",
                Stage::Verify => "Checking",
                Stage::Usb => "Writing the rescue USB stick",
                _ => "Restoring",
            };
            (
                format!("{what}: {pct:.1}%   {} of {}   {}/s\nElapsed {}   Remaining {eta}", fmt_bytes(done), fmt_bytes(total), fmt_bytes(rate as u64), fmt_dur(el)),
                Some(pct),
            )
        }
    }
}

fn on_progress(stage: Stage, done: u64, total: u64) {
    with_app(|a| {
        let Some(j) = &mut a.job else { return };
        if j.cancel.load(Ordering::Relaxed) {
            return; // "Stopping..." stays
        }
        if j.stage != Some(stage) {
            j.stage = Some(stage);
            j.stage_start = Instant::now();
        }
        if j.damage.is_some() {
            return; // `on_damage` says more
        }
        let pos = if total > 0 { (done as u128 * 1000 / total as u128) as usize } else { 0 };
        let (text, pct) = progress_text(stage, done, total, j.stage_start.elapsed().as_secs_f64());
        send(a.c.bar, PBM_SETPOS, pos, 0);
        update_text(a.c.detail, &text);
        nav_note(a, &pct.map(|p| format!("{}%", p.clamp(0.0, 100.0) as u32)).unwrap_or_else(|| "...".into()));
    });
}

/// The disk being read is damaged: shows how it goes, and asks once whether to go on after
/// everything healthy is saved.
fn on_damage(hwnd: HWND, st: imgcore::DamageStatus, d: Arc<imgcore::Damage>) {
    let trying = st.phase == Phase::Damaged && !st.in_place;
    let free = unsafe { IsWindowEnabled(hwnd) } != 0;
    let ask_now = with_app(|a| {
        let Some(j) = &mut a.job else { return false };
        if j.cancel.load(Ordering::Relaxed) {
            return false;
        }
        // Not on top of another question.
        let first_question = trying && !j.asked && free;
        j.asked |= first_question;
        // Reading is over: from here on the usual progress is shown.
        let over = st.phase == Phase::Done;
        j.damage = (!over && st.phase != Phase::Healthy).then(|| (st.clone(), d.clone()));
        let checking = j.stage.is_some_and(|s| s != Stage::Backup);
        if !(over && checking) {
            update_text(a.c.detail, &wincore::damage::status_text(&st));
            if !st.in_place && st.total > 0 {
                nav_note(a, &format!("{}%", wincore::damage::percent(st.saved, st.total) as u32));
                send(a.c.bar, PBM_SETPOS, (st.saved as u128 * 1000 / st.total as u128) as usize, 0);
            }
        }
        first_question
    });
    if !trying && st.phase != Phase::Gone {
        ask::dismiss();
    }
    if ask_now == Some(true) {
        ask_damaged(hwnd, &st, &d);
    }
}

/// Finish now, or keep trying the damaged areas? Not answered: the time limit stays.
pub fn ask_damaged(hwnd: HWND, st: &imgcore::DamageStatus, d: &imgcore::Damage) {
    let left = st.total.saturating_sub(st.saved);
    let body = format!(
        "{:.2}% of the data is saved. The other {} are in damaged areas of the disk.\n\n\
         Reading those may take hours and can make a failing disk worse, but may still save some of the data. It is being tried now.\n\n\
         \"Finish now\" completes the job with what is saved and tells you which files are damaged. \
         \"Keep trying\" goes on until every place was tried.{}",
        wincore::damage::percent(st.saved, st.total),
        fmt_bytes(left),
        st.left.map_or(String::new(), |l| format!(" Without an answer it finishes by itself in {}.", fmt_dur(l.as_secs_f64())))
    );
    match ask::ask3(hwnd, &Ask { title: "Everything that reads well is saved. Keep trying the damaged areas?", body: &body, warnings: &[], yes: "Finish now", no: "Keep trying", danger: false }) {
        Some(true) => {
            d.finish.store(true, Ordering::Relaxed);
            log_line("finishing with what is saved");
        }
        Some(false) => {
            d.no_limit.store(true, Ordering::Relaxed);
            log_line("the damaged areas are tried without a time limit (\"Stop...\" can finish it earlier)");
        }
        None => {}
    }
}

/// Only damaged areas are left to read: the job can be finished with what is saved.
pub fn trying_damaged() -> Option<(imgcore::DamageStatus, Arc<imgcore::Damage>)> {
    with_app(|a| a.job.as_ref().and_then(|j| j.damage.clone())).flatten().filter(|(s, d)| s.healthy_saved && !d.finish.load(Ordering::Relaxed))
}

fn on_done(kind: JobKind, r: Result<String, String>) {
    ask::dismiss();
    let offer = HW_OFFER.lock().unwrap().take();
    let quiet = kind == JobKind::Drivers && r.is_ok();
    let ok = r.is_ok();
    let (hwnd, close) = with_app(|a| {
        let close = a.job.as_ref().map(|j| j.close_after).unwrap_or(false);
        let stopped = a.job.as_ref().is_some_and(|j| j.cancel.load(Ordering::Relaxed)) && !ok;
        a.job = None;
        send(a.c.bar, PBM_SETPOS, if ok { 1000 } else { 0 }, 0);
        let (text, head) = match &r {
            Ok(s) => {
                append_line(a.c.log, &format!("DONE: {s}"));
                (s, "Done")
            }
            Err(e) => {
                append_line(a.c.log, &format!("FAILED: {e}"));
                (e, if stopped { "Stopped" } else { "Failed" })
            }
        };
        let warned = ok && text.contains("WARNING");
        set_role(a.c.headline, if ok && !warned { Role::Good } else { Role::Warning });
        set_text(a.c.headline, &format!("{}: {}", if ok && text.contains(wincore::jobs::UNREADABLE) { "Completed with unreadable areas" } else if warned { "Done, with warnings" } else { head }, get_text(a.c.headline)));
        set_text(a.c.detail, "");
        set_text(a.c.result, &text.replace('\n', "\r\n"));
        a.has_result = !quiet;
        nav_note(a, if quiet || PAGE.get() == Page::Activity { "" } else { head });
        if quiet {
            set_role(a.c.headline, Role::Plain);
            set_text(a.c.headline, "No task is running.");
        }
        if matches!(kind, JobKind::Backup | JobKind::Import) {
            a.images_loaded = false;
        }
        layout(a);
        (a.hwnd, close)
    })
    .unwrap_or((null_hwnd(), false));
    update_buttons();
    if close {
        unsafe { DestroyWindow(hwnd) };
        return;
    }
    if matches!(kind, JobKind::Restore | JobKind::Drivers | JobKind::Apply | JobKind::Clone | JobKind::Repair | JobKind::Usb | JobKind::Browse) {
        refresh_disks();
    }
    if PAGE.get() == Page::Images {
        load_images(false);
    }
    if quiet {
        return;
    }
    unsafe {
        // Long jobs: the taskbar button flashes if another program is in front.
        if GetForegroundWindow() != hwnd {
            FlashWindow(hwnd, 1);
        }
    }
    if let (true, Some(n), JobKind::Restore | JobKind::Clone) = (ok, offer, kind) {
        let body = format!(
            "The disk was written, but the Windows on disk {n} may not start on this PC (the warnings are on the \"{ACTIVITY}\" page).\n\n\
             \"Add drivers for this PC\" makes it start on this PC's storage controllers and adds the drivers from the rescue stick's drivers folder, \
             including those saved from the disk before it was overwritten. You see what will change before anything is written."
        );
        if ask(hwnd, &Ask { title: "Add drivers for this PC?", body: &body, warnings: &[], yes: "Add drivers...", no: "Not now", danger: false }) {
            open_hw(hwnd, n);
        }
    }
}

/// Restore / clone ended with boot warnings for disk n: offer "Add drivers for this PC" (set on the worker thread).
static HW_OFFER: Mutex<Option<u32>> = Mutex::new(None);

// ---------------------------------------------------------------- disks

/// Status text and whether the disk may be offered as a restore target. Physical disks only
/// in the rescue environment (WinPE); on a running Windows only virtual disks.
#[cfg_attr(feature = "demo", allow(dead_code))]
fn disk_status(d: &DiskInfo, protected: &std::collections::BTreeMap<u32, Vec<String>>) -> (String, bool) {
    if let Some(why) = protected.get(&d.number) {
        return (format!("Cannot be changed now: it holds the {}", why.join(", ")), false);
    }
    if d.bus_type == wincore::target::BUS_FILE_BACKED_VIRTUAL {
        ("Virtual disk: can be overwritten".into(), true)
    } else if wincore::pe::is_winpe() {
        ("Can be chosen; everything on it would be erased".into(), true)
    } else {
        ("Real disk: can only be changed after starting the PC from the rescue USB stick".into(), false)
    }
}

#[cfg(feature = "demo")]
fn read_disks() -> Vec<DiskRow> {
    demo::disks()
}

#[cfg(not(feature = "demo"))]
fn read_disks() -> Vec<DiskRow> {
    let exe = std::env::current_exe().unwrap_or_default();
    let (prot, _) = wincore::target::protected_disks(&exe);
    let vols = wincore::volume::list_volumes();
    wincore::disk::list_disks()
        .into_iter()
        .map(|info| {
            let (status, restorable) = disk_status(&info, &prot);
            let system = prot.get(&info.number).is_some_and(|w| w.iter().any(|x| x == "running Windows"));
            DiskRow { parts: wincore::diskview::describe(&info, &vols), info, status, restorable, system }
        })
        .collect()
}

/// "Samsung SSD 970 EVO 500GB".
fn disk_name(d: &DiskInfo) -> String {
    let n = format!("{} {}", d.vendor.trim(), d.model.trim()).trim().to_string();
    if n.is_empty() {
        "Unknown model".into()
    } else {
        n
    }
}

fn bus_text(d: &DiskInfo) -> &'static str {
    if d.bus_type == wincore::target::BUS_FILE_BACKED_VIRTUAL {
        "Virtual disk"
    } else {
        d.bus_name()
    }
}

/// Last line of a disk card.
fn card_note(r: &DiskRow, page: Page) -> String {
    if page == Page::Repair && r.restorable {
        let win: Vec<&str> = r.parts.iter().map(|p| p.windows.as_str()).filter(|w| !w.is_empty()).collect();
        return if win.is_empty() { "No Windows found on this disk".into() } else { win.join("; ") };
    }
    if !only_reads(page) {
        return r.status.clone();
    }
    let win: Vec<&str> = r.parts.iter().map(|p| p.windows.as_str()).filter(|w| !w.is_empty()).collect();
    let mut s = if r.system {
        "This PC's running Windows".to_string()
    } else if !win.is_empty() {
        win.join("; ")
    } else {
        String::new()
    };
    let serial = r.info.serial.trim().trim_end_matches('.');
    if !serial.is_empty() {
        s = if s.is_empty() { format!("Serial {serial}") } else { format!("{s}   |   Serial {serial}") };
    }
    s
}

fn refresh_disks() {
    let old = selected_disk();
    let first = disks().is_empty();
    let rows = Rc::new(read_disks());
    DISKS.with(|d| *d.borrow_mut() = rows.clone());
    // The same disk stays selected (not just the same number: disks may have been swapped).
    // First time on a desktop: the system disk, the usual one to back up (never a restore target).
    let sel = match old {
        Some(o) => rows.iter().position(|r| r.info.number == o.number && r.info.serial == o.serial && r.info.model == o.model && r.info.size == o.size),
        None if first => rows.iter().position(|r| r.system),
        None => None,
    };
    with_app(|a| {
        send(a.c.list, WM_SETREDRAW, 0, 0);
        send(a.c.list, LB_RESETCONTENT, 0, 0);
        for r in rows.iter() {
            // The text is what screen readers read; the card is drawn from the row.
            let t = wide(&format!("Disk {}, {}, {}, {}", r.info.number, disk_name(&r.info), fmt_bytes(r.info.size), r.status));
            send(a.c.list, LB_ADDSTRING, 0, t.as_ptr() as isize);
        }
        send(a.c.list, LB_SETCURSEL, sel.unwrap_or(usize::MAX), 0);
        send(a.c.list, WM_SETREDRAW, 1, 0);
        unsafe { InvalidateRect(a.c.list, std::ptr::null(), 1) };
    });
    update_buttons();
    trace_state("disks-read");
}

/// Not for the made-up disks of the demo build.
fn trace_state(when: &'static str) {
    if !cfg!(feature = "demo") {
        wincore::sysinfo::log_state_later(when);
    }
}

fn selected_row() -> Option<usize> {
    with_app(|a| send(a.c.list, LB_GETCURSEL, 0, 0)).filter(|&i| i >= 0).map(|i| i as usize)
}

fn selected_disk() -> Option<DiskInfo> {
    selected_row().and_then(|i| disks().get(i).map(|r| r.info.clone()))
}

fn select_disk(n: u32) {
    if let Some(i) = disks().iter().position(|r| r.info.number == n) {
        with_app(|a| send(a.c.list, LB_SETCURSEL, i, 0));
    }
    update_buttons();
}

fn draw_disk(d: &DRAWITEMSTRUCT) {
    let rows = disks();
    let Some(r) = rows.get(d.itemID as usize) else { return };
    let page = PAGE.get();
    let style = if r.info.partitions.is_empty() { String::new() } else { format!("   {}", format!("{:?}", r.info.style).to_uppercase()) };
    theme::draw_card(
        d,
        &theme::Card {
            title: &format!("Disk {}   {}", r.info.number, disk_name(&r.info)),
            facts: &format!("{}   {}{style}", fmt_bytes(r.info.size), bus_text(&r.info)),
            note: &card_note(r, page),
            parts: &r.parts,
            size: r.info.size,
            locked: !only_reads(page) && !r.restorable,
        },
    );
}

// ---------------------------------------------------------------- images

/// Fills the image list (searching the drives on a worker thread unless it is already known).
fn load_images(force: bool) {
    let hwnd = with_app(|a| {
        if a.images_loading || (a.images_loaded && !force) {
            return None;
        }
        a.images_loading = true;
        set_text(a.c.images_note, "Searching the drives for backups...");
        Some(a.hwnd as isize)
    })
    .flatten();
    let Some(hwnd) = hwnd else { return };
    update_buttons();
    std::thread::spawn(move || {
        #[cfg(not(feature = "demo"))]
        let v = wincore::images::find_images();
        #[cfg(feature = "demo")]
        let v = demo::images();
        unsafe { PostMessageW(hwnd as HWND, WM_IMAGES, 0, Box::into_raw(Box::new(v)) as isize) };
    });
}

fn show_images(found: Vec<ImageEntry>) {
    with_app(|a| {
        // Files added by hand from places the search does not reach stay in the list.
        let extra: Vec<ImageEntry> = a.images.drain(..).filter(|e| !found.iter().any(|f| f.path == e.path) && e.path.is_file()).collect();
        a.images = found;
        a.images.extend(extra);
        a.images.sort_by_key(|e| std::cmp::Reverse(e.taken_unix));
        a.images_loaded = true;
        a.images_loading = false;
        fill_images(a, 0);
    });
    update_buttons();
}

fn fill_images(a: &App, select: usize) {
    lv_clear(a.c.images);
    for e in &a.images {
        lv_add(a.c.images, &dialogs::image_cells(e));
    }
    lv_select(a.c.images, select);
    if PAGE.get() == Page::Images {
        update_text(a.c.subtitle, subtitle(a, Page::Images));
    }
    set_text(
        a.c.images_note,
        &if a.images.is_empty() {
            "No backups found.".to_string()
        } else {
            match a.images.len() {
                1 => "1 backup found".to_string(),
                n => format!("{n} backups found"),
            }
        },
    );
}

fn selected_image() -> Option<ImageEntry> {
    with_app(|a| lv_selected(a.c.images).and_then(|i| a.images.get(i).cloned())).flatten()
}

/// The explaining lines of a page.
fn subtitle(a: &App, p: Page) -> &'static str {
    if p == Page::Images && a.images_loaded && a.images.is_empty() {
        return "No backups were found (drives are searched 3 folder levels deep). Plug in the drive with your backups and search again, connect a network folder, or add a file.";
    }
    page_text(p, rescue_view()).1
}

const ANY_IMAGE: &[(&str, &str)] =
    &[("Backups (*.cimg; *.mrimg)", "*.cimg;*.mrimg"), ("Image Rescue backups (*.cimg)", "*.cimg"), ("Macrium Reflect backups (*.mrimg)", "*.mrimg"), ("All files", "*.*")];

/// "Add a file...": puts an image from anywhere into the list and selects it.
fn add_image_file(hwnd: HWND) {
    let Some(p) = file_dialog(hwnd, false, "Choose a backup file", ANY_IMAGE, "cimg", "") else { return };
    let e = wincore::images::describe(&p);
    if !e.problem.is_empty() {
        error(hwnd, &format!("{} cannot be read:\n{}", p.display(), e.problem));
        return;
    }
    with_app(|a| {
        a.images.retain(|x| x.path != e.path);
        a.images.insert(0, e);
        fill_images(a, 0);
    });
    update_buttons();
}

/// Image for the Restore page.
fn set_image(e: ImageEntry) {
    with_app(|a| {
        let mut facts = vec![format!("Made on {}", wincore::images::fmt_time(e.taken_unix)), e.source.clone(), e.windows.clone(), fmt_bytes(e.file_bytes), e.note.clone()];
        facts.retain(|f| !f.is_empty());
        set_text(a.c.image, &format!("{}\n{}", e.path.display(), facts.join("   |   ")));
        set_role(a.c.image, Role::Plain);
        a.image = Some(e);
    });
    update_buttons();
}

fn choose_image(hwnd: HWND) -> Option<PathBuf> {
    let p = dialogs::pick_image(hwnd, "Choose the backup to restore")?;
    set_image(wincore::images::describe(&p));
    Some(p)
}

// ---------------------------------------------------------------- pages

fn set_page(p: Page) {
    PAGE.set(p);
    with_app(|a| {
        for (i, h) in a.c.nav.iter().enumerate() {
            set_role(*h, if PAGES[i].0 == p { Role::NavSelected } else { Role::Nav });
        }
        set_text(a.c.title, page_text(p, rescue_view()).0);
        set_text(a.c.subtitle, subtitle(a, p));
        set_text(a.c.disk_label, disk_step(p));
        if p == Page::Activity && a.job.is_none() {
            nav_note(a, "");
        }
        layout(a);
        unsafe { InvalidateRect(a.c.list, std::ptr::null(), 0) };
    });
    if p == Page::Images {
        load_images(false);
    }
    update_buttons();
}

fn update_buttons() {
    let rows = disks();
    with_app(|a| {
        let busy = a.job.is_some();
        let c = &a.c;
        let i = send(c.list, LB_GETCURSEL, 0, 0);
        let sel = if i >= 0 { rows.get(i as usize) } else { None };
        let target = sel.filter(|r| r.restorable);
        let n = |r: Option<&DiskRow>, with: &str, without: &str| match r {
            Some(r) => with.replace('#', &r.info.number.to_string()),
            None => without.to_string(),
        };
        update_text(c.backup, &n(sel, "Back up disk #...", "Back up disk..."));
        update_text(c.clone, &n(sel, "Clone disk #...", "Clone disk..."));
        update_text(c.restore, &n(target, "Restore onto disk #...", "Restore onto disk..."));
        update_text(c.apply, &n(target, "Install Windows on disk #...", "Install Windows..."));
        let t = hint(a, PAGE.get(), &rows, sel);
        if get_text(c.hint) != t {
            set_text(c.hint, &t);
            layout(a); // its height may have changed
        }
        enable(c.refresh, !busy);
        enable(c.backup, !busy && sel.is_some());
        enable(c.clone, !busy && sel.is_some_and(|r| clone_target(&rows, r.info.number)));
        enable(c.format, !busy);
        enable(c.preset, !busy);
        enable(c.choose, !busy);
        enable(c.restore, !busy && target.is_some() && a.image.is_some());
        for h in [c.apply, c.repair, c.hw] {
            enable(h, !busy && target.is_some());
        }
        let img = lv_selected(c.images).and_then(|i| a.images.get(i)).filter(|e| e.problem.is_empty());
        enable(c.img_restore, !busy && img.is_some());
        enable(c.verify, !busy && img.is_some());
        enable(c.browse, !busy && img.is_some_and(|e| !e.mrimg));
        enable(c.import, !busy && img.is_some_and(|e| e.mrimg));
        enable(c.add_file, !busy);
        enable(c.rescan, !busy && !a.images_loading);
        for h in [c.newvhd, c.detach, c.usb, c.net] {
            enable(h, !busy);
        }
        // The command prompt (rescue environment) is useful while a job runs, too.
        enable(c.tool, !busy || wincore::pe::is_winpe());
        // Rescue environment: from the Windows on the chosen disk; otherwise this PC.
        enable(c.savedrv, !busy && (!wincore::pe::is_winpe() || sel.is_some()));
        enable(c.cancel, a.job.as_ref().is_some_and(|j| can_stop(j.kind)));
    });
}

/// Macrium images know two levels; says which one the chosen compression means.
fn update_preset_note() {
    with_app(|a| {
        let (mr, p) = (combo_sel(a.c.format) == 1, combo_sel(a.c.preset));
        set_text(
            a.c.preset_note,
            match (mr, p) {
                (true, 0) => "Opens in Macrium Reflect 8. Saved with Macrium's Medium compression.",
                (true, _) => "Opens in Macrium Reflect 8. Saved with Macrium's High compression.",
                (false, 0) => "Quickest, but the largest file.",
                (false, 1) => "Smaller file, somewhat slower.",
                (false, 2) => "Small file, slower.",
                (false, _) => "Smallest file, much slower.",
            },
        );
    });
}

// ---------------------------------------------------------------- window

const SIDEBAR: f32 = 200.0;

/// Places the controls of the current page and hides the others.
fn layout(a: &App) {
    let mut rc: RECT = unsafe { std::mem::zeroed() };
    unsafe { GetClientRect(a.hwnd, &mut rc) };
    let s = a.scale;
    let px = |v: f32| (v * s).round() as i32;
    let c = &a.c;
    let f = theme::fonts(s);
    let (w, h) = (rc.right, rc.bottom);
    let side = px(SIDEBAR);
    let mut shown: Vec<(HWND, i32, i32, i32, i32)> = Vec::new();
    let mut put = |h: HWND, x: i32, y: i32, w: i32, hh: i32| shown.push((h, x, y, w, hh));

    put(c.brand, px(20.0), px(18.0), side - px(24.0), px(30.0));
    let mut y = px(56.0);
    for (i, n) in c.nav.iter().enumerate() {
        if let Some(g) = GROUPS.iter().position(|g| g.0 == PAGES[i].0) {
            put(c.groups[g], px(20.0), y + px(9.0), side - px(24.0), px(17.0));
            y += px(28.0);
        }
        if PAGES[i].0 == Page::Activity {
            y += px(12.0);
        }
        put(*n, 0, y, side, px(33.0));
        y += px(33.0);
    }
    put(c.place, px(20.0), h - px(54.0), side - px(28.0), px(40.0));

    let m = px(24.0);
    let x = side + m;
    let cw = w - x - m;
    let bh = px(32.0);
    let gap = px(8.0);
    let width = |b: HWND| (theme::text_size(b, &get_text(b), f.body, 4000).0 + px(32.0)).max(px(96.0));
    put(c.title, x, px(16.0), cw, px(32.0));
    let page = PAGE.get();
    if page != Page::Activity {
        put(c.subtitle, x, px(52.0), cw, px(34.0));
    }
    let top = px(94.0);
    let foot = h - px(20.0) - bh;
    // Heading of the disk list with "Reload disks" at its right end, then the list down to `end`.
    let disk_list = |put: &mut dyn FnMut(HWND, i32, i32, i32, i32), y: i32, end: i32| {
        let rw = width(c.refresh);
        put(c.disk_label, x, y + px(5.0), cw - rw - gap, px(20.0));
        put(c.refresh, x + cw - rw, y, rw, px(28.0));
        put(c.list, x, y + px(36.0), cw, end - y - px(36.0));
    };
    // An explanation, centered on the button to its left (at `y`, `bh` high).
    let beside = |put: &mut dyn FnMut(HWND, i32, i32, i32, i32), n: HWND, nx: i32, y: i32, bh: i32| {
        let nw = (x + cw - nx).min(px(560.0));
        let nh = theme::text_size(n, &get_text(n), f.body, nw).1.max(px(16.0));
        put(n, nx, y + (bh - nh) / 2, nw, nh);
    };
    // Main button and the line beside it.
    let main_button = |put: &mut dyn FnMut(HWND, i32, i32, i32, i32), b: HWND, bw: i32| {
        put(b, x, foot, bw, bh);
        beside(put, c.hint, x + bw + px(16.0), foot, bh);
    };
    match page {
        Page::Backup => {
            let opt = foot - px(104.0);
            disk_list(&mut put, top, opt - px(10.0));
            let nw = width(c.net);
            put(c.options_label, x, opt + px(5.0), cw - nw - gap, px(20.0));
            put(c.net, x + cw - nw, opt, nw, px(28.0));
            let y = opt + px(36.0);
            put(c.format_label, x, y + px(4.0), px(60.0), px(20.0));
            put(c.format, x + px(60.0), y, px(200.0), px(200.0));
            put(c.preset_label, x + px(274.0), y + px(4.0), px(82.0), px(20.0));
            put(c.preset, x + px(356.0), y, px(170.0), px(200.0));
            put(c.preset_note, x, y + px(32.0), cw, px(20.0));
            // Fixed widths: room for a two-digit disk number, so nothing moves with the selection.
            main_button(&mut put, c.backup, px(150.0));
        }
        Page::Restore => {
            put(c.image_label, x, top + px(5.0), cw, px(20.0));
            let kw = width(c.choose);
            put(c.image, x, top + px(30.0), cw - kw - px(16.0), px(48.0));
            put(c.choose, x + cw - kw, top + px(30.0), kw, bh);
            disk_list(&mut put, top + px(86.0), foot - px(14.0));
            main_button(&mut put, c.restore, px(180.0));
        }
        Page::Clone => {
            disk_list(&mut put, top, foot - px(14.0));
            main_button(&mut put, c.clone, px(150.0));
        }
        Page::Install => {
            disk_list(&mut put, top, foot - px(14.0));
            main_button(&mut put, c.apply, px(210.0));
        }
        Page::Images => {
            // On top: how to find more files. Below the list: what to do with the chosen one.
            let mut bx = x + cw;
            for b in [c.net, c.add_file, c.rescan] {
                bx -= width(b);
                put(b, bx, top, width(b), px(28.0));
                bx -= gap;
            }
            put(c.images_note, x, top + px(5.0), bx - x, px(20.0));
            put(c.images, x, top + px(36.0), cw, foot - px(34.0) - top - px(36.0));
            put(c.hint, x, foot - px(26.0), cw, px(20.0));
            let mut bx = x;
            for b in [c.img_restore, c.browse, c.verify, c.import] {
                put(b, bx, foot, width(b), bh);
                bx += width(b) + gap;
            }
        }
        Page::Repair => {
            let pe = rescue_view();
            let rows: Vec<(HWND, HWND)> =
                if pe { vec![(c.repair, c.repair_note), (c.hw, c.hw_note), (c.savedrv, c.savedrv_note)] } else { vec![(c.repair, c.repair_note), (c.hw, c.hw_note)] };
            let first = h - px(8.0) - rows.len() as i32 * px(44.0);
            disk_list(&mut put, top, first - px(36.0));
            put(c.hint, x, first - px(28.0), cw, px(20.0));
            for (i, (b, n)) in rows.into_iter().enumerate() {
                let y = first + i as i32 * px(44.0);
                put(b, x, y, px(190.0), bh);
                beside(&mut put, n, x + px(206.0), y, bh);
            }
        }
        Page::Media | Page::Tools => {
            let pe = rescue_view();
            let rows: Vec<(HWND, HWND)> = match (page, pe) {
                (Page::Media, false) => vec![(c.usb, c.usb_note), (c.savedrv, c.savedrv_note), (c.tool, c.tool_note)],
                (Page::Media, true) => vec![(c.usb, c.usb_note)],
                (_, false) => vec![(c.net, c.net_note), (c.newvhd, c.newvhd_note), (c.detach, c.detach_note)],
                (_, true) => vec![(c.net, c.net_note), (c.tool, c.tool_note), (c.newvhd, c.newvhd_note), (c.detach, c.detach_note)],
            };
            for (i, (b, n)) in rows.into_iter().enumerate() {
                let y = top + i as i32 * px(60.0);
                put(b, x, y, px(220.0), px(36.0));
                beside(&mut put, n, x + px(240.0), y, px(36.0));
            }
        }
        Page::Activity => {
            let kw = px(100.0);
            let mut y = px(58.0);
            put(c.headline, x, y, cw, px(38.0));
            y += px(44.0);
            if a.job.is_some() {
                put(c.bar, x, y + px(5.0), cw - kw - px(16.0), px(22.0));
                put(c.cancel, x + cw - kw, y, kw, bh);
                y += px(42.0);
                put(c.detail, x, y, cw, px(38.0));
                y += px(48.0);
            } else if a.has_result {
                let text_h = theme::text_size(c.result, &get_text(c.result), f.body, cw - px(30.0)).1;
                let rh = (text_h + px(14.0)).clamp(px(44.0), ((h - y) / 2).max(px(44.0)));
                put(c.result, x, y, cw, rh);
                y += rh + px(14.0);
            }
            put(c.log_label, x, y, cw, px(20.0));
            y += px(24.0);
            put(c.log, x, y, cw, h - y - px(20.0));
        }
    }
    for child in c.all() {
        match shown.iter().find(|p| p.0 == child) {
            Some(&(h, x, y, w, hh)) => {
                place(h, x, y, w, hh);
                unsafe { ShowWindow(h, SW_SHOWNA) };
            }
            None => unsafe {
                ShowWindow(child, SW_HIDE);
            },
        }
    }
}

impl Ctl {
    fn all(&self) -> Vec<HWND> {
        let mut v = self.nav.clone();
        v.extend(&self.groups);
        v.extend([
            self.brand, self.place, self.title, self.subtitle, self.list, self.refresh, self.hint, self.options_label, self.format_label, self.format, self.preset_label, self.preset,
            self.preset_note, self.backup, self.clone, self.image_label, self.image, self.choose, self.disk_label, self.restore, self.apply, self.images_note,
            self.images, self.img_restore, self.browse, self.verify, self.import, self.add_file, self.rescan, self.repair, self.repair_note, self.hw, self.hw_note,
            self.usb, self.usb_note, self.tool, self.tool_note, self.savedrv, self.savedrv_note, self.net, self.net_note, self.newvhd, self.newvhd_note,
            self.detach, self.detach_note, self.headline, self.bar, self.cancel, self.detail, self.result, self.log_label, self.log,
        ]);
        v
    }

    fn set_fonts(&self, hwnd: HWND, scale: f32) {
        let f = theme::fonts(scale);
        set_font_all(hwnd, f.body);
        for h in [self.brand, self.headline, self.image_label, self.disk_label, self.options_label, self.log_label] {
            send(h, WM_SETFONT, f.bold as usize, 1);
        }
        send(self.title, WM_SETFONT, f.title as usize, 1);
        send(self.log, WM_SETFONT, mono_font(scale) as usize, 1);
        send(self.list, LB_SETITEMHEIGHT, 0, (theme::CARD_HEIGHT * scale).round() as isize);
    }
}

fn create_controls(hwnd: HWND) {
    let scale = dpi_scale(hwnd);
    let pe = rescue_view();
    // Created in tab order: sidebar, then each page from top to bottom.
    let c = Ctl {
        brand: label(hwnd, APP_TITLE),
        groups: GROUPS.iter().map(|g| label(hwnd, g.1)).collect(),
        nav: PAGES.iter().enumerate().map(|(i, p)| button(hwnd, p.1, ID_NAV + i as i32)).collect(),
        place: label(hwnd, if pe { "Started from rescue USB\nClosing restarts the PC" } else { "Running in Windows" }),
        title: label(hwnd, ""),
        subtitle: label(hwnd, ""),
        image_label: label(hwnd, "1.  Choose the backup to restore"),
        image: label(hwnd, "No backup chosen yet."),
        choose: button(hwnd, "Choose backup...", ID_CHOOSE),
        disk_label: label(hwnd, ""),
        refresh: button(hwnd, "Reload disks", ID_REFRESH),
        list: child(
            hwnd,
            "LISTBOX",
            "",
            WS_TABSTOP | WS_VSCROLL | (LBS_NOTIFY | LBS_OWNERDRAWFIXED | LBS_HASSTRINGS | LBS_NOINTEGRALHEIGHT) as u32,
            0,
            ID_LIST,
        ),
        options_label: label(hwnd, "2.  Choose how to save it"),
        format_label: label(hwnd, "File type:"),
        format: combo(hwnd, ID_FORMAT),
        preset_label: label(hwnd, "Compression:"),
        preset: combo(hwnd, ID_PRESET),
        preset_note: label(hwnd, ""),
        backup: button(hwnd, "Back up disk...", ID_BACKUP),
        hint: label(hwnd, ""),
        clone: button(hwnd, "Clone disk...", ID_CLONE),
        restore: button(hwnd, "Restore onto disk...", ID_RESTORE),
        apply: button(hwnd, "Install Windows...", ID_APPLY),
        images_note: label(hwnd, ""),
        images: lv_create(hwnd, ID_IMAGES),
        img_restore: button(hwnd, "Restore...", ID_IMG_RESTORE),
        browse: button(hwnd, "View files inside...", ID_BROWSE),
        verify: button(hwnd, "Check for damage", ID_VERIFY),
        import: button(hwnd, "Convert to .cimg...", ID_IMPORT),
        add_file: button(hwnd, "Add a file...", ID_ADDFILE),
        rescan: button(hwnd, "Search again", ID_RESCAN),
        repair: button(hwnd, "Rebuild boot files...", ID_REPAIR),
        repair_note: label(hwnd, "Try this first: when Windows no longer starts after a restore, a clone or a disk change."),
        hw: button(hwnd, "Add drivers for this PC...", ID_HW),
        hw_note: label(hwnd, "When the Windows came from another PC: lets it start with this PC's storage controller and other hardware."),
        usb: button(hwnd, "Create or update rescue USB...", ID_USB),
        usb_note: label(hwnd, "Makes a USB stick that starts this PC or another one. There is room for your backups on it, too. Updating an existing rescue stick keeps the backups on it."),
        savedrv: button(hwnd, "Copy drivers to rescue USB...", ID_SAVEDRV),
        savedrv_note: label(
            hwnd,
            if pe {
                "Copies the storage and network drivers of the chosen disk's Windows to the rescue stick, for \"Add drivers for this PC\"."
            } else {
                "Copies this PC's storage and network drivers to the rescue stick, so its disks and network work after starting from the stick."
            },
        ),
        net: button(hwnd, "Connect network folder...", ID_NET),
        net_note: label(hwnd, "Connects a shared folder on another computer or a NAS, to save backups there or restore from it."),
        tool: button(hwnd, if pe { "Command prompt" } else { "Create rescue ISO file..." }, ID_TOOL),
        tool_note: label(hwnd, if pe { "Opens a command window (diskpart, notepad and other tools)." } else { "The same rescue system as a file, for a virtual machine or to write to a stick later." }),
        newvhd: button(hwnd, "Create a virtual disk...", ID_NEWVHD),
        newvhd_note: label(hwnd, "Makes an empty disk inside a file (.vhdx). Use it to try a restore or a clone without touching a real disk."),
        detach: button(hwnd, "Detach a virtual disk...", ID_DETACH),
        detach_note: label(hwnd, "Closes a virtual disk, also one opened with \"View files inside\". Its file can then be deleted or used in Hyper-V."),
        headline: label(hwnd, "No task is running."),
        bar: progress_bar(hwnd),
        cancel: button(hwnd, "Stop...", ID_CANCEL),
        detail: label(hwnd, ""),
        result: edit(hwnd, "", 0, true),
        log_label: label(hwnd, "Log"),
        log: edit(hwnd, "", 0, true),
    };
    let px = |v: f32| (v * scale) as i32;
    lv_columns(c.images, &dialogs::IMAGE_COLUMNS.map(|(n, w)| (n, px(w))));
    combo_set(c.format, &["Image Rescue (.cimg)".into(), "Macrium Reflect (.mrimg)".into()], 0);
    combo_set(c.preset, &["Fast".into(), "Balanced".into(), "Maximum (recommended)".into(), "Ultra".into()], 2);
    set_role(c.brand, Role::SideTitle);
    set_role(c.place, Role::SideMuted);
    for g in &c.groups {
        set_role(*g, Role::SideMuted);
    }
    set_role(c.title, Role::Title);
    for h in [c.subtitle, c.hint, c.preset_note, c.images_note, c.repair_note, c.hw_note, c.usb_note, c.savedrv_note, c.net_note, c.tool_note, c.newvhd_note, c.detach_note, c.image] {
        set_role(h, Role::Muted);
    }
    for h in [c.backup, c.restore, c.clone, c.apply, c.img_restore, c.usb] {
        set_role(h, Role::Primary);
    }
    c.set_fonts(hwnd, scale);
    if pe {
        append_line(c.log, "Image Rescue - development build, rescue environment (Windows PE). Restores onto real disks are allowed here; the disk number must be typed to confirm. Closing this window restarts the computer.");
    } else {
        append_line(c.log, "Image Rescue - development build. On a running Windows, restores are only allowed onto virtual disks (VHD/VHDX); restore real disks from the rescue USB.");
    }
    APP.with(|a| {
        *a.borrow_mut() = Some(App { hwnd, c, job: None, scale, image: None, images: Vec::new(), images_loaded: false, images_loading: false, has_result: false })
    });
    update_preset_note();
    // The rescue stick is booted to restore; on Windows the usual task is a backup.
    set_page(if pe { Page::Restore } else { Page::Backup });
}

fn on_command(hwnd: HWND, id: i32, code: u32) {
    match id {
        ID_LIST if code == LBN_SELCHANGE => update_buttons(),
        ID_FORMAT | ID_PRESET if code == CBN_SELCHANGE => update_preset_note(),
        ID_LIST | ID_FORMAT | ID_PRESET => {}
        ID_REFRESH => refresh_disks(),
        ID_BACKUP => act_backup(hwnd),
        ID_CLONE => act_clone(hwnd),
        ID_REPAIR => act_repair(hwnd),
        ID_HW => act_hw(hwnd),
        ID_USB => act_usb(hwnd),
        ID_NET => {
            dialogs::network_folder(hwnd);
            // Images on a newly connected folder should show up.
            with_app(|a| a.images_loaded = false);
            if PAGE.get() == Page::Images {
                load_images(false);
            }
        }
        ID_SAVEDRV => act_savedrv(hwnd),
        ID_CHOOSE => {
            choose_image(hwnd);
        }
        ID_RESTORE => act_restore(hwnd),
        ID_NEWVHD => act_newvhd(hwnd),
        ID_DETACH => act_detach(hwnd),
        ID_APPLY => act_apply(hwnd),
        ID_RESCAN => load_images(true),
        ID_ADDFILE => add_image_file(hwnd),
        ID_VERIFY | ID_IMPORT | ID_BROWSE | ID_IMG_RESTORE => {
            let Some(e) = selected_image() else { return };
            match id {
                ID_VERIFY => act_verify(e.path),
                ID_IMPORT => act_import(hwnd, e.path),
                ID_BROWSE => act_browse(hwnd, e.path),
                _ => {
                    set_image(e);
                    set_page(Page::Restore);
                }
            }
        }
        ID_TOOL => act_tool(hwnd),
        ID_CANCEL => act_cancel(hwnd),
        n if n >= ID_NAV && n < ID_NAV + PAGES.len() as i32 => set_page(PAGES[(n - ID_NAV) as usize].0),
        _ => {}
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if let Some(r) = theme::paint_message(msg, wp, lp) {
        return r;
    }
    match msg {
        WM_CREATE => {
            create_controls(hwnd);
            PostMessageW(hwnd, WM_STARTED, 0, 0);
            0
        }
        WM_STARTED => {
            let h = hwnd as isize;
            refresh_disks();
            if !cfg!(feature = "demo") {
                std::thread::spawn(move || {
                    let text = trace::path().map_or("no session log: no place to write it (rescue stick not found)".into(), |p| format!("session log: {}", p.display()));
                    let b = Box::new(text);
                    PostMessageW(h as HWND, WM_JOB_MESSAGE, 0, Box::into_raw(b) as isize);
                });
            }
            if wincore::pe::is_winpe() {
                start_driver_load();
            }
            #[cfg(feature = "demo")]
            demo::show(hwnd);
            0
        }
        WM_ERASEBKGND => {
            let mut rc: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut rc);
            let side = (SIDEBAR * dpi_scale(hwnd)).round() as i32;
            theme::fill(wp as HDC, &RECT { right: side, ..rc }, theme::SIDE);
            theme::fill(wp as HDC, &RECT { left: side, ..rc }, theme::WHITE);
            1
        }
        WM_DRAWITEM => {
            if wp == ID_LIST as usize {
                draw_disk(&*(lp as *const DRAWITEMSTRUCT));
            }
            1
        }
        WM_SIZE => {
            with_app(|a| layout(a));
            0
        }
        WM_GETMINMAXINFO => {
            let mm = &mut *(lp as *mut MINMAXINFO);
            let s = dpi_scale(hwnd);
            mm.ptMinTrackSize = POINT { x: (840.0 * s) as i32, y: (600.0 * s) as i32 };
            0
        }
        WM_DPICHANGED => {
            let r = &*(lp as *const RECT);
            with_app(|a| {
                a.scale = dpi_scale(hwnd);
                a.c.set_fonts(hwnd, a.scale);
            });
            SetWindowPos(hwnd, null_hwnd(), r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
            with_app(|a| layout(a));
            0
        }
        WM_NOTIFY => {
            let nm = &*(lp as *const NMHDR);
            if nm.idFrom == ID_IMAGES as usize && nm.code == LVN_ITEMCHANGED {
                update_buttons();
            }
            0
        }
        WM_COMMAND => {
            trace_control(hwnd, wp, lp);
            on_command(hwnd, (wp & 0xFFFF) as i32, ((wp >> 16) & 0xFFFF) as u32);
            0
        }
        WM_JOB_PROGRESS | WM_JOB_MESSAGE | WM_JOB_DAMAGE | WM_JOB_DONE | WM_IMAGES => {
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
                    show_line(&b);
                }
                WM_JOB_DAMAGE => {
                    let b = Box::from_raw(lp as *mut (imgcore::DamageStatus, Arc<imgcore::Damage>));
                    on_damage(hwnd, b.0, b.1);
                }
                WM_IMAGES => show_images(*Box::from_raw(lp as *mut Vec<ImageEntry>)),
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
                    let q = Ask {
                        title: "Restart the PC?",
                        body: "Closing Image Rescue ends the rescue environment and restarts the PC. Remove the rescue stick if the PC should start from its own disk.",
                        warnings: &[],
                        yes: "Close and restart",
                        no: "Stay here",
                        danger: false,
                    };
                    if !wincore::pe::is_winpe() || ask(hwnd, &q) {
                        DestroyWindow(hwnd);
                    }
                }
                Some(k) if !can_stop(k) => info(hwnd, "Please wait for the current task to finish."),
                Some(k) => {
                    let (title, body, _) = stop_question(k);
                    if ask(hwnd, &Ask { title, body, warnings: &[], yes: "Stop and close", no: "Keep running", danger: true }) {
                        let running = with_app(|a| {
                            if let Some(j) = &mut a.job {
                                j.cancel.store(true, Ordering::Relaxed);
                                j.close_after = true;
                                set_text(a.c.detail, "Stopping...");
                            }
                            a.job.is_some()
                        });
                        // It finished while the question was open: nothing to wait for.
                        if running == Some(false) {
                            PostMessageW(hwnd, WM_CLOSE, 0, 0);
                        }
                    }
                }
            }
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        WM_DEVICECHANGE => {
            devices_changed(wp);
            1
        }
        WM_POWERBROADCAST => {
            // 4: going to sleep, 7 and 18: back, 10: battery or mains.
            trace::line("power", &format!("event={wp}"));
            1
        }
        WM_ENDSESSION => {
            if wp != 0 {
                trace::end(&format!("Windows shuts down or signs out, job_running={}", trace::job_runs() as u8));
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// Disks and drive letters after something was plugged in or out, or a volume came or went. Only
/// counts them: a closer look could disturb a job that locks volumes.
fn devices_changed(event: usize) {
    thread_local! {
        static SEEN: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    }
    let letters: String = wincore::pe::drive_letters().into_iter().collect();
    let now = format!("letters={letters} disks={}", wincore::disk::numbers().iter().map(|n| n.to_string()).collect::<Vec<_>>().join(","));
    SEEN.with(|s| {
        if *s.borrow() != now {
            trace::line("plug", &format!("event={event:#x} {now}"));
            *s.borrow_mut() = now;
        }
    });
}

/// A panic ends the program (panic = "abort"); in the rescue environment that also restarts the
/// PC. Keep the reason: a file in %TEMP% and the log folder, and a message box before the end.
fn crash_hook() {
    std::panic::set_hook(Box::new(|info| {
        let msg = format!("Image Rescue stopped because of a program error:\n{info}\n\nPlease report this text.");
        trace::last_words("PANIC", &info.to_string());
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
    if !cfg!(feature = "demo") {
        trace::begin("gui");
        trace::catch_crashes();
    }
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
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassExW(&wc);
        dialogs::register();
        ask::register();
        let title = wide(&if wincore::pe::is_winpe() { format!("{APP_TITLE} (rescue environment)") } else { APP_TITLE.to_string() });
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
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
            trace::line("retry", t);
            let b = Box::new(format!("warning: {t}"));
            PostMessageW(h as HWND, WM_JOB_MESSAGE, 0, Box::into_raw(b) as isize);
        }));
        // Size for the monitor's DPI.
        let s = dpi_scale(hwnd);
        let mut work: RECT = std::mem::zeroed();
        SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut work as *mut RECT as *mut _, 0);
        let (ww, wh) = ((1120.0 * s) as i32, (740.0 * s) as i32);
        if ww > work.right - work.left || wh > work.bottom - work.top {
            // Small screen (the rescue environment often runs at 1024 x 768): use all of it.
            ShowWindow(hwnd, SW_MAXIMIZE);
        } else {
            SetWindowPos(hwnd, null_hwnd(), 0, 0, ww, wh, SWP_NOMOVE | SWP_NOZORDER);
            ShowWindow(hwnd, SW_SHOW);
        }
        SetFocus(with_app(|a| a.c.nav[PAGE.get() as usize]).unwrap_or(null_hwnd()));
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            if msg.message == WM_KEYDOWN && msg.wParam == VK_F5 as usize && with_app(|a| a.job.is_none()) == Some(true) {
                refresh_disks();
                continue;
            }
            if IsDialogMessageW(hwnd, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
    trace::end("closed by the user");
}
