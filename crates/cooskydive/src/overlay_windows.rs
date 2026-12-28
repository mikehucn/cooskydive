//! Windows overlay annotation layer: one transparent topmost window over
//! the virtual desktop drawing pen/marker strokes, circle/ellipse
//! outlines, labels, a caption bar and the virtual cursor. Color-keyed
//! layered window (key color never drawn intentionally), items expire
//! after their TTL. Spawned lazily on first use, on its own UI thread.

#![cfg(windows)]

use std::sync::{Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreatePen, CreateSolidBrush,
    DeleteDC, DeleteObject, Ellipse, EndPaint, FillRect, GetStockObject, InvalidateRect, LineTo,
    MoveToEx, Polyline, RoundRect, SelectObject, SetTextColor, UpdateWindow, DEFAULT_GUI_FONT,
    HOLLOW_BRUSH, PS_SOLID, SRCCOPY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DrawIconEx, GetMessageW, GetSystemMetrics,
    GetWindowLongPtrW, KillTimer, LoadCursorW, PostMessageW, PostQuitMessage,
    RegisterClassW, SetLayeredWindowAttributes, SetTimer, SetWindowLongPtrW, SetWindowPos,
    ShowWindow, DI_NORMAL, GWLP_USERDATA, HWND_TOPMOST, IDC_ARROW, LWA_COLORKEY,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_HIDE,
    SW_SHOW, SWP_NOACTIVATE, SWP_SHOWWINDOW, WM_DESTROY, WM_ERASEBKGND, WM_LBUTTONDOWN,
    WM_PAINT, WM_TIMER, WS_POPUP, WS_VISIBLE, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
};

const COLORKEY: u32 = 0x0003_0201; // RGB(1,2,3) as COLORREF 0x00BBGGRR
const WM_REPAINT: u32 = 0x0400 + 77;
const TIMER_ID: usize = 1;
/// Two characters drawn under the system arrow while the agent cursor is shown.
pub(crate) const CURSOR_BADGE: &str = "AI";

#[derive(Debug, Clone)]
#[allow(dead_code)]
enum Item {
    Stroke {
        pts: Vec<(i32, i32)>,
        color: u32,
        width: i32,
        marker: bool,
    },
    Ellipse {
        l: i32,
        t: i32,
        r: i32,
        b: i32,
        color: u32,
        width: i32,
        filled: bool,
    },
    Label {
        x: i32,
        y: i32,
        text: String,
        color: u32,
    },
    Caption {
        text: String,
    },
    Cursor {
        x: i32,
        y: i32,
    },
}

static ITEMS: Mutex<Vec<(Item, Instant)>> = Mutex::new(Vec::new());
static HWND_SLOT: OnceLock<usize> = OnceLock::new();
static STARTED: Once = Once::new();

const WM_REFRESH_BTNS: u32 = 0x0400 + 92;
const BTN_SIZE: i32 = 30;
const BTN_GAP: i32 = 6;
static BTN_SAVE_HWND: OnceLock<usize> = OnceLock::new();
static BTN_DEL_HWND: OnceLock<usize> = OnceLock::new();
static SAVE_CB: Mutex<Option<std::sync::Arc<dyn Fn() + Send + Sync>>> = Mutex::new(None);
static DELETE_CB: Mutex<Option<std::sync::Arc<dyn Fn() + Send + Sync>>> = Mutex::new(None);

/// Host hooks for the bottom-right save/delete icon buttons drawn next
/// to the artwork. Registered once by the host (desktop supervisor /
/// standalone bin); clicks run on a spawned thread.
pub fn set_drawing_action_callbacks(
    save: std::sync::Arc<dyn Fn() + Send + Sync>,
    delete: std::sync::Arc<dyn Fn() + Send + Sync>,
) {
    *SAVE_CB.lock().unwrap() = Some(save);
    *DELETE_CB.lock().unwrap() = Some(delete);
}

/// Ask the overlay thread to reposition/hide the action buttons
/// (call after external changes to the recorded drawing).
pub fn refresh_action_buttons() {
    post_refresh_buttons();
}

fn post_refresh_buttons() {
    if let Some(&p) = HWND_SLOT.get() {
        let hwnd = HWND(p as *mut _);
        let _ = unsafe { PostMessageW(Some(hwnd), WM_REFRESH_BTNS, WPARAM(0), LPARAM(0)) };
    }
}
static VIRTUAL_RECT: OnceLock<(i32, i32, i32, i32)> = OnceLock::new();

fn virtual_rect() -> (i32, i32, i32, i32) {
    *VIRTUAL_RECT.get_or_init(|| unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    })
}

pub fn named_color(name: &str) -> u32 {
    let (r, g, b) = match name.trim().to_ascii_lowercase().as_str() {
        "coral" => (255, 127, 80),
        "rose" => (255, 107, 157),
        "amber" => (255, 191, 0),
        "gold" => (255, 215, 0),
        "sky" => (86, 180, 248),
        "mint" => (152, 255, 152),
        "violet" => (143, 123, 255),
        "white" => (255, 255, 255),
        "ink" => (26, 26, 26),
        _ => (255, 127, 80),
    };
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

fn lighten(color: u32) -> u32 {
    let r = color & 0xFF;
    let g = (color >> 8) & 0xFF;
    let b = (color >> 16) & 0xFF;
    let mix = |c: u32| c + (255 - c) / 2;
    mix(r) | (mix(g) << 8) | (mix(b) << 16)
}

fn push(item: Item, ttl_ms: i64) {
    ensure_window();
    let expiry = Instant::now() + Duration::from_millis(ttl_ms.max(100) as u64);
    {
        let mut items = ITEMS.lock().unwrap();
        // The AI cursor badge is a singleton: a new anchor replaces the old
        // one instead of leaving ghost arrows at previous positions.
        if matches!(item, Item::Cursor { .. }) {
            items.retain(|(it, _)| !matches!(it, Item::Cursor { .. }));
        }
        items.push((item, expiry));
    }
    invalidate();
}

pub fn draw_stroke(pts_screen: Vec<(i32, i32)>, color: &str, width: i32, marker: bool, ttl_ms: i64) {
    if pts_screen.len() < 2 {
        return;
    }
    let mut c = named_color(color);
    if marker {
        c = lighten(c);
    }
    let eff_width = if marker { (width * 3).max(6) } else { width.max(1) };
    // Every displayed stroke is also recorded for PNG save/export.
    crate::drawing::record_stroke(&pts_screen, c, eff_width);
    push(
        Item::Stroke {
            pts: pts_screen,
            color: c,
            width: eff_width,
            marker,
        },
        ttl_ms,
    );
    post_refresh_buttons();
}

#[allow(clippy::too_many_arguments)]
pub fn draw_ellipse(
    l: i32,
    t: i32,
    r: i32,
    b: i32,
    color: &str,
    width: i32,
    filled_wash: bool,
    ttl_ms: i64,
) {
    let c = if filled_wash {
        lighten(named_color(color))
    } else {
        named_color(color)
    };
    push(
        Item::Ellipse {
            l,
            t,
            r,
            b,
            color: c,
            width: width.max(1),
            filled: filled_wash,
        },
        ttl_ms,
    );
    post_refresh_buttons();
}

pub fn draw_label(x: i32, y: i32, text: &str, color: &str, ttl_ms: i64) {
    push(
        Item::Label {
            x,
            y,
            text: text.to_string(),
            color: named_color(color),
        },
        ttl_ms,
    );
}

pub fn draw_caption(text: &str, ttl_ms: i64) {
    push(
        Item::Caption {
            text: text.to_string(),
        },
        ttl_ms,
    );
}

pub fn draw_cursor(x: i32, y: i32) {
    push(Item::Cursor { x, y }, 2000);
}

pub fn clear_all() {
    crate::drawing::clear();
    ITEMS.lock().unwrap().clear();
    invalidate();
    post_refresh_buttons();
}

fn invalidate() {
    if let Some(&p) = HWND_SLOT.get() {
        let hwnd = HWND(p as *mut _);
        let _ = unsafe { PostMessageW(Some(hwnd), WM_REPAINT, WPARAM(0), LPARAM(0)) };
    }
}

fn ensure_window() {
    STARTED.call_once(|| {
        std::thread::spawn(|| unsafe {
            run_window_thread();
        });
        // brief wait for HWND registration
        for _ in 0..50 {
            if HWND_SLOT.get().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    });
}

static AI_FONT: OnceLock<usize> = OnceLock::new();

/// Bold Segoe UI for the cursor "AI" label, created once per process
/// (stored as usize like HWND_SLOT: HGDIOBJ is not Sync).
/// Falls back to the stock GUI font if creation fails.
fn ai_label_font() -> windows::Win32::Graphics::Gdi::HGDIOBJ {
    let ptr = *AI_FONT.get_or_init(|| unsafe {
        let face = windows::core::w!("Segoe UI");
        let font = windows::Win32::Graphics::Gdi::CreateFontW(
            16,
            0,
            0,
            0,
            windows::Win32::Graphics::Gdi::FW_BOLD.0 as i32,
            0,
            0,
            0,
            windows::Win32::Graphics::Gdi::DEFAULT_CHARSET,
            windows::Win32::Graphics::Gdi::OUT_DEFAULT_PRECIS,
            windows::Win32::Graphics::Gdi::CLIP_DEFAULT_PRECIS,
            windows::Win32::Graphics::Gdi::DEFAULT_QUALITY,
            0,
            face,
        );
        let handle: windows::Win32::Graphics::Gdi::HGDIOBJ = if font.is_invalid() {
            GetStockObject(DEFAULT_GUI_FONT)
        } else {
            font.into()
        };
        handle.0 as usize
    });
    windows::Win32::Graphics::Gdi::HGDIOBJ(ptr as *mut core::ffi::c_void)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        match msg {
            WM_PAINT => {
                paint(hwnd);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_REPAINT => {
                let _ = InvalidateRect(Some(hwnd), None, false);
                LRESULT(0)
            }
            WM_REFRESH_BTNS => {
                position_action_buttons();
                LRESULT(0)
            }
            WM_TIMER => {
                if wparam.0 == TIMER_ID {
                    let before = ITEMS.lock().unwrap().len();
                    ITEMS
                        .lock()
                        .unwrap()
                        .retain(|(_, exp)| *exp > Instant::now());
                    let after = ITEMS.lock().unwrap().len();
                    if after != before {
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

unsafe fn paint(hwnd: HWND) {
    let (vx, vy, vw, vh) = virtual_rect();
    if vw <= 0 || vh <= 0 {
        return;
    }
    let mut ps = windows::Win32::Graphics::Gdi::PAINTSTRUCT::default();
    let hdc = BeginPaint(hwnd, &mut ps);
    if hdc.is_invalid() {
        return;
    }
    let mem = CreateCompatibleDC(Some(hdc));
    let bmp = CreateCompatibleBitmap(hdc, vw, vh);
    let old_bmp = SelectObject(mem, bmp.into());
    let old_font = SelectObject(mem, GetStockObject(DEFAULT_GUI_FONT));
    // Colorkey background = transparent under LWA_COLORKEY.
    let bg = CreateSolidBrush(windows::Win32::Foundation::COLORREF(COLORKEY));
    let full = RECT {
        left: 0,
        top: 0,
        right: vw,
        bottom: vh,
    };
    let _ = FillRect(mem, &full, bg);
    let _ = DeleteObject(bg.into());
    // Transparent text background: the DC default paints white cell
    // backgrounds, which made white text invisible on dark fills (badge,
    // caption platter). Transparent mode draws glyphs only.
    let _ = windows::Win32::Graphics::Gdi::SetBkMode(
        mem,
        windows::Win32::Graphics::Gdi::TRANSPARENT,
    );

    let rel = |p: (i32, i32)| windows::Win32::Foundation::POINT {
        x: p.0 - vx,
        y: p.1 - vy,
    };

    let items = ITEMS.lock().unwrap().clone();
    for (item, _) in &items {
        match item {
            Item::Stroke { pts, color, width, .. } => {
                let pen = CreatePen(PS_SOLID, *width, windows::Win32::Foundation::COLORREF(*color));
                let old_pen = SelectObject(mem, pen.into());
                let pts_rel: Vec<windows::Win32::Foundation::POINT> =
                    pts.iter().map(|&p| rel(p)).collect();
                let _ = Polyline(mem, &pts_rel);
                let _ = SelectObject(mem, old_pen);
                let _ = DeleteObject(pen.into());
            }
            Item::Ellipse { l, t, r, b, color, width, filled } => {
                let pen = CreatePen(PS_SOLID, *width, windows::Win32::Foundation::COLORREF(*color));
                let old_pen = SelectObject(mem, pen.into());
                let (old_brush, brush) = if *filled {
                    let br = CreateSolidBrush(windows::Win32::Foundation::COLORREF(*color));
                    let old = SelectObject(mem, br.into());
                    (old, Some(br))
                } else {
                    (SelectObject(mem, GetStockObject(HOLLOW_BRUSH)), None)
                };
                let _ = Ellipse(mem, l - vx, t - vy, r - vx, b - vy);
                let _ = SelectObject(mem, old_brush);
                if let Some(br) = brush {
                    let _ = DeleteObject(br.into());
                }
                let _ = SelectObject(mem, old_pen);
                let _ = DeleteObject(pen.into());
            }
            Item::Label { x, y, text, color } => {
                let _ = SetTextColor(mem, windows::Win32::Foundation::COLORREF(*color));
                let mut buf = wide(text);
                let _ = windows::Win32::Graphics::Gdi::TextOutW(mem, x - vx, y - vy, &mut buf);
            }
            Item::Caption { text } => {
                let bar_h = 44;
                let bar_w = ((text.chars().count() as i32) * 13 + 48).min(vw - 40).max(220);
                let x0 = (vw - bar_w) / 2;
                let y0 = vh - bar_h - 28;
                let rect = RECT {
                    left: x0,
                    top: y0,
                    right: x0 + bar_w,
                    bottom: y0 + bar_h,
                };
                let br = CreateSolidBrush(windows::Win32::Foundation::COLORREF(0x00202020));
                let _ = FillRect(mem, &rect, br);
                let _ = DeleteObject(br.into());
                let _ = SetTextColor(
                    mem,
                    windows::Win32::Foundation::COLORREF(0x00FFFFFF),
                );
                let mut buf = wide(text);
                let mut r2 = rect;
                let _ = windows::Win32::Graphics::Gdi::DrawTextW(
                    mem,
                    &mut buf,
                    &mut r2,
                    windows::Win32::Graphics::Gdi::DT_CENTER
                        | windows::Win32::Graphics::Gdi::DT_VCENTER
                        | windows::Win32::Graphics::Gdi::DT_SINGLELINE
                        | windows::Win32::Graphics::Gdi::DT_END_ELLIPSIS,
                );
            }
            Item::Cursor { x, y } => {
                let (cx, cy) = (x - vx, y - vy);
                if let Ok(cursor) = LoadCursorW(None, IDC_ARROW) {
                    let icon = windows::Win32::UI::WindowsAndMessaging::HICON(cursor.0);
                    let _ = DrawIconEx(mem, cx, cy, icon, 0, 0, 0, None, DI_NORMAL);
                }
                // Bold yellow "AI" at the arrow's lower right, dark-outlined
                // so it stays readable on any wallpaper (blue washes it out).
                // GDI text is vector-rendered from the font at paint time.
                let old_ai_font = SelectObject(mem, ai_label_font());
                let mut label = wide(CURSOR_BADGE);
                let lx = cx + 11;
                let ly = cy + 17;
                for (ox, oy) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
                    let _ = SetTextColor(mem, windows::Win32::Foundation::COLORREF(0x00002040));
                    let _ = windows::Win32::Graphics::Gdi::TextOutW(mem, lx + ox, ly + oy, &mut label);
                }
                let _ = SetTextColor(mem, windows::Win32::Foundation::COLORREF(0x0000FFFF));
                let _ = windows::Win32::Graphics::Gdi::TextOutW(mem, lx, ly, &mut label);
                let _ = SelectObject(mem, old_ai_font);
            }
        }
    }

    let _ = BitBlt(hdc, 0, 0, vw, vh, Some(mem), 0, 0, SRCCOPY);
    let _ = SelectObject(mem, old_bmp);
    let _ = SelectObject(mem, old_font);
    let _ = DeleteObject(bmp.into());
    let _ = DeleteDC(mem);
    let _ = EndPaint(hwnd, &mut ps);
}

/// Union bbox of recorded ops and live stroke/ellipse items (labels,
/// captions and the cursor badge don't anchor the buttons).
fn action_bbox() -> Option<(i32, i32, i32, i32)> {
    fn union(a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)) -> (i32, i32, i32, i32) {
        (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3))
    }
    let mut out = crate::drawing::current_bbox();
    let items = ITEMS.lock().unwrap();
    for (item, _) in items.iter() {
        let b = match item {
            Item::Stroke { pts, .. } => {
                let mut it: Option<(i32, i32, i32, i32)> = None;
                for &(x, y) in pts {
                    it = Some(match it {
                        None => (x, y, x, y),
                        Some(o) => union(o, (x, y, x, y)),
                    });
                }
                it
            }
            Item::Ellipse { l, t, r, b, .. } => Some((*l, *t, *r, *b)),
            _ => None,
        };
        if let Some(b) = b {
            out = Some(match out {
                None => b,
                Some(o) => union(o, b),
            });
        }
    }
    out
}

unsafe fn ensure_action_buttons() {
    static REGISTERED: Once = Once::new();
    REGISTERED.call_once(|| unsafe {
        let hinst = windows::Win32::System::LibraryLoader::GetModuleHandleW(None)
            .unwrap_or_default();
        let class_name = wide("CooskydiveDrawBtn");
        let mut wc = WNDCLASSW::default();
        wc.lpfnWndProc = Some(btn_wnd_proc);
        wc.hInstance = hinst.into();
        wc.lpszClassName = windows::core::PCWSTR(class_name.as_ptr());
        let _atom = RegisterClassW(&wc);
    });
    if BTN_SAVE_HWND.get().is_none() {
        if let Some(h) = create_action_button(0) {
            let _ = BTN_SAVE_HWND.set(h.0 as usize);
        }
    }
    if BTN_DEL_HWND.get().is_none() {
        if let Some(h) = create_action_button(1) {
            let _ = BTN_DEL_HWND.set(h.0 as usize);
        }
    }
}

unsafe fn create_action_button(tag: isize) -> Option<HWND> {
    unsafe {
        let hinst = windows::Win32::System::LibraryLoader::GetModuleHandleW(None)
            .unwrap_or_default();
        let class_name = wide("CooskydiveDrawBtn");
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            windows::core::PCWSTR(class_name.as_ptr()),
            windows::core::PCWSTR::null(),
            WS_POPUP,
            0,
            0,
            BTN_SIZE,
            BTN_SIZE,
            None,
            None,
            Some(hinst.into()),
            None,
        )
        .ok()?;
        let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, tag);
        let _ = SetLayeredWindowAttributes(
            hwnd,
            windows::Win32::Foundation::COLORREF(COLORKEY),
            0,
            LWA_COLORKEY,
        );
        Some(hwnd)
    }
}

/// Move the save/delete buttons to the artwork's bottom-right (or hide
/// them when nothing is drawn). Runs on the overlay window thread.
unsafe fn position_action_buttons() {
    unsafe {
        ensure_action_buttons();
        let (Some(&sp), Some(&dp)) = (BTN_SAVE_HWND.get(), BTN_DEL_HWND.get()) else {
            return;
        };
        let save = HWND(sp as *mut _);
        let del = HWND(dp as *mut _);
        match action_bbox() {
            None => {
                let _ = ShowWindow(save, SW_HIDE);
                let _ = ShowWindow(del, SW_HIDE);
            }
            Some((_, _, r, b)) => {
                let (vx, vy, vw, vh) = virtual_rect();
                let max_x = (vx + vw - BTN_SIZE).max(vx);
                let max_y = (vy + vh - BTN_SIZE).max(vy);
                let y = (b + 1 + BTN_GAP).clamp(vy, max_y);
                let save_x = (r + 1 - BTN_SIZE).clamp(vx, max_x);
                let del_x = (r + 1 - BTN_SIZE * 2 - BTN_GAP).clamp(vx, max_x);
                let flags = SWP_NOACTIVATE | SWP_SHOWWINDOW;
                let _ = SetWindowPos(
                    save,
                    Some(HWND_TOPMOST),
                    save_x,
                    y,
                    BTN_SIZE,
                    BTN_SIZE,
                    flags,
                );
                let _ = SetWindowPos(
                    del,
                    Some(HWND_TOPMOST),
                    del_x,
                    y,
                    BTN_SIZE,
                    BTN_SIZE,
                    flags,
                );
            }
        }
    }
}

unsafe extern "system" fn btn_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        match msg {
            WM_PAINT => {
                paint_button(hwnd);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_LBUTTONDOWN => {
                let tag = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
                // Host callbacks do file IO / Tauri emits; keep them off
                // the overlay UI thread so painting never stalls.
                std::thread::spawn(move || {
                    let cb = {
                        let guard = if tag == 0 {
                            SAVE_CB.lock().unwrap()
                        } else {
                            DELETE_CB.lock().unwrap()
                        };
                        guard.clone()
                    };
                    if let Some(cb) = cb {
                        cb();
                    }
                });
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

unsafe fn paint_button(hwnd: HWND) {
    unsafe {
        let tag = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
        let mut ps = windows::Win32::Graphics::Gdi::PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        if hdc.is_invalid() {
            return;
        }
        let bg = CreateSolidBrush(windows::Win32::Foundation::COLORREF(COLORKEY));
        let full = RECT {
            left: 0,
            top: 0,
            right: BTN_SIZE,
            bottom: BTN_SIZE,
        };
        let _ = FillRect(hdc, &full, bg);
        let _ = DeleteObject(bg.into());
        let face = CreateSolidBrush(windows::Win32::Foundation::COLORREF(0x00282828));
        let old_face = SelectObject(hdc, face.into());
        let edge = CreatePen(
            PS_SOLID,
            1,
            windows::Win32::Foundation::COLORREF(0x00FFFFFF),
        );
        let old_edge = SelectObject(hdc, edge.into());
        let _ = RoundRect(hdc, 2, 2, BTN_SIZE - 2, BTN_SIZE - 2, 8, 8);
        let glyph = CreatePen(
            PS_SOLID,
            2,
            windows::Win32::Foundation::COLORREF(0x00FFFFFF),
        );
        let old_glyph = SelectObject(hdc, glyph.into());
        let line = |x1: i32, y1: i32, x2: i32, y2: i32| {
            let _ = MoveToEx(hdc, x1, y1, None);
            let _ = LineTo(hdc, x2, y2);
        };
        if tag == 0 {
            // Save: down arrow into a tray.
            line(15, 6, 15, 17);
            line(15, 17, 10, 12);
            line(15, 17, 20, 12);
            line(8, 15, 8, 23);
            line(8, 23, 22, 23);
            line(22, 23, 22, 15);
        } else {
            // Delete: trash can with lid and ribs.
            line(13, 6, 13, 9);
            line(13, 6, 17, 6);
            line(17, 6, 17, 9);
            line(7, 9, 23, 9);
            line(10, 9, 11, 24);
            line(20, 9, 19, 24);
            line(11, 24, 19, 24);
            line(13, 13, 13, 21);
            line(17, 13, 17, 21);
        }
        let _ = SelectObject(hdc, old_glyph);
        let _ = DeleteObject(glyph.into());
        let _ = SelectObject(hdc, old_edge);
        let _ = DeleteObject(edge.into());
        let _ = SelectObject(hdc, old_face);
        let _ = DeleteObject(face.into());
        let _ = EndPaint(hwnd, &mut ps);
    }
}

unsafe fn run_window_thread() {
    unsafe {
        let (vx, vy, vw, vh) = virtual_rect();
        if vw <= 0 || vh <= 0 {
            return;
        }
        let hinst = windows::Win32::System::LibraryLoader::GetModuleHandleW(None)
            .unwrap_or_default();
        let class_name = wide("CooskydiveOverlay");
        let mut wc = WNDCLASSW::default();
        wc.lpfnWndProc = Some(wnd_proc);
        wc.hInstance = hinst.into();
        wc.lpszClassName = windows::core::PCWSTR(class_name.as_ptr());
        let _atom = RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            windows::core::PCWSTR(class_name.as_ptr()),
            windows::core::PCWSTR::null(),
            WS_POPUP | WS_VISIBLE,
            vx,
            vy,
            vw,
            vh,
            None,
            None,
            Some(hinst.into()),
            None,
        );
        let Ok(hwnd) = hwnd else { return };
        let _ = HWND_SLOT.set(hwnd.0 as usize);
        let _ = SetLayeredWindowAttributes(
            hwnd,
            windows::Win32::Foundation::COLORREF(COLORKEY),
            0,
            LWA_COLORKEY,
        );
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = UpdateWindow(hwnd);
        let _ = SetTimer(Some(hwnd), TIMER_ID, 100, None);
        let mut msg = windows::Win32::UI::WindowsAndMessaging::MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = windows::Win32::UI::WindowsAndMessaging::TranslateMessage(&msg);
            windows::Win32::UI::WindowsAndMessaging::DispatchMessageW(&msg);
        }
        let _ = KillTimer(Some(hwnd), TIMER_ID);
    }
}

#[cfg(test)]
mod tests;
