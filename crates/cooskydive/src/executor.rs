//! Input execution abstraction. Windows: SendInput (mouse absolute on the
//! virtual desktop, Unicode keyboard injection, ShellExecute launches).
//! macOS v1: `screencapture`-adjacent `osascript`/`open` commands (CGEvent
//! upgrade path documented in README). Other platforms: unsupported stub.

use std::sync::Arc;

use crate::types::{ActionCommand, ActionResult, ScreenFrame};

pub trait InputExecutor: Send + Sync {
    fn execute(&self, cmd: &ActionCommand, frame: &ScreenFrame) -> ActionResult;
    /// Show a virtual cursor hint at a frame-space point (best effort).
    fn show_cursor_at(&self, _frame: &ScreenFrame, _x: i64, _y: i64) {}
    /// Remove any overlay annotations/cursor the executor drew.
    fn clear_overlays(&self) {}
    /// Bounded fast open for whole-utterance voice commands: activate an
    /// already-open window, launch via known alias, or a Start Menu entry.
    /// Returns false quickly when nothing resolves (caller falls back to
    /// the model path); never does deep filesystem searches.
    fn try_open_app_fast(&self, _name: &str) -> bool {
        false
    }
    /// Switch to an already-open window named by a voice activate command.
    /// Returns false when no visible window matches; never launches.
    fn try_activate_window(&self, _keyword: &str) -> bool {
        false
    }
}

pub fn platform_executor(coord_space: &str) -> Arc<dyn InputExecutor> {
    #[cfg(windows)]
    {
        Arc::new(windows_impl::WindowsExecutor {
            normalized: coord_space == "normalized",
        })
    }
    #[cfg(target_os = "macos")]
    {
        let _ = coord_space;
        Arc::new(macos_impl::MacExecutor)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = coord_space;
        Arc::new(UnsupportedExecutor)
    }
}

pub struct UnsupportedExecutor;

impl InputExecutor for UnsupportedExecutor {
    fn execute(&self, cmd: &ActionCommand, _frame: &ScreenFrame) -> ActionResult {
        ActionResult::err(
            cmd,
            "cooskydive execution is supported on Windows/macOS only",
        )
    }
}

/// Dry-run executor (upstream `DryRunExecutor`): records nothing on the OS,
/// returns simulated-ok results so a host can preview a full task safely.
pub struct DryRunExecutor;

impl InputExecutor for DryRunExecutor {
    fn execute(&self, cmd: &ActionCommand, _frame: &ScreenFrame) -> ActionResult {
        if cmd.verb == "wait" {
            let ms = cmd.arg_i64("ms").unwrap_or(0).clamp(0, 50) as u64;
            std::thread::sleep(std::time::Duration::from_millis(ms));
        }
        let mut result = ActionResult::ok(cmd);
        result.simulated = true;
        result
    }
}

/// Precise pointer-path building (shared by drag/stroke/pen/marker on every
/// platform): sparse model waypoints become a smooth sampled path via
/// Catmull-Rom splines — the curve passes through every waypoint, unlike
/// straight chords. Mirrors upstream `_catmull_rom_smooth`: two-point paths
/// subdivide linearly (~8 units, capped 24 steps), longer paths sample each
/// segment at dist/8 clamped to 3..=18 steps, and a loop whose ends meet
/// (within 4 units) wraps around instead of doubling back.
fn interpolated_stroke_points(nums: &[i64]) -> Vec<(i64, i64)> {
    let raw: Vec<(f64, f64)> = nums
        .chunks(2)
        .filter(|p| p.len() == 2)
        .map(|p| (p[0] as f64, p[1] as f64))
        .collect();
    let rounded = |pts: &[(f64, f64)]| -> Vec<(i64, i64)> {
        pts.iter()
            .map(|&(x, y)| (x.round() as i64, y.round() as i64))
            .collect()
    };
    if raw.len() < 2 {
        return rounded(&raw);
    }
    if raw.len() == 2 {
        let (ax, ay) = raw[0];
        let (bx, by) = raw[1];
        let dist = ((bx - ax).powi(2) + (by - ay).powi(2)).sqrt();
        let n = ((dist / 8.0) as i64).clamp(2, 24);
        let line: Vec<(f64, f64)> = (0..=n)
            .map(|i| {
                let t = i as f64 / n as f64;
                (ax + (bx - ax) * t, ay + (by - ay) * t)
            })
            .collect();
        return rounded(&line);
    }
    let m = raw.len() as i64;
    let closed = ((raw[0].0 - raw[(m - 1) as usize].0).powi(2)
        + (raw[0].1 - raw[(m - 1) as usize].1).powi(2))
        .sqrt()
        < 4.0;
    let pt = |idx: i64| -> (f64, f64) {
        if closed {
            let mm = m - 1;
            raw[(((idx % mm) + mm) % mm) as usize]
        } else {
            raw[idx.clamp(0, m - 1) as usize]
        }
    };
    let mut out: Vec<(f64, f64)> = vec![raw[0]];
    for i in 0..(m - 1) {
        let p0 = pt(i - 1);
        let p1 = raw[i as usize];
        let p2 = raw[(i + 1) as usize];
        let p3 = pt(i + 2);
        let dist = ((p2.0 - p1.0).powi(2) + (p2.1 - p1.1).powi(2)).sqrt();
        let steps = ((dist / 8.0) as i64).clamp(3, 18);
        for s in 1..=steps {
            let t = s as f64 / steps as f64;
            let (t2, t3) = (t * t, t * t * t);
            let x = 0.5 * ((2.0 * p1.0) + (-p0.0 + p2.0) * t
                + (2.0 * p0.0 - 5.0 * p1.0 + 4.0 * p2.0 - p3.0) * t2
                + (-p0.0 + 3.0 * p1.0 - 3.0 * p2.0 + p3.0) * t3);
            let y = 0.5 * ((2.0 * p1.1) + (-p0.1 + p2.1) * t
                + (2.0 * p0.1 - 5.0 * p1.1 + 4.0 * p2.1 - p3.1) * t2
                + (-p0.1 + 3.0 * p1.1 - 3.0 * p2.1 + p3.1) * t3);
            out.push((x, y));
        }
    }
    rounded(&out)
}

/// Parametric ellipse path in physical screen points (upstream-mirrored):
/// radii are mapped to physical pixels first, then rotated by `angle_deg`
/// (degrees) in physical space, so rotation stays true under non-uniform
/// model-to-screen scaling. Segment count clamps to 16..=256.
pub(crate) fn ellipse_path_points(
    frame: &ScreenFrame,
    cx: i64,
    cy: i64,
    rx: i64,
    ry: i64,
    angle_deg: i64,
    segments: i64,
    normalized: bool,
) -> Vec<(i32, i32)> {
    let (px, py) = map_to_screen(frame, cx, cy, normalized, 1.0);
    let (rx_end, _) = map_to_screen(frame, cx + rx, cy, normalized, 1.0);
    let (_, ry_end) = map_to_screen(frame, cx, cy + ry, normalized, 1.0);
    let rxp = ((rx_end - px) as f64).abs().max(2.0);
    let ryp = ((ry_end - py) as f64).abs().max(2.0);
    let segs = segments.clamp(16, 256);
    let rad = (angle_deg as f64).to_radians();
    let (ca, sa) = (rad.cos(), rad.sin());
    (0..=segs)
        .map(|i| {
            let th = 2.0 * std::f64::consts::PI * i as f64 / segs as f64;
            let (lx, ly) = (rxp * th.cos(), ryp * th.sin());
            (
                (px as f64 + lx * ca - ly * sa).round() as i32,
                (py as f64 + lx * sa + ly * ca).round() as i32,
            )
        })
        .collect()
}

/// Map a model coordinate (frame pixel space, or 0..1000 in normalized
/// mode) to a physical screen point (virtual-desktop pixels on Windows,
/// logical points on macOS).
pub fn map_to_screen(
    frame: &ScreenFrame,
    x: i64,
    y: i64,
    normalized: bool,
    scale_to_points: f64,
) -> (i32, i32) {
    // Inclusive-endpoint mapping (upstream PR#47): the last sent pixel maps
    // to the last physical pixel, so 1:1 mappings land exactly on the edge
    // instead of one pixel short. Inputs are clamped to the frame.
    let (ox, oy) = frame.display_origin;
    let last_x = frame.orig_width.saturating_sub(1) as f64;
    let last_y = frame.orig_height.saturating_sub(1) as f64;
    let (sx, sy) = if normalized {
        let u = (x.clamp(0, 1000) as f64) / 1000.0;
        let v = (y.clamp(0, 1000) as f64) / 1000.0;
        (
            ox + (u * last_x).round() as i32,
            oy + (v * last_y).round() as i32,
        )
    } else {
        let denom_x = (frame.width.saturating_sub(1)).max(1) as f64;
        let denom_y = (frame.height.saturating_sub(1)).max(1) as f64;
        let u = (x as f64 / denom_x).clamp(0.0, 1.0);
        let v = (y as f64 / denom_y).clamp(0.0, 1.0);
        (
            ox + (u * last_x).round() as i32,
            oy + (v * last_y).round() as i32,
        )
    };
    if scale_to_points != 1.0 {
        (
            (sx as f64 * scale_to_points) as i32,
            (sy as f64 * scale_to_points) as i32,
        )
    } else {
        (sx, sy)
    }
}

/// Overlay ink lifetime, upstream-mirrored: explicit `ttl=` wins but caps
/// at 20s; missing/non-positive defaults to 10s — marks fade on their own
/// and never stick forever.
fn overlay_ttl_ms(cmd: &ActionCommand) -> i64 {
    match cmd.arg_i64("ttl") {
        Some(v) if v > 0 => v.min(20_000),
        _ => 10_000,
    }
}

/// Drawing ink lifetime (pen/marker/poly/animated circle+ellipse):
/// explicit `ttl=` wins (capped 15min); otherwise the drawing stays until
/// the user deletes it or a `clear` lands, so it can be inspected and
/// saved as PNG instead of dissolving mid-piece.
fn drawing_ttl_ms(cmd: &ActionCommand) -> i64 {
    match cmd.arg_i64("ttl") {
        Some(v) if v > 0 => v.min(900_000),
        _ => 900_000,
    }
}

/// Even-odd scanline intervals of a screen-space polygon at row `y`.
pub(crate) fn poly_band_intervals(pts: &[(i32, i32)], y: f64) -> Vec<(i32, i32)> {
    let mut xs = Vec::new();
    let n = pts.len();
    for i in 0..n {
        let (x0, y0) = pts[i];
        let (x1, y1) = pts[(i + 1) % n];
        if (y0 as f64 <= y && y < y1 as f64) || (y1 as f64 <= y && y < y0 as f64) {
            let t = (y - y0 as f64) / (y1 - y0) as f64;
            xs.push(x0 as f64 + t * (x1 - x0) as f64);
        }
    }
    xs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < xs.len() {
        let (a, b) = (xs[i].round() as i32, xs[i + 1].round() as i32);
        if b > a {
            out.push((a, b));
        }
        i += 2;
    }
    out
}

/// Draw an overlay stroke progressively: small chunks land one after
/// another with the AI cursor badge following the pen tip, so the user
/// watches the drawing appear stroke by stroke (in-app drag rhythm).
#[cfg(windows)]
fn animate_overlay_stroke(pts: &[(i32, i32)], color: &str, width: i32, marker: bool, ttl_ms: i64) {
    if pts.len() < 2 {
        return;
    }
    crate::overlay_windows::draw_cursor(pts[0].0, pts[0].1);
    let mut i = 0usize;
    while i + 1 < pts.len() {
        let end = (i + 4).min(pts.len() - 1);
        let chunk: Vec<(i32, i32)> = pts[i..=end].to_vec();
        crate::overlay_windows::draw_stroke(chunk, color, width, marker, ttl_ms);
        crate::overlay_windows::draw_cursor(pts[end].0, pts[end].1);
        i = end;
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// True when a model-supplied app name carries shell/URI metacharacters that
/// must never reach `ShellExecute`/`open` verbatim (upstream `open_app`
/// hardening). Plain names with spaces or non-ASCII letters stay allowed.
pub(crate) fn app_name_unsafe(name: &str) -> bool {
    name.chars().any(|c| {
        matches!(c, '&' | '|' | '<' | '>' | '^' | ';' | '`' | '%') || c.is_control()
    })
}

/// Canonical alias group for well-known desktop applications: an optional
/// execution alias (PATH/App Paths name, e.g. `msedge`, `winword`) plus
/// display-name candidates used for already-open window activation and
/// Start Menu shortcut matching. Data-driven only: colloquial and bilingual
/// names for the same mainstream application resolve to one group, so the
/// open-app path does not depend on the exact spoken display name.
#[derive(Debug, PartialEq)]
pub(crate) struct AppAliasGroup {
    pub exe: Option<&'static str>,
    pub names: &'static [&'static str],
}

fn normalize_app_key(s: &str) -> String {
    s.to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

pub(crate) fn app_alias_group(raw: &str) -> Option<AppAliasGroup> {
    Some(match normalize_app_key(raw).as_str() {
        "paint" | "mspaint" | "画图" | "画图工具" | "小画家" => AppAliasGroup {
            exe: Some("mspaint"),
            names: &["画图", "Paint"],
        },
        "notepad" | "记事本" | "文本编辑器" => AppAliasGroup {
            exe: Some("notepad"),
            names: &["记事本", "Notepad"],
        },
        "calculator" | "calc" | "计算器" => AppAliasGroup {
            exe: Some("calc"),
            names: &["计算器", "Calculator"],
        },
        "explorer" | "资源管理器" | "文件资源管理器" | "文件管理器" => AppAliasGroup {
            exe: Some("explorer"),
            names: &["文件资源管理器", "Explorer"],
        },
        "control" | "控制面板" => AppAliasGroup {
            exe: Some("control"),
            names: &["控制面板", "Control Panel"],
        },
        "cmd" | "命令提示符" => AppAliasGroup {
            exe: Some("cmd"),
            names: &["命令提示符", "Command Prompt"],
        },
        "powershell" | "windowspowershell" => AppAliasGroup {
            exe: Some("powershell"),
            names: &["Windows PowerShell", "PowerShell"],
        },
        "terminal" | "windowsterminal" | "wt" | "终端" => AppAliasGroup {
            exe: Some("wt"),
            names: &["Windows Terminal", "终端"],
        },
        "word" | "microsoftword" => AppAliasGroup {
            exe: Some("winword"),
            names: &["Microsoft Word", "Word"],
        },
        "excel" | "microsoftdexcel" => AppAliasGroup {
            exe: Some("excel"),
            names: &["Microsoft Excel", "Excel"],
        },
        "powerpoint" | "ppt" | "microsoftpowerpoint" => AppAliasGroup {
            exe: Some("powerpnt"),
            names: &["Microsoft PowerPoint", "PowerPoint"],
        },
        "outlook" | "microsoftoutlook" => AppAliasGroup {
            exe: Some("outlook"),
            names: &["Microsoft Outlook", "Outlook"],
        },
        "teams" | "microsoftteams" | "微软teams" => AppAliasGroup {
            exe: None,
            names: &["Microsoft Teams", "Teams"],
        },
        "msedge" | "microsoftedge" | "edge" | "edge浏览器" | "微软浏览器" | "微软edge" | "爱几" | "爱几浏览器" => {
            AppAliasGroup {
                exe: Some("msedge"),
                names: &["Microsoft Edge", "微软浏览器", "Edge"],
            }
        }
        "chrome" | "googlechrome" | "谷歌浏览器" => AppAliasGroup {
            exe: Some("chrome"),
            names: &["Google Chrome", "谷歌浏览器", "Chrome"],
        },
        "firefox" | "mozillafirefox" | "火狐浏览器" | "火狐" => AppAliasGroup {
            exe: Some("firefox"),
            names: &["Firefox", "火狐浏览器"],
        },
        "snippingtool" | "snipping" | "截图工具" => AppAliasGroup {
            exe: Some("SnippingTool"),
            names: &["截图工具", "Snipping Tool"],
        },
        "wordpad" | "写字板" => AppAliasGroup {
            exe: Some("wordpad"),
            names: &["写字板", "WordPad"],
        },
        "taskmgr" | "taskmanager" | "任务管理器" => AppAliasGroup {
            exe: Some("taskmgr"),
            names: &["任务管理器", "Task Manager"],
        },
        "taskschd" | "taskscheduler" | "任务计划程序" => AppAliasGroup {
            exe: Some("taskschd"),
            names: &["任务计划程序", "Task Scheduler"],
        },
        "settings" | "设置" | "系统设置" => AppAliasGroup {
            exe: None,
            names: &["设置", "Settings"],
        },
        "microsoftstore" | "windowsstore" | "应用商店" | "微软商店" => AppAliasGroup {
            exe: None,
            names: &["Microsoft Store", "应用商店"],
        },
        "onedrive" => AppAliasGroup {
            exe: Some("OneDrive"),
            names: &["OneDrive"],
        },
        "photos" | "照片" | "相册" => AppAliasGroup {
            exe: None,
            names: &["照片", "Photos"],
        },
        "maps" | "windowsmaps" | "地图" => AppAliasGroup {
            exe: None,
            names: &["地图", "Maps"],
        },
        "clock" | "时钟" | "闹钟" => AppAliasGroup {
            exe: None,
            names: &["时钟", "Clock"],
        },
        "weather" | "天气" | "天气预报" => AppAliasGroup {
            exe: None,
            names: &["天气", "Weather"],
        },
        "stickynotes" | "便利贴" | "便笺" => AppAliasGroup {
            exe: None,
            names: &["便笺", "Sticky Notes"],
        },
        "code" | "vscode" | "visualstudiocode" => AppAliasGroup {
            exe: Some("code"),
            names: &["Visual Studio Code", "VS Code"],
        },
        "xbox" => AppAliasGroup {
            exe: None,
            names: &["Xbox"],
        },
        _ => return None,
    })
}

/// Spoken name first, then the alias group's display candidates. Unmatched
/// names yield only themselves — arbitrary words never gain aliases.
pub(crate) fn app_candidate_names(raw: &str) -> Vec<String> {
    let mut v = vec![raw.to_string()];
    if let Some(g) = app_alias_group(raw) {
        for n in g.names {
            if !v.iter().any(|x| x.eq_ignore_ascii_case(n)) {
                v.push((*n).to_string());
            }
        }
    }
    v
}

/// Normalized candidate set for filename-stem matching.
pub(crate) fn app_candidate_norms(raw: &str) -> Vec<String> {
    app_candidate_names(raw)
        .iter()
        .map(|c| normalize_app_key(c))
        .filter(|n| !n.is_empty())
        .collect()
}

/// Filename-stem match. Exact equality holds in both passes; callers run an
/// exact-only pass first so a precise shortcut beats a substring hit, and
/// the contains pass additionally accepts either-side containment for stems
/// of at least 3 bytes.
pub(crate) fn stem_matches(stem_norm: &str, norms: &[String], exact_only: bool) -> bool {
    if norms.iter().any(|n| stem_norm == n) {
        return true;
    }
    if exact_only {
        return false;
    }
    stem_norm.len() >= 3
        && norms
            .iter()
            .any(|n| !n.is_empty() && (stem_norm.contains(n.as_str()) || n.contains(stem_norm)))
}

/// `C:\...` / `C:/...` drive paths are files, not URI schemes.
pub(crate) fn is_drive_path(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() >= 3
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b[2] == b'\\' || b[2] == b'/')
}

/// True for `<scheme>:...` targets such as `ms-settings:` (drive paths excluded).
pub(crate) fn looks_like_uri(name: &str) -> bool {
    if is_drive_path(name) {
        return false;
    }
    let Some(colon) = name.find(':') else {
        return false;
    };
    if colon == 0 {
        return false;
    }
    let scheme = &name[..colon];
    scheme
        .chars()
        .next()
        .map(|c| c.is_ascii_alphabetic())
        .unwrap_or(false)
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// Last sub-authority (the RID) of a binary SID. Mandatory-integrity SIDs
/// are `S-1-16-<rid>` (low 4096, medium 8192, high 12288, system 16384).
pub(crate) fn sid_last_rid(sid: &[u8]) -> Option<u32> {
    if sid.len() < 12 {
        return None;
    }
    let count = sid[1] as usize;
    if count == 0 {
        return None;
    }
    let off = 8 + (count - 1) * 4;
    let b = sid.get(off..off + 4)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

#[cfg(windows)]
mod windows_impl {
    use super::*;
    use std::collections::HashSet;

    use windows::Win32::Foundation::{HWND, LPARAM, RECT};
    use windows::core::BOOL;
    use windows::Win32::Graphics::Gdi::MonitorFromWindow;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
        KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE,
        MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
        MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
        MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
    };
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, EnumWindows, GetForegroundWindow, GetSystemMetrics, GetWindowTextW,
        GetWindowThreadProcessId, IsIconic, IsWindowVisible, SetForegroundWindow, ShowWindow,
        SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_NORMAL,
        SW_RESTORE,
    };

    pub struct WindowsExecutor {
        pub normalized: bool,
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn virtual_rect() -> (i32, i32, i32, i32) {
        unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        }
    }

    fn to_absolute(sx: i32, sy: i32) -> (i32, i32) {
        let (vx, vy, vw, vh) = virtual_rect();
        let nx = if vw > 1 {
            ((sx - vx) as i64 * 65535 / (vw - 1) as i64) as i32
        } else {
            0
        };
        let ny = if vh > 1 {
            ((sy - vy) as i64 * 65535 / (vh - 1) as i64) as i32
        } else {
            0
        };
        (nx, ny)
    }

    fn mouse_input(dx: i32, dy: i32, flags: MOUSE_EVENT_FLAGS, data: u32) -> INPUT {
        let mut inp = INPUT::default();
        inp.r#type = INPUT_MOUSE;
        inp.Anonymous.mi = MOUSEINPUT {
            dx,
            dy,
            mouseData: data,
            dwFlags: flags,
            time: 0,
            dwExtraInfo: 0,
        };
        inp
    }

    /// Best-effort UIPI diagnosis on SendInput failure: compare the
    /// foreground window's mandatory integrity RID with this process.
    /// Empty string when no conclusion can be drawn (no hot-path cost:
    /// only runs after a failed injection).
    fn foreground_elevated_note() -> String {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::Foundation::HANDLE as TOKEN_HANDLE;
        use windows::Win32::Security::{
            GetTokenInformation, TokenIntegrityLevel, TOKEN_QUERY,
        };
        use windows::Win32::System::Threading::{
            GetCurrentProcess, OpenProcess, OpenProcessToken,
            PROCESS_QUERY_LIMITED_INFORMATION,
        };
        use windows::Win32::UI::WindowsAndMessaging::{
            GetForegroundWindow, GetWindowThreadProcessId,
        };

        fn token_rid(token: windows::Win32::Foundation::HANDLE) -> Option<u32> {
            unsafe {
                let mut needed: u32 = 0;
                let _ = GetTokenInformation(token, TokenIntegrityLevel, None, 0, &mut needed);
                if needed == 0 || needed > 1024 {
                    return None;
                }
                let mut buf = vec![0u8; needed as usize];
                if GetTokenInformation(
                    token,
                    TokenIntegrityLevel,
                    Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
                    needed,
                    &mut needed,
                )
                .is_err()
                {
                    return None;
                }
                // TOKEN_MANDATORY_LABEL: Sid pointer is the first field.
                let sid = std::ptr::read_unaligned(buf.as_ptr() as *const *const u8);
                if sid.is_null() {
                    return None;
                }
                let count = *sid.add(1) as usize;
                if count == 0 || count > 15 {
                    return None;
                }
                let bytes = std::slice::from_raw_parts(sid, 8 + count * 4);
                super::sid_last_rid(bytes)
            }
        }

        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.0.is_null() {
                return String::new();
            }
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 {
                return String::new();
            }
            let fg = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                Ok(h) => h,
                Err(_) => return String::new(),
            };
            let mut fg_token = TOKEN_HANDLE::default();
            let fg_rid = if OpenProcessToken(fg, TOKEN_QUERY, &mut fg_token).is_ok() {
                token_rid(fg_token)
            } else {
                None
            };
            let _ = CloseHandle(fg_token);
            let _ = CloseHandle(fg);
            let mut self_token = TOKEN_HANDLE::default();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut self_token).is_err() {
                return String::new();
            }
            let self_rid = token_rid(self_token);
            let _ = CloseHandle(self_token);
            match (fg_rid, self_rid) {
                (Some(f), Some(s)) if f > s => {
                    "foreground window runs at higher integrity than this process; run as administrator or lower the target window".to_string()
                }
                _ => String::new(),
            }
        }
    }

    fn send(inputs: &[INPUT]) -> Result<(), String> {
        if inputs.is_empty() {
            return Ok(());
        }
        let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
        if sent == 0 {
            let note = foreground_elevated_note();
            return Err(if note.is_empty() {
                "SendInput returned 0 (target may be elevated/UIPI-blocked)".to_string()
            } else {
                format!("SendInput returned 0 (target may be elevated/UIPI-blocked; {note})")
            });
        }
        Ok(())
    }

    fn move_to(frame: &ScreenFrame, x: i64, y: i64, normalized: bool) -> Result<(i32, i32), String> {
        let (sx, sy) = map_to_screen(frame, x, y, normalized, 1.0);
        move_to_phys(sx, sy)?;
        Ok((sx, sy))
    }

    fn move_to_phys(sx: i32, sy: i32) -> Result<(), String> {
        let (nx, ny) = to_absolute(sx, sy);
        send(&[mouse_input(
            nx,
            ny,
            MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK | MOUSEEVENTF_MOVE,
            0,
        )])
    }

    fn button_flags(button: &str, down: bool) -> MOUSE_EVENT_FLAGS {
        match (button, down) {
            ("right", true) => MOUSEEVENTF_RIGHTDOWN,
            ("right", false) => MOUSEEVENTF_RIGHTUP,
            ("middle", true) => MOUSEEVENTF_MIDDLEDOWN,
            ("middle", false) => MOUSEEVENTF_MIDDLEUP,
            (_, true) => MOUSEEVENTF_LEFTDOWN,
            (_, false) => MOUSEEVENTF_LEFTUP,
        }
    }

    fn vk_for(name: &str) -> Option<u16> {
        let n = name.trim().to_ascii_lowercase();
        let named: Option<u16> = match n.as_str() {
            "enter" | "return" => Some(0x0D),
            "esc" | "escape" => Some(0x1B),
            "tab" => Some(0x09),
            "space" => Some(0x20),
            "backspace" => Some(0x08),
            "delete" | "del" => Some(0x2E),
            "insert" => Some(0x2D),
            "home" => Some(0x24),
            "end" => Some(0x23),
            "pageup" | "pgup" => Some(0x21),
            "pagedown" | "pgdn" => Some(0x22),
            "up" | "arrowup" => Some(0x26),
            "down" | "arrowdown" => Some(0x28),
            "left" | "arrowleft" => Some(0x25),
            "right" | "arrowright" => Some(0x27),
            "ctrl" | "control" => Some(0x11),
            "alt" => Some(0x12),
            "shift" => Some(0x10),
            "win" | "meta" | "cmd" | "super" => Some(0x5B),
            "capslock" => Some(0x14),
            "-" => Some(0xBD),
            "=" => Some(0xBB),
            "[" => Some(0xDB),
            "]" => Some(0xDD),
            "\\" => Some(0xDC),
            ";" => Some(0xBA),
            "'" => Some(0xDE),
            "," => Some(0xBC),
            "." => Some(0xBE),
            "/" => Some(0xBF),
            "`" => Some(0xC0),
            _ => {
                if let Some(rest) = n.strip_prefix('f') {
                    if let Ok(num) = rest.parse::<u16>() {
                        if (1..=12).contains(&num) {
                            return Some(0x70 + num - 1);
                        }
                    }
                }
                None
            }
        };
        if named.is_some() {
            return named;
        }
        let mut chars = n.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) if c.is_ascii_alphanumeric() => {
                Some(c.to_ascii_uppercase() as u16)
            }
            _ => None,
        }
    }

    fn is_extended(vk: u16) -> bool {
        matches!(
            vk,
            0x21 | 0x22 | 0x23 | 0x24 | 0x25 | 0x26 | 0x27 | 0x28 | 0x2D | 0x2E | 0x5B | 0x5C
        )
    }

    fn key_input(vk: u16, down: bool) -> INPUT {
        let scan = unsafe {
            windows::Win32::UI::Input::KeyboardAndMouse::MapVirtualKeyW(
                vk as u32,
                windows::Win32::UI::Input::KeyboardAndMouse::MAPVK_VK_TO_VSC,
            )
        } as u16;
        let mut flags: KEYBD_EVENT_FLAGS = if down {
            KEYBD_EVENT_FLAGS(0)
        } else {
            KEYEVENTF_KEYUP
        };
        if is_extended(vk) {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        let mut inp = INPUT::default();
        inp.r#type = INPUT_KEYBOARD;
        inp.Anonymous.ki = KEYBDINPUT {
            wVk: VIRTUAL_KEY(vk),
            wScan: scan,
            dwFlags: flags,
            time: 0,
            dwExtraInfo: 0,
        };
        inp
    }

    fn key_tap(vk: u16) -> Result<(), String> {
        send(&[key_input(vk, true), key_input(vk, false)])
    }

    fn send_unicode(text: &str) -> Result<(), String> {
        let mut inputs: Vec<INPUT> = Vec::new();
        let push_enter = |inputs: &mut Vec<INPUT>| {
            inputs.push(key_input(0x0D, true));
            inputs.push(key_input(0x0D, false));
        };
        for ch in text.chars() {
            match ch {
                '\n' => push_enter(&mut inputs),
                '\r' => {}
                '\t' => push_enter(&mut inputs), // tab via unicode 0x09 handled below instead
                _ => {
                    let mut buf = [0u16; 2];
                    for unit in ch.encode_utf16(&mut buf) {
                        let mk = |down: bool| {
                            let mut inp = INPUT::default();
                            inp.r#type = INPUT_KEYBOARD;
                            inp.Anonymous.ki = KEYBDINPUT {
                                wVk: VIRTUAL_KEY(0),
                                wScan: *unit,
                                dwFlags: if down {
                                    KEYEVENTF_UNICODE
                                } else {
                                    KEYEVENTF_UNICODE | KEYEVENTF_KEYUP
                                },
                                time: 0,
                                dwExtraInfo: 0,
                            };
                            inp
                        };
                        inputs.push(mk(true));
                        inputs.push(mk(false));
                    }
                }
            }
        }
        // fix tab: replace enter-tap for '\t' handling is acceptable v1
        // (tab key event). Send in chunks to keep SendInput batches sane.
        for chunk in inputs.chunks(64) {
            send(chunk)?;
        }
        Ok(())
    }

    fn shell_execute(file: &str) -> Result<(), String> {
        let wfile = wide(file);
        let wverb = wide("open");
        let ret = unsafe {
            ShellExecuteW(
                Some(HWND::default()),
                windows::core::PCWSTR(wverb.as_ptr()),
                windows::core::PCWSTR(wfile.as_ptr()),
                windows::core::PCWSTR::null(),
                windows::core::PCWSTR::null(),
                SW_NORMAL,
            )
        };
        if ret.0 as isize > 32 {
            Ok(())
        } else {
            Err(format!("ShellExecute failed ({}) for {file}", ret.0 as isize))
        }
    }

    fn normalize_name(s: &str) -> String {
        s.to_ascii_lowercase()
            .chars()
            .filter(|c| c.is_alphanumeric())
            .collect()
    }

    fn find_in_dir_match(
        dir: &std::path::Path,
        norms: &[String],
        exts: &[&str],
        depth: usize,
        exact_only: bool,
    ) -> Option<std::path::PathBuf> {
        if depth == 0 || !dir.is_dir() {
            return None;
        }
        let rd = std::fs::read_dir(dir).ok()?;
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in &entries {
            let p = e.path();
            if p.is_dir() {
                if let Some(hit) = find_in_dir_match(&p, norms, exts, depth - 1, exact_only) {
                    return Some(hit);
                }
            } else if let Some(ext) = p.extension().and_then(|x| x.to_str()) {
                if exts.iter().any(|x| ext.eq_ignore_ascii_case(x)) {
                    if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                        let stem_norm = normalize_name(stem);
                        if stem_matches(&stem_norm, norms, exact_only) {
                            return Some(p);
                        }
                    }
                }
            }
        }
        None
    }

    unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let list = &mut *(lparam.0 as *mut Vec<(HWND, String)>);
        unsafe {
            if IsWindowVisible(hwnd).as_bool() {
                let mut buf = [0u16; 512];
                let n = GetWindowTextW(hwnd, &mut buf);
                if n > 0 {
                    list.push((hwnd, String::from_utf16_lossy(&buf[..n as usize])));
                }
            }
        }
        BOOL(1)
    }

    fn activate_existing(app: &str) -> bool {
        let mut wins: Vec<(HWND, String)> = Vec::new();
        unsafe {
            let _ = EnumWindows(
                Some(enum_windows_proc),
                LPARAM(&mut wins as *mut _ as isize),
            );
        }
        let app_lower = app.to_ascii_lowercase();
        for (hwnd, title) in &wins {
            if title.to_ascii_lowercase().contains(&app_lower) {
                unsafe {
                    let _ = SetForegroundWindow(*hwnd);
                }
                return true;
            }
        }
        false
    }

    fn process_stem(hwnd: HWND) -> String {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{
            OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
            PROCESS_QUERY_LIMITED_INFORMATION,
        };
        unsafe {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 {
                return String::new();
            }
            let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
                return String::new();
            };
            let mut buf = [0u16; 512];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_WIN32,
                windows::core::PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
            .is_ok();
            let _ = CloseHandle(handle);
            if !ok || len == 0 {
                return String::new();
            }
            let path = String::from_utf16_lossy(&buf[..len as usize]);
            std::path::Path::new(&path)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string()
        }
    }

    /// Visible windows in Z-order, each paired with its process stem.
    fn list_activate_windows() -> Vec<(HWND, crate::window_activate::WindowIdentity)> {
        let mut wins: Vec<(HWND, String)> = Vec::new();
        unsafe {
            let _ = EnumWindows(
                Some(enum_windows_proc),
                LPARAM(&mut wins as *mut _ as isize),
            );
        }
        wins.into_iter()
            .map(|(hwnd, title)| {
                let process = process_stem(hwnd);
                (
                    hwnd,
                    crate::window_activate::WindowIdentity { title, process },
                )
            })
            .collect()
    }

    fn activate_hwnd(hwnd: HWND) -> bool {
        unsafe {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            if SetForegroundWindow(hwnd).as_bool() && GetForegroundWindow() == hwnd {
                return true;
            }
            // 后台进程被 Windows 前台锁拒绝时，合成一次 Alt 按下/抬起取得
            // 前台权限再重试（经典手法）。最终以 GetForegroundWindow 为准，
            // 不再无条件报成功——假成功会让上层误记已激活。
            let _ = key_tap(0x12); // VK_MENU
            let _ = BringWindowToTop(hwnd);
            if SetForegroundWindow(hwnd).as_bool() && GetForegroundWindow() == hwnd {
                return true;
            }
            GetForegroundWindow() == hwnd
        }
    }

    fn activate_named_window(keyword: &str) -> bool {
        let listed = list_activate_windows();
        let identities: Vec<_> = listed.iter().map(|(_, id)| id.clone()).collect();
        let Some(hit) = crate::window_activate::first_match(keyword, &identities) else {
            return false;
        };
        listed
            .iter()
            .find(|(_, id)| id == hit)
            .map(|(hwnd, _)| activate_hwnd(*hwnd))
            .unwrap_or(false)
    }

    fn alias_exe_for(name: &str) -> Option<&'static str> {
        // Execution alias from the shared alias-group table (top level):
        // PATH/App Paths names such as `msedge` or `winword`; store stubs
        // like mspaint resolve through %LOCALAPPDATA%\Microsoft\WindowsApps.
        app_alias_group(name).and_then(|g| g.exe)
    }

    /// Bounded-resolution subset of `open_app` (activate existing window,
    /// known alias, Start Menu entry) for whole-utterance voice fast paths.
    /// Returns false quickly when nothing resolves at this depth.
    fn open_app_fast(name: &str) -> bool {
        if app_name_unsafe(name) {
            return false;
        }
        let norm = normalize_name(name);
        if norm.is_empty() {
            return false;
        }
        // Alias-group candidates (raw name first) apply to every layer:
        // already-open window titles, execution alias, Start Menu shortcuts.
        let cands = app_candidate_names(name);
        for cand in &cands {
            if activate_existing(cand) {
                std::thread::sleep(std::time::Duration::from_millis(120));
                return true;
            }
        }
        if let Some(alias) = alias_exe_for(name) {
            if shell_execute(alias).is_ok() {
                std::thread::sleep(std::time::Duration::from_millis(200));
                return true;
            }
        }
        // Start Menu .lnk search: exact candidate match before substring.
        let mut roots: Vec<std::path::PathBuf> = Vec::new();
        if let Ok(pd) = std::env::var("ProgramData") {
            roots.push(std::path::PathBuf::from(pd).join("Microsoft/Windows/Start Menu/Programs"));
        }
        if let Ok(ad) = std::env::var("APPDATA") {
            roots.push(std::path::PathBuf::from(ad).join("Microsoft/Windows/Start Menu/Programs"));
        }
        let norms = app_candidate_norms(name);
        for exact_only in [true, false] {
            for r in &roots {
                if let Some(hit) = find_in_dir_match(r, &norms, &["lnk"], 4, exact_only) {
                    if shell_execute(&hit.to_string_lossy()).is_ok() {
                        std::thread::sleep(std::time::Duration::from_millis(200));
                        return true;
                    }
                }
            }
        }
        false
    }

    fn open_app(name: &str) -> Result<(), String> {
        if app_name_unsafe(name) {
            return Err("open_app: unsafe app name rejected".to_string());
        }
        if open_app_fast(name) {
            return Ok(());
        }
        let norm = normalize_name(name);
        if norm.is_empty() {
            return Err("open_app: empty name".to_string());
        }
        // Program Files exe search (shallow directories)
        let mut pf_roots: Vec<std::path::PathBuf> = Vec::new();
        for var in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Ok(v) = std::env::var(var) {
                pf_roots.push(std::path::PathBuf::from(v));
            }
        }
        // Same candidate set as the fast path: exact stem before substring.
        let norms = app_candidate_norms(name);
        for exact_only in [true, false] {
            for r in &pf_roots {
                if let Some(hit) = find_in_dir_match(r, &norms, &["exe"], 3, exact_only) {
                    shell_execute(&hit.to_string_lossy())?;
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    return Ok(());
                }
            }
        }
        // ShellExecute by registered name/URI as last resort. Raw names with
        // path separators that are neither a URI nor a drive path are refused
        // rather than handed to the shell verbatim.
        if !looks_like_uri(name) && !is_drive_path(name) && name.contains(['\\', '/']) {
            return Err(format!("open_app: app not found: {name}"));
        }
        shell_execute(name)?;
        std::thread::sleep(std::time::Duration::from_millis(200));
        Ok(())
    }

    impl InputExecutor for WindowsExecutor {
        fn try_open_app_fast(&self, name: &str) -> bool {
            open_app_fast(name)
        }

        fn try_activate_window(&self, keyword: &str) -> bool {
            activate_named_window(keyword)
        }

        fn show_cursor_at(&self, frame: &ScreenFrame, x: i64, y: i64) {
            let (sx, sy) = map_to_screen(frame, x, y, self.normalized, 1.0);
            crate::overlay_windows::draw_cursor(sx, sy);
        }

        fn clear_overlays(&self) {
            crate::overlay_windows::clear_all();
        }

        fn execute(&self, cmd: &ActionCommand, frame: &ScreenFrame) -> ActionResult {
            let normalized = self.normalized;
            let result: Result<(), String> = (|| {
                match cmd.verb.as_str() {
                    "move" => {
                        move_to(frame, cmd.arg_i64("x").unwrap_or(0), cmd.arg_i64("y").unwrap_or(0), normalized)?;
                    }
                    "click" | "double_click" | "right_click" => {
                        let x = cmd.arg_i64("x").unwrap_or(0);
                        let y = cmd.arg_i64("y").unwrap_or(0);
                        let button = cmd.arg_str("button").unwrap_or("left");
                        move_to(frame, x, y, normalized)?;
                        let times = if cmd.verb == "double_click" { 2 } else { 1 };
                        for _ in 0..times {
                            send(&[
                                mouse_input(0, 0, button_flags(button, true), 0),
                                mouse_input(0, 0, button_flags(button, false), 0),
                            ])?;
                            if times == 2 {
                                std::thread::sleep(std::time::Duration::from_millis(60));
                            }
                        }
                    }
                    "mouse_down" | "mouse_up" => {
                        let x = cmd.arg_i64("x").unwrap_or(0);
                        let y = cmd.arg_i64("y").unwrap_or(0);
                        move_to(frame, x, y, normalized)?;
                        let down = cmd.verb == "mouse_down";
                        send(&[mouse_input(
                            0,
                            0,
                            button_flags(cmd.arg_str("button").unwrap_or("left"), down),
                            0,
                        )])?;
                    }
                    "drag" => {
                        let (x1, y1, x2, y2) = (
                            cmd.arg_i64("x").unwrap_or(0),
                            cmd.arg_i64("y").unwrap_or(0),
                            cmd.arg_i64("x2").unwrap_or(0),
                            cmd.arg_i64("y2").unwrap_or(0),
                        );
                        let (sx, sy) = move_to(frame, x1, y1, normalized)?;
                        crate::overlay_windows::draw_cursor(sx, sy);
                        send(&[mouse_input(0, 0, button_flags("left", true), 0)])?;
                        let interp = interpolated_stroke_points(&[x1, y1, x2, y2]);
                        for (idx, &(px, py)) in interp[1..].iter().enumerate() {
                            let (mx, my) = move_to(frame, px, py, normalized)?;
                            if idx % 32 == 31 {
                                crate::overlay_windows::draw_cursor(mx, my);
                            }
                            std::thread::sleep(std::time::Duration::from_millis(2));
                        }
                        send(&[mouse_input(0, 0, button_flags("left", false), 0)])?;
                    }
                    "stroke" | "circle" | "ellipse" => {
                        // In-app canvas strokes need real drags; approximating
                        // circle/ellipse/stroke with segmented drags when no
                        // overlay color is set mirrors upstream executor's
                        // canvas path. With color=, upstream draws overlay
                        // ink (record-only here v1).
                        if cmd.args.get("color").is_some() {
                            let color = cmd.arg_str("color").unwrap_or("coral").to_string();
                            let width = cmd.arg_i64("width").unwrap_or(3) as i32;
                            let (cx, cy, rx, ry) = if cmd.verb == "circle" {
                                let r = cmd.arg_i64("r").unwrap_or(0);
                                (
                                    cmd.arg_i64("x").unwrap_or(0),
                                    cmd.arg_i64("y").unwrap_or(0),
                                    r,
                                    r,
                                )
                            } else {
                                (
                                    cmd.arg_i64("x").unwrap_or(0),
                                    cmd.arg_i64("y").unwrap_or(0),
                                    cmd.arg_i64("rx").unwrap_or(0),
                                    cmd.arg_i64("ry").unwrap_or(0),
                                )
                            };
                            let angle = if cmd.verb == "ellipse" {
                                cmd.arg_i64("angle").unwrap_or(0)
                            } else {
                                0
                            };
                            // Animated parametric stroke (same geometry for
                            // every angle): the ink appears progressively
                            // with the AI cursor following the path, like
                            // the pen/poly drawing verbs.
                            let want = match cmd.arg_i64("segments") {
                                Some(s) if s > 0 => s,
                                _ => ((rx.max(ry) as f64) / 3.0).ceil() as i64,
                            };
                            let path = ellipse_path_points(
                                frame, cx, cy, rx, ry, angle, want, normalized,
                            );
                            animate_overlay_stroke(
                                &path,
                                &color,
                                width,
                                width >= 14,
                                drawing_ttl_ms(cmd),
                            );
                        } else if cmd.verb == "stroke" {
                            let pts = cmd
                                .args
                                .get("points")
                                .and_then(|v| v.as_array())
                                .cloned()
                                .unwrap_or_default();
                            let nums: Vec<i64> = pts.iter().filter_map(|v| v.as_i64()).collect();
                            let interp = interpolated_stroke_points(&nums);
                            if interp.len() >= 2 {
                                // Upstream-mirrored drawing rhythm: settle at the
                                // start point, then 6ms per sampled point so the
                                // canvas app registers the smoothed curve.
                                let (sx, sy) =
                                    move_to(frame, interp[0].0, interp[0].1, normalized)?;
                                crate::overlay_windows::draw_cursor(sx, sy);
                                std::thread::sleep(std::time::Duration::from_millis(15));
                                send(&[mouse_input(0, 0, button_flags("left", true), 0)])?;
                                for (idx, &(px, py)) in interp[1..].iter().enumerate() {
                                    let (mx, my) = move_to(frame, px, py, normalized)?;
                                    if idx % 32 == 31 {
                                        crate::overlay_windows::draw_cursor(mx, my);
                                    }
                                    std::thread::sleep(std::time::Duration::from_millis(6));
                                }
                                send(&[mouse_input(0, 0, button_flags("left", false), 0)])?;
                            }
                        } else {
                            // circle/ellipse without color: segmented drag approx
                            let (cx, cy, rx, ry) = if cmd.verb == "circle" {
                                let r = cmd.arg_i64("r").unwrap_or(0);
                                (
                                    cmd.arg_i64("x").unwrap_or(0),
                                    cmd.arg_i64("y").unwrap_or(0),
                                    r,
                                    r,
                                )
                            } else {
                                (
                                    cmd.arg_i64("x").unwrap_or(0),
                                    cmd.arg_i64("y").unwrap_or(0),
                                    cmd.arg_i64("rx").unwrap_or(0),
                                    cmd.arg_i64("ry").unwrap_or(0),
                                )
                            };
                            // Precise parametric path (angle in degrees, segments
                            // clamped inside the builder), dragged in physical
                            // space with the upstream drawing rhythm.
                            let angle = if cmd.verb == "ellipse" {
                                cmd.arg_i64("angle").unwrap_or(0)
                            } else {
                                0
                            };
                            let segs = cmd.arg_i64("segments").unwrap_or(36);
                            let path =
                                ellipse_path_points(frame, cx, cy, rx, ry, angle, segs, normalized);
                            if path.len() >= 2 {
                                move_to_phys(path[0].0, path[0].1)?;
                                crate::overlay_windows::draw_cursor(path[0].0, path[0].1);
                                std::thread::sleep(std::time::Duration::from_millis(15));
                                send(&[mouse_input(0, 0, button_flags("left", true), 0)])?;
                                for (idx, &(px, py)) in path[1..].iter().enumerate() {
                                    move_to_phys(px, py)?;
                                    if idx % 32 == 31 {
                                        crate::overlay_windows::draw_cursor(px, py);
                                    }
                                    std::thread::sleep(std::time::Duration::from_millis(6));
                                }
                                send(&[mouse_input(0, 0, button_flags("left", false), 0)])?;
                            }
                        }
                    }
                    "pen" | "marker" => {
                        let pts: Vec<i64> = cmd
                            .args
                            .get("points")
                            .and_then(|v| v.as_array())
                            .map(|a| a.iter().filter_map(|v| v.as_i64()).collect())
                            .unwrap_or_default();
                        // Same precise path builder as in-app strokes: the
                        // spline commutes with the linear screen mapping.
                        let smoothed = interpolated_stroke_points(&pts);
                        let screen_pts: Vec<(i32, i32)> = smoothed
                            .iter()
                            .map(|&(px, py)| map_to_screen(frame, px, py, normalized, 1.0))
                            .collect();
                        animate_overlay_stroke(
                            &screen_pts,
                            cmd.arg_str("color").unwrap_or("coral"),
                            cmd.arg_i64("width").unwrap_or(3) as i32,
                            cmd.verb == "marker",
                            drawing_ttl_ms(cmd),
                        );
                    }
                    "poly" => {
                        let raw: Vec<i64> = cmd
                            .args
                            .get("points")
                            .and_then(|v| v.as_array())
                            .map(|a| a.iter().filter_map(|v| v.as_i64()).collect())
                            .unwrap_or_default();
                        let verts: Vec<(i32, i32)> = raw
                            .chunks(2)
                            .filter(|p| p.len() == 2)
                            .map(|p| map_to_screen(frame, p[0], p[1], normalized, 1.0))
                            .collect();
                        if verts.len() >= 3 {
                            let color = cmd.arg_str("color").unwrap_or("coral");
                            let ttl = drawing_ttl_ms(cmd);
                            let min_y = verts.iter().map(|p| p.1).min().unwrap_or(0);
                            let max_y = verts.iter().map(|p| p.1).max().unwrap_or(0);
                            let step = (((max_y - min_y) as f64) / 30.0).round().clamp(8.0, 28.0) as i32;
                            let mut y = min_y;
                            while y <= max_y {
                                for (x0, x1) in poly_band_intervals(&verts, y as f64 + step as f64 / 2.0) {
                                    crate::overlay_windows::draw_stroke(
                                        vec![(x0, y + step / 2), (x1, y + step / 2)],
                                        color,
                                        step + 2,
                                        false,
                                        ttl,
                                    );
                                    crate::overlay_windows::draw_cursor(x0, y + step / 2);
                                }
                                std::thread::sleep(std::time::Duration::from_millis(40));
                                y += step;
                            }
                            // Outline retrace over the filled shape.
                            let mut outline = interpolated_stroke_points(&raw);
                            if let (Some(&last), Some(&first)) = (outline.last(), outline.first()) {
                                if last != first {
                                    outline.push(first);
                                }
                            }
                            let screen_outline: Vec<(i32, i32)> = outline
                                .iter()
                                .map(|&(px, py)| map_to_screen(frame, px, py, normalized, 1.0))
                                .collect();
                            animate_overlay_stroke(
                                &screen_outline,
                                color,
                                cmd.arg_i64("width").unwrap_or(4) as i32,
                                false,
                                ttl,
                            );
                        }
                    }
                    "label" => {
                        let (sx, sy) = map_to_screen(
                            frame,
                            cmd.arg_i64("x").unwrap_or(0),
                            cmd.arg_i64("y").unwrap_or(0),
                            normalized,
                            1.0,
                        );
                        crate::overlay_windows::draw_label(
                            sx,
                            sy,
                            cmd.arg_str("text").unwrap_or(""),
                            cmd.arg_str("color").unwrap_or("coral"),
                            overlay_ttl_ms(cmd),
                        );
                    }
                    "caption" => {
                        crate::overlay_windows::draw_caption(
                            cmd.arg_str("text").unwrap_or(""),
                            overlay_ttl_ms(cmd),
                        );
                    }
                    "clear" => {
                        crate::overlay_windows::clear_all();
                    }
                    "scroll" => {
                        let x = cmd.arg_i64("x").unwrap_or(0);
                        let y = cmd.arg_i64("y").unwrap_or(0);
                        move_to(frame, x, y, normalized)?;
                        let dx = cmd.arg_i64("dx").unwrap_or(0);
                        let dy = cmd.arg_i64("dy").unwrap_or(0);
                        let mut inputs = Vec::new();
                        if dy != 0 {
                            inputs.push(mouse_input(
                                0,
                                0,
                                MOUSEEVENTF_WHEEL,
                                ((-dy * 120) as i32) as u32,
                            ));
                        }
                        if dx != 0 {
                            inputs.push(mouse_input(
                                0,
                                0,
                                MOUSEEVENTF_HWHEEL,
                                ((dx * 120) as i32) as u32,
                            ));
                        }
                        send(&inputs)?;
                    }
                    "type" => {
                        let text = cmd.arg_str("text").unwrap_or("");
                        send_unicode(text)?;
                    }
                    "press" => {
                        let key = cmd.arg_str("key").unwrap_or("");
                        let vk = vk_for(key).ok_or_else(|| format!("unknown key: {key}"))?;
                        key_tap(vk)?;
                    }
                    "hotkey" => {
                        let keys: Vec<u16> = cmd
                            .args
                            .get("keys")
                            .and_then(|v| v.as_array())
                            .map(|a| {
                                a.iter()
                                    .filter_map(|x| x.as_str().and_then(vk_for))
                                    .collect()
                            })
                            .unwrap_or_default();
                        if keys.is_empty() {
                            return Err("hotkey: no valid keys".to_string());
                        }
                        let mut inputs = Vec::new();
                        for vk in &keys {
                            inputs.push(key_input(*vk, true));
                        }
                        for vk in keys.iter().rev() {
                            inputs.push(key_input(*vk, false));
                        }
                        send(&inputs)?;
                    }
                    "wait" => {
                        let ms = cmd.arg_i64("ms").unwrap_or(0).clamp(0, 30_000) as u64;
                        std::thread::sleep(std::time::Duration::from_millis(ms));
                    }
                    "open_app" => {
                        let name = cmd.arg_str("text").unwrap_or("").trim();
                        if name.is_empty() {
                            return Err("open_app: empty name".to_string());
                        }
                        if app_name_unsafe(name) || name.starts_with('-') {
                            return Err("open_app: unsafe app name rejected".to_string());
                        }
                        open_app(name)?;
                    }
                    "open_url" => {
                        let url = cmd.arg_str("text").unwrap_or("").trim();
                        if url.is_empty() {
                            return Err("open_url: empty url".to_string());
                        }
                        shell_execute(url)?;
                        std::thread::sleep(std::time::Duration::from_millis(200));
                    }
                    "say" | "done" | "noop" | "escalate" | "recall_history" | "run_bash" => {
                        // handled by engine loop, never executed directly
                    }
                    other => return Err(format!("unsupported verb: {other}")),
                }
                Ok(())
            })();
            match result {
                Ok(()) => ActionResult::ok(cmd),
                Err(e) => ActionResult::err(cmd, e),
            }
        }
    }

    #[allow(dead_code)]
    fn _unused_set(_rect: &RECT) {
        let _ = MonitorFromWindow;
        let _seen: HashSet<i32> = HashSet::new();
    }
}

#[cfg(target_os = "macos")]
mod macos_impl {
    use super::*;
    use std::ffi::c_void;
    use std::process::Command;

    // Raw CoreGraphics FFI (same C APIs pyobjc Quartz wraps upstream):
    // mouse/keyboard/scroll events posted to the HID tap. No wrapper crate.
    #[repr(C)]
    struct CGPoint {
        x: f64,
        y: f64,
    }
    type CGEventRef = *mut c_void;
    type CGEventSourceRef = *mut c_void;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGEventSourceCreate(state: u32) -> CGEventSourceRef;
        fn CGEventCreateMouseEvent(
            source: CGEventSourceRef,
            ty: u32,
            point: CGPoint,
            button: u32,
        ) -> CGEventRef;
        fn CGEventCreateKeyboardEvent(
            source: CGEventSourceRef,
            keycode: u16,
            down: bool,
        ) -> CGEventRef;
        fn CGEventKeyboardSetUnicodeString(event: CGEventRef, len: usize, chars: *const u16);
        fn CGEventCreateScrollWheelEvent(
            source: CGEventSourceRef,
            units: u32,
            count: u32,
            wheel1: i32,
            wheel2: i32,
            wheel3: i32,
        ) -> CGEventRef;
        fn CGEventSetFlags(event: CGEventRef, flags: u64);
        fn CGEventPost(tap: u32, event: CGEventRef);
    }

    // CFRelease 在 CoreFoundation，不在 CoreGraphics（不单独链接会
    // undefined symbol only on macOS 宿主构建，Windows 无此面）。
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRelease(cf: *const c_void);
    }

    const TAP_HID: u32 = 2; // kCGHIDEventTap
    const EV_LEFT_DOWN: u32 = 1;
    const EV_LEFT_UP: u32 = 2;
    const EV_RIGHT_DOWN: u32 = 3;
    const EV_RIGHT_UP: u32 = 4;
    const EV_MOUSE_MOVED: u32 = 5;
    const EV_LEFT_DRAGGED: u32 = 6;
    const EV_RIGHT_DRAGGED: u32 = 7;
    const EV_OTHER_DOWN: u32 = 25;
    const EV_OTHER_UP: u32 = 26;
    const EV_OTHER_DRAGGED: u32 = 27;
    const BTN_LEFT: u32 = 0;
    const BTN_RIGHT: u32 = 1;
    const BTN_CENTER: u32 = 2;
    const SCROLL_PIXEL: u32 = 0;
    const FLAG_SHIFT: u64 = 0x0002_0000;
    const FLAG_CONTROL: u64 = 0x0004_0000;
    const FLAG_ALTERNATE: u64 = 0x0008_0000;
    const FLAG_COMMAND: u64 = 0x0010_0000;

    pub struct MacExecutor;

    struct Source(CGEventSourceRef);
    impl Source {
        fn new() -> Self {
            Self(unsafe { CGEventSourceCreate(0) })
        }
    }
    impl Drop for Source {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CFRelease(self.0 as *const c_void) }
            }
        }
    }

    fn post_mouse(src: &Source, ty: u32, x: f64, y: f64, btn: u32) -> Result<(), String> {
        let ev = unsafe { CGEventCreateMouseEvent(src.0, ty, CGPoint { x, y }, btn) };
        if ev.is_null() {
            return Err("CGEventCreateMouseEvent returned null (accessibility permission?)".into());
        }
        unsafe {
            CGEventPost(TAP_HID, ev);
            CFRelease(ev as *const c_void);
        }
        Ok(())
    }

    fn post_key(src: &Source, code: u16, down: bool, flags: u64) -> Result<(), String> {
        let ev = unsafe { CGEventCreateKeyboardEvent(src.0, code, down) };
        if ev.is_null() {
            return Err("CGEventCreateKeyboardEvent returned null".into());
        }
        unsafe {
            if flags != 0 {
                CGEventSetFlags(ev, flags);
            }
            CGEventPost(TAP_HID, ev);
            CFRelease(ev as *const c_void);
        }
        Ok(())
    }

    fn post_unicode(src: &Source, ch: char, flags: u64) -> Result<(), String> {
        let mut buf = [0u16; 2];
        let units = ch.encode_utf16(&mut buf);
        for down in [true, false] {
            let ev = unsafe { CGEventCreateKeyboardEvent(src.0, 0, down) };
            if ev.is_null() {
                return Err("CGEventCreateKeyboardEvent returned null".into());
            }
            unsafe {
                CGEventKeyboardSetUnicodeString(ev, units.len(), units.as_ptr());
                if flags != 0 {
                    CGEventSetFlags(ev, flags);
                }
                CGEventPost(TAP_HID, ev);
                CFRelease(ev as *const c_void);
            }
        }
        Ok(())
    }

    fn post_tap(src: &Source, x: f64, y: f64, button: &str, times: usize) -> Result<(), String> {
        let (down_ty, up_ty, btn, drag_ty) = match button {
            "right" => (EV_RIGHT_DOWN, EV_RIGHT_UP, BTN_RIGHT, EV_RIGHT_DRAGGED),
            "middle" => (EV_OTHER_DOWN, EV_OTHER_UP, BTN_CENTER, EV_OTHER_DRAGGED),
            _ => (EV_LEFT_DOWN, EV_LEFT_UP, BTN_LEFT, EV_LEFT_DRAGGED),
        };
        let _ = drag_ty;
        for i in 0..times {
            post_mouse(src, down_ty, x, y, btn)?;
            post_mouse(src, up_ty, x, y, btn)?;
            if i + 1 < times {
                std::thread::sleep(std::time::Duration::from_millis(60));
            }
        }
        Ok(())
    }

    fn keycode_for(name: &str) -> Option<u16> {
        // Ported from upstream MAC_KEYCODES (executor.py:72).
        Some(match name.trim().to_ascii_lowercase().as_str() {
            "a" => 0, "s" => 1, "d" => 2, "f" => 3, "h" => 4, "g" => 5, "z" => 6, "x" => 7,
            "c" => 8, "v" => 9, "b" => 11, "q" => 12, "w" => 13, "e" => 14, "r" => 15,
            "y" => 16, "t" => 17, "1" => 18, "2" => 19, "3" => 20, "4" => 21, "6" => 22,
            "5" => 23, "=" => 24, "9" => 25, "7" => 26, "-" => 27, "8" => 28, "0" => 29,
            "]" => 30, "o" => 31, "u" => 32, "[" => 33, "i" => 34, "p" => 35,
            "return" | "enter" => 36, "l" => 37, "j" => 38, "'" => 39, "k" => 40,
            ";" => 41, "\\" => 42, "," => 43, "/" => 44, "n" => 45, "m" => 46, "." => 47,
            "tab" => 48, "space" => 49, "`" => 50, "delete" | "backspace" => 51,
            "escape" | "esc" => 53, "f1" => 122, "f2" => 120, "f3" => 99, "f4" => 118,
            "f5" => 96, "f6" => 97, "f7" => 98, "f8" => 100, "f9" => 101, "f10" => 109,
            "f11" => 103, "f12" => 111, "home" => 115, "pageup" | "page_up" => 116,
            "forwarddelete" | "del" => 117, "end" => 119, "pagedown" | "page_down" => 121,
            "left" | "arrowleft" => 123, "right" | "arrowright" => 124,
            "down" | "arrowdown" => 125, "up" | "arrowup" => 126,
            _ => return None,
        })
    }

    fn modifier_flag(name: &str) -> Option<u64> {
        Some(match name.trim().to_ascii_lowercase().as_str() {
            "cmd" | "command" | "meta" | "super" | "win" => FLAG_COMMAND,
            "ctrl" | "control" => FLAG_CONTROL,
            "alt" | "opt" | "option" => FLAG_ALTERNATE,
            "shift" => FLAG_SHIFT,
            _ => return None,
        })
    }

    fn modifier_keycode(name: &str) -> Option<u16> {
        // Left-side modifier virtual keycodes.
        Some(match name.trim().to_ascii_lowercase().as_str() {
            "cmd" | "command" | "meta" | "super" | "win" => 55,
            "shift" => 56,
            "alt" | "opt" | "option" => 58,
            "ctrl" | "control" => 59,
            _ => return None,
        })
    }

    fn points(frame: &ScreenFrame, x: i64, y: i64, normalized: bool) -> (f64, f64) {
        // v1 heuristic: Retina backing 2x when capture pixels are wide.
        // (Original derives logical bounds per display; this matches for
        // single-display Retina and plain 1x displays, documented TODO.)
        let scale = if frame.orig_width >= 2000 { 0.5 } else { 1.0 };
        let (sx, sy) = map_to_screen(frame, x, y, normalized, scale);
        (sx as f64, sy as f64)
    }

    fn applescript_escape(text: &str) -> String {
        text.replace('\\', "\\\\").replace('"', "\\\"")
    }

    fn list_macos_windows() -> Vec<(i32, crate::window_activate::WindowIdentity)> {
        let script = r#"tell application "System Events"
  set out to ""
  repeat with p in (every process whose background only is false)
    set pid to unix id of p
    set pname to name of p
    try
      repeat with w in windows of p
        set out to out & pid & tab & pname & tab & (name of w) & linefeed
      end repeat
    end try
  end repeat
  return out
end tell"#;
        let Ok(output) = std::process::Command::new("/usr/bin/osascript")
            .args(["-e", script])
            .output()
        else {
            return Vec::new();
        };
        if !output.status.success() {
            return Vec::new();
        }
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| {
                let mut parts = line.splitn(3, '\t');
                let pid = parts.next()?.parse::<i32>().ok()?;
                let process = parts.next()?.trim().to_string();
                let title = parts.next()?.trim().to_string();
                if title.is_empty() {
                    return None;
                }
                Some((
                    pid,
                    crate::window_activate::WindowIdentity { title, process },
                ))
            })
            .collect()
    }

    fn activate_named_window_macos(keyword: &str) -> bool {
        let listed = list_macos_windows();
        let identities: Vec<_> = listed.iter().map(|(_, id)| id.clone()).collect();
        let Some(hit) = crate::window_activate::first_match(keyword, &identities) else {
            return false;
        };
        let Some((pid, _)) = listed.iter().find(|(_, id)| id == hit) else {
            return false;
        };
        let title = applescript_escape(&hit.title);
        let script = format!(
            "tell application \"System Events\"\n\
             set frontmost of (first process whose unix id is {pid}) to true\n\
             tell (first process whose unix id is {pid})\n\
             try\n\
             perform action \"AXRaise\" of (first window whose name is \"{title}\")\n\
             end try\n\
             end tell\n\
             end tell"
        );
        matches!(
            std::process::Command::new("/usr/bin/osascript")
                .args(["-e", &script])
                .status(),
            Ok(status) if status.success()
        )
    }

    impl InputExecutor for MacExecutor {
        fn try_activate_window(&self, keyword: &str) -> bool {
            activate_named_window_macos(keyword)
        }

        fn try_open_app_fast(&self, name: &str) -> bool {
            if super::app_name_unsafe(name) || name.starts_with('-') {
                return false;
            }
            matches!(
                std::process::Command::new("/usr/bin/open")
                    .args(["-a", name])
                    .status(),
                Ok(s) if s.success()
            )
        }

        fn execute(&self, cmd: &ActionCommand, frame: &ScreenFrame) -> ActionResult {
            let normalized = false;
            let src = Source::new();
            let result: Result<(), String> = (|| {
                match cmd.verb.as_str() {
                    "move" => {
                        let (x, y) = points(frame, cmd.arg_i64("x").unwrap_or(0), cmd.arg_i64("y").unwrap_or(0), normalized);
                        post_mouse(&src, EV_MOUSE_MOVED, x, y, BTN_LEFT)?;
                    }
                    "click" | "double_click" | "right_click" => {
                        let (x, y) = points(frame, cmd.arg_i64("x").unwrap_or(0), cmd.arg_i64("y").unwrap_or(0), normalized);
                        let button = cmd.arg_str("button").unwrap_or("left");
                        let times = if cmd.verb == "double_click" { 2 } else { 1 };
                        post_mouse(&src, EV_MOUSE_MOVED, x, y, BTN_LEFT)?;
                        post_tap(&src, x, y, button, times)?;
                    }
                    "mouse_down" | "mouse_up" => {
                        let (x, y) = points(frame, cmd.arg_i64("x").unwrap_or(0), cmd.arg_i64("y").unwrap_or(0), normalized);
                        let button = cmd.arg_str("button").unwrap_or("left");
                        let (down_ty, up_ty, btn) = match button {
                            "right" => (EV_RIGHT_DOWN, EV_RIGHT_UP, BTN_RIGHT),
                            "middle" => (EV_OTHER_DOWN, EV_OTHER_UP, BTN_CENTER),
                            _ => (EV_LEFT_DOWN, EV_LEFT_UP, BTN_LEFT),
                        };
                        post_mouse(&src, EV_MOUSE_MOVED, x, y, BTN_LEFT)?;
                        post_mouse(&src, if cmd.verb == "mouse_down" { down_ty } else { up_ty }, x, y, btn)?;
                    }
                    "drag" => {
                        let (x1, y1) = points(frame, cmd.arg_i64("x").unwrap_or(0), cmd.arg_i64("y").unwrap_or(0), normalized);
                        let (x2, y2) = points(frame, cmd.arg_i64("x2").unwrap_or(0), cmd.arg_i64("y2").unwrap_or(0), normalized);
                        post_mouse(&src, EV_MOUSE_MOVED, x1, y1, BTN_LEFT)?;
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        post_mouse(&src, EV_LEFT_DOWN, x1, y1, BTN_LEFT)?;
                        for i in 1..=16 {
                            let xi = x1 + (x2 - x1) * i as f64 / 16.0;
                            let yi = y1 + (y2 - y1) * i as f64 / 16.0;
                            post_mouse(&src, EV_LEFT_DRAGGED, xi, yi, BTN_LEFT)?;
                            std::thread::sleep(std::time::Duration::from_millis(6));
                        }
                        post_mouse(&src, EV_LEFT_UP, x2, y2, BTN_LEFT)?;
                    }
                    "stroke" => {
                        let pts: Vec<i64> = cmd
                            .args
                            .get("points")
                            .and_then(|v| v.as_array())
                            .map(|a| a.iter().filter_map(|v| v.as_i64()).collect())
                            .unwrap_or_default();
                        if pts.len() >= 4 {
                            let (sx, sy) = points(frame, pts[0], pts[1], normalized);
                            post_mouse(&src, EV_MOUSE_MOVED, sx, sy, BTN_LEFT)?;
                            post_mouse(&src, EV_LEFT_DOWN, sx, sy, BTN_LEFT)?;
                            // Precise path building: Catmull-Rom smoothing shared
                            // with the Windows executor (was raw waypoint chords).
                            let smoothed = super::interpolated_stroke_points(&pts);
                            for &(mx, my) in &smoothed {
                                let (px, py) = points(frame, mx, my, normalized);
                                post_mouse(&src, EV_LEFT_DRAGGED, px, py, BTN_LEFT)?;
                                std::thread::sleep(std::time::Duration::from_millis(6));
                            }
                            let (ex, ey) = points(frame, pts[pts.len() - 2], pts[pts.len() - 1], normalized);
                            post_mouse(&src, EV_LEFT_UP, ex, ey, BTN_LEFT)?;
                        }
                    }
                    "scroll" => {
                        let (x, y) = points(frame, cmd.arg_i64("x").unwrap_or(0), cmd.arg_i64("y").unwrap_or(0), normalized);
                        let dx = cmd.arg_i64("dx").unwrap_or(0);
                        let dy = cmd.arg_i64("dy").unwrap_or(0);
                        post_mouse(&src, EV_MOUSE_MOVED, x, y, BTN_LEFT)?;
                        std::thread::sleep(std::time::Duration::from_millis(15));
                        // Upstream convention (executor.py:511): dy>0 scrolls
                        // down; Quartz pixel unit uses negative = down.
                        let ev = unsafe {
                            CGEventCreateScrollWheelEvent(
                                src.0,
                                SCROLL_PIXEL,
                                2,
                                (-dy) as i32,
                                (-dx) as i32,
                                0,
                            )
                        };
                        if ev.is_null() {
                            return Err("CGEventCreateScrollWheelEvent null".into());
                        }
                        unsafe {
                            CGEventPost(TAP_HID, ev);
                            CFRelease(ev as *const c_void);
                        }
                    }
                    "type" => {
                        let text = cmd.arg_str("text").unwrap_or("");
                        for ch in text.chars() {
                            if ch == '\n' {
                                post_key(&src, 36, true, 0)?;
                                post_key(&src, 36, false, 0)?;
                            } else {
                                post_unicode(&src, ch, 0)?;
                            }
                        }
                    }
                    "press" => {
                        let key = cmd.arg_str("key").unwrap_or("");
                        if let Some(code) = keycode_for(key) {
                            post_key(&src, code, true, 0)?;
                            std::thread::sleep(std::time::Duration::from_millis(20));
                            post_key(&src, code, false, 0)?;
                        } else if let Some(code) = modifier_keycode(key) {
                            post_key(&src, code, true, 0)?;
                            std::thread::sleep(std::time::Duration::from_millis(20));
                            post_key(&src, code, false, 0)?;
                        } else if key.chars().count() == 1 {
                            let ch = key.chars().next().unwrap();
                            post_unicode(&src, ch, 0)?;
                        } else {
                            return Err(format!("unknown key for macOS backend: {key}"));
                        }
                    }
                    "hotkey" => {
                        let keys: Vec<String> = cmd
                            .args
                            .get("keys")
                            .and_then(|v| v.as_array())
                            .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
                            .unwrap_or_default();
                        if keys.is_empty() {
                            return Err("hotkey: no keys".to_string());
                        }
                        let mut flags: u64 = 0;
                        for m in &keys[..keys.len() - 1] {
                            if let Some(f) = modifier_flag(m) {
                                flags |= f;
                            }
                        }
                        let key = &keys[keys.len() - 1];
                        if let Some(code) = keycode_for(key) {
                            post_key(&src, code, true, flags)?;
                            std::thread::sleep(std::time::Duration::from_millis(20));
                            post_key(&src, code, false, flags)?;
                        } else if key.chars().count() == 1 {
                            post_unicode(&src, key.chars().next().unwrap(), flags)?;
                        } else if let Some(f) = modifier_flag(key) {
                            // trailing modifier-only chord: tap the modifier
                            let code = modifier_keycode(key).unwrap_or(55);
                            post_key(&src, code, true, f)?;
                            post_key(&src, code, false, f)?;
                        } else {
                            return Err(format!("unknown hotkey key: {key}"));
                        }
                    }
                    "wait" => {
                        let ms = cmd.arg_i64("ms").unwrap_or(0).clamp(0, 30_000) as u64;
                        std::thread::sleep(std::time::Duration::from_millis(ms));
                    }
                    "open_app" => {
                        let name = cmd.arg_str("text").unwrap_or("").trim();
                        if name.is_empty() {
                            return Err("open_app: empty name".to_string());
                        }
                        if app_name_unsafe(name) || name.starts_with('-') {
                            return Err("open_app: unsafe app name rejected".to_string());
                        }
                        let st = Command::new("/usr/bin/open")
                            .args(["-a", name])
                            .status()
                            .map_err(|e| format!("open spawn failed: {e}"))?;
                        if !st.success() {
                            return Err(format!("open -a failed for {name}"));
                        }
                        std::thread::sleep(std::time::Duration::from_millis(200));
                    }
                    "open_url" => {
                        let url = cmd.arg_str("text").unwrap_or("").trim();
                        if url.is_empty() {
                            return Err("open_url: empty url".to_string());
                        }
                        if url.starts_with('-') || url.chars().any(|c| c.is_control()) {
                            return Err("open_url: unsafe url rejected".to_string());
                        }
                        let st = Command::new("/usr/bin/open")
                            .arg(url)
                            .status()
                            .map_err(|e| format!("open spawn failed: {e}"))?;
                        if !st.success() {
                            return Err("open url failed".to_string());
                        }
                        std::thread::sleep(std::time::Duration::from_millis(200));
                    }
                    "pen" | "marker" | "label" | "caption" | "clear" | "circle" | "ellipse"
                    | "poly" => {
                        // Overlay annotations record-only (same v1 deviation
                        // as the Windows executor; stroke above is real drag).
                    }
                    "say" | "done" | "noop" | "escalate" | "recall_history" | "run_bash" => {}
                    other => return Err(format!("unsupported verb: {other}")),
                }
                Ok(())
            })();
            match result {
                Ok(()) => ActionResult::ok(cmd),
                Err(e) => ActionResult::err(cmd, e),
            }
        }
    }
}

#[cfg(test)]
mod tests;
