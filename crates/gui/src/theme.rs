//! Look of the program: colors, fonts, and drawing of buttons, disk cards and the sidebar.
//! Plain GDI, so it looks the same on Windows 10/11 and in Windows PE (no theme service there).
//! Controls stay real Win32 controls (keyboard, screen readers); only their painting is ours.

use crate::w::*;
use wincore::diskview::{PartKind, PartView};
use wincore::jobs::fmt_bytes;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const fn rgb(v: u32) -> COLORREF {
    ((v & 0xFF) << 16) | (v & 0xFF00) | (v >> 16)
}

pub const WHITE: COLORREF = rgb(0xFFFFFF);
pub const TEXT: COLORREF = rgb(0x1B2430);
pub const MUTED: COLORREF = rgb(0x5A6675);
pub const FAINT: COLORREF = rgb(0x7C8794);
pub const LINE: COLORREF = rgb(0xD5DAE1);
pub const CARD: COLORREF = rgb(0xF6F8FA);
pub const ACCENT: COLORREF = rgb(0x1A5FB4);
pub const ACCENT_HOT: COLORREF = rgb(0x164F96);
pub const ACCENT_SOFT: COLORREF = rgb(0xE6EFFA);
pub const DANGER: COLORREF = rgb(0xB3261E);
pub const DANGER_HOT: COLORREF = rgb(0x8F1D17);
pub const GOOD: COLORREF = rgb(0x1B6E36);
pub const SIDE: COLORREF = rgb(0x1D2836);
pub const SIDE_HOT: COLORREF = rgb(0x2A3848);
pub const SIDE_SEL: COLORREF = rgb(0x35465A);
pub const SIDE_TEXT: COLORREF = rgb(0xDCE3EB);
pub const SIDE_MUTED: COLORREF = rgb(0x9FADBC);

/// Role of a button or label, kept in the control's GWLP_USERDATA (free for the application),
/// so painting never needs the application state.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(isize)]
pub enum Role {
    Plain = 0,
    /// Main action of a page or dialog.
    Primary = 1,
    /// Main action that destroys data.
    Danger = 2,
    Nav = 3,
    NavSelected = 4,
    Title = 10,
    Muted = 11,
    Warning = 12,
    Good = 13,
    SideTitle = 14,
    SideMuted = 15,
}

pub fn set_role(h: HWND, r: Role) {
    unsafe {
        if GetWindowLongPtrW(h, GWLP_USERDATA) != r as isize {
            SetWindowLongPtrW(h, GWLP_USERDATA, r as isize);
            InvalidateRect(h, std::ptr::null(), 1);
        }
    }
}

fn role(h: HWND) -> isize {
    unsafe { GetWindowLongPtrW(h, GWLP_USERDATA) }
}

/// Cached solid brush (a handful of colors, kept for the life of the program).
pub fn brush(c: COLORREF) -> HBRUSH {
    thread_local! {
        static B: std::cell::RefCell<Vec<(COLORREF, isize)>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    B.with(|b| {
        let mut b = b.borrow_mut();
        if let Some(x) = b.iter().find(|x| x.0 == c) {
            return x.1 as HBRUSH;
        }
        let h = unsafe { CreateSolidBrush(c) };
        b.push((c, h as isize));
        h
    })
}

#[derive(Clone, Copy)]
pub struct Fonts {
    pub body: HFONT,
    pub bold: HFONT,
    pub small: HFONT,
    pub title: HFONT,
    pub mono: HFONT,
    pub scale: f32,
}

thread_local! {
    static FONTS: std::cell::RefCell<Vec<Fonts>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Fonts for a DPI scale. Made once per scale and kept: windows on monitors with different
/// DPI use them at the same time.
pub fn fonts(scale: f32) -> Fonts {
    FONTS.with(|v| {
        let mut v = v.borrow_mut();
        if let Some(f) = v.iter().find(|f| f.scale == scale) {
            return *f;
        }
        let f = Fonts {
            body: font(scale, 12.0, 400),
            bold: font(scale, 13.0, 600),
            small: font(scale, 11.0, 400),
            title: font(scale, 21.0, 600),
            mono: make_mono(scale),
            scale,
        };
        v.push(f);
        f
    })
}

pub fn fill(dc: HDC, r: &RECT, c: COLORREF) {
    unsafe { FillRect(dc, r, brush(c)) };
}

pub fn frame(dc: HDC, r: &RECT, c: COLORREF, width: i32) {
    let mut r = *r;
    for _ in 0..width.max(1) {
        unsafe { FrameRect(dc, &r, brush(c)) };
        r = RECT { left: r.left + 1, top: r.top + 1, right: r.right - 1, bottom: r.bottom - 1 };
    }
}

pub fn text(dc: HDC, s: &str, r: &RECT, f: HFONT, c: COLORREF, flags: u32) {
    if s.is_empty() {
        return; // DrawTextW reads the text pointer even for length 0
    }
    let t: Vec<u16> = s.encode_utf16().collect();
    let mut r = *r;
    unsafe {
        let old = SelectObject(dc, f);
        SetTextColor(dc, c);
        SetBkMode(dc, TRANSPARENT as i32);
        DrawTextW(dc, t.as_ptr(), t.len() as i32, &mut r, flags | DT_NOPREFIX);
        SelectObject(dc, old);
    }
}

pub fn text_size(h: HWND, s: &str, f: HFONT, width: i32) -> (i32, i32) {
    if s.is_empty() {
        return (0, 0);
    }
    let t: Vec<u16> = s.encode_utf16().collect();
    let mut r = RECT { left: 0, top: 0, right: width, bottom: 0 };
    unsafe {
        let dc = GetDC(h);
        let old = SelectObject(dc, f);
        DrawTextW(dc, t.as_ptr(), t.len() as i32, &mut r, DT_CALCRECT | DT_WORDBREAK | DT_NOPREFIX | DT_EDITCONTROL);
        SelectObject(dc, old);
        ReleaseDC(h, dc);
    }
    (r.right, r.bottom)
}

// ---------------------------------------------------------------- messages every window shares

/// Handles the painting messages of our controls. None = not ours.
pub fn paint_message(msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
    match msg {
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            let dc = wp as HDC;
            let (fg, bg) = match role(lp as HWND) {
                r if r == Role::Muted as isize => (MUTED, WHITE),
                r if r == Role::Warning as isize => (DANGER, WHITE),
                r if r == Role::Good as isize => (GOOD, WHITE),
                r if r == Role::SideTitle as isize => (WHITE, SIDE),
                r if r == Role::SideMuted as isize => (SIDE_MUTED, SIDE),
                _ => (TEXT, WHITE),
            };
            unsafe {
                SetTextColor(dc, fg);
                SetBkColor(dc, bg);
            }
            Some(brush(bg) as isize)
        }
        WM_NOTIFY => unsafe {
            let nm = &*(lp as *const NMHDR);
            if nm.code != NM_CUSTOMDRAW || !is_push_button(nm.hwndFrom) {
                return None;
            }
            let cd = &*(lp as *const NMCUSTOMDRAW);
            if cd.dwDrawStage != CDDS_PREPAINT {
                return Some(CDRF_DODEFAULT as isize);
            }
            draw_button(cd);
            Some(CDRF_SKIPDEFAULT as isize)
        },
        _ => None,
    }
}

fn is_push_button(h: HWND) -> bool {
    let mut b = [0u16; 16];
    let n = unsafe { GetClassNameW(h, b.as_mut_ptr(), 16) };
    String::from_utf16_lossy(&b[..n.max(0) as usize]).eq_ignore_ascii_case("button")
        && (unsafe { GetWindowLongPtrW(h, GWL_STYLE) } as i32 & BS_TYPEMASK) <= BS_DEFPUSHBUTTON
}

fn draw_button(cd: &NMCUSTOMDRAW) {
    let h = cd.hdr.hwndFrom;
    let st = cd.uItemState;
    let on = |f| st & f != 0;
    let s = dpi_scale(h);
    let f = fonts(s);
    let px = |v: f32| (v * s).round() as i32;
    let r = cd.rc;
    let r_ = role(h);
    let (disabled, hot, down) = (on(CDIS_DISABLED), on(CDIS_HOT), on(CDIS_SELECTED));
    let caption = get_text(h);
    if r_ == Role::Nav as isize || r_ == Role::NavSelected as isize {
        let sel = r_ == Role::NavSelected as isize;
        fill(cd.hdc, &r, if sel { SIDE_SEL } else if hot || down { SIDE_HOT } else { SIDE });
        if sel {
            fill(cd.hdc, &RECT { right: r.left + px(4.0), ..r }, rgb(0x6FB1FF));
        }
        let tr = RECT { left: r.left + px(20.0), right: r.right - px(8.0), ..r };
        // Two parts separated by a tab: name, and a note at the right edge ("42%").
        let (name, note) = caption.split_once('\t').unwrap_or((&caption, ""));
        text(cd.hdc, name, &tr, if sel { f.bold } else { f.body }, if sel { WHITE } else { SIDE_TEXT }, DT_SINGLELINE | DT_VCENTER);
        text(cd.hdc, note, &tr, f.body, WHITE, DT_SINGLELINE | DT_VCENTER | DT_RIGHT);
        if on(CDIS_FOCUS) && on(CDIS_SHOWKEYBOARDCUES) {
            frame(cd.hdc, &r, SIDE_TEXT, 1);
        }
        return;
    }
    let (bg, fg, edge) = if disabled {
        (rgb(0xF1F3F5), rgb(0x98A1AC), rgb(0xE0E4E9))
    } else if r_ == Role::Primary as isize {
        let c = if hot || down { ACCENT_HOT } else { ACCENT };
        (c, WHITE, c)
    } else if r_ == Role::Danger as isize {
        let c = if hot || down { DANGER_HOT } else { DANGER };
        (c, WHITE, c)
    } else if down {
        (LINE, TEXT, FAINT)
    } else if hot {
        (ACCENT_SOFT, TEXT, ACCENT)
    } else {
        (WHITE, TEXT, rgb(0xAEB7C2))
    };
    fill(cd.hdc, &r, bg);
    frame(cd.hdc, &r, edge, 1);
    let filled = !disabled && (r_ == Role::Primary as isize || r_ == Role::Danger as isize);
    if on(CDIS_FOCUS) {
        let i = px(3.0);
        let inner = RECT { left: r.left + i, top: r.top + i, right: r.right - i, bottom: r.bottom - i };
        frame(cd.hdc, &inner, if filled { WHITE } else { ACCENT }, 1);
    }
    let tr = RECT { left: r.left + px(6.0), right: r.right - px(6.0), ..r };
    text(cd.hdc, &caption, &tr, f.body, fg, DT_SINGLELINE | DT_VCENTER | DT_CENTER | DT_END_ELLIPSIS);
}

// ---------------------------------------------------------------- disk cards

/// One disk as the list shows it.
pub struct Card<'a> {
    pub title: &'a str,
    /// Right of the title: size, bus, partition style.
    pub facts: &'a str,
    pub note: &'a str,
    pub parts: &'a [PartView],
    pub size: u64,
    /// Cannot be used on this page: drawn grey, `note` says why.
    pub locked: bool,
}

pub const CARD_HEIGHT: f32 = 112.0;

fn part_colors(k: PartKind) -> (COLORREF, COLORREF) {
    // (used part, background)
    match k {
        PartKind::Data => (rgb(0xB5D2F3), rgb(0xE3EEFA)),
        PartKind::System => (rgb(0xB9DDC6), rgb(0xE4F3EA)),
        PartKind::Recovery => (rgb(0xE8D3A6), rgb(0xF7EED9)),
        PartKind::Reserved | PartKind::Other => (rgb(0xCDD3DA), rgb(0xE9ECEF)),
        PartKind::Free => (WHITE, WHITE),
    }
}

/// Widths of the partition boxes: proportional, but small partitions keep a visible minimum.
pub fn map_widths(lens: &[u64], total: i32, min: i32) -> Vec<i32> {
    let n = lens.len() as i32;
    if n == 0 {
        return Vec::new();
    }
    let min = min.min(total / n);
    let sum: f64 = lens.iter().map(|&l| l as f64).sum::<f64>().max(1.0);
    let spare = (total - min * n) as f64;
    let mut w: Vec<i32> = lens.iter().map(|&l| min + (spare * l as f64 / sum) as i32).collect();
    let rest = total - w.iter().sum::<i32>();
    let big = (0..lens.len()).max_by_key(|&i| lens[i]).unwrap_or(0);
    w[big] += rest;
    w
}

pub fn draw_card(d: &DRAWITEMSTRUCT, card: &Card) {
    let s = dpi_scale(d.hwndItem);
    let f = fonts(s);
    let px = |v: f32| (v * s).round() as i32;
    let full = d.rcItem;
    let (w, h) = (full.right - full.left, full.bottom - full.top);
    unsafe {
        // Off-screen first: no flicker while selecting.
        let dc = CreateCompatibleDC(d.hDC);
        let bmp = CreateCompatibleBitmap(d.hDC, w, h);
        let old = SelectObject(dc, bmp);
        let all = RECT { left: 0, top: 0, right: w, bottom: h };
        fill(dc, &all, WHITE);
        let sel = d.itemState & ODS_SELECTED != 0;
        let c = RECT { left: 0, top: px(3.0), right: w - px(4.0), bottom: h - px(5.0) };
        fill(dc, &c, if sel { ACCENT_SOFT } else { CARD });
        frame(dc, &c, if sel { ACCENT } else { LINE }, if sel { px(2.0) } else { 1 });
        if d.itemState & ODS_FOCUS != 0 && sel {
            let i = px(4.0);
            frame(dc, &RECT { left: c.left + i, top: c.top + i, right: c.right - i, bottom: c.bottom - i }, rgb(0x9DBFE6), 1);
        }
        let pad = px(12.0);
        let (x0, x1) = (c.left + pad, c.right - pad);
        let line = RECT { left: x0, top: c.top + px(7.0), right: x1, bottom: c.top + px(27.0) };
        let fg = if card.locked { FAINT } else { TEXT };
        let facts_w = text_size(d.hwndItem, card.facts, f.body, w).0;
        text(dc, card.title, &RECT { right: x1 - facts_w - px(12.0), ..line }, f.bold, fg, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
        text(dc, card.facts, &line, f.body, if card.locked { FAINT } else { MUTED }, DT_SINGLELINE | DT_VCENTER | DT_RIGHT);

        let map = RECT { left: x0, top: line.bottom + px(4.0), right: x1, bottom: line.bottom + px(42.0) };
        if card.parts.iter().all(|p| p.kind == PartKind::Free) {
            fill(dc, &map, WHITE);
            frame(dc, &map, LINE, 1);
            text(dc, &format!("Empty disk, {}", fmt_bytes(card.size)), &map, f.small, MUTED, DT_SINGLELINE | DT_VCENTER | DT_CENTER);
        } else {
            let gap = px(2.0);
            let lens: Vec<u64> = card.parts.iter().map(|p| p.len).collect();
            let mut x = map.left;
            for (p, bw) in card.parts.iter().zip(map_widths(&lens, map.right - map.left, px(14.0))) {
                let b = RECT { left: x, top: map.top, right: x + bw - gap, bottom: map.bottom };
                x += bw;
                let (used_c, back_c) = part_colors(p.kind);
                fill(dc, &b, back_c);
                if let Some(u) = p.used {
                    let uw = ((b.right - b.left) as f64 * (u as f64 / p.len.max(1) as f64).min(1.0)) as i32;
                    fill(dc, &RECT { right: b.left + uw, ..b }, used_c);
                }
                frame(dc, &b, if p.kind == PartKind::Free { LINE } else { rgb(0xA9B6C4) }, 1);
                if b.right - b.left >= px(46.0) {
                    let tx = RECT { left: b.left + px(6.0), top: b.top + px(3.0), right: b.right - px(4.0), bottom: b.top + px(19.0) };
                    let sz = match p.used {
                        Some(u) => format!("{} of {} used", fmt_bytes(u), fmt_bytes(p.len)),
                        None => fmt_bytes(p.len),
                    };
                    // Too narrow for "x of y used": the size alone.
                    let sz = if text_size(d.hwndItem, &sz, f.small, 4000).0 > tx.right - tx.left { fmt_bytes(p.len) } else { sz };
                    text(dc, &p.title(), &tx, f.small, TEXT, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
                    text(dc, &sz, &RECT { top: tx.bottom, bottom: tx.bottom + px(15.0), ..tx }, f.small, MUTED, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
                }
            }
        }
        let nr = RECT { left: x0, top: map.bottom + px(4.0), right: x1, bottom: c.bottom - px(4.0) };
        text(dc, card.note, &nr, f.body, MUTED, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
        BitBlt(d.hDC, full.left, full.top, w, h, dc, 0, 0, SRCCOPY);
        SelectObject(dc, old);
        DeleteObject(bmp);
        DeleteDC(dc);
    }
}

#[cfg(test)]
mod tests {
    use super::map_widths;

    #[test]
    fn partition_boxes_fill_the_map_and_stay_visible() {
        let w = map_widths(&[100, 16, 500_000, 900], 800, 14);
        assert_eq!(w.iter().sum::<i32>(), 800);
        assert!(w.iter().all(|&x| x >= 14), "{w:?}");
        assert!(w[2] > 700, "{w:?}");
        // More partitions than fit at the minimum: still inside the map.
        let w = map_widths(&[1; 100], 300, 14);
        assert_eq!(w.iter().sum::<i32>(), 300);
        assert!(map_widths(&[], 300, 14).is_empty());
    }
}
