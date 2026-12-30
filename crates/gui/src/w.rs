//! Minimal Win32 helpers (windows-sys): controls, text, fonts, dialogs.
#![allow(clippy::missing_safety_doc)]

use std::path::PathBuf;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::Controls::Dialogs::*;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, GetFocus, SetFocus};
use windows_sys::Win32::System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy, ShutdownBlockReasonQuery};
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

/// Windows asks before it restarts, shuts down or signs out, and shows `reason`, until
/// `allow_shutdown`. Both only on the thread of the window.
pub fn block_shutdown(h: HWND, reason: &str) {
    // Longer texts are refused (MAX_STR_BLOCKREASON is 256).
    let t = wide(&reason.chars().take(200).collect::<String>());
    // SAFETY: `t` ends with 0 and outlives the call.
    if unsafe { ShutdownBlockReasonCreate(h, t.as_ptr()) } == 0 {
        wincore::trace::line("power", &format!("a restart cannot be held back: {}", std::io::Error::last_os_error()));
    }
}

pub fn allow_shutdown(h: HWND) {
    // SAFETY: no pointers; without a reason it does nothing.
    unsafe { ShutdownBlockReasonDestroy(h) };
}

/// Answer to WM_QUERYENDSESSION: 0 = not now, 1 = go on.
pub fn may_end_session(h: HWND) -> LRESULT {
    let mut n = 0u32;
    // SAFETY: without a buffer only the length is asked for.
    let blocked = unsafe { ShutdownBlockReasonQuery(h, null_mut(), &mut n) } != 0;
    !blocked as LRESULT
}

pub fn button(parent: HWND, text: &str, id: i32) -> HWND {
    child(parent, "BUTTON", text, WS_TABSTOP | BS_PUSHBUTTON as u32, 0, id)
}

pub fn label(parent: HWND, text: &str) -> HWND {
    child(parent, "STATIC", text, SS_LEFT | SS_NOPREFIX, 0, 0)
}

/// Static control style that windows-sys does not have.
const SS_PATHELLIPSIS: u32 = 0x8000;

/// One line; a path that is too long loses its middle.
pub fn path_label(parent: HWND, text: &str) -> HWND {
    child(parent, "STATIC", text, SS_LEFT | SS_NOPREFIX | SS_PATHELLIPSIS, 0, 0)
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

/// The monitor `h` is on, without the taskbar.
pub fn work_area(h: HWND) -> RECT {
    unsafe {
        let mut m: MONITORINFO = std::mem::zeroed();
        m.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST), &mut m) == 0 {
            SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut m.rcWork as *mut RECT as *mut _, 0);
        }
        m.rcWork
    }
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

/// Fixed width, for logs and summaries. Kept: do not delete it.
pub fn mono_font(scale: f32) -> HFONT {
    crate::theme::fonts(scale).mono
}

/// Makes the font of `mono_font`.
pub fn make_mono(scale: f32) -> HFONT {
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
    let r = unsafe { MessageBoxW(parent, t.as_ptr(), c.as_ptr(), flags) };
    wincore::trace::line("box", &format!("{} -> {}", text, if r == IDOK { "OK" } else { "cancel" }));
    r
}

/// For the session log: which control was used, and with a button of a dialog everything the dialog
/// shows then (plan, warnings, check boxes, lists). What is typed into it is left out (passwords,
/// recovery keys).
pub fn trace_control(parent: HWND, wp: WPARAM, lp: LPARAM) {
    let (c, code) = (lp as HWND, (wp >> 16 & 0xFFFF) as u32);
    if c.is_null() {
        return;
    }
    let class = class_name(c);
    let one_line = |t: String| t.replace("\r\n", " | ").replace(['\n', '\t'], " ");
    // Without the explanation of a tile and the percentage in the sidebar.
    let name = |t: String| one_line(t.split('\t').next().unwrap_or_default().to_string());
    if class == "Button" && code == BN_CLICKED {
        let tick = is_tick(c);
        let state = if tick { format!(" = {}", send(c, BM_GETCHECK, 0, 0)) } else { String::new() };
        wincore::trace::line("click", &format!("\"{}\" id={}{state}", name(get_text(c)), wp & 0xFFFF));
        if !tick && class_name(parent) == "ImageRescueDialog" {
            let mut v: Vec<HWND> = Vec::new();
            unsafe extern "system" fn add(h: HWND, v: LPARAM) -> BOOL {
                (*(v as *mut Vec<HWND>)).push(h);
                1
            }
            unsafe { EnumChildWindows(parent, Some(add), &mut v as *mut _ as LPARAM) };
            let shown = |h: HWND| -> Option<String> {
                let style = unsafe { GetWindowLongPtrW(h, GWL_STYLE) } as u32;
                match class_name(h).as_str() {
                    "Button" if is_tick(h) => Some(format!("[{}] {}", if send(h, BM_GETCHECK, 0, 0) != 0 { "x" } else { " " }, get_text(h))),
                    "ComboBox" => Some(format!("<{}>", get_text(h))),
                    "Edit" if style & ES_READONLY as u32 != 0 => Some(get_text(h)),
                    _ => None,
                }
                .filter(|_| style & WS_VISIBLE != 0)
            };
            let all: Vec<String> = v.into_iter().filter_map(shown).filter(|t| !t.trim().is_empty()).collect();
            wincore::trace::line("dialog", &format!("\"{}\" {}", get_text(parent), all.join(" | ")));
        }
    } else if class == "ComboBox" && code == CBN_SELCHANGE {
        // The text of the box itself changes only after this message.
        let i = send(c, CB_GETCURSEL, 0, 0);
        let mut b = [0u16; 512];
        if i >= 0 && (0..500).contains(&send(c, CB_GETLBTEXTLEN, i as usize, 0)) {
            let n = send(c, CB_GETLBTEXT, i as usize, b.as_mut_ptr() as isize).max(0) as usize;
            wincore::trace::line("choose", &one_line(String::from_utf16_lossy(&b[..n.min(512)])));
        }
    } else if class == "ListBox" && code == LBN_SELCHANGE {
        wincore::trace::line("choose", &format!("disk list id={} row {}", wp & 0xFFFF, send(c, LB_GETCURSEL, 0, 0)));
    }
}

pub fn class_name(h: HWND) -> String {
    let mut b = [0u16; 64];
    let n = unsafe { GetClassNameW(h, b.as_mut_ptr(), 64) };
    String::from_utf16_lossy(&b[..n.max(0) as usize])
}

/// A check box or radio button.
fn is_tick(h: HWND) -> bool {
    let kind = unsafe { GetWindowLongPtrW(h, GWL_STYLE) } & 0xF;
    [BS_CHECKBOX, BS_AUTOCHECKBOX, BS_RADIOBUTTON, BS_AUTORADIOBUTTON].iter().any(|&k| k as isize == kind)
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
    o.Flags = OFN_NOCHANGEDIR | OFN_EXPLORER | match (save, def_ext) {
        // An existing virtual disk is never replaced: no question about it.
        (true, "vhdx") => OFN_PATHMUSTEXIST,
        (true, _) => OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST,
        _ => OFN_FILEMUSTEXIST,
    };
    let ok = unsafe { if save { GetSaveFileNameW(&mut o) } else { GetOpenFileNameW(&mut o) } };
    if ok == 0 {
        return None;
    }
    let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
    let p = PathBuf::from(String::from_utf16_lossy(&buf[..n]));
    wincore::trace::line("choose", &format!("\"{title}\" {}", p.display()));
    Some((p, o.nFilterIndex))
}

// ---------------------------------------------------------------- list view

pub fn lv_create(parent: HWND, id: i32) -> HWND {
    let h = child(
        parent,
        "SysListView32",
        "",
        WS_TABSTOP | WS_BORDER | LVS_REPORT | LVS_SINGLESEL | LVS_SHOWSELALWAYS,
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

pub fn lv_widths(h: HWND, widths: &[i32]) {
    for (i, w) in widths.iter().enumerate() {
        send(h, LVM_SETCOLUMNWIDTH, i, *w as isize);
    }
}

/// Makes the last column as wide as the room that is left (at least as wide as its heading).
pub fn lv_fill(h: HWND, last: usize) {
    send(h, LVM_SETCOLUMNWIDTH, last, LVSCW_AUTOSIZE_USEHEADER as isize);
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
    let h = child(parent, "EDIT", text, style, WS_EX_CLIENTEDGE, id);
    if multiline {
        // Without this a log stops growing after 30000 characters.
        send(h, windows_sys::Win32::UI::Controls::EM_SETLIMITTEXT, 0x7FFF_FFFE, 0);
    }
    h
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

/// Runs `f` on another thread while window `h` is blocked but still drawn; Windows calls a window
/// that does not answer for 5 seconds "not responding".
pub fn busy<T: Send>(h: HWND, f: impl FnOnce() -> T + Send) -> T {
    unsafe {
        let focus = GetFocus();
        EnableWindow(h, 0);
        let r = std::thread::scope(|s| {
            let t = s.spawn(f);
            let mut msg: MSG = std::mem::zeroed();
            while !t.is_finished() {
                MsgWaitForMultipleObjects(0, null(), 0, 50, QS_ALLINPUT);
                while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            t.join().expect("panic = abort")
        });
        EnableWindow(h, 1);
        SetFocus(focus);
        r
    }
}

pub fn null_hwnd() -> HWND {
    null_mut()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only asks this program's own hidden window; nothing is shut down.
    #[test]
    fn a_running_job_holds_back_a_restart_until_it_ends() {
        let (class, none) = (wide("STATIC"), wide(""));
        let h = unsafe { CreateWindowExW(0, class.as_ptr(), none.as_ptr(), WS_OVERLAPPED, 0, 0, 10, 10, null_mut(), null_mut(), hinstance(), null()) };
        assert!(!h.is_null());
        assert_eq!(may_end_session(h), 1);
        block_shutdown(h, &format!("Backup of disk 1 {}", "ü".repeat(400)));
        assert_eq!(may_end_session(h), 0);
        let mut b = [0u16; 257];
        let mut n = b.len() as u32;
        assert!(unsafe { ShutdownBlockReasonQuery(h, b.as_mut_ptr(), &mut n) } != 0);
        assert!(String::from_utf16_lossy(&b).starts_with("Backup of disk 1"));
        allow_shutdown(h);
        assert_eq!(may_end_session(h), 1);
        allow_shutdown(h);
        unsafe { DestroyWindow(h) };
    }
}
