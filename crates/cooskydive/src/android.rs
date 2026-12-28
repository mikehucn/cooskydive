//! Android (ADB) capture + execution. Used when `device_target=android`.
//! Ported in spirit from upstream `actions/android_executor.py`: screencap
//! PNG frames, `input tap/swipe/text/keyevent`, monkey launch, VIEW intent.

use std::process::Command;
use std::sync::Mutex;

use crate::capture::{downscale_jpeg, CaptureProvider};
use crate::executor::{map_to_screen, InputExecutor};
use crate::types::{ActionCommand, ActionResult, DisplayInfo, ScreenFrame};

pub struct AndroidCapture {
    serial: String,
    adb_path: String,
    cached_dims: Mutex<Option<(u32, u32)>>,
}

impl AndroidCapture {
    pub fn new(serial: String, adb_path: String) -> Self {
        Self {
            serial,
            adb_path,
            cached_dims: Mutex::new(None),
        }
    }
    fn adb(&self, args: &[&str]) -> Result<Vec<u8>, String> {
        let mut cmd = Command::new(&self.adb_path);
        if !self.serial.is_empty() {
            cmd.args(["-s", &self.serial]);
        }
        cmd.args(args);
        let out = cmd
            .output()
            .map_err(|e| format!("adb spawn failed: {e}"))?;
        if out.status.success() {
            Ok(out.stdout)
        } else {
            Err(format!(
                "adb {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    }
}

impl CaptureProvider for AndroidCapture {
    fn displays(&self) -> Vec<DisplayInfo> {
        let (w, h) = self.cached_dims.lock().unwrap().unwrap_or((0, 0));
        vec![DisplayInfo {
            index: 0,
            name: self.serial.clone(),
            origin: (0, 0),
            width_px: w,
            height_px: h,
            scale: 1.0,
            primary: true,
        }]
    }

    fn capture(&self, max_edge: u32, quality: u8, seq: u64) -> Result<ScreenFrame, String> {
        self.capture_display(0, max_edge, quality, seq)
    }

    fn capture_display(
        &self,
        _display_index: usize,
        max_edge: u32,
        quality: u8,
        seq: u64,
    ) -> Result<ScreenFrame, String> {
        let png = self.adb(&["exec-out", "screencap", "-p"])?;
        let img = image::load_from_memory(&png)
            .map_err(|e| format!("decode screencap failed: {e}"))?;
        let (ow, oh) = (img.width(), img.height());
        {
            let mut c = self.cached_dims.lock().unwrap();
            *c = Some((ow, oh));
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
            display_index: 0,
            jpeg,
            ts_str: crate::capture::ts_now(),
        })
    }
}

pub struct AndroidExecutor {
    serial: String,
    adb_path: String,
}

impl AndroidExecutor {
    pub fn new(serial: String, adb_path: String) -> Self {
        Self { serial, adb_path }
    }
    fn adb(&self, args: &[&str]) -> Result<String, String> {
        let mut cmd = Command::new(&self.adb_path);
        if !self.serial.is_empty() {
            cmd.args(["-s", &self.serial]);
        }
        cmd.args(args);
        let out = cmd
            .output()
            .map_err(|e| format!("adb spawn failed: {e}"))?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).to_string())
        } else {
            Err(format!(
                "adb {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    }
    fn shell(&self, script: &str) -> Result<String, String> {
        self.adb(&["shell", script])
    }
}

/// Display-name → Android package id for common apps (upstream
/// `ANDROID_APP_PACKAGES` subset). Unknown names pass through (callers may
/// already hand us a package id containing '.').
fn resolve_package(name: &str) -> String {
    let key = name.trim().to_ascii_lowercase();
    let hit = match key.as_str() {
        "wechat" | "微信" => Some("com.tencent.mm"),
        "qq" => Some("com.tencent.mobileqq"),
        "taobao" | "淘宝" => Some("com.taobao.taobao"),
        "jd" | "京东" => Some("com.jingdong.app.mall"),
        "meituan" | "美团" => Some("com.sankuai.meituan"),
        "douyin" | "抖音" => Some("com.ss.android.ugc.aweme"),
        "快手" => Some("com.smile.gifmaker"),
        "小红书" | "rednote" => Some("com.xingin.xhs"),
        "amap" | "高德地图" | "高德" => Some("com.autonavi.minimap"),
        "dingtalk" | "钉钉" => Some("com.alibaba.android.rimet"),
        "网易云音乐" => Some("com.netease.cloudmusic"),
        "google chrome" | "chrome" | "谷歌浏览器" | "浏览器" => Some("com.android.chrome"),
        "calculator" | "计算器" => Some("com.android.calculator2"),
        "settings" | "系统设置" => Some("com.android.settings"),
        "calendar" | "日历" => Some("com.android.calendar"),
        _ => None,
    };
    hit.map(|s| s.to_string()).unwrap_or_else(|| name.trim().to_string())
}

fn keyevent_for(name: &str) -> Option<i64> {
    Some(match name.trim().to_ascii_lowercase().as_str() {
        "enter" | "return" => 66,
        "tab" => 61,
        "space" => 62,
        "backspace" => 67,
        "delete" | "del" => 112,
        "esc" | "escape" => 111,
        "home" => 3,
        "back" => 4,
        "up" | "arrowup" => 19,
        "down" | "arrowdown" => 20,
        "left" | "arrowleft" => 21,
        "right" | "arrowright" => 22,
        "pageup" => 92,
        "pagedown" => 93,
        "insert" => 57,
        "menu" => 82,
        "recent" | "app_switch" => 187,
        "f1" => 131,
        "f2" => 132,
        "f3" => 133,
        "f4" => 134,
        "f5" => 135,
        "f6" => 136,
        "f7" => 137,
        "f8" => 138,
        "f9" => 139,
        "f10" => 140,
        "f11" => 141,
        "f12" => 142,
        _ => return None,
    })
}

fn escape_input_text(text: &str) -> String {
    // `adb shell input text` uses %s for spaces; escape shell specials.
    let mut out = String::new();
    for ch in text.chars() {
        match ch {
            ' ' => out.push_str("%s"),
            '\'' => out.push_str("\\'"),
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '$' => out.push_str("\\$"),
            '`' => out.push_str("\\`"),
            _ => out.push(ch),
        }
    }
    out
}

impl InputExecutor for AndroidExecutor {
    fn execute(&self, cmd: &ActionCommand, frame: &ScreenFrame) -> ActionResult {
        let result: Result<(), String> = (|| {
            let pt = |x: i64, y: i64| map_to_screen(frame, x, y, false, 1.0);
            match cmd.verb.as_str() {
                "click" | "double_click" => {
                    let (x, y) = pt(cmd.arg_i64("x").unwrap_or(0), cmd.arg_i64("y").unwrap_or(0));
                    self.shell(&format!("input tap {x} {y}"))?;
                    if cmd.verb == "double_click" {
                        std::thread::sleep(std::time::Duration::from_millis(120));
                        self.shell(&format!("input tap {x} {y}"))?;
                    }
                }
                "right_click" => {
                    let (x, y) = pt(cmd.arg_i64("x").unwrap_or(0), cmd.arg_i64("y").unwrap_or(0));
                    self.shell(&format!("input swipe {x} {y} {x} {y} 600"))?;
                }
                "move" => {
                    // No hover on Android; tap-free move is a no-op success
                    // only as positioning for a following drag in same turn.
                }
                "drag" => {
                    let (x1, y1) = pt(cmd.arg_i64("x").unwrap_or(0), cmd.arg_i64("y").unwrap_or(0));
                    let (x2, y2) = pt(
                        cmd.arg_i64("x2").unwrap_or(0),
                        cmd.arg_i64("y2").unwrap_or(0),
                    );
                    self.shell(&format!("input swipe {x1} {y1} {x2} {y2} 300"))?;
                }
                "scroll" => {
                    let (x, y) = pt(cmd.arg_i64("x").unwrap_or(0), cmd.arg_i64("y").unwrap_or(0));
                    let dx = cmd.arg_i64("dx").unwrap_or(0);
                    let dy = cmd.arg_i64("dy").unwrap_or(0);
                    let ex = (x as i64 - dx).max(0);
                    let ey = (y as i64 - dy).max(0);
                    self.shell(&format!("input swipe {x} {y} {ex} {ey} 300"))?;
                }
                "type" => {
                    let text = cmd.arg_str("text").unwrap_or("");
                    if !text.is_empty() {
                        let esc = escape_input_text(text);
                        self.shell(&format!("input text \"{esc}\""))?;
                    }
                }
                "press" => {
                    let key = cmd.arg_str("key").unwrap_or("");
                    let code = keyevent_for(key)
                        .ok_or_else(|| format!("unknown keyevent: {key}"))?;
                    self.shell(&format!("input keyevent {code}"))?;
                }
                "hotkey" => {
                    // Android IME chords are rare; send keys sequentially.
                    let keys: Vec<&str> = cmd
                        .args
                        .get("keys")
                        .and_then(|v| v.as_array())
                        .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
                        .unwrap_or_default();
                    for k in &keys {
                        if let Some(code) = keyevent_for(k) {
                            self.shell(&format!("input keyevent {code}"))?;
                        }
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
                    // Display name -> package id resolution (upstream maps
                    // via ANDROID_APP_PACKAGES; this is the common-app set).
                    let package = resolve_package(name);
                    let out = self.adb(&[
                        "shell",
                        "monkey",
                        "-p",
                        &package,
                        "-c",
                        "android.intent.category.LAUNCHER",
                        "1",
                    ]);
                    match out {
                        Ok(_) => std::thread::sleep(std::time::Duration::from_millis(300)),
                        Err(e) => return Err(e),
                    }
                }
                "open_url" => {
                    let url = cmd.arg_str("text").unwrap_or("").trim();
                    if url.is_empty() {
                        return Err("open_url: empty url".to_string());
                    }
                    self.shell(&format!(
                        "am start -a android.intent.action.VIEW -d \"{}\"",
                        url.replace('"', "\\\"")
                    ))?;
                    std::thread::sleep(std::time::Duration::from_millis(300));
                }
                "pen" | "marker" | "label" | "caption" | "clear" | "circle" | "ellipse" | "poly"
                | "stroke" => {
                    return Err(format!(
                        "{} overlay verbs unsupported on Android backend",
                        cmd.verb
                    ));
                }
                "mouse_down" | "mouse_up" => {
                    return Err("mouse_down/up unsupported on Android backend".to_string());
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
