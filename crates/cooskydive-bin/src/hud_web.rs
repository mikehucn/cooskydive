//! Standalone HUD host (Windows): loads the exact CooCoder HUD frontend
//! (hud-dist, built from apps/desktop with Tauri API shims) into a WebView2
//! window via wry + tao. IPC invoke() calls are forwarded to the runtime
//! loop (BinCmd::IpcInvoke); engine events are pushed back by evaluating
//! the shim bridge (`__cooskyEmit`) on the UI thread via tao user events.

#![cfg(windows)]

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tao::dpi::{LogicalSize, PhysicalPosition, Position};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::platform::windows::{WindowBuilderExtWindows, WindowExtWindows};
use tao::window::WindowBuilder;
use tokio::sync::mpsc::UnboundedSender;
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, GetWindowLongW, GetWindowRect, IsIconic, IsWindowVisible,
    SetWindowLongW, SetWindowPos, ShowWindow, GWL_EXSTYLE, GWL_STYLE, HWND_TOPMOST, SM_CXSCREEN,
    SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_RESTORE,
    SW_SHOWNOACTIVATE, WS_BORDER, WS_CAPTION, WS_DLGFRAME, WS_EX_TOPMOST,
};
use wry::http::{Request, Response};
use wry::WebViewBuilder;

use crate::{BinCmd, HudState};

#[cfg(test)]
#[path = "hud_web_tests.rs"]
mod tests;

enum UserEvent {
    Eval(String),
    OpenHistory,
    OpenSettings,
    StartDrag,
    StartDragHistory,
    StartDragSettings,
    CloseHistory,
    CloseSettings,
    SyncLocale(String),
    KeepVisible,
    SetAlwaysOnTop(bool),
    FitHud {
        chip_width: f64,
        chip_height: f64,
        line_width: f64,
        line_height: f64,
    },
    CollapseHud,
    ExpandHud,
}

static HUD_KEEP_VISIBLE: AtomicBool = AtomicBool::new(true);
static HUD_ALWAYS_ON_TOP: AtomicBool = AtomicBool::new(true);

fn hud_should_restore(keep: bool, iconic: bool, visible: bool) -> bool {
    keep && (iconic || !visible)
}

fn hud_offscreen(left: i32, top: i32, right: i32, bottom: i32, vx: i32, vy: i32, vw: i32, vh: i32) -> bool {
    right < vx || left > vx + vw || bottom < vy || top > vy + vh
}

static UI_LOCALE: Mutex<String> = Mutex::new(String::new());

fn set_ui_locale(locale: &str) {
    if let Ok(mut slot) = UI_LOCALE.lock() {
        *slot = locale.to_string();
    }
}

fn ui_locale() -> String {
    UI_LOCALE
        .lock()
        .ok()
        .map(|slot| slot.clone())
        .filter(|locale| locale == "en" || locale == "zh")
        .unwrap_or_else(|| "zh".to_string())
}

fn locale_init_script() -> String {
    format!(
        "try{{localStorage.setItem('coocoder-desktop-locale','{}')}}catch(e){{}}",
        ui_locale()
    )
}

fn locale_sync_script(locale: &str) -> String {
    format!(
        "try{{localStorage.setItem('coocoder-desktop-locale','{locale}')}}catch(e){{}};window.dispatchEvent(new Event('coocoder-desktop-ui-prefs-changed'));"
    )
}

fn force_topmost(window: &tao::window::Window) {
    unsafe {
        let hwnd = HWND(window.hwnd() as *mut _);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

fn keep_hud_visible(window: &tao::window::Window) {
    unsafe {
        let hwnd = HWND(window.hwnd() as *mut _);
        let iconic = IsIconic(hwnd).as_bool();
        let visible = IsWindowVisible(hwnd).as_bool();
        let restored = hud_should_restore(HUD_KEEP_VISIBLE.load(Ordering::SeqCst), iconic, visible);
        if restored {
            let _ = ShowWindow(hwnd, if iconic { SW_RESTORE } else { SW_SHOWNOACTIVATE });
        }
        if HUD_ALWAYS_ON_TOP.load(Ordering::SeqCst) {
            let exstyle = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            if restored || exstyle & WS_EX_TOPMOST.0 == 0 {
                force_topmost(window);
            }
        }
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_ok()
            && hud_offscreen(
                rect.left,
                rect.top,
                rect.right,
                rect.bottom,
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
            && !IsIconic(hwnd).as_bool()
        {
            let width = (rect.right - rect.left).max(1);
            let screen_w = GetSystemMetrics(SM_CXSCREEN);
            let _ = SetWindowPos(
                hwnd,
                if HUD_ALWAYS_ON_TOP.load(Ordering::SeqCst) {
                    Some(HWND_TOPMOST)
                } else {
                    None
                },
                ((screen_w - width) / 2).max(0),
                16,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }
}

/// Frameless transparent windows can still keep caption/border bits, which
/// draw a rectangle around the HUD. Drop those bits after the window exists.
fn strip_window_border(window: &tao::window::Window) {
    unsafe {
        let hwnd = HWND(window.hwnd() as *mut _);
        let style = GetWindowLongW(hwnd, GWL_STYLE);
        let cleared = style
            & !(WS_CAPTION.0 as i32)
            & !(WS_BORDER.0 as i32)
            & !(WS_DLGFRAME.0 as i32);
        SetWindowLongW(hwnd, GWL_STYLE, cleared);
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED,
        );
    }
}

/// Caption bits are removed so the HUD has no frame. `drag_window` needs those
/// bits, so move the window with the cursor while the left button stays down.
fn drag_captionless_window(window: &tao::window::Window) {
    let hwnd_raw = window.hwnd();
    std::thread::spawn(move || unsafe {
        let hwnd = HWND(hwnd_raw as *mut _);
        let mut start = POINT::default();
        if GetCursorPos(&mut start).is_err() {
            return;
        }
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return;
        }
        while GetAsyncKeyState(VK_LBUTTON.0 as i32) < 0 {
            let mut now = POINT::default();
            if GetCursorPos(&mut now).is_err() {
                break;
            }
            let _ = SetWindowPos(
                hwnd,
                None,
                rect.left + (now.x - start.x),
                rect.top + (now.y - start.y),
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER,
            );
            std::thread::sleep(std::time::Duration::from_millis(8));
        }
    });
}

fn window_icon() -> Option<tao::window::Icon> {
    let img = image::load_from_memory(include_bytes!(
        "../../../apps/desktop/src/assets/voiceControlLogo.png"
    ))
    .ok()?
    .into_rgba8();
    let (w, h) = img.dimensions();
    tao::window::Icon::from_rgba(img.into_raw(), w, h).ok()
}

/// Script poster: any thread pushes JS eval requests to the UI thread.
#[derive(Clone)]
pub struct WebPoster {
    proxy: EventLoopProxy<UserEvent>,
}

impl WebPoster {
    pub fn post(&self, script: String) {
        let _ = self.proxy.send_event(UserEvent::Eval(script));
    }
    /// Push a dynamics line exactly like the desktop main window does:
    /// localStorage mirror + `cua-overlay-dynamics` event emit.
    pub fn emit_dynamics(&self, line: &str) {
        let line_json = serde_json::to_string(line).unwrap_or_else(|_| "\"\"".to_string());
        let mut script = String::from("try{localStorage.setItem('coocoder.cuaOverlayDynamics.v1',");
        script.push_str(&line_json);
        script.push_str(")}catch(e){};window.__cooskyEmit&&window.__cooskyEmit('cua-overlay-dynamics',{line:");
        script.push_str(&line_json);
        script.push_str("});");
        self.post(script);
    }
    pub fn emit_event(&self, event: &str, payload: &Value) {
        let event_json = serde_json::to_string(event).unwrap_or_else(|_| "\"\"".to_string());
        let payload_json = serde_json::to_string(payload).unwrap_or_else(|_| "null".to_string());
        self.post(format!(
            "window.__cooskyEmit&&window.__cooskyEmit({event_json},{payload_json});"
        ));
    }
    pub fn open_history(&self) {
        let _ = self.proxy.send_event(UserEvent::OpenHistory);
    }
    pub fn open_settings(&self) {
        let _ = self.proxy.send_event(UserEvent::OpenSettings);
    }
    pub fn start_drag(&self) {
        let _ = self.proxy.send_event(UserEvent::StartDrag);
    }
    pub fn fit_hud(&self, chip_width: f64, chip_height: f64, line_width: f64, line_height: f64) {
        let _ = self.proxy.send_event(UserEvent::FitHud {
            chip_width,
            chip_height,
            line_width,
            line_height,
        });
    }
    pub fn collapse_hud(&self) {
        let _ = self.proxy.send_event(UserEvent::CollapseHud);
    }
    pub fn expand_hud(&self) {
        let _ = self.proxy.send_event(UserEvent::ExpandHud);
    }
    pub fn start_drag_history(&self) {
        let _ = self.proxy.send_event(UserEvent::StartDragHistory);
    }
    pub fn start_drag_settings(&self) {
        let _ = self.proxy.send_event(UserEvent::StartDragSettings);
    }
    pub fn close_history(&self) {
        let _ = self.proxy.send_event(UserEvent::CloseHistory);
    }
    pub fn close_settings(&self) {
        let _ = self.proxy.send_event(UserEvent::CloseSettings);
    }
    pub fn sync_locale(&self, locale: &str) {
        set_ui_locale(locale);
        let _ = self.proxy.send_event(UserEvent::SyncLocale(locale.to_string()));
    }
    pub fn set_always_on_top(&self, enabled: bool) {
        HUD_ALWAYS_ON_TOP.store(enabled, Ordering::SeqCst);
        let _ = self.proxy.send_event(UserEvent::SetAlwaysOnTop(enabled));
    }
    pub fn ipc_response(&self, id: u64, ok: bool, value: &Value) {
        let v = serde_json::to_string(value).unwrap_or_else(|_| "null".to_string());
        self.post(format!(
            "window.__cooskyIpcResponse&&window.__cooskyIpcResponse({id},{ok},{v});"
        ));
    }
}

fn mime_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        _ => "application/octet-stream",
    }
}

fn serve_file(root: &Path, uri_path: &str) -> Vec<u8> {
    let rel = uri_path.trim_start_matches('/');
    let rel = if rel.is_empty() {
        "hud-standalone.html"
    } else {
        rel
    };
    let root_canon = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let target = root_canon.join(rel);
    let canon = target.canonicalize().unwrap_or(target);
    if !canon.starts_with(&root_canon) {
        return b"forbidden".to_vec();
    }
    std::fs::read(&canon).unwrap_or_default()
}

/// Run the WebView HUD. Blocks (tao event loop) until window closes.
/// Returns Err when hud-dist is missing so caller can fall back to terminal.
pub fn run(
    hud_dir: PathBuf,
    title: &str,
    always_on_top: bool,
    voice_reply_init: bool,
    locale: &str,
    cmd_tx: UnboundedSender<BinCmd>,
    _state: Arc<Mutex<HudState>>,
    poster_slot: Arc<Mutex<Option<WebPoster>>>,
    open_settings_on_start: bool,
) -> Result<(), String> {
    set_ui_locale(locale);
    let index = hud_dir.join("hud-standalone.html");
    if !index.is_file() {
        return Err(format!("hud-dist not found at {}", hud_dir.display()));
    }
    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    if let Ok(mut slot) = poster_slot.lock() {
        *slot = Some(WebPoster { proxy: proxy.clone() });
    }
    let (sx, sy) = unsafe {
        (
            GetSystemMetrics(SM_CXSCREEN),
            GetSystemMetrics(SM_CYSCREEN),
        )
    };
    let hud_w = 560.0;
    let mut window_builder = WindowBuilder::new()
        .with_title(title)
        .with_inner_size(LogicalSize::new(hud_w, 220.0))
        .with_position(Position::Physical(PhysicalPosition {
            x: ((sx as f64 - hud_w) / 2.0).max(0.0) as i32,
            y: 16,
        }))
        .with_decorations(false)
        .with_resizable(false)
        .with_transparent(true)
        .with_no_redirection_bitmap(true)
        .with_always_on_top(always_on_top);
    if let Some(icon) = window_icon() {
        window_builder = window_builder.with_window_icon(Some(icon));
    }
    let window = window_builder
        .build(&event_loop)
        .map_err(|e| format!("window build failed: {e}"))?;
    strip_window_border(&window);
    HUD_KEEP_VISIBLE.store(true, Ordering::SeqCst);
    HUD_ALWAYS_ON_TOP.store(always_on_top, Ordering::SeqCst);
    if always_on_top {
        force_topmost(&window);
    }
    let keep_proxy = proxy.clone();
    std::thread::spawn(move || {
        while HUD_KEEP_VISIBLE.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(400));
            if !HUD_KEEP_VISIBLE.load(Ordering::SeqCst) {
                break;
            }
            let _ = keep_proxy.send_event(UserEvent::KeepVisible);
        }
    });
    let _ = sy;
    let window_id = window.id();

    let root = hud_dir.clone();
    let root_for_protocol = root.clone();
    let ipc_tx = cmd_tx.clone();
    let poster_for_ipc = poster_slot.lock().unwrap().clone();
    let init_script = format!(
        "window.__TAURI_INTERNALS__={{}};try{{localStorage.setItem('coocoder.cuaOverlayVoiceReply.enabled','{}')}}catch(e){{}};{}",
        if voice_reply_init { "1" } else { "0" },
        locale_init_script()
    );
    let webview = WebViewBuilder::new()
        .with_custom_protocol("cooskydive".into(), move |_id, request: Request<Vec<u8>>| {
            let path = request.uri().path().to_string();
            let bytes = serve_file(&root_for_protocol, &path);
            let mime = mime_for(Path::new(&path));
            match Response::builder()
                .header("Content-Type", mime)
                .body(Cow::Owned(bytes))
            {
                Ok(r) => r,
                Err(_) => Response::new(Cow::Borrowed(b"error" as &[u8])),
            }
        })
        .with_ipc_handler(move |request: Request<String>| {
            let body = request.body();
            let Ok(msg) = serde_json::from_str::<Value>(body) else {
                return;
            };
            if msg.get("type").and_then(|t| t.as_str()) != Some("invoke") {
                return;
            }
            let id = msg.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
            let cmd = msg
                .get("cmd")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let args = msg.get("args").cloned().unwrap_or(Value::Null);
            let (reply_tx, reply_rx) = std::sync::mpsc::channel::<(bool, Value)>();
            let _ = ipc_tx.send(BinCmd::IpcInvoke {
                id,
                cmd,
                args,
                reply: reply_tx,
            });
            let poster = poster_for_ipc.clone();
            std::thread::spawn(move || {
                if let Ok((ok, value)) = reply_rx.recv() {
                    if let Some(p) = poster {
                        p.ipc_response(id, ok, &value);
                    }
                }
            });
        })
        .with_initialization_script(&format!(
            "{init_script};document.documentElement.style.background='transparent';document.addEventListener('DOMContentLoaded',()=>{{document.documentElement.style.background='transparent';if(document.body)document.body.style.background='transparent';}});"
        ))
        .with_url("cooskydive://localhost/hud-standalone.html")
        .with_transparent(true)
        .with_background_color((0, 0, 0, 0))
        .build(&window)
        .map_err(|e| format!("webview build failed: {e}"))?;
    let _ = webview.set_background_color((0, 0, 0, 0));

    if let Some(poster) = poster_slot.lock().unwrap().clone() {
        *crate::HISTORY_POSTER.lock().unwrap() = Some(poster.clone());
        if open_settings_on_start {
            poster.open_settings();
        }
    }
    let ipc_tx_history = cmd_tx.clone();
    let poster_history = poster_slot.lock().unwrap().clone();
    let mut history_window: Option<(tao::window::Window, wry::WebView)> = None;
    let mut settings_window: Option<(tao::window::Window, wry::WebView)> = None;
    let mut hud_collapsed = false;
    let mut hud_saved_pos: Option<PhysicalPosition<i32>> = None;
    let mut hud_restore_pos = false;
    event_loop.run(move |event, target, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                window_id: wid,
                event: WindowEvent::CloseRequested,
                ..
            } if wid == window_id => {
                HUD_KEEP_VISIBLE.store(false, Ordering::SeqCst);
                *control_flow = ControlFlow::Exit;
            }
            Event::WindowEvent {
                window_id: wid,
                event: WindowEvent::CloseRequested,
                ..
            } if history_window.as_ref().is_some_and(|(w, _)| w.id() == wid) => {
                history_window = None;
            }
            Event::WindowEvent {
                window_id: wid,
                event: WindowEvent::CloseRequested,
                ..
            } if settings_window.as_ref().is_some_and(|(w, _)| w.id() == wid) => {
                settings_window = None;
            }
            Event::WindowEvent {
                window_id: wid,
                event: WindowEvent::Resized(size),
                ..
            } if wid == window_id => {
                let _ = size;
                // Fixed-size HUD window (resizable=false); nothing to do.
            }
            Event::UserEvent(UserEvent::Eval(script)) => {
                let _ = webview.evaluate_script(&script);
                if let Some((_, history_view)) = history_window.as_ref() {
                    let _ = history_view.evaluate_script(&script);
                }
                if let Some((_, settings_view)) = settings_window.as_ref() {
                    let _ = settings_view.evaluate_script(&script);
                }
            }
            Event::UserEvent(UserEvent::OpenHistory) => {
                if history_window.is_none() {
                    if let Ok(pair) = open_history_window(target, &root, &ipc_tx_history, &poster_history) {
                        pair.0
                            .set_min_inner_size(Some(LogicalSize::new(1040.0, 420.0)));
                        history_window = Some(pair);
                    }
                }
            }
            Event::UserEvent(UserEvent::OpenSettings) => {
                if settings_window.is_none() {
                    if let Ok(pair) = open_page_window(
                        target,
                        &root,
                        &ipc_tx_history,
                        &poster_history,
                        "CooSkydive 设置",
                        "cooskydive://localhost/hud-standalone.html?popout=cua-settings",
                        480.0,
                        720.0,
                    ) {
                        settings_window = Some(pair);
                    }
                }
            }
            Event::UserEvent(UserEvent::CollapseHud) => {
                if !hud_collapsed {
                    if let Ok(pos) = window.outer_position() {
                        hud_saved_pos = Some(pos);
                    }
                }
                hud_collapsed = true;
                hud_restore_pos = false;
            }
            Event::UserEvent(UserEvent::ExpandHud) => {
                hud_collapsed = false;
                hud_restore_pos = true;
            }
            Event::UserEvent(UserEvent::FitHud {
                chip_width,
                chip_height,
                line_width,
                line_height,
            }) => {
                apply_standalone_hud_frame(
                    &window,
                    hud_collapsed,
                    hud_restore_pos,
                    hud_saved_pos,
                    chip_width,
                    chip_height,
                    line_width,
                    line_height,
                );
                hud_restore_pos = false;
            }
            Event::UserEvent(UserEvent::StartDrag) => {
                drag_captionless_window(&window);
            }
            Event::UserEvent(UserEvent::StartDragHistory) => {
                if let Some((history, _)) = history_window.as_ref() {
                    drag_captionless_window(history);
                }
            }
            Event::UserEvent(UserEvent::StartDragSettings) => {
                if let Some((settings, _)) = settings_window.as_ref() {
                    drag_captionless_window(settings);
                }
            }
            Event::UserEvent(UserEvent::CloseHistory) => {
                history_window = None;
            }
            Event::UserEvent(UserEvent::SyncLocale(locale)) => {
                let script = locale_sync_script(&locale);
                let _ = webview.evaluate_script(&script);
                if let Some((_, history_view)) = history_window.as_ref() {
                    let _ = history_view.evaluate_script(&script);
                }
                if let Some((_, settings_view)) = settings_window.as_ref() {
                    let _ = settings_view.evaluate_script(&script);
                }
            }
            Event::UserEvent(UserEvent::KeepVisible) => {
                keep_hud_visible(&window);
            }
            Event::UserEvent(UserEvent::SetAlwaysOnTop(enabled)) => {
                let _ = window.set_always_on_top(enabled);
                if enabled {
                    force_topmost(&window);
                }
                keep_hud_visible(&window);
            }
            Event::UserEvent(UserEvent::CloseSettings) => {
                settings_window = None;
            }
            _ => {}
        }
    });
}

fn open_history_window(
    target: &tao::event_loop::EventLoopWindowTarget<UserEvent>,
    root: &Path,
    ipc_tx: &UnboundedSender<BinCmd>,
    poster: &Option<WebPoster>,
) -> Result<(tao::window::Window, wry::WebView), String> {
    open_page_window(
        target,
        root,
        ipc_tx,
        poster,
        "CooSkydive 语音操作记录",
        "cooskydive://localhost/hud-standalone.html?popout=cua-history",
        1140.0,
        560.0,
    )
}

fn open_page_window(
    target: &tao::event_loop::EventLoopWindowTarget<UserEvent>,
    root: &Path,
    ipc_tx: &UnboundedSender<BinCmd>,
    poster: &Option<WebPoster>,
    title: &str,
    url: &str,
    width: f64,
    height: f64,
) -> Result<(tao::window::Window, wry::WebView), String> {
    let mut builder = WindowBuilder::new()
        .with_title(title)
        .with_inner_size(LogicalSize::new(width, height))
        .with_decorations(false)
        .with_transparent(true)
        .with_no_redirection_bitmap(true);
    if let Some(icon) = window_icon() {
        builder = builder.with_window_icon(Some(icon));
    }
    let window = builder
        .build(target)
        .map_err(|e| format!("window failed: {e}"))?;
    strip_window_border(&window);
    let (sw, sh) = unsafe {
        (
            GetSystemMetrics(SM_CXSCREEN),
            GetSystemMetrics(SM_CYSCREEN),
        )
    };
    let outer = window.outer_size();
    let _ = window.set_outer_position(PhysicalPosition::new(
        ((sw - outer.width as i32) / 2).max(0),
        ((sh - outer.height as i32) / 2).max(0),
    ));
    let root = root.to_path_buf();
    let ipc_tx = ipc_tx.clone();
    let poster = poster.clone();
    let webview = WebViewBuilder::new()
        .with_custom_protocol("cooskydive".into(), move |_id, request: Request<Vec<u8>>| {
            let path = request.uri().path().to_string();
            let bytes = serve_file(&root, &path);
            let mime = mime_for(Path::new(&path));
            Response::builder()
                .header("Content-Type", mime)
                .body(Cow::Owned(bytes))
                .unwrap_or_else(|_| Response::new(Cow::Owned(b"error".to_vec())))
        })
        .with_ipc_handler(move |request: Request<String>| {
            let body = request.body();
            let Ok(msg) = serde_json::from_str::<Value>(body) else {
                return;
            };
            if msg.get("type").and_then(|t| t.as_str()) != Some("invoke") {
                return;
            }
            let id = msg.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
            let cmd = msg.get("cmd").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let args = msg.get("args").cloned().unwrap_or(Value::Null);
            let (reply_tx, reply_rx) = std::sync::mpsc::channel::<(bool, Value)>();
            let _ = ipc_tx.send(BinCmd::IpcInvoke {
                id,
                cmd,
                args,
                reply: reply_tx,
            });
            let poster = poster.clone();
            std::thread::spawn(move || {
                if let Ok((ok, value)) = reply_rx.recv() {
                    if let Some(p) = poster {
                        p.ipc_response(id, ok, &value);
                    }
                }
            });
        })
        .with_initialization_script(&format!(
            "window.__TAURI_INTERNALS__={{}};{}",
            locale_init_script()
        ))
        .with_url(url)
        .with_background_color((13, 17, 23, 255))
        .build(&window)
        .map_err(|e| format!("history webview failed: {e}"))?;
    Ok((window, webview))
}

fn apply_standalone_hud_frame(
    window: &tao::window::Window,
    collapsed: bool,
    restore: bool,
    saved: Option<PhysicalPosition<i32>>,
    chip_width: f64,
    chip_height: f64,
    line_width: f64,
    line_height: f64,
) {
    let (screen_w, _) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    let scale = window.scale_factor();
    let screen_logical = if scale > 0.0 {
        screen_w as f64 / scale
    } else {
        screen_w as f64
    };
    let (width, height) = if collapsed {
        (line_width.max(240.0) + 6.0, line_height.max(28.0))
    } else {
        let width = chip_width.max(line_width).max(160.0) + 6.0;
        let height = if line_height > 0.0 {
            chip_height.max(32.0) + 6.0 + line_height
        } else {
            chip_height.max(32.0)
        };
        (width, height)
    };
    let width = width.min((screen_logical - 24.0).max(160.0));
    let _ = window.set_inner_size(LogicalSize::new(width, height));
    if collapsed {
        let x = ((screen_w as f64 - width * scale) / 2.0).max(0.0) as i32;
        let _ = window.set_outer_position(PhysicalPosition::new(x, 16));
    } else if restore {
        if let Some(pos) = saved {
            let _ = window.set_outer_position(pos);
        }
    }
}
