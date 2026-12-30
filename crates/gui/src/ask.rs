//! Question window with the action as the button text ("Back up", "Stop the restore"), instead
//! of OK/Cancel message boxes. Its state is its own, so it may open over any other window.

use crate::theme::{self, Role};
use crate::w::*;
use std::cell::Cell;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::{InvalidateRect, MapWindowPoints};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, GetFocus, SetFocus};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const CLASS: &str = "ImageRescueAsk";
/// Height of the bar with the buttons.
const BAR: f32 = 56.0;
const ID_YES: i32 = 100;
const ID_NO: i32 = 2;
/// "No" of `ask3`: not the id that Esc sends.
const ID_NO3: i32 = 101;
/// The headline: its font is larger than the others.
const ID_TITLE: i32 = 102;

pub struct Ask<'a> {
    pub title: &'a str,
    pub body: &'a str,
    /// Shown in red under the text.
    pub warnings: &'a [String],
    pub yes: &'a str,
    pub no: &'a str,
    /// The action loses data: red button.
    pub danger: bool,
}

unsafe extern "system" fn proc_(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if let Some(r) = theme::paint_message(msg, wp, lp) {
        return r;
    }
    match msg {
        WM_DPICHANGED => {
            // Moved to a monitor with another scale: everything keeps its place, new size.
            let new = (wp & 0xFFFF) as f32 / 96.0;
            let old = f32::from_bits(SetWindowLongPtrW(h, SCALE, new.to_bits() as isize) as u32);
            let taller = if old > 0.0 { rescale(h, new, new / old) } else { 0 };
            let r = &*(lp as *const RECT);
            SetWindowPos(h, std::ptr::null_mut(), r.left, r.top, r.right - r.left, r.bottom - r.top + taller, SWP_NOZORDER | SWP_NOACTIVATE);
            InvalidateRect(h, std::ptr::null(), 1);
            0
        }
        WM_ERASEBKGND => {
            let mut rc: RECT = std::mem::zeroed();
            GetClientRect(h, &mut rc);
            let dc = wp as windows_sys::Win32::Graphics::Gdi::HDC;
            let top = rc.bottom - (BAR * dpi_scale(h)).round() as i32;
            theme::fill(dc, &RECT { bottom: top, ..rc }, theme::WHITE);
            theme::fill(dc, &RECT { top, ..rc }, theme::CARD);
            theme::fill(dc, &RECT { top, bottom: top + 1, ..rc }, theme::LINE);
            1
        }
        WM_COMMAND => {
            let yes = GetDlgItem(h, ID_YES);
            let answer = match (wp & 0xFFFF) as i32 {
                ID_YES => Some(true),
                // Enter without a pushed button: only the focused button counts.
                1 => Some(GetFocus() == yes),
                ID_NO3 => Some(false),
                // Esc in `ask3` is no answer.
                ID_NO if GetDlgItem(h, ID_NO).is_null() => None,
                ID_NO => Some(false),
                _ => return 0,
            };
            let p = GetWindowLongPtrW(h, GWLP_USERDATA) as *const Cell<Option<bool>>;
            if !p.is_null() {
                (*p).set(answer);
            }
            DestroyWindow(h);
            0
        }
        _ => DefWindowProcW(h, msg, wp, lp),
    }
}

/// Window memory (`cbWndExtra`): the scale the controls are laid out for, as f32 bits.
const SCALE: WINDOW_LONG_PTR_INDEX = 0;

/// Fonts for `scale`; places and sizes of all controls times `k`. Texts are measured again (lines
/// break elsewhere) and move what is below them; returns by how much in all.
unsafe fn rescale(h: HWND, scale: f32, k: f32) -> i32 {
    let f = theme::fonts(scale);
    let px = |v: i32| (v as f32 * k).round() as i32;
    let mut down = 0;
    // From top to bottom, as they were made.
    let mut c = GetWindow(h, GW_CHILD);
    while !c.is_null() {
        let mut r: RECT = std::mem::zeroed();
        GetWindowRect(c, &mut r);
        MapWindowPoints(std::ptr::null_mut(), h, &mut r as *mut RECT as *mut POINT, 2);
        let title = GetDlgCtrlID(c) == ID_TITLE;
        let font = if title { f.title } else { f.body };
        send(c, WM_SETFONT, font as usize, 1);
        let (y, w, hh) = (px(r.top) + down, px(r.right - r.left), px(r.bottom - r.top));
        let need = if class_name(c) == "Static" {
            theme::text_size(h, &get_text(c), font, w).1 + if title { 0 } else { (4.0 * scale).round() as i32 }
        } else {
            hh
        };
        place(c, px(r.left), y, w, need);
        down += need - hh;
        c = GetWindow(c, GW_HWNDNEXT);
    }
    down
}

pub fn register() {
    let class = wide(CLASS);
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(proc_),
        cbWndExtra: std::mem::size_of::<isize>() as i32,
        hInstance: hinstance(),
        hCursor: unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW) },
        hbrBackground: theme::brush(theme::WHITE),
        lpszClassName: class.as_ptr(),
        ..unsafe { std::mem::zeroed() }
    };
    unsafe { RegisterClassExW(&wc) };
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Plain,
    Three,
    Stop,
}

thread_local! {
    /// The open question of `ask3`, so that it can be taken back.
    static OPEN: Cell<HWND> = const { Cell::new(std::ptr::null_mut()) };
    /// The open question of `ask_stop`.
    static STOP: Cell<HWND> = const { Cell::new(std::ptr::null_mut()) };
}

/// Closes an open `ask_stop` question: the job it is about has ended.
pub fn dismiss_stop() {
    let h = STOP.replace(std::ptr::null_mut());
    if !h.is_null() {
        unsafe {
            // Now, not when its loop ends: the end of the job may open the next question.
            EnableWindow(GetWindow(h, GW_OWNER), 1);
            DestroyWindow(h);
        }
    }
}

/// Closes an open `ask3` question without an answer (it no longer matters).
pub fn dismiss() {
    let h = OPEN.replace(std::ptr::null_mut());
    if !h.is_null() {
        unsafe { DestroyWindow(h) };
    }
}

/// Asks and waits. Closing the window or Esc = no; "no" has the keyboard focus.
pub fn ask(owner: HWND, a: &Ask) -> bool {
    question(owner, a, Kind::Plain) == Some(true)
}

/// Like `ask`, about the running job: `dismiss_stop` closes it.
pub fn ask_stop(owner: HWND, a: &Ask) -> bool {
    question(owner, a, Kind::Stop) == Some(true)
}

/// Like `ask`, but closing the window is no answer (None), and `dismiss` closes it.
pub fn ask3(owner: HWND, a: &Ask) -> Option<bool> {
    question(owner, a, Kind::Three)
}

fn question(owner: HWND, a: &Ask, kind: Kind) -> Option<bool> {
    let open = kind == Kind::Three;
    let s = dpi_scale(owner);
    let px = |v: f32| (v * s).round() as i32;
    let f = theme::fonts(s);
    let work = work_area(owner);
    let m = px(20.0);
    let w = px(600.0).min(work.right - work.left - px(20.0));
    let inner = w - 2 * m;
    let warn = a.warnings.join("\n\n");
    let title_h = theme::text_size(owner, a.title, f.title, inner).1;
    let mut body_h = theme::text_size(owner, a.body, f.body, inner).1 + px(4.0);
    let mut warn_h = if warn.is_empty() { 0 } else { theme::text_size(owner, &warn, f.body, inner).1 + px(4.0) };
    let rest = m + title_h + px(12.0) + if warn_h > 0 { px(12.0) } else { 0 } + px(20.0) + px(BAR);
    // Too long for the screen: the text scrolls.
    let room = (work.bottom - work.top) - px(60.0) - rest;
    let scroll = body_h + warn_h > room;
    if scroll {
        warn_h = warn_h.min(room / 2);
        body_h = body_h.min(room - warn_h);
    }
    let client_h = rest + body_h + warn_h;
    let answer: Cell<Option<bool>> = Cell::new(None);
    unsafe {
        let style = WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN;
        let mut r = RECT { left: 0, top: 0, right: w, bottom: client_h };
        windows_sys::Win32::UI::HiDpi::AdjustWindowRectExForDpi(&mut r, style, 0, WS_EX_DLGMODALFRAME, (s * 96.0) as u32);
        let (ww, hh) = (r.right - r.left, r.bottom - r.top);
        let mut o: RECT = std::mem::zeroed();
        GetWindowRect(owner, &mut o);
        let x = (o.left + (o.right - o.left - ww) / 2).clamp(work.left, (work.right - ww).max(work.left));
        let y = (o.top + (o.bottom - o.top - hh) / 3).clamp(work.top, (work.bottom - hh).max(work.top));
        let (class, caption) = (wide(CLASS), wide(crate::APP_TITLE));
        let h = CreateWindowExW(WS_EX_DLGMODALFRAME, class.as_ptr(), caption.as_ptr(), style, x, y, ww, hh, owner, std::ptr::null_mut(), hinstance(), std::ptr::null());
        if h.is_null() {
            return None;
        }
        SetWindowLongPtrW(h, GWLP_USERDATA, &answer as *const Cell<Option<bool>> as isize);
        let block = |t: &str| if scroll { edit(h, &t.replace('\n', "\r\n"), 0, true) } else { label(h, t) };
        SetWindowLongPtrW(h, SCALE, s.to_bits() as isize);
        let title = label(h, a.title);
        SetWindowLongPtrW(title, GWLP_ID, ID_TITLE as isize);
        let body = block(a.body);
        let warning = (!warn.is_empty()).then(|| block(&warn));
        let yes = button(h, a.yes, ID_YES);
        let no = button(h, a.no, if open { ID_NO3 } else { ID_NO });
        set_font_all(h, f.body);
        send(title, WM_SETFONT, f.title as usize, 1);
        theme::set_role(yes, if a.danger { Role::Danger } else { Role::Primary });
        let mut y = m;
        place(title, m, y, inner, title_h);
        y += title_h + px(12.0);
        place(body, m, y, inner, body_h);
        y += body_h;
        if let Some(l) = warning {
            theme::set_role(l, Role::Warning);
            y += px(12.0);
            place(l, m, y, inner, warn_h);
            y += warn_h;
        }
        y += px(20.0) + px(12.0);
        let bw = |t: &str| (theme::text_size(h, t, f.body, 4000).0 + px(36.0)).max(px(110.0));
        let (yw, nw) = (bw(a.yes), bw(a.no));
        place(no, w - m - nw, y, nw, px(32.0));
        place(yes, w - m - nw - px(8.0) - yw, y, yw, px(32.0));
        if open {
            OPEN.set(h);
        }
        if kind == Kind::Stop {
            STOP.set(h);
        }
        EnableWindow(owner, 0);
        ShowWindow(h, SW_SHOW);
        SetFocus(no);
        let mut msg: MSG = std::mem::zeroed();
        while IsWindow(h) != 0 && GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            if IsDialogMessageW(h, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if open {
            OPEN.set(std::ptr::null_mut());
        }
        if kind == Kind::Stop {
            STOP.set(std::ptr::null_mut());
        }
        EnableWindow(owner, 1);
        SetForegroundWindow(owner);
    }
    let r = answer.get();
    let text = if a.danger || !a.warnings.is_empty() { format!(" body: {}", a.body) } else { String::new() };
    let warn = if a.warnings.is_empty() { String::new() } else { format!(" warnings: {}", a.warnings.join(" | ")) };
    wincore::trace::line("ask", &format!("\"{}\" -> {}{text}{warn}", a.title, match r {
        Some(true) => a.yes,
        Some(false) => a.no,
        None => "(closed)",
    }));
    r
}
