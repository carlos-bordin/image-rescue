//! Modal windows: restore confirmation and "new test virtual disk".

use crate::w::*;
use std::any::Any;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use wincore::jobs::{fmt_bytes, RestorePrep};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::{COLOR_BTNFACE, HBRUSH};
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow;

const CLASS: &str = "ImageRescueDialog";

const ID_OK: i32 = 1;
const ID_CANCEL: i32 = 2;
const ID_GROW: i32 = 300;
const ID_BROWSE: i32 = 301;
const ID_MATCH: i32 = 302;
const ID_TYPED: i32 = 304;
const EN_CHANGE: u32 = 0x0300;

trait Dialog: Any {
    fn create(&mut self, h: HWND);
    fn layout(&self, w: i32, h: i32, s: f32);
    /// Returns true to close the dialog.
    fn command(&mut self, h: HWND, id: i32, code: u32) -> bool;
    fn into_any(self: Box<Self>) -> Box<dyn Any>;
    /// After the UI font is set (e.g. monospace for summaries).
    fn fonts(&mut self, _s: f32) {}
}

thread_local! {
    static DLG: RefCell<Option<Box<dyn Dialog>>> = const { RefCell::new(None) };
}

unsafe extern "system" fn proc_(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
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
        hbrBackground: (COLOR_BTNFACE + 1) as usize as HBRUSH,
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
    let (ww, hh) = ((w * s) as i32, (hgt * s) as i32);
    let h = unsafe {
        CreateWindowExW(
            WS_EX_DLGMODALFRAME,
            class.as_ptr(),
            t.as_ptr(),
            WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_THICKFRAME,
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

// ---------------------------------------------------------------- restore confirmation

struct ConfirmRestore {
    image: PathBuf,
    disk: u32,
    parts: Vec<(u32, u64, u64, bool)>,
    prep: Option<RestorePrep>,
    result: Option<(RestorePrep, bool)>,
    intro: HWND,
    summary: HWND,
    grow_label: HWND,
    grow: HWND,
    verify: HWND,
    /// Physical target (rescue environment only): the disk number must be typed to enable OK.
    need_typed: bool,
    typed_label: HWND,
    typed: HWND,
    warn: HWND,
    ok: HWND,
    cancel: HWND,
}

impl ConfirmRestore {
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
        let grow = self.grow_choice();
        // Physical targets are allowed only in the rescue environment (WinPE).
        let (text, ok) = match wincore::jobs::prepare_restore(&self.image, self.disk, grow, wincore::pe::is_winpe()) {
            Ok(p) => {
                let ok = !p.refused();
                self.need_typed = p.check.disk.bus_type != wincore::target::BUS_FILE_BACKED_VIRTUAL;
                let t = p.summary().join("\r\n");
                self.prep = Some(p);
                (t, ok)
            }
            Err(e) => {
                self.prep = None;
                (format!("Cannot restore to disk {}:\r\n{e}", self.disk), false)
            }
        };
        set_text(self.summary, &text);
        enable(self.typed, ok && self.need_typed);
        unsafe { ShowWindow(self.typed, if ok && self.need_typed { SW_SHOW } else { SW_HIDE }) };
        set_text(
            self.typed_label,
            if self.need_typed { "This is a real disk. To confirm, type its disk number:" } else { "" },
        );
        enable(self.ok, ok && self.typed_ok());
        set_text(
            self.warn,
            &if ok {
                format!("Everything currently on disk {} will be overwritten. This cannot be undone.", self.disk)
            } else {
                "This target was refused (see REFUSED above). Nothing will be written.".into()
            },
        );
    }
}

impl Dialog for ConfirmRestore {
    fn fonts(&mut self, s: f32) {
        send(self.summary, WM_SETFONT, mono_font(s) as usize, 1);
    }

    fn create(&mut self, h: HWND) {
        self.intro = label(h, &format!("Restore {}\r\nonto disk {}. Please check the summary:", self.image.display(), self.disk));
        self.summary = edit(h, "", 0, true);
        self.grow_label = label(h, "After restoring, grow this partition into the free space (optional):");
        self.grow = combo(h, ID_GROW);
        let mut items = vec!["Do not grow any partition".to_string()];
        for p in self.parts.iter().filter(|p| p.3) {
            items.push(format!("Partition {} (NTFS, {}, at {})", p.0, fmt_bytes(p.2), fmt_bytes(p.1)));
        }
        combo_set(self.grow, &items, 0);
        self.verify = checkbox(h, "Check the whole image before writing (recommended)", 0, true);
        self.typed_label = label(h, "");
        self.typed = edit(h, "", ID_TYPED, false);
        self.warn = label(h, "");
        self.ok = button(h, &format!("Restore and overwrite disk {}", self.disk), ID_OK);
        self.cancel = button(h, "Cancel", ID_CANCEL);
        self.recompute();
    }

    fn layout(&self, w: i32, h: i32, s: f32) {
        let px = |v: f32| (v * s) as i32;
        let m = px(12.0);
        place(self.intro, m, m, w - 2 * m, px(36.0));
        let bottom = h - m - px(30.0);
        let sum_bottom = bottom - px(120.0);
        place(self.summary, m, m + px(40.0), w - 2 * m, sum_bottom - (m + px(40.0)));
        place(self.grow_label, m, sum_bottom + px(8.0), w - 2 * m, px(20.0));
        place(self.grow, m, sum_bottom + px(28.0), px(420.0), px(200.0));
        place(self.verify, m, sum_bottom + px(60.0), (w - 2 * m) / 2, px(22.0));
        place(self.typed_label, w / 2, sum_bottom + px(62.0), w / 2 - m - px(90.0), px(22.0));
        place(self.typed, w - m - px(80.0), sum_bottom + px(58.0), px(80.0), px(24.0));
        place(self.warn, m, sum_bottom + px(88.0), w - 2 * m, px(22.0));
        place(self.cancel, w - m - px(100.0), bottom, px(100.0), px(30.0));
        place(self.ok, w - m - px(100.0) - px(8.0) - px(260.0), bottom, px(260.0), px(30.0));
    }

    fn command(&mut self, _h: HWND, id: i32, code: u32) -> bool {
        match id {
            ID_TYPED if code == EN_CHANGE => {
                enable(self.ok, self.prep.as_ref().is_some_and(|p| !p.refused()) && self.typed_ok());
                false
            }
            ID_GROW if code == CBN_SELCHANGE => {
                self.recompute();
                false
            }
            ID_OK => {
                if !self.typed_ok() {
                    return false;
                }
                if let Some(p) = self.prep.take() {
                    if !p.refused() {
                        self.result = Some((p, checked(self.verify)));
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

/// Shows the restore summary for `image` -> disk `disk`. Returns the confirmed plan and
/// whether to verify first, or None if the user cancelled / the target was refused.
pub fn confirm_restore(owner: HWND, image: &Path, disk: u32) -> Option<(RestorePrep, bool)> {
    let parts = match imgcore::Image::open(image).map_err(|e| e.to_string()).and_then(|i| wincore::jobs::image_partitions(&i)) {
        Ok(p) => p,
        Err(e) => {
            error(owner, &format!("Cannot read the image:\n{e}"));
            return None;
        }
    };
    let n = null_hwnd();
    let d = ConfirmRestore {
        image: image.to_path_buf(),
        disk,
        parts,
        prep: None,
        result: None,
        intro: n,
        summary: n,
        grow_label: n,
        grow: n,
        verify: n,
        need_typed: false,
        typed_label: n,
        typed: n,
        warn: n,
        ok: n,
        cancel: n,
    };
    let any = run_modal(owner, "Confirm restore", 900.0, 640.0, Box::new(d));
    any.downcast::<ConfirmRestore>().ok().and_then(|c| c.result)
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
        self.matchb = button(h, "Same size as an image...", ID_MATCH);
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
                        Ok(g) if g >= 0.1 && g <= 65536.0 => (g * (1u64 << 30) as f64) as u64,
                        _ => {
                            error(h, "Enter a size in GiB, for example 64 or 237.5.");
                            return false;
                        }
                    },
                };
                if path.extension().map(|e| e.to_ascii_lowercase() != "vhdx").unwrap_or(true) {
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
    let any = run_modal(owner, "New test virtual disk", 760.0, 330.0, Box::new(d));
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
        self.note = label(
            h,
            "The ISO holds Windows PE (from the Windows ADK installed on this computer) with Image Rescue, which starts \
             automatically. Write it to a USB stick with Rufus (default settings). It boots on UEFI (Secure Boot on or off) \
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
        place(self.note, m, y + px(36.0), w - 2 * m, px(130.0));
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
                    exe_dir: exe.parent().map(Path::to_path_buf).unwrap_or_default(),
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
        note: n,
        ok: n,
        cancel: n,
    };
    let any = run_modal(owner, "Create rescue ISO", 760.0, 380.0, Box::new(d));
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
    fn fonts(&mut self, s: f32) {
        send(self.summary, WM_SETFONT, mono_font(s) as usize, 1);
    }

    fn create(&mut self, h: HWND) {
        self.l_file = label(h, "Windows image (.wim / .esd):");
        self.file = edit(h, "", 0, false);
        self.browse = button(h, "Choose...", ID_BROWSE);
        self.l_edition = label(h, "Edition / image:");
        self.edition = combo(h, ID_EDITION);
        self.summary = edit(h, "", 0, true);
        self.typed_label = label(h, "");
        self.typed = edit(h, "", ID_TYPED, false);
        self.warn = label(h, "");
        self.ok = button(h, &format!("Erase disk {} and apply", self.disk), ID_OK);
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
                if let Some(p) = file_dialog(h, false, "Choose a Windows image", &f, "wim", "") {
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
    let any = run_modal(owner, "Apply a Windows image to a disk", 900.0, 560.0, Box::new(d));
    any.downcast::<ApplyWim>().ok().and_then(|c| c.result)
}
