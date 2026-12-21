//! Image Rescue GUI: a sidebar of tasks (back up, restore, images, repair, rescue media, tools)
//! and an activity page for the running job. All disk work goes through `wincore::jobs` (same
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
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::{InvalidateRect, HDC};
use windows_sys::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED};
use windows_sys::Win32::UI::Controls::{
    InitCommonControlsEx, DRAWITEMSTRUCT, ICC_LISTVIEW_CLASSES, ICC_PROGRESS_CLASS, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX, LVN_ITEMCHANGED, NMHDR, PBM_SETPOS,
};
use windows_sys::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{SetFocus, VK_F5};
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
const WM_IMAGES: u32 = WM_APP + 4;
const WM_STARTED: u32 = WM_APP + 10;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Page {
    Backup,
    Restore,
    Images,
    Repair,
    Media,
    Tools,
    Activity,
}

const PAGES: [(Page, &str); 7] = [
    (Page::Backup, "Back up"),
    (Page::Restore, "Restore"),
    (Page::Images, "Images"),
    (Page::Repair, "Repair"),
    (Page::Media, "Rescue media"),
    (Page::Tools, "Tools"),
    (Page::Activity, "Activity"),
];

/// Title and one or two explaining lines.
fn page_text(p: Page, pe: bool) -> (&'static str, &'static str) {
    match p {
        Page::Backup => ("Back up a disk", "Choose a disk. It is saved into one compressed image file (only the space in use), and the image is checked afterwards. The disk is only read."),
        Page::Restore if pe => ("Restore an image", "Choose an image and the disk to put it on. Everything on that disk is overwritten; you see a full summary before anything is written."),
        Page::Restore => (
            "Restore an image",
            "On a running Windows only virtual disks can be restored onto. To restore a real disk, start the PC from a rescue USB (see Rescue media).",
        ),
        Page::Images => ("Images", "Backup images found on this PC's drives and connected network folders, newest first."),
        Page::Repair if pe => ("Repair a disk that does not start", "Choose the disk with the Windows to repair. You see what will change before anything is written."),
        Page::Repair => (
            "Repair a disk that does not start",
            "On a running Windows only virtual disks can be repaired. To repair a real disk, start the PC from a rescue USB (see Rescue media).",
        ),
        Page::Media => ("Rescue media", "A USB stick that starts the PC without its Windows, to restore or repair its disks. Make one before you need it."),
        Page::Tools => ("Tools", "Network folders and virtual disks."),
        Page::Activity => ("Activity", ""),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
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

/// Jobs that only read or finish by themselves have no way to stop early.
pub fn can_stop(k: JobKind) -> bool {
    !matches!(k, JobKind::Verify | JobKind::Drivers)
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
    nav: Vec<HWND>,
    title: HWND,
    subtitle: HWND,
    list: HWND,
    refresh: HWND,
    // Back up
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
    with_app(|a| append_line(a.c.log, text));
}

/// Sets the text only if it differs (no flicker on every progress step).
fn update_text(h: HWND, s: &str) {
    if get_text(h) != s {
        set_text(h, s);
    }
}

fn nav_note(a: &App, note: &str) {
    update_text(a.c.nav[Page::Activity as usize], &if note.is_empty() { "Activity".to_string() } else { format!("Activity\t{note}") });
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
    std::thread::spawn(move || {
        unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) };
        let ui = GuiUi { hwnd, cancel, last: Mutex::new((None, Instant::now())) };
        let r = f(&ui);
        unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
        let b = Box::new((kind, r));
        unsafe { PostMessageW(hwnd as HWND, WM_JOB_DONE, 0, Box::into_raw(b) as isize) };
    });
}

/// Progress line for a stage: (what is happening, percent if known).
fn progress_text(stage: Stage, done: u64, total: u64, el: f64) -> (String, Option<f64>) {
    let pct = done as f64 * 100.0 / total.max(1) as f64;
    match stage {
        Stage::Plan => ("Planning: taking a snapshot and reading which parts of the disk are in use...".into(), None),
        Stage::Grow => ("Extending the partition...".into(), None),
        Stage::Apply => (format!("Applying the Windows image: {:.1}%\nElapsed {}", done as f64 / 10.0, fmt_dur(el)), Some(done as f64 / 10.0)),
        Stage::Rescue => (format!("Building the rescue media: step {} of {}...", (done + 1).min(total), total), Some(pct)),
        _ => {
            let rate = done as f64 / el.max(0.001);
            let eta = if done > 0 && total > done { fmt_dur((total - done) as f64 / rate) } else { "calculating...".into() };
            let what = match stage {
                Stage::Backup => "Backing up",
                Stage::Verify => "Verifying",
                Stage::Usb => "Writing the rescue USB",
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
        let pos = if total > 0 { (done as u128 * 1000 / total as u128) as usize } else { 0 };
        let (text, pct) = progress_text(stage, done, total, j.stage_start.elapsed().as_secs_f64());
        send(a.c.bar, PBM_SETPOS, pos, 0);
        update_text(a.c.detail, &text);
        nav_note(a, &pct.map(|p| format!("{}%", p.clamp(0.0, 100.0) as u32)).unwrap_or_else(|| "...".into()));
    });
}

fn on_done(kind: JobKind, r: Result<String, String>) {
    let offer = HW_OFFER.lock().unwrap().take();
    let bad = BAD_OFFER.lock().unwrap().take();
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
        set_text(a.c.headline, &format!("{}: {}", if warned { "Done, with warnings" } else { head }, get_text(a.c.headline)));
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
    if let Some((n, out, preset, mr)) = bad.filter(|_| !ok) {
        let body = format!(
            "Disk {n} has areas that cannot be read, so it may be failing. The backup can be made again without them: \
             everything that can be read is saved, the unreadable places are stored as zeros and listed in the result."
        );
        if ask(hwnd, &Ask { title: "Go on without the unreadable sectors?", body: &body, warnings: &[], yes: "Back up again", no: "Not now", danger: false }) {
            start_backup(n, out, preset, mr, true);
        }
        return;
    }
    if let (true, Some(n), JobKind::Restore | JobKind::Clone) = (ok, offer, kind) {
        let body = format!(
            "The disk was written, but the Windows on disk {n} may not start on this PC (the warnings are on the Activity page).\n\n\
             \"New hardware\" makes it start on this PC's storage controllers and adds the drivers from the rescue stick's drivers folder, \
             including those saved from the disk before it was overwritten. You see what will change before anything is written."
        );
        if ask(hwnd, &Ask { title: "Prepare this Windows for the PC?", body: &body, warnings: &[], yes: "Open New hardware", no: "Not now", danger: false }) {
            open_hw(hwnd, n);
        }
    }
}

/// Restore / clone ended with boot warnings for disk n: offer "New hardware" (set on the worker thread).
static HW_OFFER: Mutex<Option<u32>> = Mutex::new(None);

/// A backup stopped at an unreadable sector: offer to repeat it without those sectors.
pub static BAD_OFFER: Mutex<Option<(u32, PathBuf, wincore::jobs::Preset, u8)>> = Mutex::new(None);

// ---------------------------------------------------------------- disks

#[cfg_attr(feature = "demo", allow(dead_code))]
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
    if page != Page::Backup {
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
            locked: page != Page::Backup && !r.restorable,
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
        set_text(a.c.images_note, "Searching the drives for images...");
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
        a.images.sort_by(|x, y| y.taken_unix.cmp(&x.taken_unix));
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
    set_text(
        a.c.images_note,
        &if a.images.is_empty() {
            "No images found (searched 3 folder levels deep). Plug in the drive with your images and search again, connect a network folder, or add a file.".to_string()
        } else {
            match a.images.len() {
                1 => "1 image found".to_string(),
                n => format!("{n} images found"),
            }
        },
    );
}

fn selected_image() -> Option<ImageEntry> {
    with_app(|a| lv_selected(a.c.images).and_then(|i| a.images.get(i).cloned())).flatten()
}

const ANY_IMAGE: &[(&str, &str)] =
    &[("Disk images (*.cimg; *.mrimg)", "*.cimg;*.mrimg"), ("Image Rescue images (*.cimg)", "*.cimg"), ("Macrium Reflect images (*.mrimg)", "*.mrimg"), ("All files", "*.*")];

/// "Add a file...": puts an image from anywhere into the list and selects it.
fn add_image_file(hwnd: HWND) {
    let Some(p) = file_dialog(hwnd, false, "Choose an image", ANY_IMAGE, "cimg", "") else { return };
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
        let mut facts = vec![format!("Taken {}", wincore::images::fmt_time(e.taken_unix)), e.source.clone(), e.windows.clone(), fmt_bytes(e.file_bytes)];
        facts.retain(|f| !f.is_empty());
        set_text(a.c.image, &format!("{}\n{}", e.path.display(), facts.join("   |   ")));
        set_role(a.c.image, Role::Plain);
        a.image = Some(e);
    });
    update_buttons();
}

fn choose_image(hwnd: HWND) -> Option<PathBuf> {
    let p = dialogs::pick_image(hwnd, "Choose the image to restore", true)?;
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
        let (t, s) = page_text(p, wincore::pe::is_winpe());
        set_text(a.c.title, t);
        set_text(a.c.subtitle, s);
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
        update_text(c.restore, &n(target, "Restore image to disk #...", "Restore image to disk..."));
        enable(c.refresh, !busy);
        enable(c.backup, !busy && sel.is_some());
        enable(c.clone, !busy && sel.is_some());
        enable(c.format, !busy);
        enable(c.preset, !busy);
        enable(c.choose, !busy);
        for h in [c.restore, c.apply, c.repair, c.hw] {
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
                (false, 0) => "Fast: quickest backup, larger file.",
                (false, 1) => "Balanced: smaller file, somewhat slower.",
                (false, 2) => "Maximum: small file, slower. Recommended.",
                (false, _) => "Ultra: smallest file, much slower.",
            },
        );
    });
}

// ---------------------------------------------------------------- window

const SIDEBAR: f32 = 184.0;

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
    for (i, n) in c.nav.iter().enumerate() {
        put(*n, 0, px(66.0) + i as i32 * px(38.0), side, px(38.0));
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
    match page {
        Page::Backup => {
            let opt = foot - px(72.0);
            put(c.list, x, top, cw, opt - px(12.0) - top);
            put(c.format_label, x, opt + px(4.0), px(56.0), px(20.0));
            put(c.format, x + px(56.0), opt, px(220.0), px(200.0));
            put(c.preset_label, x + px(296.0), opt + px(4.0), px(84.0), px(20.0));
            put(c.preset, x + px(380.0), opt, px(120.0), px(200.0));
            put(c.preset_note, x, opt + px(34.0), cw, px(20.0));
            // Room for a two-digit disk number, so the buttons do not move with the selection.
            let (bw, kw) = (px(170.0), px(140.0));
            put(c.backup, x, foot, bw, bh);
            put(c.clone, x + bw + gap, foot, kw, bh);
            put(c.refresh, x + cw - width(c.refresh), foot, width(c.refresh), bh);
        }
        Page::Restore => {
            put(c.image_label, x, top, cw, px(20.0));
            let kw = width(c.choose);
            put(c.image, x, top + px(24.0), cw - kw - px(16.0), px(48.0));
            put(c.choose, x + cw - kw, top + px(24.0), kw, bh);
            let y = top + px(82.0);
            put(c.disk_label, x, y, cw, px(20.0));
            put(c.list, x, y + px(24.0), cw, foot - px(14.0) - y - px(24.0));
            let (bw, kw) = (px(210.0), width(c.apply));
            put(c.restore, x, foot, bw, bh);
            put(c.apply, x + bw + gap, foot, kw, bh);
            put(c.refresh, x + cw - width(c.refresh), foot, width(c.refresh), bh);
        }
        Page::Images => {
            let row2 = foot;
            put(c.images_note, x, px(76.0), cw, px(20.0));
            put(c.images, x, top + px(8.0), cw, row2 - px(14.0) - top - px(8.0));
            let mut bx = x;
            for b in [c.img_restore, c.browse, c.verify, c.import] {
                put(b, bx, row2, width(b), bh);
                bx += width(b) + gap;
            }
            let mut bx = x + cw;
            for b in [c.rescan, c.add_file] {
                bx -= width(b);
                put(b, bx, row2, width(b), bh);
                bx -= gap;
            }
        }
        Page::Repair => {
            let pe = wincore::pe::is_winpe();
            let rows: Vec<(HWND, HWND)> =
                if pe { vec![(c.repair, c.repair_note), (c.hw, c.hw_note), (c.savedrv, c.savedrv_note)] } else { vec![(c.repair, c.repair_note), (c.hw, c.hw_note)] };
            let first = h - px(8.0) - rows.len() as i32 * px(44.0);
            let rw = width(c.refresh);
            put(c.refresh, x + cw - rw, first, rw, bh);
            put(c.list, x, top, cw, first - px(14.0) - top);
            for (i, (b, n)) in rows.into_iter().enumerate() {
                let y = first + i as i32 * px(44.0);
                put(b, x, y, px(170.0), bh);
                put(n, x + px(186.0), y, cw - px(202.0) - rw, px(34.0));
            }
        }
        Page::Media | Page::Tools => {
            let pe = wincore::pe::is_winpe();
            let rows: Vec<(HWND, HWND)> = match (page, pe) {
                (Page::Media, false) => vec![(c.usb, c.usb_note), (c.savedrv, c.savedrv_note), (c.tool, c.tool_note)],
                (Page::Media, true) => vec![(c.usb, c.usb_note)],
                (_, false) => vec![(c.net, c.net_note), (c.newvhd, c.newvhd_note), (c.detach, c.detach_note)],
                (_, true) => vec![(c.net, c.net_note), (c.tool, c.tool_note), (c.newvhd, c.newvhd_note), (c.detach, c.detach_note)],
            };
            for (i, (b, n)) in rows.into_iter().enumerate() {
                let y = top + i as i32 * px(76.0);
                put(b, x, y, px(190.0), px(36.0));
                put(n, x + px(210.0), y, (cw - px(210.0)).min(px(560.0)), px(64.0));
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
        v.extend([
            self.brand, self.place, self.title, self.subtitle, self.list, self.refresh, self.format_label, self.format, self.preset_label, self.preset,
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
        for h in [self.brand, self.headline, self.image_label, self.disk_label, self.log_label] {
            send(h, WM_SETFONT, f.bold as usize, 1);
        }
        send(self.title, WM_SETFONT, f.title as usize, 1);
        send(self.log, WM_SETFONT, mono_font(scale) as usize, 1);
        send(self.list, LB_SETITEMHEIGHT, 0, (theme::CARD_HEIGHT * scale).round() as isize);
    }
}

fn create_controls(hwnd: HWND) {
    let scale = dpi_scale(hwnd);
    let pe = wincore::pe::is_winpe();
    // Created in tab order: sidebar, then each page from top to bottom.
    let c = Ctl {
        brand: label(hwnd, APP_TITLE),
        nav: PAGES.iter().enumerate().map(|(i, p)| button(hwnd, p.1, ID_NAV + i as i32)).collect(),
        place: label(hwnd, if pe { "Rescue environment\nClosing restarts the PC" } else { "Running in Windows" }),
        title: label(hwnd, ""),
        subtitle: label(hwnd, ""),
        image_label: label(hwnd, "1.  Image"),
        image: label(hwnd, "No image chosen yet."),
        choose: button(hwnd, "Choose image...", ID_CHOOSE),
        disk_label: label(hwnd, "2.  Disk to overwrite"),
        list: child(
            hwnd,
            "LISTBOX",
            "",
            WS_TABSTOP | WS_VSCROLL | (LBS_NOTIFY | LBS_OWNERDRAWFIXED | LBS_HASSTRINGS | LBS_NOINTEGRALHEIGHT) as u32,
            0,
            ID_LIST,
        ),
        format_label: label(hwnd, "Format:"),
        format: combo(hwnd, ID_FORMAT),
        preset_label: label(hwnd, "Compression:"),
        preset: combo(hwnd, ID_PRESET),
        preset_note: label(hwnd, ""),
        backup: button(hwnd, "Back up disk...", ID_BACKUP),
        clone: button(hwnd, "Clone disk...", ID_CLONE),
        restore: button(hwnd, "Restore image to disk...", ID_RESTORE),
        apply: button(hwnd, "Apply Windows image...", ID_APPLY),
        images_note: label(hwnd, ""),
        images: lv_create(hwnd, ID_IMAGES),
        img_restore: button(hwnd, "Restore...", ID_IMG_RESTORE),
        browse: button(hwnd, "Browse files...", ID_BROWSE),
        verify: button(hwnd, "Verify", ID_VERIFY),
        import: button(hwnd, "Convert to .cimg...", ID_IMPORT),
        add_file: button(hwnd, "Add a file...", ID_ADDFILE),
        rescan: button(hwnd, "Search again", ID_RESCAN),
        refresh: button(hwnd, "Refresh", ID_REFRESH),
        repair: button(hwnd, "Repair boot...", ID_REPAIR),
        repair_note: label(hwnd, "Rebuilds the boot files, for a Windows that no longer starts after a restore, clone or disk change."),
        hw: button(hwnd, "New hardware...", ID_HW),
        hw_note: label(hwnd, "Makes a Windows that came from another PC start on this one: storage controllers and drivers."),
        usb: button(hwnd, "Create rescue USB...", ID_USB),
        usb_note: label(hwnd, "Writes a USB stick that starts this PC or another one. The rest of the stick can hold your images. An existing rescue stick can be updated and keeps its images."),
        savedrv: button(hwnd, "Save drivers to stick", ID_SAVEDRV),
        savedrv_note: label(
            hwnd,
            if pe {
                "Copies the storage and network drivers of the chosen disk's Windows to the rescue stick."
            } else {
                "Copies this PC's storage and network drivers to the rescue stick, so the rescue environment sees its disks and network."
            },
        ),
        net: button(hwnd, "Network folder...", ID_NET),
        net_note: label(hwnd, "Connects a shared folder on another computer or a NAS, to save images there or restore from it."),
        tool: button(hwnd, if pe { "Command prompt" } else { "Create rescue ISO..." }, ID_TOOL),
        tool_note: label(hwnd, if pe { "Opens a command window (diskpart, notepad and other tools)." } else { "The same rescue environment as a file, for a virtual machine or to write to a stick later." }),
        newvhd: button(hwnd, "New test virtual disk...", ID_NEWVHD),
        newvhd_note: label(hwnd, "Creates an empty virtual disk (.vhdx) and attaches it, to try a restore without touching a real disk."),
        detach: button(hwnd, "Detach test virtual disk...", ID_DETACH),
        detach_note: label(hwnd, "Detaches a virtual disk, also one opened with \"Browse files\". The file can then be deleted or used in Hyper-V."),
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
    combo_set(c.preset, &["Fast".into(), "Balanced".into(), "Maximum".into(), "Ultra".into()], 2);
    set_role(c.brand, Role::SideTitle);
    set_role(c.place, Role::SideMuted);
    set_role(c.title, Role::Title);
    for h in [c.subtitle, c.preset_note, c.images_note, c.repair_note, c.hw_note, c.usb_note, c.savedrv_note, c.net_note, c.tool_note, c.newvhd_note, c.detach_note, c.image] {
        set_role(h, Role::Muted);
    }
    for h in [c.backup, c.restore, c.img_restore, c.usb] {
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
            refresh_disks();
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
            mm.ptMinTrackSize = POINT { x: (800.0 * s) as i32, y: (580.0 * s) as i32 };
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
            on_command(hwnd, (wp & 0xFFFF) as i32, ((wp >> 16) & 0xFFFF) as u32);
            0
        }
        WM_JOB_PROGRESS | WM_JOB_MESSAGE | WM_JOB_DONE | WM_IMAGES => {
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
}
