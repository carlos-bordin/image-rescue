//! Modal windows: restore, clone and other confirmations, rescue media, network folder, image list.

use crate::w::*;
use std::any::Any;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use wincore::jobs::{fmt_bytes, ClonePrep, RestorePrep};
use windows_sys::Win32::Foundation::*;
use crate::theme::{self, Role};
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow;

const CLASS: &str = "ImageRescueDialog";

const ID_OK: i32 = 1;
const ID_CANCEL: i32 = 2;
const ID_GROW: i32 = 300;
const ID_BROWSE: i32 = 301;
const ID_MATCH: i32 = 302;
const ID_TYPED: i32 = 304;
const ID_TARGET: i32 = 306;
/// Clone dialog: no target chosen yet (placeholder entry of the target list).
const NO_TARGET: u32 = u32::MAX;
const EN_CHANGE: u32 = 0x0300;
/// A list view row was double-clicked (sent to `Dialog::command`).
const ID_DBLCLK: i32 = 399;

trait Dialog: Any {
    fn create(&mut self, h: HWND);
    fn layout(&self, w: i32, h: i32, s: f32);
    /// Returns true to close the dialog.
    fn command(&mut self, h: HWND, id: i32, code: u32) -> bool;
    fn into_any(self: Box<Self>) -> Box<dyn Any>;
    /// After the UI font is set (e.g. monospace for summaries).
    fn fonts(&mut self, _s: f32) {}
    /// The OK button overwrites a disk (drawn red).
    fn danger(&self) -> bool {
        false
    }
}

thread_local! {
    static DLG: RefCell<Option<Box<dyn Dialog>>> = const { RefCell::new(None) };
}

unsafe extern "system" fn proc_(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // Before the dialog state: these arrive while it is in use (a control changed by `command`).
    if let Some(r) = theme::paint_message(msg, wp, lp) {
        return r;
    }
    if msg == WM_DPICHANGED {
        // Moved to a monitor with another scale: new fonts; the new size (WM_SIZE) lays it out.
        let s = dpi_scale(h);
        set_font_all(h, ui_font(s));
        DLG.with(|d| {
            if let Some(dl) = d.try_borrow_mut().ok().as_mut().and_then(|g| g.as_mut()) {
                dl.fonts(s);
            }
        });
        let r = &*(lp as *const RECT);
        SetWindowPos(h, std::ptr::null_mut(), r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
        return 0;
    }
    if msg == WM_COMMAND {
        trace_control(h, wp, lp);
    }
    let handled = DLG.with(|d| {
        let Ok(mut g) = d.try_borrow_mut() else { return None };
        let dlg = g.as_mut()?;
        match msg {
            WM_SIZE => {
                let s = dpi_scale(h);
                dlg.layout((lp & 0xFFFF) as i32, ((lp >> 16) & 0xFFFF) as i32, s);
                Some(0)
            }
            WM_COMMAND => {
                let id = (wp & 0xFFFF) as i32;
                let code = ((wp >> 16) & 0xFFFF) as u32;
                if dlg.command(h, id, code) {
                    unsafe { DestroyWindow(h) };
                }
                Some(0)
            }
            WM_CLOSE => {
                unsafe { DestroyWindow(h) };
                Some(0)
            }
            WM_NOTIFY => {
                // Double-click in a list view = the dialog's default action.
                let code = unsafe { (*(lp as *const windows_sys::Win32::UI::Controls::NMHDR)).code };
                if code == windows_sys::Win32::UI::Controls::NM_DBLCLK && dlg.command(h, ID_DBLCLK, 0) {
                    unsafe { DestroyWindow(h) };
                }
                None
            }
            _ => None,
        }
    });
    match handled {
        Some(r) => r,
        None => DefWindowProcW(h, msg, wp, lp),
    }
}

pub fn register() {
    let class = wide(CLASS);
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(proc_),
        hInstance: hinstance(),
        hCursor: unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW) },
        hbrBackground: theme::brush(theme::WHITE),
        lpszClassName: class.as_ptr(),
        ..unsafe { std::mem::zeroed() }
    };
    unsafe { RegisterClassExW(&wc) };
}

/// Runs `dlg` modally over `owner` and gives it back when closed.
fn run_modal(owner: HWND, title: &str, w: f32, hgt: f32, dlg: Box<dyn Dialog>) -> Box<dyn Any> {
    DLG.with(|d| *d.borrow_mut() = Some(dlg));
    let s = dpi_scale(owner);
    let class = wide(CLASS);
    let t = wide(title);
    let mut rc: RECT = unsafe { std::mem::zeroed() };
    unsafe { GetWindowRect(owner, &mut rc) };
    let mut work: RECT = unsafe { std::mem::zeroed() };
    unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut work as *mut RECT as *mut _, 0) };
    let (ww, hh) = (((w * s) as i32).min(work.right - work.left), ((hgt * s) as i32).min(work.bottom - work.top));
    let h = unsafe {
        CreateWindowExW(
            WS_EX_DLGMODALFRAME,
            class.as_ptr(),
            t.as_ptr(),
            WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_THICKFRAME | WS_CLIPCHILDREN,
            rc.left + ((rc.right - rc.left) - ww) / 2,
            rc.top + ((rc.bottom - rc.top) - hh) / 3,
            ww,
            hh,
            owner,
            std::ptr::null_mut(),
            hinstance(),
            std::ptr::null(),
        )
    };
    DLG.with(|d| {
        if let Some(dl) = d.borrow_mut().as_mut() {
            dl.create(h);
        }
    });
    set_font_all(h, ui_font(s));
    let danger = DLG.with(|d| d.borrow().as_ref().is_some_and(|dl| dl.danger()));
    let ok = unsafe { GetDlgItem(h, ID_OK) };
    if !ok.is_null() {
        theme::set_role(ok, if danger { Role::Danger } else { Role::Primary });
    }
    DLG.with(|d| {
        if let Some(dl) = d.borrow_mut().as_mut() {
            dl.fonts(s);
        }
    });
    let mut rc2: RECT = unsafe { std::mem::zeroed() };
    unsafe { GetClientRect(h, &mut rc2) };
    DLG.with(|d| {
        if let Some(dl) = d.borrow().as_ref() {
            dl.layout(rc2.right, rc2.bottom, s);
        }
    });
    unsafe {
        EnableWindow(owner, 0);
        ShowWindow(h, SW_SHOW);
        let mut msg: MSG = std::mem::zeroed();
        while IsWindow(h) != 0 && GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            if IsDialogMessageW(h, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        EnableWindow(owner, 1);
        SetForegroundWindow(owner);
    }
    DLG.with(|d| d.borrow_mut().take()).expect("dialog state").into_any()
}

// ---------------------------------------------------------------- restore / clone confirmation

/// What is written onto the target: an image file, or another disk (clone).
enum Src {
    Image(PathBuf),
    /// Macrium Reflect image, restored straight onto the disk.
    Mrimg(PathBuf),
    Disk(u32),
}

pub enum Prep {
    Restore(RestorePrep),
    MrRestore(wincore::jobs::MrRestorePrep),
    Clone(ClonePrep),
}

impl Prep {
    fn refused(&self) -> bool {
        match self {
            Prep::Restore(p) => p.refused(),
            Prep::MrRestore(p) => p.refused(),
            Prep::Clone(p) => p.refused(),
        }
    }
    fn summary(&self) -> Vec<String> {
        match self {
            Prep::Restore(p) => p.summary(),
            Prep::MrRestore(p) => p.summary(),
            Prep::Clone(p) => p.summary(),
        }
    }
    fn delta_mut(&mut self) -> &mut bool {
        match self {
            Prep::Restore(p) => &mut p.delta,
            Prep::MrRestore(p) => &mut p.delta,
            Prep::Clone(p) => &mut p.delta,
        }
    }
    fn target_bus(&self) -> u32 {
        match self {
            Prep::Restore(p) => p.check.disk.bus_type,
            Prep::MrRestore(p) => p.check.disk.bus_type,
            Prep::Clone(p) => p.check.disk.bus_type,
        }
    }
}

struct ConfirmRestore {
    src: Src,
    disk: u32,
    /// Clone only: candidate target disks `(number, label)` for the target combo.
    targets: Vec<(u32, String)>,
    target: HWND,
    parts: Vec<(u32, u64, u64, bool)>,
    prep: Option<Prep>,
    result: Option<(Prep, bool, bool)>,
    /// Clone onto a target too small for the layout: OK hands it to the shrink dialog.
    shrink: bool,
    shrink_chosen: Option<u32>,
    intro: HWND,
    summary: HWND,
    grow_label: HWND,
    grow: HWND,
    verify: HWND,
    /// Read the disk back and compare after writing.
    readback: HWND,
    /// Delta write (read the disk first, write only what differs).
    delta: HWND,
    /// Physical target (rescue environment only): the disk number must be typed to enable OK.
    need_typed: bool,
    typed_label: HWND,
    typed: HWND,
    warn: HWND,
    ok: HWND,
    cancel: HWND,
}

impl ConfirmRestore {
    fn is_clone(&self) -> bool {
        matches!(self.src, Src::Disk(_))
    }

    fn typed_ok(&self) -> bool {
        !self.need_typed || get_text(self.typed).trim() == self.disk.to_string()
    }

    fn grow_choice(&self) -> Option<u32> {
        let i = combo_sel(self.grow);
        let ntfs: Vec<_> = self.parts.iter().filter(|p| p.3).collect();
        if i == 0 {
            None
        } else {
            ntfs.get(i - 1).map(|p| p.0)
        }
    }

    fn recompute(&mut self) {
        if self.disk == NO_TARGET {
            self.prep = None;
            set_text(self.summary, "Choose the disk to copy onto in the list above. Everything on it will be erased.");
            set_text(self.typed, "");
            enable(self.typed, false);
            unsafe { ShowWindow(self.typed, SW_HIDE) };
            set_text(self.typed_label, "");
            set_text(self.ok, "Clone");
            enable(self.ok, false);
            enable(self.delta, false);
            set_text(self.warn, "");
            return;
        }
        let grow = self.grow_choice();
        // Physical targets are allowed only in the rescue environment (WinPE).
        let pe = wincore::pe::is_winpe();
        let r = match &self.src {
            Src::Image(img) => wincore::jobs::prepare_restore(img, self.disk, grow, pe).map(Prep::Restore),
            Src::Mrimg(img) => wincore::jobs::prepare_mrimg_restore(img, self.disk, grow, pe).map(Prep::MrRestore),
            Src::Disk(s) => wincore::jobs::prepare_clone(*s, self.disk, grow, pe).map(Prep::Clone),
        };
        let (text, ok) = match r {
            Ok(mut p) => {
                let ok = !p.refused();
                let d = *p.delta_mut();
                send(self.delta, BM_SETCHECK, d as usize, 0);
                enable(self.delta, ok);
                self.need_typed = p.target_bus() != wincore::target::BUS_FILE_BACKED_VIRTUAL;
                let t = p.summary().join("\r\n");
                self.prep = Some(p);
                (t, ok)
            }
            Err(e) => {
                self.prep = None;
                enable(self.delta, false);
                (format!("Cannot write to disk {}:\r\n{e}", self.disk), false)
            }
        };
        // Clone onto a smaller target: offer shrinking (its own dialog shows the plan).
        self.shrink = !ok
            && match self.src {
                Src::Disk(s) => wincore::shrink::needs_shrink_src(&wincore::shrink::ShrinkSource::Disk(s), self.disk),
                _ => false,
            };
        let text = if self.shrink {
            format!("{text}\r\n\r\nDisk {} is smaller than the source's layout: \"Shrink and clone...\" makes the largest NTFS partition smaller first (next screen shows the plan).", self.disk)
        } else {
            text
        };
        set_text(self.summary, &text);
        set_text(self.typed, "");
        enable(self.typed, ok && self.need_typed);
        unsafe { ShowWindow(self.typed, if ok && self.need_typed { SW_SHOW } else { SW_HIDE }) };
        set_text(
            self.typed_label,
            if self.need_typed { "This is a real disk. To confirm, type its disk number:" } else { "" },
        );
        enable(self.ok, (ok && self.typed_ok()) || self.shrink);
        set_text(
            self.ok,
            &if self.shrink { "Shrink and clone...".to_string() } else { format!("{} and overwrite disk {}", if self.is_clone() { "Clone" } else { "Restore" }, self.disk) },
        );
        set_text(
            self.warn,
            &if ok {
                format!("Everything currently on disk {} will be overwritten. This cannot be undone.", self.disk)
            } else if self.shrink {
                "Too small as it is: shrinking is offered (nothing is written before the next screen is confirmed).".into()
            } else {
                "This target was refused (see REFUSED above). Nothing will be written.".into()
            },
        );
    }
}

impl Dialog for ConfirmRestore {
    fn danger(&self) -> bool {
        true
    }

    fn fonts(&mut self, s: f32) {
        send(self.summary, WM_SETFONT, mono_font(s) as usize, 1);
    }

    fn create(&mut self, h: HWND) {
        let intro = match &self.src {
            Src::Image(img) => format!("Restore {}\r\nonto disk {}. Please check the summary:", img.display(), self.disk),
            Src::Mrimg(img) => format!("Restore the Macrium image {}\r\ndirectly onto disk {}. Please check the summary:", img.display(), self.disk),
            Src::Disk(s) => format!("Clone disk {s} (it is only read) onto the target disk chosen below. Please check the summary:"),
        };
        self.intro = label(h, &intro);
        if self.is_clone() {
            self.target = combo(h, ID_TARGET);
            let items: Vec<String> = self.targets.iter().map(|t| t.1.clone()).collect();
            let sel = self.targets.iter().position(|t| t.0 == self.disk).unwrap_or(0);
            combo_set(self.target, &items, sel);
        }
        self.summary = edit(h, "", 0, true);
        self.grow_label = label(h, "Afterwards, grow this partition into the free space (optional):");
        self.grow = combo(h, ID_GROW);
        let mut items = vec!["Do not grow any partition".to_string()];
        for p in self.parts.iter().filter(|p| p.3) {
            items.push(format!("Partition {} (NTFS, {}, at {})", p.0, fmt_bytes(p.2), fmt_bytes(p.1)));
        }
        combo_set(self.grow, &items, 0);
        self.verify = if self.is_clone() {
            let pe = wincore::pe::is_winpe();
            let c = checkbox(h, "Read through a VSS snapshot (recommended)", 0, !pe);
            enable(c, !pe);
            c
        } else {
            checkbox(h, "Check the whole image before writing (recommended)", 0, true)
        };
        self.readback = checkbox(h, "Read the disk back afterwards and compare (recommended)", 0, true);
        self.delta = checkbox(h, "Write only what differs (reads the disk first)", ID_DELTA, false);
        self.typed_label = label(h, "");
        self.typed = edit(h, "", ID_TYPED, false);
        self.warn = label(h, "");
        theme::set_role(self.warn, Role::Warning);
        self.ok = button(h, "", ID_OK);
        self.cancel = button(h, "Cancel", ID_CANCEL);
        self.recompute();
    }

    fn layout(&self, w: i32, h: i32, s: f32) {
        let px = |v: f32| (v * s) as i32;
        let m = px(12.0);
        place(self.intro, m, m, w - 2 * m, px(36.0));
        let mut top = m + px(40.0);
        if self.is_clone() {
            place(self.target, m, top, px(560.0), px(300.0));
            top += px(34.0);
        }
        let bottom = h - m - px(30.0);
        let sum_bottom = bottom - px(146.0);
        place(self.summary, m, top, w - 2 * m, sum_bottom - top);
        place(self.grow_label, m, sum_bottom + px(8.0), w - 2 * m, px(20.0));
        place(self.grow, m, sum_bottom + px(28.0), px(420.0), px(200.0));
        place(self.verify, m, sum_bottom + px(60.0), (w - 2 * m) / 2, px(22.0));
        place(self.typed_label, w / 2, sum_bottom + px(62.0), w / 2 - m - px(90.0), px(22.0));
        place(self.typed, w - m - px(80.0), sum_bottom + px(58.0), px(80.0), px(24.0));
        place(self.readback, m, sum_bottom + px(86.0), (w - 2 * m) / 2, px(22.0));
        place(self.delta, w / 2, sum_bottom + px(86.0), w / 2 - m, px(22.0));
        place(self.warn, m, sum_bottom + px(114.0), w - 2 * m, px(22.0));
        place(self.cancel, w - m - px(100.0), bottom, px(100.0), px(30.0));
        place(self.ok, w - m - px(100.0) - px(8.0) - px(260.0), bottom, px(260.0), px(30.0));
    }

    fn command(&mut self, _h: HWND, id: i32, code: u32) -> bool {
        match id {
            ID_TYPED if code == EN_CHANGE => {
                enable(self.ok, self.prep.as_ref().is_some_and(|p| !p.refused()) && self.typed_ok());
                false
            }
            ID_DELTA if code == BN_CLICKED => {
                if let Some(p) = &mut self.prep {
                    *p.delta_mut() = checked(self.delta);
                    set_text(self.summary, &p.summary().join("\r\n"));
                }
                false
            }
            ID_GROW if code == CBN_SELCHANGE => {
                self.recompute();
                false
            }
            ID_TARGET if code == CBN_SELCHANGE => {
                if let Some(t) = self.targets.get(combo_sel(self.target)) {
                    self.disk = t.0;
                }
                self.recompute();
                false
            }
            ID_OK => {
                if self.shrink {
                    self.shrink_chosen = Some(self.disk);
                    return true;
                }
                if !self.typed_ok() {
                    return false;
                }
                if let Some(p) = self.prep.take() {
                    if !p.refused() {
                        self.result = Some((p, checked(self.verify), checked(self.readback)));
                        return true;
                    }
                    self.prep = Some(p);
                }
                false
            }
            ID_CANCEL => true,
            _ => false,
        }
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

fn run_confirm(owner: HWND, title: &str, src: Src, disk: u32, targets: Vec<(u32, String)>, parts: Vec<(u32, u64, u64, bool)>) -> Option<(Option<(Prep, bool, bool)>, Option<u32>)> {
    let n = null_hwnd();
    let d = ConfirmRestore {
        src,
        disk,
        targets,
        target: n,
        parts,
        prep: None,
        result: None,
        shrink: false,
        shrink_chosen: None,
        intro: n,
        summary: n,
        grow_label: n,
        grow: n,
        verify: n,
        readback: n,
        delta: n,
        need_typed: false,
        typed_label: n,
        typed: n,
        warn: n,
        ok: n,
        cancel: n,
    };
    let any = run_modal(owner, title, 900.0, 670.0, Box::new(d));
    any.downcast::<ConfirmRestore>().ok().map(|c| (c.result, c.shrink_chosen))
}

pub enum CloneChoice {
    /// Plan, VSS snapshot, read back.
    Clone(ClonePrep, bool, bool),
    /// The target (too small) was chosen for a shrink-and-clone.
    Shrink(u32),
}

/// Shows the restore summary for `image` -> disk `disk`. Returns the confirmed plan and
/// whether to verify first, or None if the user cancelled / the target was refused.
pub fn confirm_restore(owner: HWND, image: &Path, disk: u32) -> Option<(RestorePrep, bool, bool)> {
    let parts = match wincore::jobs::open_image(image).and_then(|(i, _)| wincore::jobs::image_partitions(&i)) {
        Ok(p) => p,
        Err(e) => {
            error(owner, &format!("Cannot read the image:\n{e}"));
            return None;
        }
    };
    match run_confirm(owner, "Confirm restore", Src::Image(image.to_path_buf()), disk, Vec::new(), parts)?.0? {
        (Prep::Restore(p), v, r) => Some((p, v, r)),
        _ => None,
    }
}

/// Shows the clone summary for disk `source` onto a target chosen in the dialog (`targets`,
/// first entry preselected). Returns the confirmed plan and whether to use a VSS snapshot.
pub fn confirm_clone(owner: HWND, source: u32, targets: Vec<(u32, String)>) -> Option<CloneChoice> {
    let parts = match wincore::jobs::disk_partitions(source) {
        Ok(p) => p,
        Err(e) => {
            error(owner, &format!("Cannot read disk {source}:\n{e}"));
            return None;
        }
    };
    if targets.is_empty() {
        return None;
    }
    let mut list = vec![(NO_TARGET, "Choose the disk to copy onto...".to_string())];
    list.extend(targets);
    let (r, shrink) = run_confirm(owner, "Confirm clone", Src::Disk(source), NO_TARGET, list, parts)?;
    if let Some(t) = shrink {
        return Some(CloneChoice::Shrink(t));
    }
    match r? {
        (Prep::Clone(p), v, r) => Some(CloneChoice::Clone(p, v, r)),
        _ => None,
    }
}

// ---------------------------------------------------------------- new test virtual disk

struct NewDisk {
    exact: Option<(u64, String)>,
    result: Option<u32>,
    l_path: HWND,
    path: HWND,
    browse: HWND,
    l_size: HWND,
    size: HWND,
    matchb: HWND,
    l_sector: HWND,
    sector: HWND,
    note: HWND,
    ok: HWND,
    cancel: HWND,
}

impl Dialog for NewDisk {
    fn create(&mut self, h: HWND) {
        self.l_path = label(h, "Virtual disk file (.vhdx):");
        let docs = std::env::var("PUBLIC").map(|p| format!("{p}\\Documents\\test-target.vhdx")).unwrap_or_default();
        self.path = edit(h, &docs, 0, false);
        self.browse = button(h, "Browse...", ID_BROWSE);
        self.l_size = label(h, "Size in GiB:");
        self.size = edit(h, "64", 0, false);
        self.matchb = button(h, "Same size as a backup...", ID_MATCH);
        self.l_sector = label(h, "Sector size:");
        self.sector = combo(h, 0);
        combo_set(self.sector, &["512 bytes (normal)".into(), "4096 bytes (4Kn)".into()], 0);
        self.note = label(
            h,
            "The disk is created empty and grows as data is written (dynamic VHDX). It is attached to this \
             computer and appears in the disk list as a restore target. Detach it before using it in a Hyper-V \
             virtual machine. To restore a backup, the disk must be at least as large as the partitions in the image.",
        );
        self.ok = button(h, "Create and attach", ID_OK);
        self.cancel = button(h, "Cancel", ID_CANCEL);
    }

    fn layout(&self, w: i32, h: i32, s: f32) {
        let px = |v: f32| (v * s) as i32;
        let m = px(12.0);
        let lw = px(150.0);
        place(self.l_path, m, m + px(4.0), lw, px(20.0));
        place(self.path, m + lw, m, w - 3 * m - lw - px(100.0), px(24.0));
        place(self.browse, w - m - px(100.0), m - px(1.0), px(100.0), px(27.0));
        let y = m + px(40.0);
        place(self.l_size, m, y + px(4.0), lw, px(20.0));
        place(self.size, m + lw, y, px(220.0), px(24.0));
        place(self.matchb, m + lw + px(230.0), y - px(1.0), px(200.0), px(27.0));
        let y = y + px(40.0);
        place(self.l_sector, m, y + px(4.0), lw, px(20.0));
        place(self.sector, m + lw, y, px(220.0), px(200.0));
        place(self.note, m, y + px(40.0), w - 2 * m, px(80.0));
        place(self.cancel, w - m - px(100.0), h - m - px(30.0), px(100.0), px(30.0));
        place(self.ok, w - m - px(100.0) - px(8.0) - px(160.0), h - m - px(30.0), px(160.0), px(30.0));
    }

    fn command(&mut self, h: HWND, id: i32, _code: u32) -> bool {
        match id {
            ID_BROWSE => {
                if let Some(p) = file_dialog(h, true, "Create the virtual disk file", &[("Virtual disks (*.vhdx)", "*.vhdx")], "vhdx", &get_text(self.path)) {
                    set_text(self.path, &p.to_string_lossy());
                }
                false
            }
            ID_MATCH => {
                let filter = [("Disk images (*.cimg)", "*.cimg")];
                if let Some(img) = file_dialog(h, false, "Choose the image the disk is for", &filter, "cimg", "") {
                    match imgcore::Image::open(&img) {
                        Ok(i) => {
                            let bytes = wincore::vhd::round_size(i.header.disk_size);
                            let text = format!("{:.3}", bytes as f64 / (1u64 << 30) as f64);
                            set_text(self.size, &text);
                            combo_set(
                                self.sector,
                                &["512 bytes (normal)".into(), "4096 bytes (4Kn)".into()],
                                if i.header.sector_size == 4096 { 1 } else { 0 },
                            );
                            self.exact = Some((bytes, text));
                        }
                        Err(e) => error(h, &format!("Cannot read the image:\n{e}")),
                    }
                }
                false
            }
            ID_OK => {
                let path = PathBuf::from(get_text(self.path).trim());
                let text = get_text(self.size).trim().to_string();
                let size = match &self.exact {
                    Some((b, t)) if *t == text => *b,
                    _ => match text.replace(',', ".").parse::<f64>() {
                        Ok(g) if (0.1..=65536.0).contains(&g) => (g * (1u64 << 30) as f64) as u64,
                        _ => {
                            error(h, "Enter a size in GiB, for example 64 or 237.5.");
                            return false;
                        }
                    },
                };
                if path.extension().map(|e| !e.eq_ignore_ascii_case("vhdx")).unwrap_or(true) {
                    error(h, "The file name must end in .vhdx.");
                    return false;
                }
                let sector = if combo_sel(self.sector) == 1 { 4096 } else { 512 };
                match wincore::vhd::create_and_attach(&path, size, sector) {
                    Ok(n) => {
                        crate::log_line(&format!(
                            "created {} ({}, {sector} B sectors) and attached it as disk {n}",
                            path.display(),
                            fmt_bytes(wincore::vhd::round_size(size))
                        ));
                        self.result = Some(n);
                        true
                    }
                    Err(e) => {
                        error(h, &format!("Could not create the virtual disk:\n{e}"));
                        false
                    }
                }
            }
            ID_CANCEL => true,
            _ => false,
        }
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

/// Returns the disk number of the new, attached virtual disk.
pub fn new_test_disk(owner: HWND) -> Option<u32> {
    let n = null_hwnd();
    let d = NewDisk {
        exact: None,
        result: None,
        l_path: n,
        path: n,
        browse: n,
        l_size: n,
        size: n,
        matchb: n,
        l_sector: n,
        sector: n,
        note: n,
        ok: n,
        cancel: n,
    };
    let any = run_modal(owner, "Create a virtual disk", 760.0, 330.0, Box::new(d));
    any.downcast::<NewDisk>().ok().and_then(|c| c.result)
}

// ---------------------------------------------------------------- rescue ISO options

const ID_DRIVERS: i32 = 303;

struct RescueIso {
    result: Option<wincore::rescue::RescueOptions>,
    l_path: HWND,
    path: HWND,
    browse: HWND,
    l_drv: HWND,
    drivers: HWND,
    drv_browse: HWND,
    bootex: HWND,
    pcdrv: HWND,
    note: HWND,
    ok: HWND,
    cancel: HWND,
}

impl Dialog for RescueIso {
    fn create(&mut self, h: HWND) {
        self.l_path = label(h, "Save the ISO as:");
        let def = std::env::var("PUBLIC").map(|p| format!("{p}\\Documents\\ImageRescue.iso")).unwrap_or_default();
        self.path = edit(h, &def, 0, false);
        self.browse = button(h, "Browse...", ID_BROWSE);
        self.l_drv = label(h, "Extra drivers (optional):");
        self.drivers = edit(h, "", 0, false);
        self.drv_browse = button(h, "Choose...", ID_DRIVERS);
        self.bootex = checkbox(h, "Use boot files signed with the 2023 Microsoft certificate (only for PCs whose firmware trusts it)", 0, false);
        self.pcdrv = checkbox(h, "Add this PC's storage and network drivers that Windows PE lacks (so the rescue USB sees this PC's disks and network)", 0, true);
        self.note = label(
            h,
            "The ISO holds Windows PE (from the Windows ADK installed on this computer) with Image Rescue, which starts \
             automatically. Write it to a USB stick with \"Create or update rescue USB...\" (or Rufus). It boots on UEFI (Secure Boot on or off) \
             and legacy BIOS PCs.\n\nExtra drivers: a folder with .inf drivers (for example storage or USB drivers a PC \
             needs) is built into the image. Drivers can also be copied later into the drivers folder on the USB stick.\n\n\
             Building takes about a minute.",
        );
        self.ok = button(h, "Create ISO", ID_OK);
        self.cancel = button(h, "Cancel", ID_CANCEL);
    }

    fn layout(&self, w: i32, h: i32, s: f32) {
        let px = |v: f32| (v * s) as i32;
        let m = px(12.0);
        let lw = px(170.0);
        place(self.l_path, m, m + px(4.0), lw, px(20.0));
        place(self.path, m + lw, m, w - 3 * m - lw - px(100.0), px(24.0));
        place(self.browse, w - m - px(100.0), m - px(1.0), px(100.0), px(27.0));
        let y = m + px(40.0);
        place(self.l_drv, m, y + px(4.0), lw, px(20.0));
        place(self.drivers, m + lw, y, w - 3 * m - lw - px(100.0), px(24.0));
        place(self.drv_browse, w - m - px(100.0), y - px(1.0), px(100.0), px(27.0));
        let y = y + px(40.0);
        place(self.bootex, m, y, w - 2 * m, px(24.0));
        place(self.pcdrv, m, y + px(28.0), w - 2 * m, px(24.0));
        place(self.note, m, y + px(64.0), w - 2 * m, px(130.0));
        place(self.cancel, w - m - px(100.0), h - m - px(30.0), px(100.0), px(30.0));
        place(self.ok, w - m - px(100.0) - px(8.0) - px(140.0), h - m - px(30.0), px(140.0), px(30.0));
    }

    fn command(&mut self, h: HWND, id: i32, _code: u32) -> bool {
        match id {
            ID_BROWSE => {
                if let Some(p) = file_dialog(h, true, "Save the rescue ISO as", &[("ISO images (*.iso)", "*.iso")], "iso", &get_text(self.path)) {
                    set_text(self.path, &p.to_string_lossy());
                }
                false
            }
            ID_DRIVERS => {
                // No folder picker in plain Win32: pick any .inf, its folder (and subfolders) is used.
                let f = [("Driver files (*.inf)", "*.inf")];
                if let Some(p) = file_dialog(h, false, "Pick any .inf file in the drivers folder", &f, "inf", "") {
                    if let Some(dir) = p.parent() {
                        set_text(self.drivers, &dir.to_string_lossy());
                    }
                }
                false
            }
            ID_OK => {
                let out = PathBuf::from(get_text(self.path).trim());
                if !out.extension().is_some_and(|x| x.eq_ignore_ascii_case("iso")) {
                    error(h, "The file name must end in .iso.");
                    return false;
                }
                let drv = get_text(self.drivers).trim().to_string();
                let drivers = if drv.is_empty() { None } else { Some(PathBuf::from(drv)) };
                if let Some(d) = &drivers {
                    if !d.is_dir() {
                        error(h, "The drivers folder does not exist.");
                        return false;
                    }
                }
                if out.exists() && !confirm(h, &format!("{} exists. Replace it?", out.display())) {
                    return false;
                }
                let exe = std::env::current_exe().unwrap_or_default();
                self.result = Some(wincore::rescue::RescueOptions {
                    out,
                    bootex: checked(self.bootex),
                    drivers,
                    this_pc: checked(self.pcdrv),
                    exe_dir: exe.parent().map(Path::to_path_buf).unwrap_or_default(),
                    winre: false,
                });
                true
            }
            ID_CANCEL => true,
            _ => false,
        }
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

pub fn rescue_iso(owner: HWND) -> Option<wincore::rescue::RescueOptions> {
    let n = null_hwnd();
    let d = RescueIso {
        result: None,
        l_path: n,
        path: n,
        browse: n,
        l_drv: n,
        drivers: n,
        drv_browse: n,
        bootex: n,
        pcdrv: n,
        note: n,
        ok: n,
        cancel: n,
    };
    let any = run_modal(owner, "Create rescue ISO file", 760.0, 410.0, Box::new(d));
    any.downcast::<RescueIso>().ok().and_then(|c| c.result)
}

// ---------------------------------------------------------------- apply a Windows image (.wim)

const ID_EDITION: i32 = 305;

struct ApplyWim {
    disk: u32,
    wim: Option<PathBuf>,
    images: Vec<wincore::wim::WimImage>,
    prep: Option<wincore::wim::ApplyPrep>,
    result: Option<wincore::wim::ApplyPrep>,
    need_typed: bool,
    l_file: HWND,
    file: HWND,
    browse: HWND,
    l_edition: HWND,
    edition: HWND,
    summary: HWND,
    typed_label: HWND,
    typed: HWND,
    warn: HWND,
    ok: HWND,
    cancel: HWND,
}

impl ApplyWim {
    fn typed_ok(&self) -> bool {
        !self.need_typed || get_text(self.typed).trim() == self.disk.to_string()
    }

    fn load(&mut self, h: HWND, p: PathBuf) {
        set_text(self.file, &p.to_string_lossy());
        match wincore::wim::list_images(&p) {
            Ok(v) => {
                let items: Vec<String> = v.iter().map(|i| format!("{}: {} ({})", i.index, i.name, fmt_bytes(i.size))).collect();
                combo_set(self.edition, &items, 0);
                self.images = v;
                self.wim = Some(p);
            }
            Err(e) => {
                error(h, &format!("Cannot read the image file:\n{e}"));
                combo_set(self.edition, &[], 0);
                self.images.clear();
                self.wim = None;
            }
        }
        self.recompute();
    }

    fn recompute(&mut self) {
        self.prep = None;
        let (text, ok) = match (&self.wim, self.images.get(combo_sel(self.edition))) {
            (Some(w), Some(img)) => match wincore::wim::prepare_apply(w, img.index, self.disk, wincore::pe::is_winpe()) {
                Ok(p) => {
                    let ok = !p.refused();
                    self.need_typed = p.check.disk.bus_type != wincore::target::BUS_FILE_BACKED_VIRTUAL;
                    let t = p.summary().join("\r\n");
                    self.prep = Some(p);
                    (t, ok)
                }
                Err(e) => (format!("Cannot use disk {}:\r\n{e}", self.disk), false),
            },
            _ => ("Choose a .wim or .esd file.".to_string(), false),
        };
        set_text(self.summary, &text);
        enable(self.typed, ok && self.need_typed);
        set_text(self.typed_label, if ok && self.need_typed { "This is a real disk. To confirm, type its disk number:" } else { "" });
        set_text(
            self.warn,
            &if ok {
                format!("Everything currently on disk {} will be erased. This cannot be undone.", self.disk)
            } else {
                String::new()
            },
        );
        enable(self.ok, ok && self.typed_ok());
    }
}

impl Dialog for ApplyWim {
    fn danger(&self) -> bool {
        true
    }

    fn fonts(&mut self, s: f32) {
        send(self.summary, WM_SETFONT, mono_font(s) as usize, 1);
    }

    fn create(&mut self, h: HWND) {
        self.l_file = label(h, "Windows file (.wim / .esd):");
        self.file = edit(h, "", 0, false);
        self.browse = button(h, "Choose...", ID_BROWSE);
        self.l_edition = label(h, "Edition / image:");
        self.edition = combo(h, ID_EDITION);
        self.summary = edit(h, "", 0, true);
        self.typed_label = label(h, "");
        self.typed = edit(h, "", ID_TYPED, false);
        self.warn = label(h, "");
        theme::set_role(self.warn, Role::Warning);
        self.ok = button(h, &format!("Erase disk {} and install Windows", self.disk), ID_OK);
        self.cancel = button(h, "Cancel", ID_CANCEL);
        self.recompute();
    }

    fn layout(&self, w: i32, h: i32, s: f32) {
        let px = |v: f32| (v * s) as i32;
        let m = px(12.0);
        let lw = px(190.0);
        place(self.l_file, m, m + px(4.0), lw, px(20.0));
        place(self.file, m + lw, m, w - 3 * m - lw - px(100.0), px(24.0));
        place(self.browse, w - m - px(100.0), m - px(1.0), px(100.0), px(27.0));
        let y = m + px(38.0);
        place(self.l_edition, m, y + px(4.0), lw, px(20.0));
        place(self.edition, m + lw, y, w - 2 * m - lw, px(300.0));
        let top = y + px(38.0);
        let bottom = h - m - px(30.0);
        place(self.summary, m, top, w - 2 * m, bottom - px(70.0) - top);
        place(self.typed_label, m, bottom - px(60.0), w - 2 * m - px(90.0), px(22.0));
        place(self.typed, w - m - px(80.0), bottom - px(64.0), px(80.0), px(24.0));
        place(self.warn, m, bottom - px(30.0), w - 2 * m, px(22.0));
        place(self.cancel, w - m - px(100.0), bottom, px(100.0), px(30.0));
        place(self.ok, w - m - px(100.0) - px(8.0) - px(220.0), bottom, px(220.0), px(30.0));
    }

    fn command(&mut self, h: HWND, id: i32, code: u32) -> bool {
        match id {
            ID_BROWSE => {
                let f = [("Windows images (*.wim; *.esd)", "*.wim;*.esd"), ("All files", "*.*")];
                if let Some(p) = file_dialog(h, false, "Choose a Windows file (.wim or .esd)", &f, "wim", "") {
                    self.load(h, p);
                }
                false
            }
            ID_EDITION if code == CBN_SELCHANGE => {
                self.recompute();
                false
            }
            ID_TYPED if code == EN_CHANGE => {
                enable(self.ok, self.prep.as_ref().is_some_and(|p| !p.refused()) && self.typed_ok());
                false
            }
            ID_OK => {
                if !self.typed_ok() {
                    return false;
                }
                match self.prep.take() {
                    Some(p) if !p.refused() => {
                        self.result = Some(p);
                        true
                    }
                    other => {
                        self.prep = other;
                        false
                    }
                }
            }
            ID_CANCEL => true,
            _ => false,
        }
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

/// Choose a .wim/.esd and edition for disk `disk`, show the plan, confirm.
pub fn apply_wim(owner: HWND, disk: u32) -> Option<wincore::wim::ApplyPrep> {
    let n = null_hwnd();
    let d = ApplyWim {
        disk,
        wim: None,
        images: Vec::new(),
        prep: None,
        result: None,
        need_typed: false,
        l_file: n,
        file: n,
        browse: n,
        l_edition: n,
        edition: n,
        summary: n,
        typed_label: n,
        typed: n,
        warn: n,
        ok: n,
        cancel: n,
    };
    let any = run_modal(owner, "Install Windows", 900.0, 560.0, Box::new(d));
    any.downcast::<ApplyWim>().ok().and_then(|c| c.result)
}

// ---------------------------------------------------------------- boot repair

struct RepairBoot {
    disk: u32,
    prep: Option<wincore::wim::BootRepairPrep>,
    result: Option<wincore::wim::BootRepairPrep>,
    need_typed: bool,
    summary: HWND,
    typed_label: HWND,
    typed: HWND,
    ok: HWND,
    cancel: HWND,
}

impl RepairBoot {
    fn typed_ok(&self) -> bool {
        !self.need_typed || get_text(self.typed).trim() == self.disk.to_string()
    }
    fn allowed(&self) -> bool {
        self.prep.as_ref().is_some_and(|p| !p.refused())
    }
}

impl Dialog for RepairBoot {
    fn fonts(&mut self, s: f32) {
        send(self.summary, WM_SETFONT, mono_font(s) as usize, 1);
    }

    fn create(&mut self, h: HWND) {
        self.summary = edit(h, "", 0, true);
        self.typed_label = label(h, "");
        self.typed = edit(h, "", ID_TYPED, false);
        self.ok = button(h, &format!("Rebuild boot files on disk {}", self.disk), ID_OK);
        self.cancel = button(h, "Cancel", ID_CANCEL);
        let text = match wincore::wim::prepare_boot_repair(self.disk, wincore::pe::is_winpe()) {
            Ok(p) => {
                self.need_typed = p.check.disk.bus_type != wincore::target::BUS_FILE_BACKED_VIRTUAL;
                let t = p.summary().join("\r\n");
                self.prep = Some(p);
                t
            }
            Err(e) => format!("Cannot use disk {}:\r\n{e}", self.disk),
        };
        set_text(self.summary, &text);
        let ok = self.allowed();
        if !(ok && self.need_typed) {
            unsafe { ShowWindow(self.typed, SW_HIDE) };
        }
        enable(self.typed, ok && self.need_typed);
        set_text(self.typed_label, if ok && self.need_typed { "This is a real disk. To confirm, type its disk number:" } else { "" });
        enable(self.ok, ok && self.typed_ok());
    }

    fn layout(&self, w: i32, h: i32, s: f32) {
        let px = |v: f32| (v * s) as i32;
        let m = px(12.0);
        let bottom = h - m - px(30.0);
        place(self.summary, m, m, w - 2 * m, bottom - px(40.0) - m);
        place(self.typed_label, m, bottom - px(30.0), w - 2 * m - px(90.0), px(22.0));
        place(self.typed, w - m - px(80.0), bottom - px(34.0), px(80.0), px(24.0));
        place(self.cancel, w - m - px(100.0), bottom, px(100.0), px(30.0));
        place(self.ok, w - m - px(100.0) - px(8.0) - px(240.0), bottom, px(240.0), px(30.0));
    }

    fn command(&mut self, _h: HWND, id: i32, code: u32) -> bool {
        match id {
            ID_TYPED if code == EN_CHANGE => {
                enable(self.ok, self.allowed() && self.typed_ok());
                false
            }
            ID_OK => {
                if !self.allowed() || !self.typed_ok() {
                    return false;
                }
                self.result = self.prep.take();
                true
            }
            ID_CANCEL => true,
            _ => false,
        }
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

/// Show what a boot repair of `disk` would do, confirm.
pub fn repair_boot(owner: HWND, disk: u32) -> Option<wincore::wim::BootRepairPrep> {
    let n = null_hwnd();
    let d = RepairBoot { disk, prep: None, result: None, need_typed: false, summary: n, typed_label: n, typed: n, ok: n, cancel: n };
    let any = run_modal(owner, "Rebuild boot files", 820.0, 340.0, Box::new(d));
    any.downcast::<RepairBoot>().ok().and_then(|c| c.result)
}

// ---------------------------------------------------------------- BitLocker unlock

struct BitLockerUnlock {
    disk: u32,
    part: wincore::bitlocker::BitLockerPart,
    unlocked: bool,
    intro: HWND,
    key: HWND,
    status: HWND,
    ok: HWND,
    cancel: HWND,
}

impl Dialog for BitLockerUnlock {
    fn create(&mut self, h: HWND) {
        self.intro = label(
            h,
            &format!(
                "Partition {} of disk {} ({}) is encrypted with BitLocker and locked, so it cannot be backed up.\r\n\r\n\
                 Enter its 48-digit recovery key (8 groups of 6 digits). It is in the Microsoft account of the PC's owner \
                 (aka.ms/myrecoverykey), on a printout or a USB stick saved when BitLocker was turned on. The key is not stored anywhere.",
                self.part.number,
                self.disk,
                fmt_bytes(self.part.len)
            ),
        );
        self.key = child(h, "EDIT", "", WS_TABSTOP | ES_AUTOHSCROLL as u32 | ES_PASSWORD as u32, WS_EX_CLIENTEDGE, 0);
        self.status = label(h, "");
        self.ok = button(h, "Unlock", ID_OK);
        self.cancel = button(h, "Cancel", ID_CANCEL);
    }

    fn layout(&self, w: i32, h: i32, s: f32) {
        let px = |v: f32| (v * s) as i32;
        let m = px(12.0);
        place(self.intro, m, m, w - 2 * m, px(96.0));
        place(self.key, m, m + px(104.0), w - 2 * m, px(26.0));
        place(self.status, m, m + px(138.0), w - 2 * m, px(48.0));
        let bottom = h - m - px(30.0);
        place(self.cancel, w - m - px(100.0), bottom, px(100.0), px(30.0));
        place(self.ok, w - m - px(208.0), bottom, px(100.0), px(30.0));
    }

    fn command(&mut self, _h: HWND, id: i32, _code: u32) -> bool {
        match id {
            ID_OK => {
                let key = get_text(self.key);
                set_text(self.key, "");
                let Some(vol) = self.part.volume.clone() else {
                    set_text(self.status, "Windows shows no volume for this partition; it cannot be unlocked here.");
                    return false;
                };
                if wincore::bitlocker::normalize_key(&key).is_none() {
                    set_text(self.status, "That is not a recovery key: it has 48 digits in 8 groups of 6.");
                    return false;
                }
                set_text(self.status, "Unlocking...");
                match wincore::bitlocker::unlock(&vol, &key) {
                    Ok(()) => {
                        self.unlocked = true;
                        true
                    }
                    Err(e) => {
                        set_text(self.status, &e);
                        false
                    }
                }
            }
            ID_CANCEL => true,
            _ => false,
        }
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

/// Asks for the recovery key of each locked BitLocker partition of disk `disk` and unlocks
/// it. Returns false if the user cancelled (a partition is still locked).
pub fn unlock_bitlocker(owner: HWND, disk: u32) -> bool {
    for part in wincore::bitlocker::partitions(disk).into_iter().filter(|p| !p.unlocked) {
        let n = null_hwnd();
        let d = BitLockerUnlock { disk, part, unlocked: false, intro: n, key: n, status: n, ok: n, cancel: n };
        let any = run_modal(owner, "Unlock BitLocker drive", 640.0, 290.0, Box::new(d));
        if !any.downcast::<BitLockerUnlock>().is_ok_and(|c| c.unlocked) {
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------- shrink on restore

struct ShrinkRestore {
    src: wincore::shrink::ShrinkSource,
    disk: u32,
    prep: Option<wincore::shrink::ShrinkPrep>,
    result: Option<(wincore::shrink::ShrinkPrep, bool)>,
    need_typed: bool,
    summary: HWND,
    readback: HWND,
    typed_label: HWND,
    typed: HWND,
    ok: HWND,
    cancel: HWND,
}

impl ShrinkRestore {
    fn typed_ok(&self) -> bool {
        !self.need_typed || get_text(self.typed).trim() == self.disk.to_string()
    }
    fn allowed(&self) -> bool {
        self.prep.as_ref().is_some_and(|p| !p.refused())
    }
}

impl Dialog for ShrinkRestore {
    fn danger(&self) -> bool {
        true
    }

    fn fonts(&mut self, s: f32) {
        send(self.summary, WM_SETFONT, mono_font(s) as usize, 1);
    }

    fn create(&mut self, h: HWND) {
        self.summary = edit(h, "", 0, true);
        self.readback = checkbox(h, "Read the disk back afterwards and compare (recommended)", 0, true);
        self.typed_label = label(h, "");
        self.typed = edit(h, "", ID_TYPED, false);
        let clone = matches!(self.src, wincore::shrink::ShrinkSource::Disk(_));
        self.ok = button(h, &format!("Shrink and {} to disk {}", if clone { "clone" } else { "restore" }, self.disk), ID_OK);
        self.cancel = button(h, "Cancel", ID_CANCEL);
        let mut text = format!(
            "Disk {} is smaller than {}, so the partitions do not fit as they are.\r\n\
             The largest NTFS partition can be made smaller first, as Disk Management's \"Shrink volume\" does: \
             Windows moves its files to the front, in a temporary copy. {} is not changed.\r\n\r\n",
            self.disk,
            if clone { "the source disk" } else { "the disk this image was made of" },
            if clone { "The source disk" } else { "The image itself" }
        );
        match wincore::shrink::prepare_shrink(&self.src, self.disk, None, None, wincore::pe::is_winpe()) {
            Ok(p) => {
                self.need_typed = p.check.disk.bus_type != wincore::target::BUS_FILE_BACKED_VIRTUAL;
                text.push_str(&p.summary().join("\r\n"));
                if !p.refused() {
                    text.push_str(&format!("\r\n\r\nEVERYTHING ON DISK {} WILL BE OVERWRITTEN (in the last step; until then it is not touched).", self.disk));
                }
                self.prep = Some(p);
            }
            Err(e) => text.push_str(&format!("Cannot use disk {}:\r\n{e}", self.disk)),
        }
        set_text(self.summary, &text);
        let ok = self.allowed();
        if !(ok && self.need_typed) {
            unsafe { ShowWindow(self.typed, SW_HIDE) };
        }
        enable(self.typed, ok && self.need_typed);
        set_text(self.typed_label, if ok && self.need_typed { "This is a real disk. To confirm, type its disk number:" } else { "" });
        enable(self.ok, ok && self.typed_ok());
    }

    fn layout(&self, w: i32, h: i32, s: f32) {
        let px = |v: f32| (v * s) as i32;
        let m = px(12.0);
        let bottom = h - m - px(30.0);
        place(self.summary, m, m, w - 2 * m, bottom - px(72.0) - m);
        place(self.readback, m, bottom - px(66.0), w - 2 * m, px(22.0));
        place(self.typed_label, m, bottom - px(30.0), w - 2 * m - px(90.0), px(22.0));
        place(self.typed, w - m - px(80.0), bottom - px(34.0), px(80.0), px(24.0));
        place(self.cancel, w - m - px(100.0), bottom, px(100.0), px(30.0));
        place(self.ok, w - m - px(100.0) - px(8.0) - px(260.0), bottom, px(260.0), px(30.0));
    }

    fn command(&mut self, _h: HWND, id: i32, code: u32) -> bool {
        match id {
            ID_TYPED if code == EN_CHANGE => {
                enable(self.ok, self.allowed() && self.typed_ok());
                false
            }
            ID_OK => {
                if !self.allowed() || !self.typed_ok() {
                    return false;
                }
                self.result = self.prep.take().map(|p| (p, checked(self.readback)));
                true
            }
            ID_CANCEL => true,
            _ => false,
        }
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

/// Restore of `image` onto a disk too small for its layout: shows the shrink plan, confirms.
/// Returns the plan and whether to read the disk back.
pub fn shrink_restore(owner: HWND, src: wincore::shrink::ShrinkSource, disk: u32) -> Option<(wincore::shrink::ShrinkPrep, bool)> {
    let n = null_hwnd();
    let title = if matches!(src, wincore::shrink::ShrinkSource::Disk(_)) { "Clone onto a smaller disk" } else { "Restore onto a smaller disk" };
    let d = ShrinkRestore { src, disk, prep: None, result: None, need_typed: false, summary: n, readback: n, typed_label: n, typed: n, ok: n, cancel: n };
    let any = run_modal(owner, title, 860.0, 440.0, Box::new(d));
    any.downcast::<ShrinkRestore>().ok().and_then(|c| c.result)
}

// ---------------------------------------------------------------- rescue USB

const ID_DATA: i32 = 307;
const ID_SOURCE: i32 = 308;
const ID_BOOTEX: i32 = 309;
const ID_PCDRV: i32 = 313;
const ID_DELTA: i32 = 314;
const ID_USB_DRIVERS: i32 = 310;
const ID_UPDATE: i32 = 316;

struct UsbWriter {
    targets: Vec<(u32, String)>,
    iso: Option<PathBuf>,
    /// None = the media can be built here; Some(why) = it cannot (ISO only).
    no_build: Option<String>,
    /// No ADK: the media is built from this PC's Windows Recovery Environment.
    winre_base: bool,
    l_source: HWND,
    source: HWND,
    bootex: HWND,
    pcdrv: HWND,
    l_drv: HWND,
    drivers: HWND,
    drv_browse: HWND,
    prep: Option<wincore::usb::UsbPrep>,
    result: Option<wincore::usb::UsbPrep>,
    need_typed: bool,
    l_file: HWND,
    file: HWND,
    browse: HWND,
    l_target: HWND,
    target: HWND,
    data: HWND,
    /// "Keep the Images partition: replace only the rescue files" (existing Image Rescue stick).
    update: HWND,
    /// Disk the update box was last set for (it defaults to on for an existing stick).
    update_for: Option<u32>,
    summary: HWND,
    typed_label: HWND,
    typed: HWND,
    warn: HWND,
    ok: HWND,
    cancel: HWND,
}

impl UsbWriter {
    fn disk(&self) -> Option<u32> {
        self.targets.get(combo_sel(self.target)).map(|t| t.0).filter(|n| *n != NO_TARGET)
    }

    fn typed_ok(&self) -> bool {
        !self.need_typed || self.disk().is_some_and(|n| get_text(self.typed).trim() == n.to_string())
    }

    fn allowed(&self) -> bool {
        self.prep.as_ref().is_some_and(|p| !p.refused())
    }

    fn building(&self) -> bool {
        self.no_build.is_none() && combo_sel(self.source) == 0
    }

    /// The media source as the controls say now (None = no ISO chosen yet).
    fn source_now(&self) -> Option<wincore::usb::UsbSource> {
        if self.building() {
            let drv = get_text(self.drivers).trim().to_string();
            let exe = std::env::current_exe().ok()?;
            Some(wincore::usb::UsbSource::Build(wincore::rescue::RescueOptions {
                out: PathBuf::new(),
                bootex: checked(self.bootex),
                drivers: if drv.is_empty() { None } else { Some(PathBuf::from(drv)) },
                this_pc: checked(self.pcdrv),
                exe_dir: exe.parent()?.to_path_buf(),
                winre: self.winre_base,
            }))
        } else {
            self.iso.clone().map(wincore::usb::UsbSource::Iso)
        }
    }

    fn recompute(&mut self) {
        self.prep = None;
        self.need_typed = false;
        if self.update_for != self.disk() {
            self.update_for = self.disk();
            let stick = self.disk().is_some_and(|n| wincore::usb::existing_stick(n).is_ok());
            send(self.update, BM_SETCHECK, stick as usize, 0);
            enable(self.update, stick);
        }
        let upd = checked(self.update);
        enable(self.data, !upd);
        let b = self.building();
        for (c, on) in [(self.file, !b), (self.browse, !b), (self.bootex, b), (self.pcdrv, b), (self.drivers, b), (self.drv_browse, b)] {
            enable(c, on);
        }
        let src = self.source_now();
        let text = match (&src, self.disk()) {
            (None, _) => "Choose the rescue ISO (ImageRescue-rescue.iso).".to_string(),
            (Some(_), None) => {
                let mut t = "Choose the USB stick in the list above. Everything on it will be erased.".to_string();
                if let Some(why) = &self.no_build {
                    t.push_str(&format!("\r\n\r\nBuilding the rescue media here is not possible ({why}), so a rescue ISO is needed."));
                }
                t
            }
            (Some(src), Some(n)) => match if upd { wincore::usb::prepare_usb_update(src, n, true) } else { wincore::usb::prepare_usb(src, n, checked(self.data), true) } {
                Ok(p) => {
                    self.need_typed = p.check.disk.bus_type != wincore::target::BUS_FILE_BACKED_VIRTUAL;
                    let t = p.summary().join("\r\n");
                    self.prep = Some(p);
                    t
                }
                Err(e) => format!("Cannot use disk {n}:\r\n{e}"),
            },
        };
        set_text(self.summary, &text);
        let ok = self.allowed();
        let n = self.disk().unwrap_or(0);
        set_text(self.typed, "");
        enable(self.typed, ok && self.need_typed);
        unsafe { ShowWindow(self.typed, if ok && self.need_typed { SW_SHOW } else { SW_HIDE }) };
        set_text(self.typed_label, if ok && self.need_typed { "To confirm, type the disk number of the USB stick:" } else { "" });
        set_text(
            self.warn,
            &match (ok, upd) {
                (true, true) => format!("Only the rescue files on disk {n} are replaced; the Images partition and the drivers folder stay."),
                (true, false) => format!("Everything currently on disk {n} will be erased. This cannot be undone."),
                _ => String::new(),
            },
        );
        set_text(self.ok, &match (ok, upd) {
            (true, true) => format!("Update disk {n}"),
            (true, false) => format!("Erase disk {n} and write"),
            _ => "Write".to_string(),
        });
        enable(self.ok, ok && self.typed_ok());
    }
}

impl Dialog for UsbWriter {
    fn danger(&self) -> bool {
        true
    }

    fn fonts(&mut self, s: f32) {
        send(self.summary, WM_SETFONT, mono_font(s) as usize, 1);
    }

    fn create(&mut self, h: HWND) {
        self.l_source = label(h, "Rescue system:");
        self.source = combo(h, ID_SOURCE);
        let build = if self.winre_base {
            "Build it now from this PC's Windows Recovery Environment (the Windows ADK is not installed)"
        } else {
            "Build it now from the Windows ADK (no ISO needed)"
        };
        let mut items = vec![build.to_string(), "Copy it from a rescue ISO file".to_string()];
        if let Some(why) = &self.no_build {
            items = vec![format!("Copy it from a rescue ISO file (building here is not possible: {why})")];
        }
        combo_set(self.source, &items, 0);
        self.bootex = checkbox(h, "Use boot files signed with the 2023 Microsoft certificate (only for PCs whose firmware trusts it)", ID_BOOTEX, false);
        self.pcdrv = checkbox(h, "Add this PC's storage and network drivers that Windows PE lacks (so the rescue USB sees this PC's disks and network)", ID_PCDRV, true);
        self.l_drv = label(h, "Extra drivers:");
        self.drivers = edit(h, "", 0, false);
        self.drv_browse = button(h, "Choose...", ID_USB_DRIVERS);
        self.l_file = label(h, "Rescue ISO:");
        self.file = edit(h, "", 0, false);
        self.browse = button(h, "Choose...", ID_BROWSE);
        self.l_target = label(h, "USB stick:");
        self.target = combo(h, ID_TARGET);
        let items: Vec<String> = self.targets.iter().map(|t| t.1.clone()).collect();
        combo_set(self.target, &items, 0);
        self.data = checkbox(h, "Use the rest of the stick for an NTFS partition \"Images\" (to keep backups on the stick)", ID_DATA, true);
        self.update = checkbox(h, "Existing Image Rescue stick: keep its Images partition and drivers, replace only the rescue files", ID_UPDATE, false);
        self.summary = edit(h, "", 0, true);
        self.typed_label = label(h, "");
        self.typed = edit(h, "", ID_TYPED, false);
        self.warn = label(h, "");
        theme::set_role(self.warn, Role::Warning);
        self.ok = button(h, "Write", ID_OK);
        self.cancel = button(h, "Cancel", ID_CANCEL);
        if let Some(p) = &self.iso {
            set_text(self.file, &p.to_string_lossy());
        }
        self.recompute();
    }

    fn layout(&self, w: i32, h: i32, s: f32) {
        let px = |v: f32| (v * s) as i32;
        let m = px(12.0);
        let lw = px(110.0);
        place(self.l_source, m, m + px(4.0), lw, px(20.0));
        place(self.source, m + lw, m, w - 2 * m - lw, px(200.0));
        let y = m + px(34.0);
        place(self.bootex, m + lw, y, w - 2 * m - lw, px(22.0));
        let y = y + px(28.0);
        place(self.pcdrv, m + lw, y, w - 2 * m - lw, px(22.0));
        let y = y + px(28.0);
        place(self.l_drv, m + lw, y + px(4.0), px(100.0), px(20.0));
        place(self.drivers, m + lw + px(100.0), y, w - 3 * m - lw - px(200.0), px(24.0));
        place(self.drv_browse, w - m - px(100.0), y - px(1.0), px(100.0), px(27.0));
        let y = y + px(34.0);
        place(self.l_file, m, y + px(4.0), lw, px(20.0));
        place(self.file, m + lw, y, w - 3 * m - lw - px(100.0), px(24.0));
        place(self.browse, w - m - px(100.0), y - px(1.0), px(100.0), px(27.0));
        let y = y + px(38.0);
        place(self.l_target, m, y + px(4.0), lw, px(20.0));
        place(self.target, m + lw, y, w - 2 * m - lw, px(300.0));
        let y = y + px(34.0);
        place(self.data, m, y, w - 2 * m, px(22.0));
        let y = y + px(26.0);
        place(self.update, m, y, w - 2 * m, px(22.0));
        let top = y + px(30.0);
        let bottom = h - m - px(30.0);
        place(self.summary, m, top, w - 2 * m, bottom - px(70.0) - top);
        place(self.typed_label, m, bottom - px(60.0), w - 2 * m - px(90.0), px(22.0));
        place(self.typed, w - m - px(80.0), bottom - px(64.0), px(80.0), px(24.0));
        place(self.warn, m, bottom - px(30.0), w - 2 * m, px(22.0));
        place(self.cancel, w - m - px(100.0), bottom, px(100.0), px(30.0));
        place(self.ok, w - m - px(100.0) - px(8.0) - px(220.0), bottom, px(220.0), px(30.0));
    }

    fn command(&mut self, h: HWND, id: i32, code: u32) -> bool {
        match id {
            ID_BROWSE => {
                let f = [("ISO images (*.iso)", "*.iso"), ("All files", "*.*")];
                if let Some(p) = file_dialog(h, false, "Choose the rescue ISO", &f, "iso", "") {
                    set_text(self.file, &p.to_string_lossy());
                    self.iso = Some(p);
                    self.recompute();
                }
                false
            }
            ID_TARGET | ID_SOURCE if code == CBN_SELCHANGE => {
                self.recompute();
                false
            }
            ID_USB_DRIVERS => {
                // No folder picker in plain Win32: pick any .inf, its folder (and subfolders) is used.
                let f = [("Driver files (*.inf)", "*.inf")];
                if let Some(p) = file_dialog(h, false, "Pick any .inf file in the drivers folder", &f, "inf", "") {
                    if let Some(dir) = p.parent() {
                        set_text(self.drivers, &dir.to_string_lossy());
                        self.recompute();
                    }
                }
                false
            }
            ID_DATA | ID_BOOTEX | ID_PCDRV | ID_UPDATE => {
                self.recompute();
                false
            }
            ID_TYPED if code == EN_CHANGE => {
                enable(self.ok, self.allowed() && self.typed_ok());
                false
            }
            ID_OK => {
                if !self.allowed() || !self.typed_ok() {
                    return false;
                }
                // A typed-in drivers folder is only checked here: show the plan for it first.
                if self.prep.as_ref().map(|p| Some(&p.source)) != Some(self.source_now().as_ref()) {
                    self.recompute();
                    return false;
                }
                self.result = self.prep.take();
                true
            }
            ID_CANCEL => true,
            _ => false,
        }
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

/// Choose the rescue media (built now, or a rescue ISO) and the USB stick, show the plan,
/// confirm. `targets` = USB/SD disks (and test virtual disks).
pub fn rescue_usb(owner: HWND, iso: Option<PathBuf>, targets: Vec<(u32, String)>) -> Option<wincore::usb::UsbPrep> {
    let n = null_hwnd();
    let mut list = vec![(NO_TARGET, "Choose the USB stick...".to_string())];
    list.extend(targets);
    let adk = wincore::rescue::find_adk();
    let winre_base = !wincore::pe::is_winpe() && adk.is_err() && wincore::rescue::winre_wim().is_ok();
    let no_build = if wincore::pe::is_winpe() {
        Some("no Windows ADK in the rescue environment".to_string())
    } else if winre_base {
        None
    } else {
        adk.err().map(|e| e.split(". ").next().unwrap_or(&e).trim_end_matches('.').to_string())
    };
    let d = UsbWriter {
        targets: list,
        iso,
        no_build,
        winre_base,
        l_source: n,
        source: n,
        bootex: n,
        pcdrv: n,
        l_drv: n,
        drivers: n,
        drv_browse: n,
        prep: None,
        result: None,
        need_typed: false,
        l_file: n,
        file: n,
        browse: n,
        l_target: n,
        target: n,
        data: n,
        update: n,
        update_for: Some(u32::MAX),
        summary: n,
        typed_label: n,
        typed: n,
        warn: n,
        ok: n,
        cancel: n,
    };
    let any = run_modal(owner, "Create a rescue USB stick", 900.0, 740.0, Box::new(d));
    any.downcast::<UsbWriter>().ok().and_then(|c| c.result)
}

/// Restore summary for a Macrium `.mrimg` -> disk `disk` (written directly, no conversion).
pub fn confirm_mrimg_restore(owner: HWND, image: &Path, disk: u32) -> Option<(wincore::jobs::MrRestorePrep, bool, bool)> {
    let parts = match wincore::jobs::mrimg_partitions(image) {
        Ok(p) => p,
        Err(e) => {
            error(owner, &format!("Cannot read the Macrium image:\n{e}"));
            return None;
        }
    };
    match run_confirm(owner, "Confirm restore", Src::Mrimg(image.to_path_buf()), disk, Vec::new(), parts)?.0? {
        (Prep::MrRestore(p), v, r) => Some((p, v, r)),
        _ => None,
    }
}

// ---------------------------------------------------------------- new hardware (ReDeploy-like)

const ID_HW_DRIVERS: i32 = 311;
const ID_HW_CLEAR: i32 = 312;

struct NewHardware {
    disk: u32,
    drivers: Option<PathBuf>,
    prep: Option<wincore::redeploy::HwPrep>,
    result: Option<wincore::redeploy::HwPrep>,
    need_typed: bool,
    l_drv: HWND,
    drv: HWND,
    drv_browse: HWND,
    drv_clear: HWND,
    summary: HWND,
    typed_label: HWND,
    typed: HWND,
    ok: HWND,
    cancel: HWND,
}

impl NewHardware {
    fn typed_ok(&self) -> bool {
        !self.need_typed || get_text(self.typed).trim() == self.disk.to_string()
    }
    fn allowed(&self) -> bool {
        self.prep.as_ref().is_some_and(|p| !p.refused())
    }
    fn recompute(&mut self) {
        self.prep = None;
        set_text(self.drv, &self.drivers.as_ref().map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|| "(none)".into()));
        let text = match wincore::redeploy::prepare_hw(self.disk, self.drivers.as_deref(), wincore::pe::is_winpe()) {
            Ok(p) => {
                self.need_typed = p.check.disk.bus_type != wincore::target::BUS_FILE_BACKED_VIRTUAL;
                let t = p.summary().join("\r\n");
                self.prep = Some(p);
                t
            }
            Err(e) => format!("Cannot use disk {}:\r\n{e}", self.disk),
        };
        set_text(self.summary, &text);
        let ok = self.allowed();
        unsafe { ShowWindow(self.typed, if ok && self.need_typed { SW_SHOW } else { SW_HIDE }) };
        set_text(self.typed, "");
        enable(self.typed, ok && self.need_typed);
        set_text(self.typed_label, if ok && self.need_typed { "This is a real disk. To confirm, type its disk number:" } else { "" });
        enable(self.ok, ok && self.typed_ok());
    }
}

impl Dialog for NewHardware {
    fn fonts(&mut self, s: f32) {
        send(self.summary, WM_SETFONT, mono_font(s) as usize, 1);
    }

    fn create(&mut self, h: HWND) {
        self.l_drv = label(h, "Drivers folder:");
        self.drv = edit(h, "", 0, false);
        enable(self.drv, false);
        self.drv_browse = button(h, "Choose...", ID_HW_DRIVERS);
        self.drv_clear = button(h, "None", ID_HW_CLEAR);
        self.summary = edit(h, "", 0, true);
        self.typed_label = label(h, "");
        self.typed = edit(h, "", ID_TYPED, false);
        self.ok = button(h, &format!("Add drivers to disk {}", self.disk), ID_OK);
        self.cancel = button(h, "Cancel", ID_CANCEL);
        self.recompute();
    }

    fn layout(&self, w: i32, h: i32, s: f32) {
        let px = |v: f32| (v * s) as i32;
        let m = px(12.0);
        let lw = px(110.0);
        place(self.l_drv, m, m + px(4.0), lw, px(20.0));
        place(self.drv, m + lw, m, w - 4 * m - lw - px(180.0), px(24.0));
        place(self.drv_browse, w - 2 * m - px(180.0), m - px(1.0), px(100.0), px(27.0));
        place(self.drv_clear, w - m - px(80.0), m - px(1.0), px(80.0), px(27.0));
        let top = m + px(36.0);
        let bottom = h - m - px(30.0);
        place(self.summary, m, top, w - 2 * m, bottom - px(40.0) - top);
        place(self.typed_label, m, bottom - px(30.0), w - 2 * m - px(90.0), px(22.0));
        place(self.typed, w - m - px(80.0), bottom - px(34.0), px(80.0), px(24.0));
        place(self.cancel, w - m - px(100.0), bottom, px(100.0), px(30.0));
        place(self.ok, w - m - px(100.0) - px(8.0) - px(260.0), bottom, px(260.0), px(30.0));
    }

    fn command(&mut self, h: HWND, id: i32, code: u32) -> bool {
        match id {
            ID_HW_DRIVERS => {
                // No folder picker in plain Win32: pick any .inf, its folder (and subfolders) is used.
                let f = [("Driver files (*.inf)", "*.inf")];
                if let Some(p) = file_dialog(h, false, "Pick any .inf file in the drivers folder", &f, "inf", "") {
                    if let Some(dir) = p.parent() {
                        self.drivers = Some(dir.to_path_buf());
                        self.recompute();
                    }
                }
                false
            }
            ID_HW_CLEAR => {
                self.drivers = None;
                self.recompute();
                false
            }
            ID_TYPED if code == EN_CHANGE => {
                enable(self.ok, self.allowed() && self.typed_ok());
                false
            }
            ID_OK => {
                if !self.allowed() || !self.typed_ok() {
                    return false;
                }
                self.result = self.prep.take();
                true
            }
            ID_CANCEL => true,
            _ => false,
        }
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

/// Show what preparing the Windows on `disk` for this PC's hardware would do, confirm.
pub fn new_hardware(owner: HWND, disk: u32) -> Option<wincore::redeploy::HwPrep> {
    let n = null_hwnd();
    let d = NewHardware {
        disk,
        drivers: wincore::redeploy::default_drivers_folder(),
        prep: None,
        result: None,
        need_typed: false,
        l_drv: n,
        drv: n,
        drv_browse: n,
        drv_clear: n,
        summary: n,
        typed_label: n,
        typed: n,
        ok: n,
        cancel: n,
    };
    let any = run_modal(owner, "Add drivers for this PC", 900.0, 560.0, Box::new(d));
    any.downcast::<NewHardware>().ok().and_then(|c| c.result)
}

// ---------------------------------------------------------------- network folder

const ID_NET_CONNECT: i32 = 320;
const ID_NET_DISCONNECT: i32 = 321;

/// Connects an SMB share as a drive letter (images on a NAS / another PC), lists and
/// disconnects network drives. Works in the rescue environment (no Explorer there).
struct NetworkFolder {
    l_unc: HWND,
    unc: HWND,
    l_user: HWND,
    user: HWND,
    l_pass: HWND,
    pass: HWND,
    l_letter: HWND,
    letter: HWND,
    letters: Vec<char>,
    connect: HWND,
    summary: HWND,
    l_drives: HWND,
    drives: HWND,
    mapped: Vec<(String, String)>,
    disconnect: HWND,
    close: HWND,
    log: Vec<String>,
}

impl NetworkFolder {
    fn refresh(&mut self) {
        self.letters = wincore::net::free_letters();
        let mut items = vec!["Automatic".to_string()];
        items.extend(self.letters.iter().map(|c| format!("{c}:")));
        combo_set(self.letter, &items, 0);
        self.mapped = wincore::net::mapped_drives();
        let items: Vec<String> = self.mapped.iter().map(|(l, r)| format!("{l}  {r}")).collect();
        combo_set(self.drives, &items, 0);
        enable(self.disconnect, !self.mapped.is_empty());
        let mut t = String::from(
            "Connect a shared folder of a NAS or another PC as a drive letter; backups can then be saved to it and images restored from it.\r\n\r\n\
             Network folder: \\\\server\\share (or \\\\192.168.1.10\\share). User name: as the server knows it, e.g. nas\\backup or user@domain; leave it empty for a share without password.\r\n\r\n",
        );
        if wincore::pe::is_winpe() {
            t.push_str("Rescue environment: the network needs a cable (or a driver for this PC's network adapter on the rescue media; Wi-Fi is not supported).\r\n\r\n");
        } else {
            t.push_str("Note: drives mapped in Explorer are not visible to Image Rescue (it runs as administrator); connect them here.\r\n\r\n");
        }
        if self.mapped.is_empty() {
            t.push_str("Network drives: none\r\n");
        } else {
            t.push_str("Network drives:\r\n");
            for (l, r) in &self.mapped {
                t.push_str(&format!("  {l}  {r}\r\n"));
            }
        }
        for l in &self.log {
            t.push_str(&format!("\r\n{l}"));
        }
        set_text(self.summary, &t);
    }
}

impl Dialog for NetworkFolder {
    fn fonts(&mut self, s: f32) {
        send(self.summary, WM_SETFONT, mono_font(s) as usize, 1);
    }

    fn create(&mut self, h: HWND) {
        self.l_unc = label(h, "Network folder:");
        self.unc = edit(h, "\\\\", 0, false);
        self.l_user = label(h, "User name:");
        self.user = edit(h, "", 0, false);
        self.l_pass = label(h, "Password:");
        self.pass = child(h, "EDIT", "", WS_TABSTOP | ES_AUTOHSCROLL as u32 | ES_PASSWORD as u32, WS_EX_CLIENTEDGE, 0);
        self.l_letter = label(h, "Drive letter:");
        self.letter = combo(h, 0);
        self.connect = button(h, "Connect", ID_NET_CONNECT);
        self.summary = edit(h, "", 0, true);
        self.l_drives = label(h, "Disconnect:");
        self.drives = combo(h, 0);
        self.disconnect = button(h, "Disconnect", ID_NET_DISCONNECT);
        self.close = button(h, "Close", ID_CANCEL);
        self.refresh();
    }

    fn layout(&self, w: i32, h: i32, s: f32) {
        let px = |v: f32| (v * s) as i32;
        let m = px(12.0);
        let lw = px(110.0);
        let row = px(32.0);
        let half = (w - 2 * m - 2 * lw - px(12.0)) / 2;
        place(self.l_unc, m, m + px(4.0), lw, px(20.0));
        place(self.unc, m + lw, m, w - 2 * m - lw, px(24.0));
        place(self.l_user, m, m + row + px(4.0), lw, px(20.0));
        place(self.user, m + lw, m + row, half, px(24.0));
        place(self.l_pass, m + lw + half + px(12.0), m + row + px(4.0), lw, px(20.0));
        place(self.pass, m + 2 * lw + half + px(12.0), m + row, half, px(24.0));
        place(self.l_letter, m, m + 2 * row + px(4.0), lw, px(20.0));
        place(self.letter, m + lw, m + 2 * row, px(120.0), px(300.0));
        place(self.connect, w - m - px(140.0), m + 2 * row - px(1.0), px(140.0), px(28.0));
        let top = m + 3 * row + px(6.0);
        let bottom = h - m - px(30.0);
        place(self.summary, m, top, w - 2 * m, bottom - px(10.0) - top);
        place(self.l_drives, m, bottom + px(5.0), lw, px(20.0));
        place(self.drives, m + lw, bottom + px(2.0), w - 2 * m - lw - px(240.0), px(300.0));
        place(self.disconnect, w - m - px(220.0), bottom, px(110.0), px(30.0));
        place(self.close, w - m - px(100.0), bottom, px(100.0), px(30.0));
    }

    fn command(&mut self, h: HWND, id: i32, _code: u32) -> bool {
        match id {
            ID_NET_CONNECT => {
                let unc = get_text(self.unc);
                let user = get_text(self.user);
                let pass = get_text(self.pass);
                let sel = combo_sel(self.letter);
                let letter = if sel == 0 { None } else { self.letters.get(sel - 1).copied() };
                let user = (!user.trim().is_empty()).then_some(user.trim().to_string());
                // An empty password with a user name is a valid (empty) password.
                let pass = user.as_ref().map(|_| pass.clone());
                set_text(self.connect, "Connecting...");
                enable(self.connect, false);
                let r = wincore::net::map(&unc, user.as_deref(), pass.as_deref(), letter);
                set_text(self.connect, "Connect");
                enable(self.connect, true);
                set_text(self.pass, "");
                match r {
                    Ok(d) => {
                        crate::log_line(&format!("network folder {} connected as {d}", unc.trim()));
                        self.log.push(format!("Connected {} as {d}. Choose {d} in the file dialogs.", unc.trim()));
                    }
                    Err(e) => {
                        crate::log_line(&format!("network folder: {e}"));
                        error(h, &e);
                    }
                }
                self.refresh();
                false
            }
            ID_NET_DISCONNECT => {
                if let Some((l, r)) = self.mapped.get(combo_sel(self.drives)).cloned() {
                    match wincore::net::unmap(&l) {
                        Ok(()) => {
                            crate::log_line(&format!("network drive {l} ({r}) disconnected"));
                            self.log.push(format!("Disconnected {l}."));
                        }
                        Err(e) => error(h, &e),
                    }
                    self.refresh();
                }
                false
            }
            ID_CANCEL => true,
            _ => false,
        }
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

pub fn network_folder(owner: HWND) {
    let n = null_hwnd();
    let d = NetworkFolder {
        l_unc: n,
        unc: n,
        l_user: n,
        user: n,
        l_pass: n,
        pass: n,
        l_letter: n,
        letter: n,
        letters: Vec::new(),
        connect: n,
        summary: n,
        l_drives: n,
        drives: n,
        mapped: Vec::new(),
        disconnect: n,
        close: n,
        log: Vec::new(),
    };
    run_modal(owner, "Connect network folder", 820.0, 520.0, Box::new(d));
}

// ---------------------------------------------------------------- image picker

const ID_PICK_OTHER: i32 = 330;
const ID_PICK_RESCAN: i32 = 331;

/// Lists the images found on the drives (DESIGN 4: the tool discovers image drives itself),
/// newest first, with when they were taken, the source disk and its Windows.
pub const IMAGE_COLUMNS: [(&str, f32); 6] = [("Made on", 120.0), ("File name", 200.0), ("Backup of disk", 220.0), ("Windows", 330.0), ("Size", 80.0), ("Folder", 260.0)];

/// One image as a row of the image lists.
pub fn image_cells(e: &wincore::images::ImageEntry) -> [String; 6] {
    let name = e.path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let folder = e.path.parent().map(|p| p.display().to_string()).unwrap_or_default();
    let what = if e.problem.is_empty() { e.windows.clone() } else { format!("cannot be read: {}", e.problem) };
    [wincore::images::fmt_time(e.taken_unix), name, e.source.split_whitespace().collect::<Vec<_>>().join(" "), what, fmt_bytes(e.file_bytes), folder]
}

struct ImagePicker {
    title: String,
    intro: HWND,
    list: HWND,
    other: HWND,
    rescan: HWND,
    ok: HWND,
    cancel: HWND,
    entries: Vec<wincore::images::ImageEntry>,
    result: Option<PathBuf>,
}

impl ImagePicker {
    /// Lists the backups the main window knows already, else (or with `search`) looks for them.
    fn fill(&mut self, search: bool) {
        let known = super::with_app(|a| a.images_loaded.then(|| a.images.clone())).flatten();
        let old = unsafe { SetCursor(LoadCursorW(std::ptr::null_mut(), IDC_WAIT)) };
        set_text(self.intro, "Searching the drives for backups...");
        self.entries = known.filter(|_| !search).unwrap_or_else(wincore::images::find_images);
        lv_clear(self.list);
        for e in &self.entries {
            lv_add(self.list, &image_cells(e));
        }
        if !self.entries.is_empty() {
            let mut it: windows_sys::Win32::UI::Controls::LVITEMW = unsafe { std::mem::zeroed() };
            it.stateMask = windows_sys::Win32::UI::Controls::LVIS_SELECTED | windows_sys::Win32::UI::Controls::LVIS_FOCUSED;
            it.state = it.stateMask;
            send(self.list, windows_sys::Win32::UI::Controls::LVM_SETITEMSTATE, 0, &it as *const _ as isize);
        }
        set_text(
            self.intro,
            &if self.entries.is_empty() {
                "No backups were found on the drives (searched 3 folder levels deep). Plug in the drive with your backups and click Search again, connect a network folder, or choose a file.".to_string()
            } else {
                format!("{} backup(s) found on the drives, newest first. Choose one, or choose a file elsewhere.", self.entries.len())
            },
        );
        unsafe { SetCursor(old) };
    }
}

impl Dialog for ImagePicker {
    fn create(&mut self, h: HWND) {
        self.intro = label(h, "");
        self.list = lv_create(h, 0);
        let s = dpi_scale(h);
        let px = |v: f32| (v * s) as i32;
        lv_columns(self.list, &IMAGE_COLUMNS.map(|(n, w)| (n, px(w))));
        self.other = button(h, "Choose a file...", ID_PICK_OTHER);
        self.rescan = button(h, "Search again", ID_PICK_RESCAN);
        self.ok = button(h, "Use this backup", ID_OK);
        self.cancel = button(h, "Cancel", ID_CANCEL);
        self.fill(false);
    }

    fn layout(&self, w: i32, h: i32, s: f32) {
        let px = |v: f32| (v * s) as i32;
        let m = px(12.0);
        place(self.intro, m, m, w - 2 * m, px(36.0));
        let bottom = h - m - px(30.0);
        place(self.list, m, m + px(40.0), w - 2 * m, bottom - px(10.0) - m - px(40.0));
        place(self.other, m, bottom, px(150.0), px(30.0));
        place(self.rescan, m + px(160.0), bottom, px(130.0), px(30.0));
        place(self.ok, w - m - px(250.0), bottom, px(140.0), px(30.0));
        place(self.cancel, w - m - px(100.0), bottom, px(100.0), px(30.0));
    }

    fn command(&mut self, h: HWND, id: i32, _code: u32) -> bool {
        match id {
            ID_OK | ID_DBLCLK => match lv_selected(self.list).and_then(|i| self.entries.get(i)) {
                Some(e) if e.problem.is_empty() => {
                    self.result = Some(e.path.clone());
                    true
                }
                Some(e) => {
                    error(h, &format!("{} cannot be read:\n{}", e.path.display(), e.problem));
                    false
                }
                None => {
                    info(h, "Choose a backup in the list first, or click \"Choose a file...\".");
                    false
                }
            },
            ID_PICK_OTHER => {
                let filter = &[("Backups (*.cimg; *.mrimg)", "*.cimg;*.mrimg"), ("Image Rescue backups (*.cimg)", "*.cimg"), ("Macrium Reflect backups (*.mrimg)", "*.mrimg"), ("All files", "*.*")];
                match file_dialog(h, false, &self.title, filter, "cimg", "") {
                    Some(p) => {
                        self.result = Some(p);
                        true
                    }
                    None => false,
                }
            }
            ID_PICK_RESCAN => {
                self.fill(true);
                false
            }
            ID_CANCEL => true,
            _ => false,
        }
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

/// Image chooser: images found on the drives, or any file.
pub fn pick_image(owner: HWND, title: &str) -> Option<PathBuf> {
    let n = null_hwnd();
    let d = ImagePicker { title: title.to_string(), intro: n, list: n, other: n, rescan: n, ok: n, cancel: n, entries: Vec::new(), result: None };
    let any = run_modal(owner, title, 1100.0, 480.0, Box::new(d));
    any.downcast::<ImagePicker>().ok().and_then(|c| c.result)
}
