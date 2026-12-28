//! Shared value types: frames, displays, action commands/results, events.

use serde_json::Value;

/// A captured screen frame.
#[derive(Debug, Clone)]
pub struct ScreenFrame {
    pub seq: u64,
    /// Sent (downscaled) pixel size.
    pub width: u32,
    pub height: u32,
    /// Original capture pixel size (before downscale).
    pub orig_width: u32,
    pub orig_height: u32,
    /// Origin of the captured display in virtual-desktop physical pixels.
    pub display_origin: (i32, i32),
    pub display_index: usize,
    /// JPEG bytes (sent representation).
    pub jpeg: Vec<u8>,
    pub ts_str: String,
}

impl ScreenFrame {
    pub fn downscale_factor(&self) -> f64 {
        if self.orig_width == 0 || self.width == 0 {
            1.0
        } else {
            self.orig_width as f64 / self.width as f64
        }
    }
}

/// One physical display in virtual-desktop coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct DisplayInfo {
    pub index: usize,
    pub name: String,
    pub origin: (i32, i32),
    pub width_px: u32,
    pub height_px: u32,
    /// DPI scale relative to 96 (1.0 = 100%).
    pub scale: f64,
    pub primary: bool,
}

/// A parsed action-line command.
#[derive(Debug, Clone)]
pub struct ActionCommand {
    pub verb: String,
    pub args: Value,
    pub raw: String,
}

impl ActionCommand {
    pub fn arg_i64(&self, key: &str) -> Option<i64> {
        self.args.get(key).and_then(|v| v.as_i64())
    }
    pub fn arg_str(&self, key: &str) -> Option<&str> {
        self.args.get(key).and_then(|v| v.as_str())
    }
    /// Action signature used by cycle detection (verb + key coords/target).
    pub fn signature(&self) -> String {
        let mut sig = self.verb.clone();
        for key in ["x", "y", "x2", "y2", "text", "url", "app", "key", "keys"] {
            if let Some(v) = self.args.get(key) {
                sig.push('|');
                sig.push_str(&v.to_string());
            }
        }
        sig
    }
    pub fn is_overlay(&self) -> bool {
        matches!(
            self.verb.as_str(),
            "pen" | "marker" | "label" | "caption" | "clear" | "circle" | "ellipse" | "stroke"
            | "poly"
        )
    }
    pub fn is_gui(&self) -> bool {
        !self.is_overlay()
            && !matches!(
                self.verb.as_str(),
                "say" | "done" | "noop" | "wait" | "recall_history" | "run_bash"
            )
    }
}

/// Execution outcome of one command.
#[derive(Debug, Clone)]
pub struct ActionResult {
    pub verb: String,
    pub ok: bool,
    pub error: String,
    pub args: Value,
    /// True only for dry-run simulated executions (never injected input).
    pub simulated: bool,
}

impl ActionResult {
    pub fn ok(cmd: &ActionCommand) -> Self {
        Self {
            verb: cmd.verb.clone(),
            ok: true,
            error: String::new(),
            args: cmd.args.clone(),
            simulated: false,
        }
    }
    pub fn err(cmd: &ActionCommand, error: impl Into<String>) -> Self {
        Self {
            verb: cmd.verb.clone(),
            ok: false,
            error: error.into(),
            args: cmd.args.clone(),
            simulated: false,
        }
    }
}

/// Event emitted by the engine to the host (host maps to its transport).
#[derive(Debug, Clone)]
pub struct EngineEvent {
    /// "user_input" | "step" | "done" | "error"
    pub kind: String,
    pub text: String,
    pub image_path: Option<String>,
    pub idx: Option<i64>,
}

impl EngineEvent {
    pub fn user_input(text: impl Into<String>) -> Self {
        Self {
            kind: "user_input".to_string(),
            text: text.into(),
            image_path: None,
            idx: None,
        }
    }
    pub fn step(text: impl Into<String>) -> Self {
        Self {
            kind: "step".to_string(),
            text: text.into(),
            image_path: None,
            idx: None,
        }
    }
    pub fn done(text: impl Into<String>) -> Self {
        Self {
            kind: "done".to_string(),
            text: text.into(),
            image_path: None,
            idx: None,
        }
    }
    pub fn error(text: impl Into<String>) -> Self {
        Self {
            kind: "error".to_string(),
            text: text.into(),
            image_path: None,
            idx: None,
        }
    }
    /// Overlay drawing finished: hosts surface the Save/Delete controls.
    /// `text` is the wire sentinel in [`DRAWING_READY_TEXT`] (the HUD
    /// frontends intercept that exact line instead of displaying it).
    pub fn drawing_ready() -> Self {
        Self::drawing_ready_with_bbox(None)
    }
    pub fn drawing_ready_with_bbox(bbox: Option<(i32, i32, i32, i32)>) -> Self {
        let text = match bbox {
            Some((x0, y0, x1, y1)) => format!("{DRAWING_READY_TEXT}:{x0},{y0},{x1},{y1}"),
            None => DRAWING_READY_TEXT.to_string(),
        };
        Self {
            kind: "drawing".to_string(),
            text,
            image_path: None,
            idx: None,
        }
    }
}

/// Wire sentinel line emitted (as `kind: "drawing"`) when an on-screen
/// drawing completes, so HUD frontends can show Save/Delete buttons.
pub const DRAWING_READY_TEXT: &str = "__coosky_drawing_ready__";

/// Outcome of a speculative partial-speech submission.
#[derive(Debug, Clone, PartialEq)]
pub enum PartialOutcome {
    /// Zero-LLM instant executed.
    InstantActed { verb: String },
    /// Same instant command already executed for this utterance (duplicate
    /// partial) — hosts must not fall through to sending it as a command.
    AlreadyActed { verb: String },
    /// One speculative LLM step executed.
    EarlyActed { verb: String },
    /// Task running; partial recorded as live note.
    QueuedAsNote,
    /// Nothing executed (gates/noop/unsafe).
    Skipped { reason: String },
}
