//! Minimal Win32 helpers (windows-sys): controls, text, fonts, dialogs.
#![allow(clippy::missing_safety_doc)]

use std::path::PathBuf;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::Controls::Dialogs::*;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows_sys::Win32::System::SystemServices::{SS_LEFT, SS_NOPREFIX};
use windows_sys::core::BOOL;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn hinstance() -> HINSTANCE {
    unsafe { windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(null()) }
}

/// Child control. `class` e.g. "BUTTON", "EDIT", "STATIC", "COMBOBOX", WC_LISTVIEW.
pub fn child(parent: HWND, class: &str, text: &str, style: u32, ex: u32, id: i32) -> HWND {
    let c = wide(class);
    let t = wide(text);
    unsafe {
        CreateWindowExW(
            ex,
            c.as_ptr(),
            t.as_ptr(),
            WS_CHILD | WS_VISIBLE | style,
            0,
            0,
            10,
            10,
            parent,
            id as isize as HMENU,
            hinstance(),
            null(),
        )
    }
}

pub fn button(parent: HWND, text: &str, id: i32) -> HWND {
    child(parent, "BUTTON", text, WS_TABSTOP | BS_PUSHBUTTON as u32, 0, id)
}

pub fn label(parent: HWND, text: &str) -> HWND {
    child(parent, "STATIC", text, SS_LEFT as u32 | SS_NOPREFIX as u32, 0, 0)
}

pub fn set_text(h: HWND, s: &str) {
    let w = wide(s);
    unsafe { SetWindowTextW(h, w.as_ptr()) };
}

pub fn get_text(h: HWND) -> String {
    unsafe {
        let n = GetWindowTextLengthW(h);
        let mut b = vec![0u16; n as usize + 1];
        let got = GetWindowTextW(h, b.as_mut_ptr(), b.len() as i32);
        String::from_utf16_lossy(&b[..got as usize])
    }
}

pub fn place(h: HWND, x: i32, y: i32, w: i32, hh: i32) {
    unsafe { MoveWindow(h, x, y, w.max(0), hh.max(0), 1) };
}

pub fn enable(h: HWND, on: bool) {
    unsafe { EnableWindow(h, on as i32) };
}

pub fn send(h: HWND, msg: u32, wp: usize, lp: isize) -> isize {
    unsafe { SendMessageW(h, msg, wp, lp) }
}

pub fn dpi_scale(h: HWND) -> f32 {
    #[cfg(feature = "demo")]
    if let Some(s) = std::env::var("IR_SCALE").ok().and_then(|s| s.parse().ok()) {
        return s;
    }
    let d = unsafe { GetDpiForWindow(h) };
    if d == 0 {
        1.0
    } else {
        d as f32 / 96.0
    }
}

/// The system message font (Segoe UI) at `px` pixels for 96 DPI, scaled.
pub fn font(scale: f32, px: f32, weight: i32) -> HFONT {
    unsafe {
        let mut m: NONCLIENTMETRICSW = std::mem::zeroed();
        m.cbSize = std::mem::size_of::<NONCLIENTMETRICSW>() as u32;
        SystemParametersInfoW(SPI_GETNONCLIENTMETRICS, m.cbSize, &mut m as *mut _ as *mut _, 0);
        let mut lf = m.lfMessageFont;
        lf.lfHeight = -(px * scale).round() as i32;
        lf.lfWeight = weight;
        // Windows PE has Segoe UI in italics only: take the first font that comes out upright.
        for face in ["", "Tahoma", "Microsoft Sans Serif"] {
            if !face.is_empty() {
                let f = wide(face);
                lf.lfFaceName = [0; 32];
                lf.lfFaceName[..f.len()].copy_from_slice(&f);
            }
            let h = CreateFontIndirectW(&lf);
            if lf.lfItalic != 0 || !is_italic(h) {
                return h;
            }
            DeleteObject(h);
        }
        CreateFontIndirectW(&m.lfMessageFont)
    }
}

/// Whether the font Windows really chose is an italic one.
fn is_italic(f: HFONT) -> bool {
    unsafe {
        let dc = GetDC(null_mut());
        let old = SelectObject(dc, f);
        let mut tm: TEXTMETRICW = std::mem::zeroed();
        GetTextMetricsW(dc, &mut tm);
        SelectObject(dc, old);
        ReleaseDC(null_mut(), dc);
        tm.tmItalic != 0
    }
}

pub fn ui_font(scale: f32) -> HFONT {
    crate::theme::fonts(scale).body
}

pub fn mono_font(scale: f32) -> HFONT {
    unsafe {
        let mut lf: LOGFONTW = std::mem::zeroed();
        lf.lfHeight = (-13.0 * scale) as i32;
        let face = wide("Consolas");
        lf.lfFaceName[..face.len()].copy_from_slice(&face);
        CreateFontIndirectW(&lf)
    }
}

pub fn set_font_all(parent: HWND, font: HFONT) {
    unsafe extern "system" fn cb(h: HWND, lp: LPARAM) -> BOOL {
        SendMessageW(h, WM_SETFONT, lp as usize, 1);
        1
    }
    unsafe { EnumChildWindows(parent, Some(cb), font as isize) };
}

pub fn msgbox(parent: HWND, text: &str, title: &str, flags: u32) -> i32 {
    let t = wide(text);
    let c = wide(title);
    unsafe { MessageBoxW(parent, t.as_ptr(), c.as_ptr(), flags) }
}

pub fn info(parent: HWND, text: &str) {
    msgbox(parent, text, "Image Rescue", MB_OK | MB_ICONINFORMATION);
}

pub fn error(parent: HWND, text: &str) {
    msgbox(parent, text, "Image Rescue", MB_OK | MB_ICONERROR);
}

/// OK/Cancel box, for small questions inside a dialog; main window questions use `ask`.
pub fn confirm(parent: HWND, text: &str) -> bool {
    msgbox(parent, text, "Image Rescue", MB_OKCANCEL | MB_ICONWARNING | MB_DEFBUTTON2) == IDOK
}

/// Open/save dialog. `filter` pairs like ("Disk images (*.cimg)", "*.cimg").
pub fn file_dialog(parent: HWND, save: bool, title: &str, filter: &[(&str, &str)], def_ext: &str, initial: &str) -> Option<PathBuf> {
    file_dialog_ex(parent, save, title, filter, def_ext, initial).map(|(p, _)| p)
}

/// `file_dialog` that also returns the file type chosen (1-based index into `filter`).
pub fn file_dialog_ex(parent: HWND, save: bool, title: &str, filter: &[(&str, &str)], def_ext: &str, initial: &str) -> Option<(PathBuf, u32)> {
    let mut f: Vec<u16> = Vec::new();
    for (a, b) in filter {
        f.extend(a.encode_utf16());
        f.push(0);
        f.extend(b.encode_utf16());
        f.push(0);
    }
    f.push(0);
    let mut buf = vec![0u16; 4096];
    let init = initial.encode_utf16().collect::<Vec<_>>();
    buf[..init.len().min(4000)].copy_from_slice(&init[..init.len().min(4000)]);
    let t = wide(title);
    let de = wide(def_ext);
    let mut o: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    o.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    o.hwndOwner = parent;
    o.lpstrFilter = f.as_ptr();
    o.lpstrFile = buf.as_mut_ptr();
    o.nMaxFile = buf.len() as u32;
    o.lpstrTitle = t.as_ptr();
    o.lpstrDefExt = de.as_ptr();
    o.Flags = OFN_NOCHANGEDIR | OFN_EXPLORER | if save { OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST } else { OFN_FILEMUSTEXIST };
    let ok = unsafe { if save { GetSaveFileNameW(&mut o) } else { GetOpenFileNameW(&mut o) } };
    if ok == 0 {
        return None;
    }
    let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
    Some((PathBuf::from(String::from_utf16_lossy(&buf[..n])), o.nFilterIndex))
}

// ---------------------------------------------------------------- list view

pub fn lv_create(parent: HWND, id: i32) -> HWND {
    let h = child(
        parent,
        "SysListView32",
        "",
        WS_TABSTOP | WS_BORDER | LVS_REPORT as u32 | LVS_SINGLESEL as u32 | LVS_SHOWSELALWAYS as u32,
        0,
        id,
    );
    let ex = LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER;
    send(h, LVM_SETEXTENDEDLISTVIEWSTYLE, ex as usize, ex as isize);
    h
}

pub fn lv_columns(h: HWND, cols: &[(&str, i32)]) {
    for (i, (name, width)) in cols.iter().enumerate() {
        let w = wide(name);
        let mut c: LVCOLUMNW = unsafe { std::mem::zeroed() };
        c.mask = LVCF_TEXT | LVCF_WIDTH;
        c.cx = *width;
        c.pszText = w.as_ptr() as *mut _;
        send(h, LVM_INSERTCOLUMNW, i, &c as *const _ as isize);
    }
}

pub fn lv_clear(h: HWND) {
    send(h, LVM_DELETEALLITEMS, 0, 0);
}

pub fn lv_add(h: HWND, cells: &[String]) {
    let count = send(h, LVM_GETITEMCOUNT, 0, 0) as i32;
    for (i, text) in cells.iter().enumerate() {
        let w = wide(text);
        let mut it: LVITEMW = unsafe { std::mem::zeroed() };
        it.mask = LVIF_TEXT;
        it.iItem = count;
        it.iSubItem = i as i32;
        it.pszText = w.as_ptr() as *mut _;
        if i == 0 {
            send(h, LVM_INSERTITEMW, 0, &it as *const _ as isize);
        } else {
            send(h, LVM_SETITEMTEXTW, count as usize, &it as *const _ as isize);
        }
    }
}

pub fn lv_select(h: HWND, i: usize) {
    let mut it: LVITEMW = unsafe { std::mem::zeroed() };
    it.stateMask = LVIS_SELECTED | LVIS_FOCUSED;
    it.state = it.stateMask;
    send(h, LVM_SETITEMSTATE, i, &it as *const _ as isize);
}

pub fn lv_selected(h: HWND) -> Option<usize> {
    let i = send(h, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as isize);
    if i < 0 {
        None
    } else {
        Some(i as usize)
    }
}

// ---------------------------------------------------------------- combo / check / edit

pub fn combo(parent: HWND, id: i32) -> HWND {
    child(parent, "COMBOBOX", "", WS_TABSTOP | WS_VSCROLL | CBS_DROPDOWNLIST as u32, 0, id)
}

pub fn combo_set(h: HWND, items: &[String], sel: usize) {
    send(h, CB_RESETCONTENT, 0, 0);
    for s in items {
        let w = wide(s);
        send(h, CB_ADDSTRING, 0, w.as_ptr() as isize);
    }
    send(h, CB_SETCURSEL, sel, 0);
}

pub fn combo_sel(h: HWND) -> usize {
    send(h, CB_GETCURSEL, 0, 0).max(0) as usize
}

pub fn checkbox(parent: HWND, text: &str, id: i32, checked: bool) -> HWND {
    let h = child(parent, "BUTTON", text, WS_TABSTOP | BS_AUTOCHECKBOX as u32, 0, id);
    send(h, BM_SETCHECK, checked as usize, 0);
    h
}

pub fn checked(h: HWND) -> bool {
    send(h, BM_GETCHECK, 0, 0) == 1
}

pub fn edit(parent: HWND, text: &str, id: i32, multiline: bool) -> HWND {
    let style = if multiline {
        WS_VSCROLL | ES_MULTILINE as u32 | ES_READONLY as u32 | ES_AUTOVSCROLL as u32
    } else {
        WS_TABSTOP | ES_AUTOHSCROLL as u32
    };
    child(parent, "EDIT", text, style, WS_EX_CLIENTEDGE, id)
}

/// Appends a line to a read-only multi-line edit and scrolls to it.
pub fn append_line(h: HWND, line: &str) {
    let len = unsafe { GetWindowTextLengthW(h) } as usize;
    send(h, EM_SETSEL, len, len as isize);
    let w = wide(&format!("{}\r\n", line.replace("\r\n", "\n").replace('\n', "\r\n")));
    send(h, EM_REPLACESEL, 0, w.as_ptr() as isize);
}

pub fn progress_bar(parent: HWND) -> HWND {
    let h = child(parent, "msctls_progress32", "", 0, 0, 0);
    send(h, PBM_SETRANGE32, 0, 1000);
    h
}

pub fn null_hwnd() -> HWND {
    null_mut()
}
