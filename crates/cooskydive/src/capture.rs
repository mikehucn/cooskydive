//! Screen capture abstraction. Windows: GDI BitBlt of the active
//! (foreground-window) display with per-monitor DPI awareness. macOS:
//! `screencapture` command (v1; ScreenCaptureKit upgrade path noted).
//! Multi-display: enumeration is refreshed per capture; the active display
//! is the one containing the foreground window (fallback primary).

use std::sync::Arc;

use crate::types::{DisplayInfo, ScreenFrame};

pub trait CaptureProvider: Send + Sync {
    fn displays(&self) -> Vec<DisplayInfo>;
    fn primary_index(&self) -> usize {
        self.displays()
            .iter()
            .position(|d| d.primary)
            .unwrap_or(0)
    }
    fn capture(&self, max_edge: u32, quality: u8, seq: u64) -> Result<ScreenFrame, String>;
    fn capture_display(
        &self,
        display_index: usize,
        max_edge: u32,
        quality: u8,
        seq: u64,
    ) -> Result<ScreenFrame, String> {
        let _ = display_index;
        self.capture(max_edge, quality, seq)
    }
}

pub fn platform_capture() -> Arc<dyn CaptureProvider> {
    #[cfg(windows)]
    {
        Arc::new(windows_impl::WindowsCapture)
    }
    #[cfg(target_os = "macos")]
    {
        Arc::new(macos_impl::MacCapture::new())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        Arc::new(UnsupportedCapture)
    }
}

pub struct UnsupportedCapture;

impl CaptureProvider for UnsupportedCapture {
    fn displays(&self) -> Vec<DisplayInfo> {
        Vec::new()
    }
    fn capture(&self, _e: u32, _q: u8, _s: u64) -> Result<ScreenFrame, String> {
        Err("cooskydive capture is supported on Windows/macOS only".to_string())
    }
}

pub(crate) fn ts_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("t={secs}")
}

/// Original Windows capture converts BGRA with a bulk buffer view, not per-pixel writes.
pub(crate) fn bgra_to_rgb(buf: &[u8], width: u32, height: u32) -> image::RgbImage {
    let pixels = width as usize * height as usize;
    let mut rgb = vec![0u8; pixels * 3];
    for i in 0..pixels {
        let src = i * 4;
        let dst = i * 3;
        rgb[dst] = buf[src + 2];
        rgb[dst + 1] = buf[src + 1];
        rgb[dst + 2] = buf[src];
    }
    image::RgbImage::from_raw(width, height, rgb).expect("bgra buffer length matches rgb image")
}

pub(crate) fn downscale_jpeg(
    rgb: &image::RgbImage,
    max_edge: u32,
    quality: u8,
) -> (u32, u32, Vec<u8>) {
    let (w, h) = (rgb.width(), rgb.height());
    let longest = w.max(h);
    // Same size rule as the original capture: scale the long edge, keep at least 2px.
    let resized = if max_edge > 0 && longest > max_edge {
        let scale = max_edge as f32 / longest as f32;
        let out_w = ((w as f32 * scale).round() as u32).max(2);
        let out_h = ((h as f32 * scale).round() as u32).max(2);
        image::imageops::resize(rgb, out_w, out_h, image::imageops::FilterType::Triangle)
    } else {
        rgb.clone()
    };
    let (rw, rh) = (resized.width(), resized.height());
    let mut buf = Vec::new();
    // Original capture clamps JPEG quality to 20..=95.
    let encoder =
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality.clamp(20, 95));
    use image::ImageEncoder;
    let _ = encoder.write_image(
        resized.as_raw(),
        rw,
        rh,
        image::ExtendedColorType::Rgb8,
    );
    (rw, rh, buf)
}

#[cfg(test)]
mod tests;

#[cfg(windows)]
mod windows_impl {
    use super::*;
    use std::sync::Once;

    use windows::Win32::Foundation::{HINSTANCE, LPARAM, POINT, RECT};
    use windows::core::BOOL;
    use windows::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateDCW, DeleteDC, DeleteObject,
        EnumDisplayMonitors, GetDeviceCaps, GetDIBits, GetMonitorInfoW, GetDC, HDC, HMONITOR,
        BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, HGDIOBJ, LOGPIXELSX, MONITORINFOEXW,
        MonitorFromWindow, MONITOR_DEFAULTTONEAREST, SRCCOPY, CAPTUREBLT,
    };
    use windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetSystemMetrics, SM_CXVIRTUALSCREEN,
        SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    };

    static DPI_ONCE: Once = Once::new();

    fn ensure_dpi() {
        DPI_ONCE.call_once(|| unsafe {
            let _ = SetProcessDpiAwarenessContext(
                windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            );
        });
    }

    pub struct WindowsCapture;

    unsafe extern "system" fn collect_monitors(
        hmon: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let v = &mut *(lparam.0 as *mut Vec<HMONITOR>);
        v.push(hmon);
        BOOL(1)
    }

    fn monitor_infos() -> Vec<(HMONITOR, DisplayInfo)> {
        ensure_dpi();
        let mut mons: Vec<HMONITOR> = Vec::new();
        unsafe {
            let _ = EnumDisplayMonitors(
                None,
                None,
                Some(collect_monitors),
                LPARAM(&mut mons as *mut _ as isize),
            );
        }
        let mut out = Vec::new();
        for (i, hmon) in mons.iter().enumerate() {
            unsafe {
                let mut info = MONITORINFOEXW::default();
                info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
                if GetMonitorInfoW(*hmon, &mut info.monitorInfo as *mut _).as_bool() {
                    let rc = info.monitorInfo.rcMonitor;
                    let w = (rc.right - rc.left).max(0) as u32;
                    let h = (rc.bottom - rc.top).max(0) as u32;
                    // Scale via device caps LOGPIXELSX on the monitor DC.
                    let mut scale = 1.0f64;
                    let name_wide: Vec<u16> = info.szDevice.iter().take_while(|&&c| c != 0).copied().collect();
                    if !name_wide.is_empty() {
                        let dc = CreateDCW(
                            windows::core::PCWSTR(name_wide.as_ptr()),
                            windows::core::PCWSTR::null(),
                            windows::core::PCWSTR::null(),
                            None,
                        );
                        if !dc.is_invalid() {
                            let dpi = GetDeviceCaps(Some(dc), LOGPIXELSX);
                            if dpi > 0 {
                                scale = dpi as f64 / 96.0;
                            }
                            let _ = DeleteDC(dc);
                        }
                    }
                    let name = String::from_utf16_lossy(&name_wide);
                    // Keep only the device tail name (\\.\DISPLAY1) readable.
                    let name = name.rsplit('\\').next().unwrap_or(&name).to_string();
                    let primary = info.monitorInfo.dwFlags & 1 != 0; // MONITORINFOF_PRIMARY
                    out.push((
                        *hmon,
                        DisplayInfo {
                            index: i,
                            name,
                            origin: (rc.left, rc.top),
                            width_px: w,
                            height_px: h,
                            scale,
                            primary,
                        },
                    ));
                }
            }
        }
        out
    }

    fn active_index(infos: &[(HMONITOR, DisplayInfo)]) -> usize {
        unsafe {
            let fg = GetForegroundWindow();
            if !fg.is_invalid() {
                let mon = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
                for (i, (h, _)) in infos.iter().enumerate() {
                    if *h == mon {
                        return i;
                    }
                }
            }
        }
        infos.iter().position(|(_, d)| d.primary).unwrap_or(0)
    }

    impl CaptureProvider for WindowsCapture {
        fn displays(&self) -> Vec<DisplayInfo> {
            monitor_infos().into_iter().map(|(_, d)| d).collect()
        }

        fn capture(&self, max_edge: u32, quality: u8, seq: u64) -> Result<ScreenFrame, String> {
            let infos = monitor_infos();
            if infos.is_empty() {
                return Err("no display found".to_string());
            }
            let idx = active_index(&infos);
            self.capture_display(idx, max_edge, quality, seq)
        }

        fn capture_display(
            &self,
            display_index: usize,
            max_edge: u32,
            quality: u8,
            seq: u64,
        ) -> Result<ScreenFrame, String> {
            ensure_dpi();
            let infos = monitor_infos();
            let (_, disp) = infos
                .get(display_index)
                .ok_or_else(|| format!("display {display_index} out of range"))?;
            let (ox, oy) = disp.origin;
            let (w, h) = (disp.width_px as i32, disp.height_px as i32);
            if w <= 0 || h <= 0 {
                return Err("invalid display size".to_string());
            }
            let jpeg_tuple = unsafe { capture_rect(ox, oy, w, h, max_edge, quality) }?;
            let (sw, sh, jpeg) = jpeg_tuple;
            Ok(ScreenFrame {
                seq,
                width: sw,
                height: sh,
                orig_width: w as u32,
                orig_height: h as u32,
                display_origin: (ox, oy),
                display_index,
                jpeg,
                ts_str: ts_now(),
            })
        }
    }

    unsafe fn capture_rect(
        ox: i32,
        oy: i32,
        w: i32,
        h: i32,
        max_edge: u32,
        quality: u8,
    ) -> Result<(u32, u32, Vec<u8>), String> {
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return Err("GetDC failed".to_string());
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        if mem_dc.is_invalid() {
            return Err("CreateCompatibleDC failed".to_string());
        }
        let cleanup = |mem_dc: HDC, bmp: HGDIOBJ, screen_dc: HDC| unsafe {
            if !bmp.is_invalid() {
                let _ = DeleteObject(bmp);
            }
            let _ = DeleteDC(mem_dc);
            let _ = windows::Win32::Graphics::Gdi::ReleaseDC(None, screen_dc);
        };
        let bmp = CreateCompatibleBitmap(screen_dc, w, h);
        if bmp.is_invalid() {
            cleanup(mem_dc, bmp.into(), screen_dc);
            return Err("CreateCompatibleBitmap failed".to_string());
        }
        let old = windows::Win32::Graphics::Gdi::SelectObject(mem_dc, bmp.into());
        let blit = BitBlt(
            mem_dc,
            0,
            0,
            w,
            h,
            Some(screen_dc),
            ox,
            oy,
            SRCCOPY | CAPTUREBLT,
        );
        if blit.is_err() {
            if !old.is_invalid() {
                let _ = windows::Win32::Graphics::Gdi::SelectObject(mem_dc, old);
            }
            cleanup(mem_dc, bmp.into(), screen_dc);
            return Err("BitBlt failed".to_string());
        }
        let mut bmi = BITMAPINFO::default();
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: 0, // BI_RGB
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        };
        let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];
        let lines = GetDIBits(
            mem_dc,
            bmp.into(),
            0,
            h as u32,
            Some(buf.as_mut_ptr() as *mut _),
            &mut bmi,
            DIB_RGB_COLORS,
        );
        if !old.is_invalid() {
            let _ = windows::Win32::Graphics::Gdi::SelectObject(mem_dc, old);
        }
        cleanup(mem_dc, bmp.into(), screen_dc);
        if lines == 0 {
            return Err("GetDIBits failed".to_string());
        }
        let rgb = bgra_to_rgb(&buf, w as u32, h as u32);
        Ok(downscale_jpeg(&rgb, max_edge, quality))
    }

    /// Virtual-desktop metrics (for executor mapping; shared helper).
    #[allow(dead_code)]
    pub fn virtual_bounds() -> (i32, i32, i32, i32) {
        ensure_dpi();
        unsafe {
            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
            if vw <= 0 || vh <= 0 {
                (0, 0, GetSystemMetrics(windows::Win32::UI::WindowsAndMessaging::SM_CXSCREEN), GetSystemMetrics(windows::Win32::UI::WindowsAndMessaging::SM_CYSCREEN))
            } else {
                (vx, vy, vw, vh)
            }
        }
    }

    #[allow(dead_code)]
    fn _unused(_p: POINT, _h: HINSTANCE) {}
}

#[cfg(target_os = "macos")]
mod macos_impl {
    use super::*;
    use std::sync::Mutex;

    pub struct MacCapture {
        cached_dims: Mutex<Option<(u32, u32)>>,
    }

    impl MacCapture {
        pub fn new() -> Self {
            Self {
                cached_dims: Mutex::new(None),
            }
        }

        // JPEG intermediate instead of PNG: screencapture writes it natively
        // and `image` decodes JPEG far cheaper than a full-frame PNG; the
        // frame is resized and re-encoded at tier quality right after, so a
        // near-lossless intermediate costs no visible quality.
        fn capture_still(&self, display_index: usize) -> Result<Vec<u8>, String> {
            let tmp = std::env::temp_dir().join(format!(
                "cooskydive-cap-{}-{}.jpg",
                std::process::id(),
                display_index
            ));
            let mut cmd = std::process::Command::new("screencapture");
            cmd.args(["-x", "-t", "jpg"]);
            if display_index > 0 {
                cmd.arg(format!("-D{}", display_index + 1));
            }
            cmd.arg(&tmp);
            let out = cmd
                .output()
                .map_err(|e| format!("screencapture spawn failed: {e}"))?;
            if !out.status.success() {
                return Err(format!(
                    "screencapture failed (screen recording permission?): {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            let bytes = std::fs::read(&tmp)
                .map_err(|e| format!("screencapture read failed: {e}"))?;
            let _ = std::fs::remove_file(&tmp);
            Ok(bytes)
        }
    }

    impl CaptureProvider for MacCapture {
        fn displays(&self) -> Vec<DisplayInfo> {
            // v1: single main display learned from first capture dims.
            let dims = self.cached_dims.lock().unwrap().unwrap_or((0, 0));
            vec![DisplayInfo {
                index: 0,
                name: "main".to_string(),
                origin: (0, 0),
                width_px: dims.0,
                height_px: dims.1,
                scale: 2.0,
                primary: true,
            }]
        }

        fn capture(&self, max_edge: u32, quality: u8, seq: u64) -> Result<ScreenFrame, String> {
            self.capture_display(0, max_edge, quality, seq)
        }

        fn capture_display(
            &self,
            display_index: usize,
            max_edge: u32,
            quality: u8,
            seq: u64,
        ) -> Result<ScreenFrame, String> {
            let still = self.capture_still(display_index)?;
            let img = image::load_from_memory(&still)
                .map_err(|e| format!("decode capture failed: {e}"))?;
            let (ow, oh) = (img.width(), img.height());
            {
                let mut c = self.cached_dims.lock().unwrap();
                if c.is_none() {
                    *c = Some((ow, oh));
                }
            }
            let rgb = img.to_rgb8();
            let (sw, sh, jpeg) = downscale_jpeg(&rgb, max_edge, quality);
            Ok(ScreenFrame {
                seq,
                width: sw,
                height: sh,
                orig_width: ow,
                orig_height: oh,
                display_origin: (0, 0),
                display_index,
                jpeg,
                ts_str: ts_now(),
            })
        }
    }
}
