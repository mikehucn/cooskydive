//! cooskydive-mcp: stdio MCP server exposing computer_screenshot /
//! computer_action / computer_open over the cooskydive core crate.
//! Protocol-compatible with the upstream MiniSkydive MCP server
//! (protocol 2024-11-05); `computer_delegate` stays disabled.

use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};

use base64::{engine::general_purpose::STANDARD as B64, Engine};
use cooskydive::capture::{platform_capture, CaptureProvider};
use cooskydive::executor::{platform_executor, InputExecutor};
use cooskydive::parser::parse_action_line;
use cooskydive::types::{ActionCommand, ScreenFrame};
use serde_json::{json, Map, Value};

const SERVER_NAME: &str = "cooskydive-computer-use";
const SERVER_VERSION: &str = "0.1.0";
const PROTOCOL_VERSION: &str = "2024-11-05";

struct State {
    capture: Arc<dyn CaptureProvider>,
    executor: Arc<dyn InputExecutor>,
    last_frame: Mutex<Option<ScreenFrame>>,
    seq: Mutex<u64>,
}

impl State {
    fn next_seq(&self) -> u64 {
        let mut s = self.seq.lock().unwrap();
        *s += 1;
        *s
    }
    fn capture(&self, max_edge: u32, quality: u8) -> Result<ScreenFrame, String> {
        let frame = self.capture.capture(max_edge, quality, self.next_seq())?;
        *self.last_frame.lock().unwrap() = Some(frame.clone());
        Ok(frame)
    }
    fn last_frame(&self) -> Option<ScreenFrame> {
        self.last_frame.lock().unwrap().clone()
    }
}

fn tools_list() -> Value {
    json!([
        {
            "name": "computer_screenshot",
            "description": "Capture the current screen as a JPEG image and return its exact pixel resolution (W x H). Use the returned W x H pixel coordinates directly with `computer_action`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "max_edge": {"type": "integer", "description": "Resize longest screen edge to at most this many pixels (default 1470).", "default": 1470},
                    "jpeg_quality": {"type": "integer", "description": "JPEG quality 20..95 (default 65).", "default": 65},
                    "save_path": {"type": "string", "description": "Optional absolute file path to also save the captured JPEG on disk."},
                    "target": {"type": "string", "description": "Optional target device override: 'auto' (default host OS), 'macos', 'windows', or 'android'/'phone'. Android is not supported by this build."}
                }
            }
        },
        {
            "name": "computer_action",
            "description": "Execute one or more GUI commands in pixel coordinates matching the latest screenshot. Supported lines: `click X Y [left|right|middle]`, `double_click X Y`, `right_click X Y`, `move X Y`, `drag X1 Y1 X2 Y2`, `stroke X1 Y1 X2 Y2 ...`, `circle CX CY R`, `ellipse CX CY RX RY [ANGLE]`, `mouse_down X Y`, `mouse_up X Y`, `scroll X Y DX DY`, `type \"text\"`, `press KEY`, `hotkey KEY+KEY`, `open_app \"Name\"`, `open_url \"https://...\"`, `wait MS`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "commands": {"description": "Single command line, newline-separated block, or list of command lines."},
                    "return_screenshot": {"type": "boolean", "description": "Capture and return the updated screenshot after execution (default true).", "default": true},
                    "settle_ms": {"type": "integer", "description": "Milliseconds to wait after GUI actions before capturing the updated screen (default 220).", "default": 220},
                    "max_edge": {"type": "integer", "description": "Longest edge of the returned post-action screenshot (default 1470).", "default": 1470},
                    "dry_run": {"type": "boolean", "description": "Validate & simulate commands without touching the real mouse/keyboard.", "default": false},
                    "target": {"type": "string", "description": "Optional target device override: 'auto', 'macos', 'windows', or 'android'/'phone'. Android is not supported by this build."}
                },
                "required": ["commands"]
            }
        },
        {
            "name": "computer_open",
            "description": "Open an application by name/package or open a URL.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "app": {"type": "string", "description": "Application name, e.g. 'Google Chrome', '微信', 'Visual Studio Code'."},
                    "url": {"type": "string", "description": "HTTP(S) URL to open directly."},
                    "return_screenshot": {"type": "boolean", "default": true},
                    "settle_ms": {"type": "integer", "default": 400},
                    "target": {"type": "string", "description": "Optional target device override: 'auto', 'macos', 'windows', or 'android'/'phone'. Android is not supported by this build."}
                }
            }
        },
        {
            "name": "computer_delegate",
            "description": "Delegate a natural-language desktop goal to a running daemon (disabled in this build).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "goal": {"type": "string", "description": "Optional natural-language task (disabled in this build)."},
                    "brain_url": {"type": "string", "default": "http://127.0.0.1:8790"},
                    "timeout_s": {"type": "number", "default": 60.0}
                }
            }
        }
    ])
}

fn text_content(text: &str) -> Value {
    json!([{ "type": "text", "text": text }])
}

fn error_result(message: &str) -> Value {
    json!({
        "content": [{ "type": "text", "text": message }],
        "isError": true
    })
}

fn image_content(frame: &ScreenFrame, header: &str) -> Value {
    json!([
        { "type": "text", "text": header },
        {
            "type": "image",
            "data": B64.encode(&frame.jpeg),
            "mimeType": "image/jpeg"
        }
    ])
}

fn arg_u32(args: &Map<String, Value>, key: &str, default: u32) -> u32 {
    args.get(key)
        .and_then(|v| v.as_u64())
        .map(|n| n as u32)
        .unwrap_or(default)
}

fn check_target(args: &Map<String, Value>) -> Option<Value> {
    let t = args
        .get("target")
        .and_then(|v| v.as_str())
        .unwrap_or("auto")
        .to_ascii_lowercase();
    if ["android", "phone", "mobile", "adb"].contains(&t.as_str()) {
        return Some(error_result(
            "android target is not supported by this cooskydive-mcp build",
        ));
    }
    None
}

fn handle_screenshot(state: &State, args: &Map<String, Value>) -> Value {
    if let Some(e) = check_target(args) {
        return e;
    }
    let max_edge = arg_u32(args, "max_edge", 1470);
    let quality = arg_u32(args, "jpeg_quality", 65).clamp(20, 95) as u8;
    match state.capture(max_edge, quality) {
        Ok(frame) => {
            if let Some(p) = args.get("save_path").and_then(|v| v.as_str()) {
                let _ = std::fs::write(p, &frame.jpeg);
            }
            json!({
                "content": image_content(
                    &frame,
                    &format!("Screenshot {}x{} pixels. Use these pixel coordinates with computer_action.", frame.width, frame.height)
                )
            })
        }
        Err(e) => error_result(&format!("screenshot failed: {e}")),
    }
}

fn handle_action(state: &State, args: &Map<String, Value>) -> Value {
    if let Some(e) = check_target(args) {
        return e;
    }
    let dry_run = args.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(false);
    let settle_ms = arg_u32(args, "settle_ms", 220) as u64;
    let max_edge = arg_u32(args, "max_edge", 1470);
    let return_shot = args
        .get("return_screenshot")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let lines: Vec<String> = match args.get("commands") {
        Some(Value::String(s)) => s.lines().map(|l| l.to_string()).collect(),
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect(),
        _ => Vec::new(),
    };
    let cmds: Vec<ActionCommand> = lines.iter().filter_map(|l| parse_action_line(l)).collect();
    if cmds.is_empty() {
        return error_result("no valid commands");
    }
    let frame = match state.last_frame() {
        Some(f) => f,
        None => match state.capture(max_edge, 65) {
            Ok(f) => f,
            Err(e) => return error_result(&format!("screenshot failed: {e}")),
        },
    };
    let mut report_lines: Vec<String> = Vec::new();
    let mut any_error = false;
    for cmd in &cmds {
        if dry_run {
            report_lines.push(format!("{} {} (dry-run ok)", cmd.raw, ""));
            continue;
        }
        if matches!(cmd.verb.as_str(), "click" | "double_click" | "right_click" | "drag") {
            if let (Some(x), Some(y)) = (cmd.arg_i64("x"), cmd.arg_i64("y")) {
                state.executor.show_cursor_at(&frame, x, y);
            }
        }
        let result = state.executor.execute(cmd, &frame);
        if result.ok {
            report_lines.push(format!("{}: ok", cmd.raw));
        } else {
            any_error = true;
            report_lines.push(format!("{}: error ({})", cmd.raw, result.error));
        }
    }
    if dry_run {
        return json!({ "content": text_content(&report_lines.join("\n")) });
    }
    if settle_ms > 0 {
        std::thread::sleep(std::time::Duration::from_millis(settle_ms));
    }
    let mut result = Map::new();
    if return_shot {
        match state.capture(max_edge, 65) {
            Ok(f) => {
                result.insert(
                    "content".into(),
                    image_content(
                        &f,
                        &format!(
                            "{}\nScreenshot {}x{} pixels.",
                            report_lines.join("\n"),
                            f.width,
                            f.height
                        ),
                    ),
                );
            }
            Err(e) => {
                report_lines.push(format!("post-action screenshot failed: {e}"));
                result.insert("content".into(), text_content(&report_lines.join("\n")));
            }
        }
    } else {
        result.insert("content".into(), text_content(&report_lines.join("\n")));
    }
    if any_error {
        result.insert("isError".into(), json!(true));
    }
    Value::Object(result)
}

fn handle_open(state: &State, args: &Map<String, Value>) -> Value {
    if let Some(e) = check_target(args) {
        return e;
    }
    let settle_ms = arg_u32(args, "settle_ms", 400) as u64;
    let return_shot = args
        .get("return_screenshot")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let cmd = if let Some(app) = args.get("app").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        ActionCommand {
            verb: "open_app".to_string(),
            args: json!({ "text": app }),
            raw: format!("open_app \"{app}\""),
        }
    } else if let Some(url) = args.get("url").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        ActionCommand {
            verb: "open_url".to_string(),
            args: json!({ "text": url }),
            raw: format!("open_url \"{url}\""),
        }
    } else {
        return error_result("computer_open requires app or url");
    };
    let frame = state
        .last_frame()
        .or_else(|| state.capture(1470, 65).ok())
        .unwrap_or(ScreenFrame {
            seq: 0,
            width: 1,
            height: 1,
            orig_width: 1,
            orig_height: 1,
            display_origin: (0, 0),
            display_index: 0,
            jpeg: Vec::new(),
            ts_str: String::new(),
        });
    let result = state.executor.execute(&cmd, &frame);
    if !result.ok {
        return error_result(&format!("{} failed: {}", cmd.raw, result.error));
    }
    if settle_ms > 0 {
        std::thread::sleep(std::time::Duration::from_millis(settle_ms));
    }
    if return_shot {
        match state.capture(1470, 65) {
            Ok(f) => json!({
                "content": image_content(
                    &f,
                    &format!("{} ok\nScreenshot {}x{} pixels.", cmd.raw, f.width, f.height)
                )
            }),
            Err(e) => json!({
                "content": text_content(&format!("{} ok (screenshot failed: {e})", cmd.raw))
            }),
        }
    } else {
        json!({ "content": text_content(&format!("{} ok", cmd.raw)) })
    }
}

fn handle_call(state: &State, params: &Value) -> Value {
    let name = params
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let empty = Map::new();
    let args = params.get("arguments").and_then(|v| v.as_object()).unwrap_or(&empty);
    match name {
        "computer_screenshot" => handle_screenshot(state, args),
        "computer_action" => handle_action(state, args),
        "computer_open" => handle_open(state, args),
        "computer_delegate" => error_result(
            "computer_delegate is disabled in this build (use the desktop HUD voice path instead)",
        ),
        _ => error_result(&format!("unknown tool: {name}")),
    }
}

fn handle_message(state: &State, msg: &Value) -> Option<Value> {
    let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let id = msg.get("id").cloned().unwrap_or(Value::Null);
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let result: Value = match method {
        "initialize" => {
            let proto = params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or(PROTOCOL_VERSION);
            json!({
                "protocolVersion": proto,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": SERVER_NAME, "version": SERVER_VERSION }
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools_list() }),
        "tools/call" => handle_call(state, &params),
        m if m.starts_with("notifications/") => return None,
        _ => {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("method not found: {method}") }
            }));
        }
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn main() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    runtime.block_on(async {
        let state = State {
            capture: platform_capture(),
            executor: platform_executor("pixel"),
            last_frame: Mutex::new(None),
            seq: Mutex::new(0),
        };
        let stdin = std::io::stdin();
        let mut stdout = std::io::stdout().lock();
        for line in stdin.lock().lines() {
            let Ok(line) = line else { break };
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if let Some(resp) = handle_message(&state, &msg) {
                let _ = writeln!(stdout, "{resp}");
                let _ = stdout.flush();
            }
        }
    });
}
