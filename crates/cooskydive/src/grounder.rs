//! Local grounding sidecar client.
//!
//! Asks a local llama-server vision model for an element's center
//! coordinates instead of spending a cloud-model round trip on pixels.
//! Admission requires >= 6 GiB dedicated VRAM (same gate as the paint GPU
//! tier, probed by the host and injected here); any failure — spawn,
//! health, timeout, unparseable reply — falls back to the main model by
//! returning Err to the caller. CPU-only operation is deliberately not
//! supported: steady-state CPU inference misses the 1s budget by an
//! order of magnitude, so admission fails closed instead.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde_json::{json, Value};

use crate::config::EngineConfig;

/// Dedicated-VRAM floor for local grounding (mirrors the paint GPU tier).
pub const GROUNDED_MIN_VRAM_BYTES: u64 = 6 * 1024 * 1024 * 1024;
const LOCATE_TIMEOUT: Duration = Duration::from_secs(3);
const WARMUP_TIMEOUT: Duration = Duration::from_secs(30);
const HEALTH_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_FAILURES: usize = 3;

/// Pure admission check: known VRAM at or above the floor.
pub fn grounder_admitted(vram_bytes: Option<u64>) -> bool {
    matches!(vram_bytes, Some(b) if b >= GROUNDED_MIN_VRAM_BYTES)
}

/// Extract normalized (0..=1000) coordinates from a model reply containing
/// a JSON object like `{"x": 625, "y": 965}` (possibly fenced/prose-wrapped).
pub(crate) fn parse_grounding_coords(text: &str) -> Option<(f64, f64)> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    if end <= start {
        return None;
    }
    let v: Value = serde_json::from_str(&text[start..=end]).ok()?;
    // The model sometimes quotes the numbers ("500" instead of 500);
    // accept both shapes instead of failing an otherwise good locate.
    let coord = |key: &str| -> Option<f64> {
        let val = v.get(key)?;
        val.as_f64()
            .or_else(|| val.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
    };
    let x = coord("x")?;
    let y = coord("y")?;
    if x.is_finite() && y.is_finite() && (0.0..=1000.0).contains(&x) && (0.0..=1000.0).contains(&y) {
        Some((x, y))
    } else {
        None
    }
}

#[derive(Clone, Debug, Default)]
pub struct GrounderConfig {
    /// Already-running server base URL (e.g. http://127.0.0.1:8902).
    pub url: Option<String>,
    pub server_bin: Option<PathBuf>,
    pub model_path: Option<PathBuf>,
    pub mmproj_path: Option<PathBuf>,
    /// True only when `server_bin` is a GPU-capable build; a CPU build is
    /// treated as not configured so the grounder never spawns it.
    pub server_is_gpu: bool,
    /// Dedicated VRAM probed by the host (None = unknown => not admitted).
    pub vram_bytes: Option<u64>,
}

impl GrounderConfig {
    pub fn from_engine_cfg(cfg: &EngineConfig) -> Self {
        Self {
            url: cfg.grounder_url.clone(),
            server_bin: cfg.grounder_server_bin.as_deref().map(PathBuf::from),
            model_path: cfg.grounder_model_path.as_deref().map(PathBuf::from),
            mmproj_path: cfg.grounder_mmproj_path.as_deref().map(PathBuf::from),
            server_is_gpu: cfg.grounder_server_is_gpu,
            vram_bytes: cfg.gpu_vram_bytes,
        }
    }

    fn spawnable(&self) -> bool {
        self.server_is_gpu && self.server_bin.is_some() && self.model_path.is_some()
    }

    pub fn configured(&self) -> bool {
        self.url.is_some() || self.spawnable()
    }
}

#[derive(Default)]
struct State {
    child: Option<Child>,
    base_url: Option<String>,
    model_id: String,
    failures: usize,
    disabled: bool,
    warmed: bool,
}

pub struct Grounder {
    cfg: GrounderConfig,
    state: Mutex<State>,
}

impl Grounder {
    pub fn new(cfg: GrounderConfig) -> Self {
        let disabled = !grounder_admitted(cfg.vram_bytes) || !cfg.configured();
        Self {
            cfg,
            state: Mutex::new(State {
                disabled,
                ..Default::default()
            }),
        }
    }

    pub fn enabled(&self) -> bool {
        !self.state.lock().unwrap_or_else(|e| e.into_inner()).disabled
    }

    fn record_failure(state: &mut State) {
        state.failures += 1;
        if state.failures >= MAX_FAILURES {
            state.disabled = true;
            if let Some(mut child) = state.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            state.base_url = None;
            state.warmed = false;
        }
    }

    /// Locate an element by description. Returns pixel coordinates in the
    /// sent frame's pixel space (frame.width x frame.height).
    pub fn locate(
        &self,
        jpeg: &[u8],
        width: u32,
        height: u32,
        description: &str,
    ) -> Result<(f64, f64), String> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.disabled {
            return Err("local grounder disabled".to_string());
        }
        let base = match self.ensure_started(&mut st) {
            Ok(b) => b,
            Err(e) => {
                Self::record_failure(&mut st);
                return Err(e);
            }
        };
        let model_id = st.model_id.clone();
        match locate_once(&base, &model_id, jpeg, description, LOCATE_TIMEOUT) {
            Ok((rx, ry)) => {
                st.failures = 0;
                Ok((rx / 1000.0 * width as f64, ry / 1000.0 * height as f64))
            }
            Err(e) => {
                Self::record_failure(&mut st);
                Err(e)
            }
        }
    }

    fn ensure_started(&self, st: &mut State) -> Result<String, String> {
        if st.warmed {
            if let Some(u) = &st.base_url {
                return Ok(u.clone());
            }
        }
        // Reuse an already-running server when a URL was injected.
        if let Some(url) = self.cfg.url.clone() {
            let base = url.trim_end_matches('/').to_string();
            st.model_id = fetch_model_id(&base).unwrap_or_else(|_| "local-grounder".to_string());
            self.warmup(&base, &st.model_id)?;
            st.base_url = Some(base.clone());
            st.warmed = true;
            return Ok(base);
        }
        // Otherwise spawn our own llama-server on a free loopback port.
        let (bin, model) = (
            self.cfg
                .server_bin
                .clone()
                .ok_or_else(|| "grounder server binary not configured".to_string())?,
            self.cfg
                .model_path
                .clone()
                .ok_or_else(|| "grounder model not configured".to_string())?,
        );
        let port = pick_free_port()?;
        let mut cmd = Command::new(&bin);
        cmd.arg("-m")
            .arg(&model)
            .args(["--port", &port.to_string(), "--host", "127.0.0.1", "-c", "8192", "--jinja", "-ngl", "99"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(mmproj) = &self.cfg.mmproj_path {
            cmd.args(["--mmproj", &mmproj.to_string_lossy()]);
        }
        let child = cmd.spawn().map_err(|e| format!("spawn grounder server: {e}"))?;
        st.child = Some(child);
        let base = format!("http://127.0.0.1:{port}");
        let deadline = Instant::now() + HEALTH_TIMEOUT;
        loop {
            if let Some(child) = st.child.as_mut() {
                if let Ok(Some(_)) = child.try_wait() {
                    return Err("grounder server exited during startup".to_string());
                }
            }
            if let Ok((status, _)) = http_request(&base, "GET", "/health", None, Duration::from_secs(2)) {
                if status == 200 {
                    break;
                }
            }
            if Instant::now() >= deadline {
                return Err("grounder server health timeout".to_string());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        st.model_id = fetch_model_id(&base).unwrap_or_else(|_| "local-grounder".to_string());
        self.warmup(&base, &st.model_id)?;
        st.base_url = Some(base.clone());
        st.warmed = true;
        Ok(base)
    }

    fn warmup(&self, base: &str, model_id: &str) -> Result<(), String> {
        // One tiny real image request so the vision tower is loaded before
        // the first timed locate. Warmup time is excluded from the 3s rule.
        let img = image::DynamicImage::ImageRgb8(image::ImageBuffer::from_pixel(
            8,
            8,
            image::Rgb([255u8, 255, 255]),
        ));
        let mut bytes = Vec::new();
        {
            let mut cur = std::io::Cursor::new(&mut bytes);
            img.write_to(&mut cur, image::ImageFormat::Jpeg)
                .map_err(|e| format!("warmup encode: {e}"))?;
        }
        locate_once(base, model_id, &bytes, "screen center", WARMUP_TIMEOUT)?;
        Ok(())
    }
}

impl Drop for Grounder {
    fn drop(&mut self) {
        if let Ok(mut st) = self.state.lock() {
            if let Some(mut child) = st.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

fn pick_free_port() -> Result<u16, String> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("pick grounder port: {e}"))?;
    Ok(listener.local_addr().map_err(|e| e.to_string())?.port())
}

fn fetch_model_id(base: &str) -> Result<String, String> {
    let (status, v) = http_request(base, "GET", "/v1/models", None, Duration::from_secs(5))?;
    if status != 200 {
        return Err(format!("models list status {status}"));
    }
    v.get("data")
        .and_then(|d| d.as_array())
        .and_then(|a| a.first())
        .and_then(|m| m.get("id"))
        .and_then(|id| id.as_str())
        .map(str::to_string)
        .ok_or_else(|| "no model id in /v1/models".to_string())
}

fn locate_once(
    base: &str,
    model_id: &str,
    jpeg: &[u8],
    description: &str,
    timeout: Duration,
) -> Result<(f64, f64), String> {
    let body = json!({
        "model": model_id,
        "messages": [{
            "role": "user",
            "content": [
                {"type": "image_url", "image_url": {"url": format!("data:image/jpeg;base64,{}", B64.encode(jpeg))}},
                {"type": "text", "text": format!(
                    "Locate this UI element: {description}. Output only JSON {{\"x\": <int>, \"y\": <int>}} with the element center in coordinates normalized to 0-1000 relative to image width and height."
                )},
            ],
        }],
        "temperature": 0,
        "max_tokens": 200,
    });
    let (status, v) = http_request(base, "POST", "/v1/chat/completions", Some(&body), timeout)?;
    if status != 200 {
        let detail: String = v.to_string().chars().take(160).collect();
        return Err(format!("grounder status {status}: {detail}"));
    }
    let content = v["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or("");
    parse_grounding_coords(content).ok_or_else(|| "unparseable grounding reply".to_string())
}

/// Minimal HTTP/1.1 client for loopback llama-server (no TLS, no keep-alive).
fn http_request(
    base: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
    timeout: Duration,
) -> Result<(u16, Value), String> {
    let hostport = base
        .strip_prefix("http://")
        .ok_or_else(|| "grounder only supports http:// loopback URLs".to_string())?
        .trim_end_matches('/');
    let mut stream = TcpStream::connect(hostport).map_err(|e| format!("connect grounder: {e}"))?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    let payload = body.map(|b| serde_json::to_vec(b).unwrap_or_default());
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {hostport}\r\nConnection: close\r\n");
    if let Some(p) = &payload {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            p.len()
        ));
    }
    req.push_str("\r\n");
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("write grounder request: {e}"))?;
    if let Some(p) = &payload {
        stream
            .write_all(p)
            .map_err(|e| format!("write grounder body: {e}"))?;
    }
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|e| format!("read grounder response: {e}"))?;
    let text = String::from_utf8_lossy(&raw);
    let split = text
        .find("\r\n\r\n")
        .ok_or_else(|| "malformed grounder response".to_string())?;
    let head = &text[..split];
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| "bad grounder status line".to_string())?;
    let chunked_decoded;
    let body_text = if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        chunked_decoded = decode_chunked(&text[split + 4..]);
        &chunked_decoded
    } else {
        &text[split + 4..]
    };
    let v: Value = if body_text.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(body_text).unwrap_or(Value::Null)
    };
    Ok((status, v))
}

fn decode_chunked(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    loop {
        let Some(nl) = rest.find("\r\n") else { break };
        let Ok(size) = usize::from_str_radix(rest[..nl].trim(), 16) else {
            break;
        };
        if size == 0 {
            break;
        }
        let start = nl + 2;
        let end = (start + size).min(rest.len());
        out.push_str(&rest[start..end]);
        let next = (end + 2).min(rest.len());
        rest = &rest[next..];
    }
    out
}

#[cfg(test)]
mod tests;
