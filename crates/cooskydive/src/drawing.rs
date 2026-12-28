//! Recorded overlay drawing ops and PNG export.
//!
//! The display layer (Windows overlay window) records every stroke it is
//! asked to draw; this module keeps those ops in process memory so the
//! finished on-screen drawing can be saved as a PNG file by either host
//! (desktop Tauri command or standalone HUD command). Rasterization is
//! pure Rust (brush stamps over an RGBA buffer, supersampled 2x) so the
//! export is identical on every platform. Labels/captions are display
//! only and intentionally not recorded: text rasterization into the
//! export is deferred.

use std::path::Path;
use std::sync::Mutex;

#[cfg(test)]
mod tests;

/// One recorded stroke: screen-space polyline, RGB color, brush width.
#[derive(Debug, Clone, PartialEq)]
pub struct StrokeOp {
    pub pts: Vec<(i32, i32)>,
    pub rgb: [u8; 3],
    pub width: i32,
}

static OPS: Mutex<Vec<StrokeOp>> = Mutex::new(Vec::new());
/// Ops recorded since the current task began (selection bbox source).
static TASK_OPS: Mutex<Vec<StrokeOp>> = Mutex::new(Vec::new());

/// Hard cap so a runaway model cannot grow the recorder without bound.
const MAX_OPS: usize = 20_000;
/// Export pixel budget guard (supersampling multiplies the raw bbox).
const MAX_EXPORT_PIXELS: usize = 80_000_000;

/// Record one stroke. `color_ref` is a Win32 COLORREF (0x00BBGGRR), the
/// overlay layer's native color form.
pub fn record_stroke(pts: &[(i32, i32)], color_ref: u32, width: i32) {
    if pts.len() < 2 || width < 1 {
        return;
    }
    let rgb = [
        (color_ref & 0xFF) as u8,
        ((color_ref >> 8) & 0xFF) as u8,
        ((color_ref >> 16) & 0xFF) as u8,
    ];
    let op = StrokeOp {
        pts: pts.to_vec(),
        rgb,
        width,
    };
    let mut g = OPS.lock().unwrap();
    if g.len() >= MAX_OPS {
        return;
    }
    g.push(op.clone());
    let mut t = TASK_OPS.lock().unwrap();
    if t.len() < MAX_OPS {
        t.push(op);
    }
}

/// Start a new task's stroke accounting (bbox for the ready event).
pub fn begin_task() {
    TASK_OPS.lock().unwrap().clear();
}

/// Bbox of strokes recorded since [`begin_task`], if any.
pub fn task_bbox() -> Option<(i32, i32, i32, i32)> {
    let t = TASK_OPS.lock().unwrap();
    ops_bbox(&t)
}

/// Bbox of every recorded op so far (action-button anchor), if any.
pub fn current_bbox() -> Option<(i32, i32, i32, i32)> {
    ops_bbox(&OPS.lock().unwrap())
}

/// Drop every recorded op (delete button / `clear` verb).
pub fn clear() {
    OPS.lock().unwrap().clear();
    TASK_OPS.lock().unwrap().clear();
}

pub fn has_drawing() -> bool {
    !OPS.lock().unwrap().is_empty()
}

pub fn op_count() -> usize {
    OPS.lock().unwrap().len()
}

/// Bounding box (min_x, min_y, max_x, max_y) expanded by each op's brush.
pub fn ops_bbox(ops: &[StrokeOp]) -> Option<(i32, i32, i32, i32)> {
    let mut out: Option<(i32, i32, i32, i32)> = None;
    for op in ops {
        let pad = (op.width + 1) / 2;
        for &(x, y) in &op.pts {
            let b = (x - pad, y - pad, x + pad, y + pad);
            out = Some(match out {
                None => b,
                Some((x0, y0, x1, y1)) => (x0.min(b.0), y0.min(b.1), x1.max(b.2), y1.max(b.3)),
            });
        }
    }
    out
}

fn stamp(buf: &mut [u8], w: usize, h: usize, cx: i32, cy: i32, r: i32, rgb: [u8; 3]) {
    if r < 0 {
        return;
    }
    let r2 = r * r;
    for dy in -r..=r {
        let y = cy + dy;
        if y < 0 || y as usize >= h {
            continue;
        }
        let row = y as usize * w * 4;
        let dx_max = ((r2 - dy * dy) as f64).sqrt().ceil() as i32;
        for dx in -dx_max..=dx_max {
            let x = cx + dx;
            if x < 0 || x as usize >= w {
                continue;
            }
            let i = row + x as usize * 4;
            buf[i] = rgb[0];
            buf[i + 1] = rgb[1];
            buf[i + 2] = rgb[2];
            buf[i + 3] = 255;
        }
    }
}

/// Rasterize every recorded op and write a PNG with transparent
/// background to `path` (parent directory must exist).
pub fn export_png(path: &Path) -> Result<(), String> {
    let ops = OPS.lock().unwrap().clone();
    if ops.is_empty() {
        return Err("还没有可保存的画面".to_string());
    }
    let (mut min_x, mut min_y, mut max_x, mut max_y) =
        ops_bbox(&ops).ok_or_else(|| "还没有可保存的画面".to_string())?;
    // Breathing room around the artwork.
    const PAD: i32 = 16;
    min_x -= PAD;
    min_y -= PAD;
    max_x += PAD;
    max_y += PAD;
    let bw = (max_x - min_x + 1).max(1) as usize;
    let bh = (max_y - min_y + 1).max(1) as usize;
    // Supersample small/medium drawings for anti-aliased edges; large
    // multi-monitor compositions stay at native resolution.
    let ss: usize = if bw.max(bh) > 6000 { 1 } else { 2 };
    let (w, h) = (bw * ss, bh * ss);
    if w.checked_mul(h).is_none_or(|px| px > MAX_EXPORT_PIXELS) {
        return Err("画面过大，无法保存".to_string());
    }
    let mut buf = vec![0u8; w * h * 4];
    for op in &ops {
        let r = ((op.width as f64 * ss as f64) / 2.0).round().max(0.5) as i32;
        let step = (op.width as f64).max(1.5);
        for seg in op.pts.windows(2) {
            let (x0, y0) = seg[0];
            let (x1, y1) = seg[1];
            let dx = (x1 - x0) as f64;
            let dy = (y1 - y0) as f64;
            let len = (dx * dx + dy * dy).sqrt();
            let n = (len / step).ceil().max(1.0) as i64;
            for i in 0..=n {
                let t = i as f64 / n as f64;
                let cx = (((x0 as f64 + dx * t) - min_x as f64) * ss as f64).round() as i32;
                let cy = (((y0 as f64 + dy * t) - min_y as f64) * ss as f64).round() as i32;
                stamp(&mut buf, w, h, cx, cy, r, op.rgb);
            }
        }
    }
    let img = image::RgbaImage::from_raw(w as u32, h as u32, buf)
        .ok_or_else(|| "画面缓冲生成失败".to_string())?;
    let out = if ss == 2 {
        image::DynamicImage::ImageRgba8(img)
            .resize_exact(bw as u32, bh as u32, image::imageops::FilterType::Lanczos3)
            .to_rgba8()
    } else {
        img
    };
    out.save(path).map_err(|e| format!("保存 PNG 失败: {e}"))
}
