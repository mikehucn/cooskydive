//! FAST closed-loop engine: submit/supersede, streaming line execution,
//! speculative partial-speech steps, prefill warming, live notes injection
//! and the reflection quality gate. Ported from upstream
//! `agent/runtime.py` (Apache-2.0); deviations (completion only after the
//! task is confirmed, cancel/error split, bash default-off) are documented inline.

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::capture::{platform_capture, CaptureProvider};
use crate::config::{EngineConfig, VisionModelConfig};
use crate::executor::{platform_executor, DryRunExecutor, InputExecutor};
use crate::history::HistoryStore;
use crate::llm::LlmClient;
use crate::memory::Memory;
use crate::parser::{match_instant_clear, match_instant_partial_prep, parse_action_line};
use crate::prompts::{build_system_prompt, resolve_target};
use crate::types::{ActionCommand, ActionResult, EngineEvent, PartialOutcome, ScreenFrame};

/// Host-side event transport (desktop host emit; MCP sidecar: stdout log).
pub trait EngineEventSink: Send + Sync {
    fn on_event(&self, event: EngineEvent);
}

pub struct NoopSink;
impl EngineEventSink for NoopSink {
    fn on_event(&self, _event: EngineEvent) {}
}

/// A voice final captured while the user was speaking and a task is
/// running. Decided at the next step boundary (inject as a live note when
/// same-source, replace the goal otherwise); carries its enqueue time and
/// goal generation for TTL/gen checks at consumption.
struct PendingIntent {
    text: String,
    source: String,
    enqueued_at: Instant,
    gen: u64,
}

struct RunCtx {
    task: Option<JoinHandle<()>>,
    cancel: Arc<AtomicBool>,
    live_notes: Vec<String>,
    live_frames: Vec<ScreenFrame>,
    pending_initial: Option<ScreenFrame>,
    last_frame: Option<ScreenFrame>,
    last_frame_at: Option<Instant>,
    early_count: usize,
    last_early_len: usize,
    spec_inflight: bool,
    spec_llm_count: usize,
    last_partial_text: String,
    last_prefill_at: Option<Instant>,
    seq: u64,
    idx: i64,
    pending_final: Option<PendingIntent>,
    last_partial_at: Option<Instant>,
    /// Instant command signatures already executed this utterance
    /// (duplicate-partial guard; cleared when a new goal starts).
    instant_history: std::collections::HashSet<String>,
    /// Overlay ink lifecycle (upstream session parity): ink drawn since the
    /// last clear, ink drawn during the current utterance, and a deferred
    /// auto-clear to apply when the next round actually starts.
    ink_emitted: bool,
    ink_this_utterance: bool,
    ink_clear_pending: bool,
    /// First ok open-class action of the running goal (learning candidate).
    learn_candidate: Option<(String, String)>,
    /// Last learned-pair execution (norm, when) for user-correction feedback.
    last_learned: Option<(String, Instant)>,
}

/// 软暂停等待（原版 executor worker 门语义）：标志清零前等待，超时 6s 自动
/// 清零防无限期冻住；stop 路径清标志放行，不会被门卡死。
/// After the current command ends, start the next queued one only in queue mode
/// and only while the HUD is not paused.
pub fn should_start_queued_command(hud_paused: bool, interrupt_mode: bool) -> bool {
    !hud_paused && !interrupt_mode
}

/// HUD 暂停录入只停语音指令接收：语音来源（HUD 终句与 HUD 面板投递，
/// 均以 voice 提交）被拦；打字等非语音来源照常执行，不受录音开关影响。
pub fn hud_pause_blocks(hud_paused: bool, source: &str) -> bool {
    hud_paused && source == "voice"
}

/// Pure wake predicate for the interruptible `wait` verb: stop on cancel,
/// on deadline expiry, or as soon as fresh live speech notes arrive.
fn wait_should_stop(cancelled: bool, has_live_notes: bool, expired: bool) -> bool {
    cancelled || has_live_notes || expired
}

fn wait_soft_pause_gate(flag: &AtomicBool) {
    if !flag.load(Ordering::SeqCst) {
        return;
    }
    let start = Instant::now();
    while flag.load(Ordering::SeqCst) {
        if start.elapsed() >= std::time::Duration::from_secs(6) {
            flag.store(false, Ordering::SeqCst);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

pub struct Engine {
    cfg: EngineConfig,
    llm: Arc<LlmClient>,
    memory: Arc<Mutex<Memory>>,
    history: Arc<HistoryStore>,
    capture: Arc<dyn CaptureProvider>,
    executor: Arc<dyn InputExecutor>,
    sink: Arc<dyn EngineEventSink>,
    ctx: Mutex<RunCtx>,
    queue: Mutex<CmdQueue>,
    /// 软暂停门（原版 `_resume_event`）：置位时命令派发等待，不取消任务。
    soft_paused: AtomicBool,
    /// HUD 暂停：清空尚未执行的队列，当前任务结束后也不再取下一条。
    hud_paused: AtomicBool,
    /// 默认插队：新指令取消当前任务。关闭后才走排队。
    interrupt_mode: AtomicBool,
    /// Readonly Q&A: the model may answer, and no input or command is executed.
    readonly_qa: AtomicBool,
    /// Drawing mode: screenshot selections are animated rectangles and
    /// edits target the circled region (prompt appendage only).
    drawing_mode: AtomicBool,
    goal_gen: AtomicU64,
    /// Server `/models` context probe runs once, on the first real task.
    context_probed: AtomicBool,
    /// Edit mode hold: while set, GUI dispatch waits indefinitely (only
    /// exit phrase/button or Stop releases it).
    edit_active: AtomicBool,
    /// Serializes direct edit commands (typing/navigation) whole-utterance.
    edit_gate: Mutex<()>,
    learned: Arc<crate::learned::LearnedStore>,
    grounder: Arc<crate::grounder::Grounder>,
}

/// Verbs that only report text or end the turn. Everything else is an operation.
pub fn readonly_allows_verb(verb: &str) -> bool {
    matches!(verb, "say" | "done" | "noop" | "wait" | "escalate")
}

struct CmdQueue {
    items: Vec<crate::cmd_queue::QueueItem>,
    next_id: u64,
    version: u64,
    running_text: Option<String>,
    running_norm: Option<String>,
    recent_norm: Option<String>,
    recent_at: Option<Instant>,
    last_reply: Option<String>,
    last_reply_at: Option<Instant>,
    cmd_ms: Vec<f64>,
    model_rtt_ms: Option<f64>,
    compacting: bool,
    goal_started: Option<Instant>,
}

#[allow(dead_code)]
const OVERLAY_VERBS: &[&str] = &["pen", "marker", "label", "caption", "clear", "poly"];
const EARLY_SAFE_VERBS: &[&str] = &[
    "pen",
    "marker",
    "label",
    "caption",
    "clear",
    "say",
    "open_app",
    "open_url",
    "move",
    "click",
    "double_click",
    "scroll",
    "wait",
    "noop",
];

#[derive(Debug, Clone, PartialEq)]
enum EndReason {
    Done,
    Escalated,
    BurstEscalated,
    Cycle,
    EmptyStop,
    MaxSteps,
    Stopped,
    Error,
    /// A pending voice intent replaced this goal at a step boundary.
    Superseded,
}

/// Step-boundary arbitration outcome for a pending voice intent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Arbitration {
    /// Same-source refinement: fold into the running task as a live note.
    InjectNote,
    /// Different goal: end this task at the boundary, start the pending one.
    ReplaceAtBoundary,
}

fn arbitration_decision(pending_norm: &str, running_norm: &str) -> Arbitration {
    if crate::cmd_queue::same_command(pending_norm, running_norm) {
        Arbitration::InjectNote
    } else {
        Arbitration::ReplaceAtBoundary
    }
}

/// Clears the speculation in-flight flag on drop (all exit paths).
struct SpecGuard<'a>(&'a Mutex<RunCtx>);
impl Drop for SpecGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut c) = self.0.lock() {
            c.spec_inflight = false;
        }
    }
}

impl Engine {
    pub fn new(
        vision: VisionModelConfig,
        cfg: EngineConfig,
        history_dir: impl AsRef<Path>,
        sink: Arc<dyn EngineEventSink>,
        display_name: &str,
    ) -> Result<Arc<Self>, String> {
        let target = resolve_target(&cfg.device_target);
        let system_prompt = build_system_prompt(
            target,
            display_name,
            cfg!(windows),
            cfg.allow_slow_bash,
        );
        let llm = Arc::new(LlmClient::new(vision));
        let memory = Arc::new(Mutex::new(Memory::new(system_prompt, &cfg)));
        let history = Arc::new(
            HistoryStore::new(history_dir, cfg.frame_retention_max)
                .map_err(|e| format!("history store init failed: {e}"))?,
        );
        let learned = Arc::new(crate::learned::LearnedStore::new(
            history.dir().join("learned_index.json"),
            cfg.learned_memory,
        ));
        learned.load_async();
        let executor = platform_executor(&cfg.coord_space);
        let capture: Arc<dyn CaptureProvider> = if cfg.device_target == "android" {
            Arc::new(crate::android::AndroidCapture::new(
                cfg.adb_serial.clone(),
                cfg.adb_path.clone(),
            ))
        } else {
            platform_capture()
        };
        let executor: Arc<dyn InputExecutor> = if cfg.dry_run {
            Arc::new(DryRunExecutor)
        } else if cfg.device_target == "android" {
            Arc::new(crate::android::AndroidExecutor::new(
                cfg.adb_serial.clone(),
                cfg.adb_path.clone(),
            ))
        } else {
            executor
        };
        let grounder = Arc::new(crate::grounder::Grounder::new(
            crate::grounder::GrounderConfig::from_engine_cfg(&cfg),
        ));
        Ok(Arc::new(Self {
            cfg,
            llm,
            memory,
            history,
            capture,
            executor,
            sink,
            ctx: Mutex::new(RunCtx {
                task: None,
                cancel: Arc::new(AtomicBool::new(false)),
                live_notes: Vec::new(),
                live_frames: Vec::new(),
                pending_initial: None,
                last_frame: None,
                last_frame_at: None,
                early_count: 0,
                last_early_len: 0,
                spec_inflight: false,
                spec_llm_count: 0,
                last_partial_text: String::new(),
                last_prefill_at: None,
                seq: 0,
                idx: 0,
                pending_final: None,
                last_partial_at: None,
                instant_history: std::collections::HashSet::new(),
                ink_emitted: false,
                ink_this_utterance: false,
                ink_clear_pending: false,
                learn_candidate: None,
                last_learned: None,
            }),
            queue: Mutex::new(CmdQueue {
                items: Vec::new(),
                next_id: 1,
                version: 0,
                running_text: None,
                running_norm: None,
                recent_norm: None,
                recent_at: None,
                last_reply: None,
                last_reply_at: None,
                cmd_ms: Vec::new(),
                model_rtt_ms: None,
                compacting: false,
                goal_started: None,
            }),
            soft_paused: AtomicBool::new(false),
            hud_paused: AtomicBool::new(false),
            interrupt_mode: AtomicBool::new(true),
            readonly_qa: AtomicBool::new(false),
            drawing_mode: AtomicBool::new(false),
            goal_gen: AtomicU64::new(0),
            context_probed: AtomicBool::new(false),
            edit_active: AtomicBool::new(false),
            edit_gate: Mutex::new(()),
            learned,
            grounder,
        }))
    }

    pub fn vision_model(&self) -> String {
        self.llm.model()
    }

    /// Apply a newly saved vision endpoint without restarting the process.
    pub fn set_vision_config(&self, cfg: crate::config::VisionModelConfig) {
        self.llm.set_config(cfg);
    }

    /// One-shot frame grab for hosts that poll screenshots externally
    /// (e.g. phone step-echo thumbnails).
    pub fn capture_probe(&self, max_edge: u32, quality: u8) -> Result<ScreenFrame, String> {
        self.capture_fresh(max_edge, quality)
    }

    /// Orderly teardown: cancel running work and release the dedup-proxy
    /// remote bucket. Hosts call this when replacing the engine instance.
    pub async fn shutdown(&self) {
        self.cancel_current();
        self.llm.release_remote_session().await;
    }

    fn next_seq(&self) -> u64 {
        let mut c = self.ctx.lock().unwrap();
        c.seq += 1;
        c.seq
    }

    fn emit(&self, mut ev: EngineEvent) {
        if let Some(reply) = ev
            .text
            .strip_prefix("回复：")
            .or_else(|| ev.text.strip_prefix("问答："))
        {
            let mut q = self.queue.lock().unwrap();
            q.last_reply = Some(reply.trim().to_string());
            q.last_reply_at = Some(Instant::now());
        }
        {
            let mut c = self.ctx.lock().unwrap();
            c.idx += 1;
            if ev.idx.is_none() {
                ev.idx = Some(c.idx);
            }
        }
        self.sink.on_event(ev);
    }

    fn emit_step(&self, text: &str, image_path: Option<String>) {
        if let Some(reply) = text
            .strip_prefix("回复：")
            .or_else(|| text.strip_prefix("问答："))
        {
            let mut q = self.queue.lock().unwrap();
            q.last_reply = Some(reply.trim().to_string());
            q.last_reply_at = Some(Instant::now());
        }
        let mut ev = EngineEvent::step(text.to_string());
        ev.image_path = image_path;
        self.emit(ev);
    }

    fn capture_fresh(&self, max_edge: u32, quality: u8) -> Result<ScreenFrame, String> {
        let seq = self.next_seq();
        let frame = self.capture.capture(max_edge, quality, seq)?;
        let mut c = self.ctx.lock().unwrap();
        c.last_frame = Some(frame.clone());
        c.last_frame_at = Some(Instant::now());
        Ok(frame)
    }

    fn cached_frame(&self, max_age_secs: u64) -> Option<ScreenFrame> {
        let c = self.ctx.lock().unwrap();
        match (&c.last_frame, &c.last_frame_at) {
            (Some(f), Some(at)) if at.elapsed().as_secs() <= max_age_secs => Some(f.clone()),
            _ => None,
        }
    }

    fn res_note(&self, frame: &ScreenFrame) -> String {
        let mut note = if self.cfg.coord_space == "normalized" {
            "Coordinates: normalized 0..1000.\n".to_string()
        } else {
            format!(
                "Screenshot resolution: {}x{} pixels (X in 0..{}, Y in 0..{}).\n",
                frame.width, frame.height, frame.width, frame.height
            )
        };
        let displays = self.capture.displays();
        if displays.len() > 1 {
            note.push_str("Displays (virtual-desktop pixels, active frame origin ");
            note.push_str(&format!("{}):\n", frame.display_origin.0));
            for d in &displays {
                note.push_str(&format!(
                    "- display {} {}x{} at ({}, {}){}\n",
                    d.index,
                    d.width_px,
                    d.height_px,
                    d.origin.0,
                    d.origin.1,
                    if d.primary { " (primary)" } else { "" }
                ));
            }
            note.push_str(
                "Coordinates are virtual-desktop pixels; the attached frame shows the active display only.\n",
            );
        }
        let _ = frame.display_origin.1;
        note
    }

    /// Cancel the running task (if any) without joining it.
    pub fn cancel_current(&self) {
        // 停止：取消当前任务，并清空尚未执行的队列。精简结果因版本变化作废。
        self.soft_paused.store(false, Ordering::SeqCst);
        self.edit_active.store(false, Ordering::SeqCst);
        {
            let mut q = self.queue.lock().unwrap();
            q.items.clear();
            q.version = q.version.wrapping_add(1);
            q.compacting = false;
            q.running_text = None;
            q.running_norm = None;
        }
        let (cancel, task) = {
            let mut c = self.ctx.lock().unwrap();
            c.live_notes.clear();
            c.live_frames.clear();
            c.pending_final = None;
            c.ink_emitted = false;
            c.ink_this_utterance = false;
            c.ink_clear_pending = false;
            (
                c.cancel.clone(),
                c.task.take(),
            )
        };
        cancel.store(true, Ordering::SeqCst);
        if let Some(t) = task {
            t.abort();
        }
        self.executor.clear_overlays();
        // Stop within 10s of a learned execution counts as user rejection
        // of that mapping (same strike/evict path as a failed execution).
        if self.cfg.learned_memory {
            let learned_fail = {
                let mut c = self.ctx.lock().unwrap();
                match c.last_learned.take() {
                    Some((norm, at)) if at.elapsed() < std::time::Duration::from_secs(10) => {
                        Some(norm)
                    }
                    _ => None,
                }
            };
            if let Some(norm) = learned_fail {
                self.learned.record_fail(&norm);
            }
        }
    }

    pub fn is_running(&self) -> bool {
        let c = self.ctx.lock().unwrap();
        match &c.task {
            Some(t) => !t.is_finished(),
            None => false,
        }
    }

    /// 软暂停开关（原版 `set_soft_pause`）：冻结后续命令派发，不取消任务、
    /// 不丢弃积压；最终文本提交与 stop 时由宿主清标志放行。
    /// Unified dispatch gate: soft-pause keeps its 6s auto-release; the
    /// edit-mode hold has no auto-release (exit phrase/button or Stop via
    /// cancel_current clears it). Polls at 20ms, holding no locks.
    fn wait_dispatch_gate(&self) {
        loop {
            if self.edit_active.load(Ordering::SeqCst) {
                while self.edit_active.load(Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                continue;
            }
            wait_soft_pause_gate(&self.soft_paused);
            if !self.edit_active.load(Ordering::SeqCst) {
                return;
            }
        }
    }

    pub fn set_edit_active(&self, enabled: bool) {
        self.edit_active.store(enabled, Ordering::SeqCst);
        // Entering edit freezes agent dispatch; leaving releases the soft
        // hold so a running task resumes at the next step boundary.
        self.soft_paused.store(enabled, Ordering::SeqCst);
    }

    pub fn edit_active(&self) -> bool {
        self.edit_active.load(Ordering::SeqCst)
    }

    fn edit_frame(&self) -> ScreenFrame {
        self.cached_frame(10).unwrap_or_else(|| ScreenFrame {
            seq: 0,
            width: 1,
            height: 1,
            orig_width: 1,
            orig_height: 1,
            display_origin: (0, 0),
            display_index: 0,
            jpeg: Vec::new(),
            ts_str: String::new(),
        })
    }

    /// Type text verbatim at the current caret (edit mode dictation).
    /// Bypasses the model, the intent queue and TTL by construction;
    /// serialized whole-utterance against other edit commands.
    pub fn edit_type(&self, text: &str) -> Result<(), String> {
        if self.readonly_qa() {
            return Err("readonly_qa: edit commands are blocked".to_string());
        }
        if text.is_empty() {
            return Ok(());
        }
        let _gate = self.edit_gate.lock().unwrap();
        self.set_edit_active(true);
        let frame = self.edit_frame();
        let cmd = ActionCommand {
            verb: "type".to_string(),
            args: serde_json::json!({"text": text}),
            raw: format!("type {text}"),
        };
        let result = self.executor.execute(&cmd, &frame);
        self.history.log_actions(
            0,
            &cmd.raw,
            std::slice::from_ref(&result),
            None,
            None,
            None,
            None,
        );
        if result.ok {
            Ok(())
        } else {
            Err(result.error.clone())
        }
    }

    /// Execute a structured edit-navigation sequence at the caret.
    /// Navigation keys have no meaningful mapping on Android yet.
    pub fn edit_navigate(&self, nav: EditNav) -> Result<(), String> {
        if self.readonly_qa() {
            return Err("readonly_qa: edit commands are blocked".to_string());
        }
        if self.cfg.device_target == "android" {
            return Err("edit navigation is not supported on android".to_string());
        }
        let _gate = self.edit_gate.lock().unwrap();
        self.set_edit_active(true);
        let frame = self.edit_frame();
        // Absolute line targets verify the live line count first (Windows):
        // a missing target line is padded with newlines at the document
        // end so the caret genuinely lands on it; deleting a line beyond
        // the document is a no-op. Unverifiable cases keep keystroke flow.
        #[cfg(windows)]
        if !self.cfg.dry_run {
            match nav {
                EditNav::Line(n) => {
                    if let Some(total) = self.verified_line_count(&frame) {
                        if total < n {
                            let mut cmds = vec![nav_hotkey(&["ctrl", "end"])];
                            cmds.extend(nav_repeat(&nav_press("enter"), n - total));
                            return self.run_edit_cmds(cmds, &frame);
                        }
                    }
                }
                EditNav::DeleteLine(n) => {
                    if let Some(total) = self.verified_line_count(&frame) {
                        if total < n {
                            return Ok(());
                        }
                    }
                }
                _ => {}
            }
        }
        self.run_edit_cmds(edit_nav_commands(&nav), &frame)
    }

    /// Execute a partial-delete target (unit tail/head span, one
    /// positional character, or caret-relative counts). Line targets
    /// beyond the live document are a no-op (verified count, Windows).
    pub fn edit_delete(&self, spec: EditDelete) -> Result<(), String> {
        if self.readonly_qa() {
            return Err("readonly_qa: edit commands are blocked".to_string());
        }
        if self.cfg.device_target == "android" {
            return Err("edit navigation is not supported on android".to_string());
        }
        let _gate = self.edit_gate.lock().unwrap();
        self.set_edit_active(true);
        let frame = self.edit_frame();
        #[cfg(windows)]
        if !self.cfg.dry_run {
            let line_target = match spec {
                EditDelete::Span {
                    unit: EditUnit::Line,
                    unit_index,
                    ..
                } => Some(unit_index),
                EditDelete::CharAt {
                    unit: EditUnit::Line,
                    unit_index,
                    ..
                } => Some(unit_index),
                _ => None,
            };
            if let Some(n) = line_target {
                if let Some(total) = self.verified_line_count(&frame) {
                    if total < n {
                        return Ok(());
                    }
                }
            }
        }
        self.run_edit_cmds(edit_delete_commands(&spec), &frame)
    }

    fn run_edit_cmds(
        &self,
        cmds: Vec<ActionCommand>,
        frame: &ScreenFrame,
    ) -> Result<(), String> {
        for cmd in cmds {
            let result = self.executor.execute(&cmd, frame);
            self.history.log_actions(
                0,
                &cmd.raw,
                std::slice::from_ref(&result),
                None,
                None,
                None,
                None,
            );
            if !result.ok {
                return Err(result.error.clone());
            }
        }
        Ok(())
    }

    /// Count logical lines in the focused editable surface by copying the
    /// selection-to-end (Ctrl+Home, Ctrl+Shift+End, Ctrl+C) after saving
    /// and clearing the clipboard, then restoring it. Returns None when
    /// verification is unsafe/unavailable — callers fall back to plain
    /// keystroke navigation. Windows only.
    #[cfg(windows)]
    fn verified_line_count(&self, frame: &ScreenFrame) -> Option<usize> {
        if self.cfg.dry_run {
            return None;
        }
        let saved = match clipboard_snapshot() {
            Some(saved) => saved,
            None => {
                self.history
                    .log_error("edit-linecount", "skipped: clipboard snapshot unavailable");
                return None;
            }
        };
        let count = (|| {
            clipboard_clear();
            for cmd in [
                nav_hotkey(&["ctrl", "home"]),
                nav_hotkey(&["ctrl", "shift", "end"]),
                nav_hotkey(&["ctrl", "c"]),
            ] {
                if !self.executor.execute(&cmd, frame).ok {
                    self.history
                        .log_error("edit-linecount", "skipped: copy sequence step failed");
                    return None;
                }
            }
            // The editor may lag a beat after Ctrl+C before the copy
            // lands on the clipboard; retry briefly before giving up.
            let mut text_opt = clipboard_get_text();
            for _ in 0..5 {
                if text_opt.is_some() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
                text_opt = clipboard_get_text();
            }
            let text = match text_opt {
                Some(text) => text,
                None => {
                    self.history
                        .log_error("edit-linecount", "skipped: clipboard read failed");
                    return None;
                }
            };
            if text.chars().count() > 200_000 {
                self.history
                    .log_error("edit-linecount", "skipped: copied text too large");
                return None;
            }
            Some(count_lines(&text))
        })();
        clipboard_restore(&saved);
        count
    }

    pub fn set_soft_pause(&self, paused: bool) {
        self.soft_paused.store(paused, Ordering::SeqCst);
    }

    pub fn is_soft_paused(&self) -> bool {
        self.soft_paused.load(Ordering::SeqCst)
    }

    /// HUD pause. Queue mode drops every command that has not started.
    /// The running command is left alone; resume does not restore the cleared queue.
    pub fn set_hud_paused(&self, paused: bool) {
        self.hud_paused.store(paused, Ordering::SeqCst);
        self.soft_paused.store(paused, Ordering::SeqCst);
        if paused {
            self.clear_pending_queue();
        }
    }

    pub fn is_hud_paused(&self) -> bool {
        self.hud_paused.load(Ordering::SeqCst)
    }

    /// Higher capture resolution in drawing mode: selection coordinates
    /// are estimated from the downscaled frame, so a bigger frame means
    /// proportionally smaller grounding error on the physical screen.
    fn capture_edge(&self) -> u32 {
        if self.drawing_mode() {
            self.cfg.watch_max_edge.max(2560)
        } else {
            self.cfg.watch_max_edge
        }
    }

    pub fn set_drawing_mode(&self, on: bool) {
        self.drawing_mode.store(on, Ordering::SeqCst);
    }

    pub fn drawing_mode(&self) -> bool {
        self.drawing_mode.load(Ordering::SeqCst)
    }

    /// Save the recorded on-screen drawing as PNG under the history dir.
    pub fn save_drawing_png(&self) -> Result<String, String> {
        let dir = self.history.dir().join("drawings");
        std::fs::create_dir_all(&dir).map_err(|e| format!("保存目录创建失败: {e}"))?;
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let path = dir.join(format!("drawing-{ms}.png"));
        crate::drawing::export_png(&path)?;
        Ok(path.to_string_lossy().to_string())
    }

    /// Delete the current on-screen drawing (display ink + recording).
    pub fn delete_drawing(&self) {
        crate::drawing::clear();
        #[cfg(windows)]
        crate::overlay_windows::clear_all();
    }

    pub fn clear_pending_queue(&self) {
        let mut q = self.queue.lock().unwrap();
        if q.items.is_empty() {
            return;
        }
        q.items.clear();
        q.version = q.version.wrapping_add(1);
        q.compacting = false;
    }

    /// Record a live partial-speech / screen-change update arriving while a
    /// task may be running (upstream `push_live_stream_update`).
    pub fn push_live_update(&self, speech: Option<&str>, frame: Option<ScreenFrame>) {
        let mut c = self.ctx.lock().unwrap();
        if let Some(s) = speech.map(str::trim).filter(|s| !s.is_empty()) {
            c.live_notes.push(format!("Live partial speech: {s}"));
            if c.live_notes.len() > 8 {
                let excess = c.live_notes.len() - 8;
                c.live_notes.drain(..excess);
            }
        }
        if let Some(f) = frame {
            let dup = c
                .live_frames
                .last()
                .map(|last| last.jpeg == f.jpeg)
                .unwrap_or(false);
            if !dup {
                c.live_frames.push(f);
                if c.live_frames.len() > 24 {
                    let excess = c.live_frames.len() - 24;
                    c.live_frames.drain(..excess);
                }
            }
        }
    }

    /// Warm the provider KV/prefix cache for a likely imminent submit.
    /// Throttled; no-op while a task is running.
    pub fn maybe_prefill(&self, partial: &str) {
        if self.is_running() {
            return;
        }
        let now = Instant::now();
        {
            let mut c = self.ctx.lock().unwrap();
            if c.last_partial_text == partial {
                return;
            }
            if let Some(at) = c.last_prefill_at {
                if now.duration_since(at).as_secs() < 2 {
                    return;
                }
            }
            c.last_partial_text = partial.to_string();
            c.last_prefill_at = Some(now);
        }
        let llm = self.llm.clone();
        let memory = self.memory.clone();
        tokio::spawn(async move {
            let msgs = memory.lock().unwrap().messages();
            llm.prefill(msgs).await;
        });
    }

    /// Warm the provider prefix cache once at engine start (best effort;
    /// no-op outside a tokio runtime context).
    pub fn prefill_now(&self) {
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let llm = self.llm.clone();
        let memory = self.memory.clone();
        tokio::spawn(async move {
            let msgs = memory.lock().unwrap().messages();
            llm.prefill(msgs).await;
        });
    }

    pub fn set_interrupt_mode(&self, enabled: bool) {
        self.interrupt_mode.store(enabled, Ordering::SeqCst);
        if enabled {
            let mut q = self.queue.lock().unwrap();
            q.items.clear();
            q.version = q.version.wrapping_add(1);
            q.compacting = false;
        }
    }

    pub fn interrupt_mode(&self) -> bool {
        self.interrupt_mode.load(Ordering::SeqCst)
    }

    pub fn set_readonly_qa(&self, enabled: bool) {
        self.readonly_qa.store(enabled, Ordering::SeqCst);
    }

    pub fn readonly_qa(&self) -> bool {
        self.readonly_qa.load(Ordering::SeqCst)
    }

    fn fast_output(&self) -> String {
        crate::prompts::fast_output_text(
            self.cfg.local_checkpoint_enabled,
            self.readonly_qa(),
            self.grounder.enabled(),
        )
    }

    fn reply_prefix(&self, step_had_gui: bool) -> &'static str {
        if self.readonly_qa() || !step_had_gui {
            "问答："
        } else {
            "回复："
        }
    }

    /// Submit a full user goal. Interrupt mode cancels the running task; queue mode waits in line.
    pub fn submit_text(self: &Arc<Self>, text: &str, source: &str) -> Result<(), String> {
        let goal = text.trim().to_string();
        if goal.is_empty() {
            return Err("empty input text".to_string());
        }
        if source == "voice" && !crate::cmd_queue::voice_utterance_ready(&goal) {
            return Ok(());
        }
        // Ink lifecycle (upstream session parity): a new round wipes the
        // previous round's overlay ink — deferred to round start so ink from
        // a still-running task is not cleared mid-flight when this text queues.
        {
            let mut c = self.ctx.lock().unwrap();
            let recent_partial = c
                .last_partial_at
                .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(2));
            if should_auto_clear_ink(
                c.ink_emitted,
                c.ink_this_utterance,
                recent_partial,
                match_instant_clear(&goal),
            ) {
                c.ink_clear_pending = true;
            }
            c.ink_this_utterance = false;
        }
        // Final-speech clear fast path (upstream `instant_clear`): zero model
        // calls, bypasses the model-configured gate and the queue. Readonly
        // QA never takes it — the model path treats clear as a blocked verb.
        if !self.readonly_qa() && match_instant_clear(&goal) {
            if hud_pause_blocks(self.is_hud_paused(), source) {
                return Ok(());
            }
            if self.try_instant_clear(&goal, source) {
                return Ok(());
            }
        }
        // Whole-utterance open/show-desktop fast paths: deterministic
        // executor resolution with no screenshot or model round-trip.
        // Misses fall through to the normal model path untouched.
        if !self.readonly_qa() && !hud_pause_blocks(self.is_hud_paused(), source) {
            if let Some(keyword) = crate::window_activate::activate_keyword(&goal) {
                if self.try_activate_named_window(&keyword, &goal, source) {
                    return Ok(());
                }
                // 口令已是激活，但没有对上的已开窗口：停下，不改去启动程序。
                self.finish_activate_miss(&keyword, &goal, source);
                return Ok(());
            }
            if let Some(app_name) = fast_open_app_name(&goal) {
                if self.executor.try_open_app_fast(&app_name) {
                    let cmd = ActionCommand {
                        verb: "open_app".to_string(),
                        args: serde_json::json!({"text": app_name}),
                        raw: format!("open_app \"{app_name}\""),
                    };
                    let result = ActionResult::ok(&cmd);
                    self.finish_direct_command(&cmd, &result, &goal, source);
                    return Ok(());
                }
            } else if show_desktop_command(&goal) {
                let cmd = show_desktop_action(&self.cfg.device_target);
                if self.execute_direct_command(&cmd, &goal, source) {
                    return Ok(());
                }
            }
        }
        // User-correction feedback: a different command within 10s of a
        // learned execution counts against that mapping (3 strikes evict;
        // the next verified success re-learns the correct mapping).
        if self.cfg.learned_memory {
            let correction = {
                let c = self.ctx.lock().unwrap();
                match &c.last_learned {
                    Some((prev_norm, at))
                        if at.elapsed() < std::time::Duration::from_secs(10)
                            && *prev_norm != crate::cmd_queue::normalize_cmd(&goal) =>
                    {
                        Some(prev_norm.clone())
                    }
                    _ => None,
                }
            };
            if let Some(prev_norm) = correction {
                self.learned.record_fail(&prev_norm);
                self.ctx.lock().unwrap().last_learned = None;
            }
        }
        // Learned pairs: verified past successes consulted before the model
        // path (after handcrafted fast paths). Resolver miss falls through.
        if self.cfg.learned_memory
            && !self.readonly_qa()
            && !hud_pause_blocks(self.is_hud_paused(), source)
        {
            let norm = crate::cmd_queue::normalize_cmd(&goal);
            // Same recent-duplicate guard as the model-path intake: repeated
            // finals of one utterance must not each execute the learned pair.
            let recent_dup = {
                let q = self.queue.lock().unwrap();
                q.recent_norm.as_deref() == Some(norm.as_str())
                    && q.recent_at
                        .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(8))
            };
            if !recent_dup {
              if let Some(pair) = self.learned.lookup(&norm) {
                let verb = pair.verb.clone();
                let arg = pair.arg.clone();
                let mut consumed = false;
                match verb.as_str() {
                    "open_app" if self.executor.try_open_app_fast(&arg) => {
                        let cmd = ActionCommand {
                            verb: "open_app".to_string(),
                            args: serde_json::json!({"text": arg.clone()}),
                            raw: format!("open_app \"{arg}\""),
                        };
                        let result = ActionResult::ok(&cmd);
                        self.finish_direct_command(&cmd, &result, &goal, source);
                        consumed = true;
                    }
                    "open_url" => {
                        let cmd = ActionCommand {
                            verb: "open_url".to_string(),
                            args: serde_json::json!({"text": arg.clone()}),
                            raw: format!("open_url \"{arg}\""),
                        };
                        if self.execute_direct_command(&cmd, &goal, source) {
                            consumed = true;
                        }
                    }
                    _ => {}
                }
                if consumed {
                    self.learned.record_hit(&norm);
                    self.ctx.lock().unwrap().last_learned = Some((norm.clone(), Instant::now()));
                    return Ok(());
                }
                self.learned.record_fail(&norm);
              }
            }
        }
        if !model_configured(&self.vision_model()) {
            self.emit_step("请先设置模型", None);
            return Ok(());
        }
        if hud_pause_blocks(self.is_hud_paused(), source) {
            return Ok(());
        }
        // Voice-active arbitration: a final that lands while the user is
        // speaking (recent partial) and a task is running waits in the
        // pending slot for a step-boundary decision instead of cancelling
        // mid-step (interrupt) or queueing behind the whole task (queue).
        // Typed/phone commands keep their existing semantics below.
        if source == "voice" && self.is_running() {
            let recent_speech = self
                .ctx
                .lock()
                .unwrap()
                .last_partial_at
                .map(|t| t.elapsed() < std::time::Duration::from_secs(2))
                .unwrap_or(false);
            if recent_speech {
                let pending = PendingIntent {
                    text: goal.clone(),
                    source: source.to_string(),
                    enqueued_at: Instant::now(),
                    gen: self.goal_gen.load(Ordering::SeqCst),
                };
                self.ctx.lock().unwrap().pending_final = Some(pending);
                self.history.log_user_input(&goal, source);
                self.emit(EngineEvent::user_input(goal));
                return Ok(());
            }
        }
        let now = Instant::now();
        if self.interrupt_mode() {
            // Same duplicate guards as queue mode (echo window, same-as-
            // running, recent-same within 8s): sequential finals of one
            // utterance (stream + offline) must not each start a goal.
            let intake = {
                let q = self.queue.lock().unwrap();
                crate::cmd_queue::classify(
                    &goal,
                    q.running_norm.as_deref(),
                    &q.items,
                    q.recent_norm.as_deref(),
                    q.recent_at,
                    q.last_reply.as_deref(),
                    q.last_reply_at,
                    now,
                )
            };
            if intake == crate::cmd_queue::Intake::Drop {
                return Ok(());
            }
            if self.is_running() {
                self.cancel_current();
            }
            self.start_goal(goal, source.to_string());
            return Ok(());
        }
        let intake = {
            let q = self.queue.lock().unwrap();
            crate::cmd_queue::classify(
                &goal,
                q.running_norm.as_deref(),
                &q.items,
                q.recent_norm.as_deref(),
                q.recent_at,
                q.last_reply.as_deref(),
                q.last_reply_at,
                now,
            )
        };
        match intake {
            crate::cmd_queue::Intake::Drop => return Ok(()),
            crate::cmd_queue::Intake::Replace { id } => {
                let mut q = self.queue.lock().unwrap();
                if let Some(item) = q.items.iter_mut().find(|item| item.id == id) {
                    item.text = goal.clone();
                    item.norm = crate::cmd_queue::normalize_cmd(&goal);
                    item.source = source.to_string();
                    item.enqueued_at = now;
                }
                q.version = q.version.wrapping_add(1);
                let summary = queue_summary(&q.items);
                drop(q);
                self.emit_step(&summary, None);
                return Ok(());
            }
            crate::cmd_queue::Intake::Enqueue => {
                let mut q = self.queue.lock().unwrap();
                let id = q.next_id;
                q.next_id += 1;
                q.items.push(crate::cmd_queue::QueueItem {
                    id,
                    text: goal.clone(),
                    source: source.to_string(),
                    norm: crate::cmd_queue::normalize_cmd(&goal),
                    enqueued_at: now,
                });
                q.version = q.version.wrapping_add(1);
                let summary = queue_summary(&q.items);
                let pending = q.items.len();
                drop(q);
                self.history.log_user_input(&goal, source);
                self.emit(EngineEvent::user_input(goal));
                self.emit_step(&summary, None);
                self.maybe_compact(pending);
                return Ok(());
            }
            crate::cmd_queue::Intake::Start => {}
        }
        self.start_goal(goal, source.to_string());
        Ok(())
    }

    /// Execute a final-speech clear command directly (no model call, no
    /// queue). Returns false when execution fails so the caller falls
    /// through to the normal model path.
    /// Record a direct (no-model) command success: user input, recent
    /// dedup registration, action log, memory pair, step echo, done event.
    fn finish_direct_command(
        &self,
        cmd: &ActionCommand,
        result: &ActionResult,
        goal: &str,
        source: &str,
    ) {
        // Deferred ink wipe from submit time applies here too, so direct
        // rounds (fast open / show desktop) also retire the previous ink.
        let pending_ink_clear = {
            let mut c = self.ctx.lock().unwrap();
            let p = c.ink_clear_pending;
            c.ink_clear_pending = false;
            if p {
                c.ink_emitted = false;
            }
            p
        };
        if pending_ink_clear {
            self.executor.clear_overlays();
        }
        if cmd.verb == "clear" {
            self.ctx.lock().unwrap().ink_emitted = false;
        }
        self.history.log_user_input(goal, source);
        self.emit(EngineEvent::user_input(goal.to_string()));
        {
            let mut q = self.queue.lock().unwrap();
            q.recent_norm = Some(crate::cmd_queue::normalize_cmd(goal));
            q.recent_at = Some(Instant::now());
        }
        self.history.log_actions(
            0,
            &cmd.raw,
            std::slice::from_ref(result),
            None,
            None,
            None,
            None,
        );
        {
            let mut mem = self.memory.lock().unwrap();
            mem.append_user(
                &format!("[MODE: FAST_ACTION]\nUser request ({source}): {goal}"),
                Vec::new(),
                "goal_direct_command",
            );
            mem.append_assistant(&cmd.raw, "goal_direct_command_reply");
        }
        let spoken_reply = if cmd.verb == "open_app" {
            let spoken = cmd.arg_str("text").unwrap_or(goal);
            let line = crate::window_activate::opened_reply(spoken);
            self.emit_step(&line, None);
            Some(line)
        } else if cmd.verb == "activate_window" {
            let spoken = cmd.arg_str("text").unwrap_or(goal);
            let line = format!("回复：已激活{spoken}");
            self.emit_step(&line, None);
            Some(line)
        } else {
            self.emit_step(&cmd.raw, None);
            None
        };
        if let Some(text) = task_done_event_text(true, spoken_reply.as_deref(), &EndReason::Done) {
            self.emit(EngineEvent::done(text));
        }
    }

    /// Execute one deterministic command directly (no screenshot, no model)
    /// and record it like an instant command. False falls through to the
    /// normal model path.
    fn execute_direct_command(&self, cmd: &ActionCommand, goal: &str, source: &str) -> bool {
        let frame = self.edit_frame();
        self.wait_dispatch_gate();
        let result = self.executor.execute(cmd, &frame);
        if !result.ok {
            return false;
        }
        self.finish_direct_command(cmd, &result, goal, source);
        true
    }

    fn try_activate_named_window(&self, keyword: &str, goal: &str, source: &str) -> bool {
        if !self.executor.try_activate_window(keyword) {
            return false;
        }
        let cmd = ActionCommand {
            verb: "activate_window".to_string(),
            args: serde_json::json!({"text": keyword}),
            raw: format!("activate_window \"{keyword}\""),
        };
        let result = ActionResult::ok(&cmd);
        self.finish_direct_command(&cmd, &result, goal, source);
        true
    }

    fn finish_activate_miss(&self, keyword: &str, goal: &str, source: &str) {
        self.history.log_user_input(goal, source);
        self.emit(EngineEvent::user_input(goal.to_string()));
        let line = format!("回复：没有找到正在运行的{keyword}");
        self.emit_step(&line, None);
        if let Some(text) = task_done_event_text(true, Some(&line), &EndReason::Done) {
            self.emit(EngineEvent::done(text));
        }
    }

    fn try_instant_clear(&self, goal: &str, source: &str) -> bool {
        let target = self.cfg.device_target.clone();
        let Some(cmd) = match_instant_partial_prep(goal, &target) else {
            return false;
        };
        if cmd.verb != "clear" {
            return false;
        }
        self.execute_direct_command(&cmd, goal, source)
    }

    fn start_goal(self: &Arc<Self>, goal: String, source: String) {
        let cancel = {
            let mut c = self.ctx.lock().unwrap();
            c.cancel = Arc::new(AtomicBool::new(false));
            c.live_notes.clear();
            c.live_frames.clear();
            c.early_count = 0;
            c.last_early_len = 0;
            c.spec_inflight = false;
            c.spec_llm_count = 0;
            c.instant_history.clear();
            c.cancel.clone()
        };
        {
            let mut q = self.queue.lock().unwrap();
            q.running_text = Some(goal.clone());
            q.running_norm = Some(crate::cmd_queue::normalize_cmd(&goal));
            q.goal_started = Some(Instant::now());
        }
        self.history.log_user_input(&goal, &source);
        self.emit(EngineEvent::user_input(goal.clone()));
        let engine = self.clone();
        let gen = self.goal_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let handle = tokio::spawn(async move {
            engine.run_goal(goal, source, cancel, gen).await;
        });
        self.ctx.lock().unwrap().task = Some(handle);
    }

    fn maybe_compact(self: &Arc<Self>, pending: usize) {
        let (avg, rtt, version, snapshot) = {
            let q = self.queue.lock().unwrap();
            if q.compacting {
                return;
            }
            let avg = if q.cmd_ms.is_empty() {
                None
            } else {
                Some(q.cmd_ms.iter().sum::<f64>() / q.cmd_ms.len() as f64)
            };
            (avg, q.model_rtt_ms, q.version, q.items.clone())
        };
        if !crate::cmd_queue::should_compact(pending, avg, rtt) {
            return;
        }
        {
            let mut q = self.queue.lock().unwrap();
            q.compacting = true;
        }
        let engine = self.clone();
        tokio::spawn(async move {
            engine.run_compact(version, snapshot).await;
        });
    }

    async fn run_compact(self: Arc<Self>, version: u64, snapshot: Vec<crate::cmd_queue::QueueItem>) {
        let mut lines = String::from(
            "Return JSON only: {\"keep\":[ids in execution order]}. Keep commands that are still needed. Drop a later command only when an earlier queued command already covers it.\n",
        );
        for item in &snapshot {
            lines.push_str(&format!("{}: {}\n", item.id, item.text));
        }
        let messages = vec![json!({"role": "user", "content": lines})];
        let started = Instant::now();
        let result = self.llm.reflect_low_thinking(messages).await;
        let elapsed = started.elapsed().as_secs_f64() * 1000.0;
        {
            let mut q = self.queue.lock().unwrap();
            q.model_rtt_ms = Some(elapsed);
            q.compacting = false;
            if q.version != version {
                return;
            }
            let Ok((text, _, _)) = result else {
                return;
            };
            let Some(keep) = parse_keep_ids(&text) else {
                return;
            };
            let Some(next) = crate::cmd_queue::apply_keep_ids(&q.items, &keep) else {
                return;
            };
            if next.len() != q.items.len() {
                let dropped: Vec<String> = q
                    .items
                    .iter()
                    .filter(|item| !keep.contains(&item.id))
                    .map(|item| item.text.clone())
                    .collect();
                q.items = next;
                q.version = q.version.wrapping_add(1);
                drop(q);
                if !dropped.is_empty() {
                    self.emit_step(&format!("队列已精简，去掉：{}", dropped.join("；")), None);
                }
            }
        }
    }

    fn note_model_rtt(&self, ms: f64) {
        self.queue.lock().unwrap().model_rtt_ms = Some(ms);
    }

    fn finish_running_goal(self: &Arc<Self>, stopped: bool, gen: u64) {
        if self.goal_gen.load(Ordering::SeqCst) != gen {
            return;
        }
        let ttl = std::time::Duration::from_secs(self.cfg.intent_ttl_s.max(1));
        // Pending intent is taken before the queue lock (lock order stays
        // queue-free here) and dropped when stopped: stop kills pendings.
        let pending_take = self.ctx.lock().unwrap().pending_final.take();
        let mut expired: Vec<String> = Vec::new();
        let next_pair: Option<(String, String)> = {
            let mut q = self.queue.lock().unwrap();
            if let Some(started) = q.goal_started.take() {
                q.cmd_ms.push(started.elapsed().as_secs_f64() * 1000.0);
                if q.cmd_ms.len() > 8 {
                    q.cmd_ms.remove(0);
                }
            }
            q.recent_norm = q.running_norm.take();
            q.recent_at = Some(Instant::now());
            q.running_text = None;
            if stopped || self.hud_paused.load(Ordering::SeqCst) {
                q.items.clear();
                q.version = q.version.wrapping_add(1);
                None
            } else {
                // Pending (spoken, present-tense) wins over the FIFO queue
                // in both modes; queue items still only drain in queue mode.
                let mut chosen: Option<(String, String)> = None;
                if let Some(p) = pending_take {
                    if p.gen == gen && p.enqueued_at.elapsed() <= ttl {
                        chosen = Some((p.text, p.source));
                    } else {
                        expired.push(p.text);
                    }
                }
                if chosen.is_none() && !self.interrupt_mode() {
                    let (fresh, stale) =
                        crate::cmd_queue::pop_fresh_front(&mut q.items, Instant::now(), ttl);
                    expired.extend(stale);
                    if let Some(item) = fresh {
                        chosen = Some((item.text, item.source));
                    }
                }
                if chosen.is_some() || !expired.is_empty() {
                    q.version = q.version.wrapping_add(1);
                }
                chosen
            }
        };
        for t in &expired {
            self.emit_step(&format!("已过期跳过：{t}"), None);
            self.history.log_error("intent_expired", t);
        }
        if !stopped && self.memory.lock().unwrap().needs_prefill() {
            self.prefill_now();
            self.memory.lock().unwrap().mark_prefilled();
        }
        if !stopped {
            let pending_len = self.queue.lock().unwrap().items.len();
            if pending_len >= 2 {
                self.maybe_compact(pending_len);
            }
        }
        if let Some((text, source)) = next_pair {
            self.start_goal(text, source);
        }
    }

    fn task_running(&self) -> bool {
        self.is_running()
    }

    /// Speculative partial-speech handling (upstream `submit_partial_speech`
    /// + session partial gates).
    pub async fn submit_partial_speech(
        self: &Arc<Self>,
        partial_text: &str,
        allow_instant_match: bool,
    ) -> PartialOutcome {
        let text = partial_text.trim();
        if !text.is_empty() {
            self.ctx.lock().unwrap().last_partial_at = Some(Instant::now());
        }
        if !self.cfg.early_action_on_partial || text.is_empty() {
            return PartialOutcome::Skipped {
                reason: "disabled_or_empty".to_string(),
            };
        }
        // 1) Zero-LLM instant fast-path.
        if allow_instant_match && !self.readonly_qa() {
            if let Some(keyword) = crate::window_activate::activate_keyword(text) {
                let sig = format!("activate_window:{keyword}");
                if self.ctx.lock().unwrap().instant_history.contains(&sig) {
                    return PartialOutcome::AlreadyActed {
                        verb: "activate_window".to_string(),
                    };
                }
                if self.is_hud_paused() {
                    return PartialOutcome::Skipped {
                        reason: "hud_paused".to_string(),
                    };
                }
                self.wait_dispatch_gate();
                if self.executor.try_activate_window(&keyword) {
                    {
                        let mut c = self.ctx.lock().unwrap();
                        c.early_count += 1;
                        c.instant_history.insert(sig);
                    }
                    {
                        let mut q = self.queue.lock().unwrap();
                        q.recent_norm = Some(crate::cmd_queue::normalize_cmd(text));
                        q.recent_at = Some(Instant::now());
                    }
                    self.emit_step(&format!("回复：已激活{keyword}"), None);
                    return PartialOutcome::InstantActed {
                        verb: "activate_window".to_string(),
                    };
                }
                return PartialOutcome::Skipped {
                    reason: "activate miss".to_string(),
                };
            }
            let target = self.cfg.device_target.clone();
            if let Some(cmd) = match_instant_partial_prep(text, &target) {
                // Duplicate-partial guard: same instant command already
                // executed for this utterance (growing partial texts each
                // match the same alias). Hosts must not fall through to
                // resending it as a textual command.
                let sig = cmd.signature();
                if self.ctx.lock().unwrap().instant_history.contains(&sig) {
                    return PartialOutcome::AlreadyActed { verb: cmd.verb };
                }
                let frame = self
                    .cached_frame(10)
                    .or_else(|| self.capture_fresh(self.capture_edge(), self.cfg.jpeg_quality).ok())
                    .unwrap_or_else(|| ScreenFrame {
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
                self.wait_dispatch_gate();
                let result = self.executor.execute(&cmd, &frame);
                if result.ok {
                    {
                        let mut c = self.ctx.lock().unwrap();
                        c.early_count += 1;
                        c.instant_history.insert(sig);
                    }
                    {
                        // Register as recent so a following final of the
                        // same utterance dedups in both queue modes.
                        let mut q = self.queue.lock().unwrap();
                        q.recent_norm = Some(crate::cmd_queue::normalize_cmd(text));
                        q.recent_at = Some(Instant::now());
                    }
                    self.history.log_actions(
                        0,
                        &cmd.raw,
                        std::slice::from_ref(&result),
                        None,
                        None,
                        None,
                        None,
                    );
                    if cmd.verb == "open_app" {
                        let spoken = fast_open_app_name(text)
                            .unwrap_or_else(|| cmd.arg_str("text").unwrap_or(text).to_string());
                        self.emit_step(&crate::window_activate::opened_reply(&spoken), None);
                    }
                    return PartialOutcome::InstantActed { verb: cmd.verb };
                }
                return PartialOutcome::Skipped {
                    reason: format!("instant failed: {}", result.error),
                };
            }
        }
        // 2) Task already running: record as live note for the next step.
        if self.task_running() {
            self.push_live_update(Some(text), None);
            return PartialOutcome::QueuedAsNote;
        }
        // 3) Gates (session partial policy).
        {
            let c = self.ctx.lock().unwrap();
            if c.early_count >= self.cfg.early_action_max_per_utterance {
                return PartialOutcome::Skipped {
                    reason: "max_per_utterance".to_string(),
                };
            }
        }
        let cleaned_len = text
            .trim_matches(|c: char| matches!(c, '。' | '，' | '！' | '？' | ',' | '.' | '!' | '?' | '…' | '~' | '～' | '、' | ' '))
            .chars()
            .count();
        let first = self.ctx.lock().unwrap().early_count == 0;
        let min_len = if first {
            self.cfg.early_action_min_chars.max(5)
        } else {
            self.cfg.early_action_min_chars
        };
        if cleaned_len < min_len || is_incomplete_partial_prefix(text) {
            return PartialOutcome::Skipped {
                reason: "too_short_or_incomplete".to_string(),
            };
        }
        if !first {
            let last_len = self.ctx.lock().unwrap().last_early_len;
            if cleaned_len.saturating_sub(last_len) < 4 {
                return PartialOutcome::Skipped {
                    reason: "insufficient_growth".to_string(),
                };
            }
        }
        // 3b) One in-flight speculation at a time, at most one LLM
        // speculation per utterance (partials arrive every ~250ms;
        // without this guard concurrent speculative calls pile up and
        // compete with the final submit).
        {
            let mut c = self.ctx.lock().unwrap();
            if c.spec_inflight {
                return PartialOutcome::Skipped {
                    reason: "speculation_inflight".to_string(),
                };
            }
            if c.spec_llm_count >= 2 {
                return PartialOutcome::Skipped {
                    reason: "speculation_cap".to_string(),
                };
            }
            c.spec_llm_count += 1;
            c.spec_inflight = true;
        }
        let _spec_guard = SpecGuard(&self.ctx);
        // 4) One speculative LLM step on an ephemeral probe.
        let frame = match self
            .cached_frame(3)
            .or_else(|| self.capture_fresh(self.capture_edge(), self.cfg.jpeg_quality).ok())
        {
            Some(f) => f,
            None => {
                return PartialOutcome::Skipped {
                    reason: "capture_failed".to_string(),
                }
            }
        };
        let prompt = format!(
            "[MODE: FAST_ACTION]\nTimestamp: {}\nTrigger: partial_speech (live streaming audio + screen — user is still speaking)\nPartial utterance so far: {text}\n{}Evaluate the live partial speech together with the current screen and ongoing conversation. If an immediate response is warranted right now, emit ONE safe action (`say \"...\"` for a timely reply, or a reversible prep action like `open_app`, `open_url`, `scroll`, `click`). Emit `noop` if still incomplete, nothing needs action yet, or the intent is destructive/irreversible.\n{}",
            crate::capture::ts_now(),
            self.res_note(&frame),
            self.fast_output()
        );
        let messages = self
            .memory
            .lock()
            .unwrap()
            .messages_with_ephemeral_user(&prompt, std::slice::from_ref(&frame));
        let (tx, mut rx) = mpsc::channel::<String>(32);
        let llm = self.llm.clone();
        let send_task = tokio::spawn(async move { llm.stream_fast_action(messages, tx).await });
        let mut buffer = String::new();
        let mut first_cmd: Option<ActionCommand> = None;
        while let Some(chunk) = rx.recv().await {
            buffer.push_str(&chunk);
            if let Some(pos) = buffer.find('\n') {
                let line: String = buffer.drain(..=pos).collect();
                first_cmd = parse_action_line(line.trim());
                break;
            }
        }
        send_task.abort();
        let _ = send_task.await;
        let Some(cmd) = first_cmd else {
            return PartialOutcome::Skipped {
                reason: "no_complete_action".to_string(),
            };
        };
        if cmd.verb == "noop" || !EARLY_SAFE_VERBS.contains(&cmd.verb.as_str()) {
            return PartialOutcome::Skipped {
                reason: format!("unsafe_or_noop: {}", cmd.verb),
            };
        }
        if self.readonly_qa() && !readonly_allows_verb(&cmd.verb) {
            return PartialOutcome::Skipped {
                reason: "readonly_qa".to_string(),
            };
        }
        if cmd.verb == "say" {
            if let Some(t) = cmd.arg_str("text") {
                if !t.is_empty() {
                    self.emit_step(&format!("{}{t}", self.reply_prefix(false)), None);
                }
            }
            let mut c = self.ctx.lock().unwrap();
            c.early_count += 1;
            c.last_early_len = cleaned_len;
            return PartialOutcome::EarlyActed { verb: cmd.verb };
        }
        self.wait_dispatch_gate();
        let result = self.executor.execute(&cmd, &frame);
        if !result.ok {
            return PartialOutcome::Skipped {
                reason: format!("speculative execute failed: {}", result.error),
            };
        }
        // Capture post-action frame as the next task's initial frame.
        if let Ok(after) = self.capture_fresh(self.capture_edge(), self.cfg.jpeg_quality) {
            self.ctx.lock().unwrap().pending_initial = Some(after);
        }
        {
            let mut c = self.ctx.lock().unwrap();
            c.early_count += 1;
            c.last_early_len = cleaned_len;
        }
        PartialOutcome::EarlyActed { verb: cmd.verb }
    }

    fn drain_live(&self) -> (Vec<String>, Vec<ScreenFrame>) {
        let mut c = self.ctx.lock().unwrap();
        let notes = std::mem::take(&mut c.live_notes);
        let mut frames = std::mem::take(&mut c.live_frames);
        if frames.len() > 3 {
            frames.drain(..frames.len() - 3);
        }
        (notes, frames)
    }

    async fn stream_turn(
        self: &Arc<Self>,
        messages: Vec<Value>,
        cancel: &Arc<AtomicBool>,
        frame: &ScreenFrame,
    ) -> TurnOutcome {
        let (tx, mut rx) = mpsc::channel::<String>(64);
        let llm = self.llm.clone();
        let send_task = tokio::spawn(async move { llm.stream_fast_action(messages, tx).await });
        // Executor worker (upstream shape): the streaming task only parses
        // lines and enqueues commands; execution runs concurrently on this
        // FIFO worker so slow verbs overlap continued generation.
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<ActionCommand>();
        let worker_engine = self.clone();
        let worker_frame = frame.clone();
        let worker_cancel = cancel.clone();
        let worker_handle = tokio::spawn(async move {
            let mut worker_outcome = TurnOutcome::default();
            let checkpoint_enabled = worker_engine.cfg.local_checkpoint_enabled
                && !worker_engine.cfg.dry_run
                && worker_engine.cfg.device_target != "android";
            let mut batch_aborted = false;
            while let Some(cmd) = cmd_rx.recv().await {
                if worker_cancel.load(Ordering::SeqCst) {
                    continue;
                }
                if batch_aborted {
                    continue;
                }
                let expects_change = checkpoint_enabled && checkpoint_expects_change(&cmd);
                let base_thumb = if expects_change {
                    worker_engine.thumb_hash()
                } else {
                    None
                };
                let verb = cmd.verb.clone();
                worker_engine.execute_fast_line(
                    cmd,
                    &worker_frame,
                    &mut worker_outcome,
                    &worker_cancel,
                );
                if expects_change && !worker_engine.wait_thumb_change(base_thumb, &worker_cancel) {
                    batch_aborted = true;
                    worker_outcome.batch_aborted = true;
                    worker_engine.history.log_error(
                        "checkpoint",
                        &format!("batch aborted after {verb}: screen unchanged"),
                    );
                }
            }
            worker_outcome
        });
        let mut buffer = String::new();
        let mut outcome = TurnOutcome::default();
        let mut aborted = false;
        let mut stall = false;
        loop {
            tokio::select! {
                biased;
                _ = async { loop { if cancel.load(Ordering::SeqCst) { break; } tokio::time::sleep(std::time::Duration::from_millis(20)).await; } } => {
                    aborted = true;
                    break;
                }
                chunk = rx.recv() => {
                    match chunk {
                        Some(content) => {
                            buffer.push_str(&content);
                            while let Some(pos) = buffer.find('\n') {
                                let line: String = buffer.drain(..=pos).collect();
                                let line = line.trim().to_string();
                                if line.is_empty() { continue; }
                                let Some(cmd) = parse_action_line(&line) else { continue; };
                                outcome.raw_lines.push(line.clone());
                                outcome.signatures.push(cmd.signature());
                                let stop_after = matches!(cmd.verb.as_str(), "done" | "escalate")
                                    || ((cmd.verb == "recall_history" || cmd.verb == "run_bash")
                                        && !self.readonly_qa());
                                if cmd.verb == "done" {
                                    outcome.done = true;
                                }
                                if cmd.verb == "escalate"
                                    || ((cmd.verb == "recall_history" || cmd.verb == "run_bash")
                                        && !self.readonly_qa())
                                {
                                    outcome.escalated = true;
                                }
                                let _ = cmd_tx.send(cmd);
                                if stop_after {
                                    outcome.stop_streaming = true;
                                }
                                if outcome.stop_streaming { break; }
                            }
                            if outcome.stop_streaming { break; }
                        }
                        None => break,
                    }
                }
                // 与 llm 层单次读流等待对齐。思考阶段可能超过 25 秒才吐出动作正文。
                _ = tokio::time::sleep(std::time::Duration::from_secs(60)) => {
                    stall = true;
                    break;
                }
            }
        }
        if stall {
            send_task.abort();
            outcome.stream_error = Some("model stream stall timeout (60s)".to_string());
        }
        if aborted {
            send_task.abort();
        }
        // Flush trailing partial line.
        if !aborted && !stall && !outcome.stop_streaming {
            let rest = buffer.trim().to_string();
            if !rest.is_empty() {
                if let Some(cmd) = parse_action_line(&rest) {
                    outcome.raw_lines.push(rest.clone());
                    outcome.signatures.push(cmd.signature());
                    if cmd.verb == "done" {
                        outcome.done = true;
                    }
                    if cmd.verb == "escalate"
                        || ((cmd.verb == "recall_history" || cmd.verb == "run_bash")
                            && !self.readonly_qa())
                    {
                        outcome.escalated = true;
                    }
                    let _ = cmd_tx.send(cmd);
                }
            }
        }
        // Drain the executor worker into the outcome (bounded wait: a stuck
        // verb must not hang the step forever).
        drop(cmd_tx);
        // No timeout-abort: executor calls are synchronous and cannot be
        // interrupted mid-flight, so discarding a slow worker's outcome
        // only loses results (observed: a >10s open_app search discarded
        // its result and reflection then repeated the launch). Cancelled
        // workers skip queued commands via the cancel flag and still
        // finish promptly; stop paths clear the edit hold releasing gates.
        let worker_outcome = worker_handle.await.ok();
        if let Some(w) = worker_outcome {
            outcome.batch_aborted = w.batch_aborted;
            if w.batch_aborted {
                outcome.signatures.truncate(w.commands.len());
            }
            outcome.commands = w.commands;
            outcome.results = w.results;
            outcome.any_gui |= w.any_gui;
            outcome.any_overlay |= w.any_overlay;
            outcome.had_error |= w.had_error;
            outcome.noop |= w.noop;
            outcome.say_emitted = w.say_emitted;
        }
        let send_result = send_task.await;
        if !aborted && !stall {
            if let Ok(Ok(o)) = send_result {
                outcome.ttft_ms = o.ttft_ms;
                outcome.usage = o.usage;
            } else if let Ok(Err(e)) = send_result {
                outcome.stream_error = Some(e);
            }
        }
        outcome.cancelled = aborted || cancel.load(Ordering::SeqCst);
        outcome
    }

    /// Execute one already-parsed action line on the worker task (FIFO).
    /// Parsing, raw-line recording and stop-streaming classification happen
    /// on the streaming task so execution overlaps model generation.
    fn execute_fast_line(
        &self,
        mut cmd: ActionCommand,
        frame: &ScreenFrame,
        out: &mut TurnOutcome,
        cancel: &AtomicBool,
    ) {
        // click_desc: resolve coordinates via the local grounder, then fall
        // through as a plain click. Failure records an error result so the
        // model re-plans with explicit coordinates next round.
        if cmd.verb == "click_desc" {
            let desc = cmd.arg_str("text").unwrap_or("").to_string();
            match self.grounder.locate(&frame.jpeg, frame.width, frame.height, &desc) {
                Ok((gx, gy)) => {
                    let (cx, cy) = if self.cfg.coord_space == "normalized" {
                        (
                            (gx / frame.width.max(1) as f64 * 1000.0).round() as i64,
                            (gy / frame.height.max(1) as f64 * 1000.0).round() as i64,
                        )
                    } else {
                        (gx.round() as i64, gy.round() as i64)
                    };
                    cmd.verb = "click".to_string();
                    cmd.args["x"] = serde_json::json!(cx);
                    cmd.args["y"] = serde_json::json!(cy);
                }
                Err(e) => {
                    out.results
                        .push(ActionResult::err(&cmd, format!("local grounding failed: {e}")));
                    out.commands.push(cmd);
                    return;
                }
            }
        }
        match cmd.verb.as_str() {
            "done" => {
                out.results.push(ActionResult::ok(&cmd));
                out.done = true;
                out.stop_streaming = true;
            }
            "say" => {
                out.results.push(ActionResult::ok(&cmd));
                // Speak as soon as the line executes instead of waiting for
                // the whole step to finish generating; only the first say
                // in a step speaks (step-end dedup via `say_emitted`).
                if out.say_emitted.is_none() {
                    if let Some(t) = cmd.arg_str("text") {
                        if !t.trim().is_empty() {
                            let line = format!("{}{}", self.reply_prefix(out.any_gui), t);
                            self.emit_step(&line, None);
                            out.say_emitted = Some(line);
                        }
                    }
                }
            }
            "noop" => {
                out.results.push(ActionResult::ok(&cmd));
                out.noop = true;
            }
            "escalate" => {
                out.results.push(ActionResult::ok(&cmd));
                out.escalated = true;
                out.stop_streaming = true;
            }
            "wait" => {
                // 原版 worker 的可中断等待：钳到 2.5s 且可被取消打断，
                // 不再整段 sleep（取代/停止时立刻收尾走完流式收尾）。
                self.wait_dispatch_gate();
                let ms = cmd.arg_i64("ms").unwrap_or(0).clamp(50, 2500);
                // Interruptible wait: fresh live speech notes end the wait
                // immediately (peek only — notes are still consumed via
                // drain_live on the next step).
                let deadline = Instant::now() + std::time::Duration::from_millis(ms as u64);
                while !wait_should_stop(
                    cancel.load(Ordering::SeqCst),
                    !self.ctx.lock().unwrap().live_notes.is_empty(),
                    Instant::now() >= deadline,
                ) {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                out.results.push(ActionResult::ok(&cmd));
            }
            "recall_history" | "run_bash" if self.readonly_qa() => {
                out.results.push(ActionResult::ok(&cmd));
            }
            "recall_history" | "run_bash" => {
                // Slow tools belong to reflection; in FAST treat as escalate.
                out.results.push(ActionResult::ok(&cmd));
                out.escalated = true;
                out.stop_streaming = true;
            }
            _ => {
                if self.readonly_qa() && !readonly_allows_verb(&cmd.verb) {
                    out.results.push(ActionResult::ok(&cmd));
                    out.commands.push(cmd);
                    return;
                }
                if let Some((x, y)) = cursor_badge_point(&cmd) {
                    self.executor.show_cursor_at(frame, x, y);
                }
                self.wait_dispatch_gate();
                let result = self.executor.execute(&cmd, frame);
                if result.ok && matches!(cmd.verb.as_str(), "open_app" | "open_url") {
                    if let Some(arg) = cmd.arg_str("text") {
                        let mut c = self.ctx.lock().unwrap();
                        if c.learn_candidate.is_none() {
                            c.learn_candidate = Some((cmd.verb.clone(), arg.to_string()));
                        }
                    }
                }
                if result.ok && is_overlay_ink(&cmd) {
                    let mut c = self.ctx.lock().unwrap();
                    c.ink_emitted = true;
                    c.ink_this_utterance = true;
                } else if result.ok && cmd.verb == "clear" {
                    self.ctx.lock().unwrap().ink_emitted = false;
                }
                if cmd.is_overlay() {
                    out.any_overlay = true;
                } else if cmd.is_gui() && result.ok {
                    out.any_gui = true;
                }
                if !result.ok {
                    out.had_error = true;
                }
                out.results.push(result);
            }
        }
        out.commands.push(cmd);
    }

    #[allow(unused_assignments)]
    async fn run_goal(self: Arc<Self>, goal: String, source: String, cancel: Arc<AtomicBool>, gen: u64) {
        // Apply a deferred ink wipe from submit time: the previous round's
        // marks clear exactly when this round starts executing.
        let pending_ink_clear = {
            let mut c = self.ctx.lock().unwrap();
            let p = c.ink_clear_pending;
            c.ink_clear_pending = false;
            if p {
                c.ink_emitted = false;
            }
            p
        };
        if pending_ink_clear {
            self.executor.clear_overlays();
        }
        // Initial frame (speculation may have prepared one).
        let initial = {
            let mut c = self.ctx.lock().unwrap();
            c.learn_candidate = None;
            c.pending_initial.take()
        }
        .or_else(|| self.capture_fresh(self.capture_edge(), self.cfg.jpeg_quality).ok());
        let Some(mut frame) = initial else {
            self.emit(EngineEvent::error("capture failed: unable to grab screen"));
            self.history.log_error("capture", "initial capture failed");
            self.finish_running_goal(false, gen);
            return;
        };
        let mut frame_path = self
            .history
            .archive_frame(&frame)
            .to_string_lossy()
            .to_string();

        let instant_clear = match_instant_clear(&goal);
        // One-time downward clamp to the deployed server's context limit
        // (upstream `detect_max_model_len`): protects small-window local
        // servers from an over-budget prompt; never raises the window.
        if !self.context_probed.swap(true, Ordering::SeqCst) {
            if let Some(len) = self.llm.detect_max_model_len().await {
                self.memory.lock().unwrap().set_server_max_model_len(Some(len));
            }
        }
        let step1_text = if instant_clear {
            format!(
                "[MODE: FAST_ACTION]\nUser request ({source}): {goal}\n{}",
                self.fast_output()
            )
        } else {
            format!(
                "[MODE: FAST_ACTION]\nTimestamp: {}\nUser request ({source}): {goal}\nInitial screenshot seq={} captured at {}.\n{}{}",
                crate::capture::ts_now(),
                frame.seq,
                frame.ts_str,
                self.res_note(&frame),
                self.fast_output()
            )
        };
        let step1_text = if self.drawing_mode() {
            format!(
                "{step1_text}\n[MODE: DRAWING_EDIT] The user is editing an image by voice. For a screenshot selection, draw the selection as an animated RECTANGLE (pen lines along the four edges); never use an ellipse for screenshot selection. For a direct edit, circle the exact part to change, then say a one-line summary of the requested edit. If the user asks to write text itself on screen (current time/date or specific words), handwrite each character with large pen strokes across a blank area instead of a label; label is only for marking a position."
            )
        } else {
            step1_text
        };
        self.memory
            .lock()
            .unwrap()
            .append_user(&step1_text, vec![frame.clone()], "goal_step_1");

        let mut step: i64 = 0;
        let mut burst: usize = 0;
        let mut recent_sigs: Vec<String> = Vec::new();
        // Continuation bookkeeping: signatures executed over the whole goal
        // (never cleared between segments) vs. the baseline at segment start.
        let mut goal_done_sigs: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let mut segment_start_sigs: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let mut segment_start_frame_hash: u64 = frame_hash(&frame);
        let mut segment_escalate_reason: Option<String> = None;
        let mut prev_escalate_reason: Option<String> = None;
        let mut continuations_used: usize = 0;
        let mut cycle_continuation_used: bool = false;
        let mut continuation_note: String = String::new();
        let mut last_sent_frame_hash: Option<u64> = None;
        let mut last_outcome_pure_wait: bool = false;
        let mut consecutive_waits: usize = 0;
        crate::drawing::begin_task();
        let mut any_gui = false;
        let mut any_overlay = false;
        let mut had_error = false;
        let mut task_drew = false;
        let mut end_reason = EndReason::MaxSteps;
        let mut prev_frame = frame.clone();
        let mut burst_lines: Vec<String> = Vec::new();
        let mut cycle_len: usize = 0;
        let mut frame_stale = false;
        let mut cur_edge = self.capture_edge();
        let mut cur_quality = self.cfg.jpeg_quality;
        let mut frame_edge = self.capture_edge();
        let mut reflect_rounds: usize = 0;
        let mut spoken_reply: Option<String> = None;
        let mut confirmed = false;

        'outer: loop {
            // FAST burst loop until done/escalate/burst/cycle/max.
            loop {
                if cancel.load(Ordering::SeqCst) {
                    end_reason = EndReason::Stopped;
                    break 'outer;
                }
                // Step-boundary arbitration for a voice final captured
                // while the user was speaking: same-source folds in as a
                // live note; different-source ends this goal here and the
                // pending intent starts from finish_running_goal.
                let pending_now = {
                    let mut c = self.ctx.lock().unwrap();
                    c.pending_final.take()
                };
                if let Some(p) = pending_now {
                    if p.gen == gen {
                        if p.enqueued_at.elapsed()
                            > std::time::Duration::from_secs(self.cfg.intent_ttl_s.max(1))
                        {
                            self.emit_step(&format!("已过期跳过：{}", p.text), None);
                            self.history.log_error("intent_expired", &p.text);
                        } else {
                            let running_norm = self
                                .queue
                                .lock()
                                .unwrap()
                                .running_norm
                                .clone()
                                .unwrap_or_default();
                            let decision = arbitration_decision(
                                &crate::cmd_queue::normalize_cmd(&p.text),
                                &running_norm,
                            );
                            match decision {
                                Arbitration::InjectNote => {
                                    self.push_live_update(Some(&p.text), None);
                                }
                                Arbitration::ReplaceAtBoundary => {
                                    self.ctx.lock().unwrap().pending_final = Some(p);
                                    end_reason = EndReason::Superseded;
                                    break 'outer;
                                }
                            }
                        }
                    }
                }
                // Unchanged-frame gate: if the frame is identical to the last
                // one sent to the model and nothing new arrived meanwhile,
                // poll locally for a change instead of spending a model
                // round on the same picture. Pure waits skip the gate (they
                // already waited); timeout proceeds with the stale note.
                if self.cfg.local_checkpoint_enabled
                    && self.cfg.device_target != "android"
                    && !last_outcome_pure_wait
                {
                    let cur_hash = frame_hash(&frame);
                    let has_pending = {
                        let c = self.ctx.lock().unwrap();
                        c.pending_final.is_some() || !c.live_notes.is_empty()
                    };
                    if last_sent_frame_hash == Some(cur_hash)
                        && !has_pending
                        && !cancel.load(Ordering::SeqCst)
                    {
                        let gate_start = Instant::now();
                        let polled = self.poll_until_frame_changes(&cancel, cur_edge, cur_quality);
                        let gate_changed = polled.is_some();
                        let waited_ms = gate_start.elapsed().as_millis();
                        match polled {
                            Some(fresh) => {
                                frame = fresh;
                                frame_path = self
                                    .history
                                    .archive_frame(&frame)
                                    .to_string_lossy()
                                    .to_string();
                                frame_edge = cur_edge;
                                frame_stale = false;
                            }
                            None => {
                                if cancel.load(Ordering::SeqCst) {
                                    end_reason = EndReason::Stopped;
                                    break 'outer;
                                }
                                frame_stale = true;
                            }
                        }
                        self.history.log_error(
                            "checkpoint_gate",
                            &format!(
                                "unchanged frame wait waited_ms={waited_ms} changed={gate_changed}"
                            ),
                        );
                    }
                }
                if step as usize >= self.cfg.max_steps_per_task {
                    end_reason = EndReason::MaxSteps;
                    break;
                }
                step += 1;
                burst += 1;
                let messages = self.memory.lock().unwrap().messages();
                last_sent_frame_hash = Some(frame_hash(&frame));
                let model_started = Instant::now();
                let mut outcome = self.stream_turn(messages.clone(), &cancel, &frame).await;
                self.note_model_rtt(model_started.elapsed().as_secs_f64() * 1000.0);
                // 一步都还没执行就断流时重试一次。半截动作已经落地的不重试，避免重复点击。
                if stall_retry_allowed(outcome.stream_error.as_deref(), outcome.raw_lines.is_empty())
                    && !cancel.load(Ordering::SeqCst)
                {
                    outcome = self.stream_turn(messages, &cancel, &frame).await;
                }
                if outcome.cancelled {
                    end_reason = EndReason::Stopped;
                    break 'outer;
                }
                if let Some(err) = &outcome.stream_error {
                    had_error = true;
                    self.history.log_error("llm", err);
                    self.emit(EngineEvent::error(format!("model call failed: {err}")));
                    self.history.log_actions(
                        step,
                        &outcome.raw_lines.join("\n"),
                        &outcome.results,
                        outcome.ttft_ms,
                        None,
                        Some(frame.jpeg.len()),
                        Some(frame_edge),
                    );
                    end_reason = EndReason::Error;
                    break;
                }
                if !outcome.usage.is_null() {
                    self.memory.lock().unwrap().record_usage(outcome.usage.clone());
                }
                any_gui |= outcome.any_gui;
                any_overlay |= outcome.any_overlay;
                had_error |= outcome.had_error;
                if outcome.commands.iter().zip(outcome.results.iter()).any(|(c, r)| {
                    r.ok
                        && (matches!(c.verb.as_str(), "pen" | "marker" | "poly")
                            || (matches!(c.verb.as_str(), "circle" | "ellipse")
                                && c.args.get("color").is_some()))
                }) {
                    task_drew = true;
                }
                recent_sigs.extend(outcome.signatures.iter().cloned());
                goal_done_sigs.extend(outcome.signatures.iter().cloned());
                if outcome.escalated && segment_escalate_reason.is_none() {
                    segment_escalate_reason = outcome
                        .commands
                        .iter()
                        .find(|c| c.verb == "escalate")
                        .and_then(|c| c.arg_str("text"))
                        .map(str::to_string);
                }

                // History + event mirroring (poller-compatible mapping).
                self.history.log_actions(
                    step,
                    &outcome.raw_lines.join("\n"),
                    &outcome.results,
                    outcome.ttft_ms,
                    None,
                    Some(frame.jpeg.len()),
                    Some(frame_edge),
                );
                let step_reply = step_reply_text(&outcome.commands, &outcome.results);
                for (cmd, res) in outcome.commands.iter().zip(outcome.results.iter()) {
                    if !res.ok {
                        self.emit(EngineEvent::error(format!(
                            "{}（{}）",
                            cmd.raw, res.error
                        )));
                    } else if cmd.verb == "say" || cmd.verb == "done" {
                        // say and done in the same step are one answer. Emitting both
                        // repeats the reply on the HUD.
                    } else if self.readonly_qa() && !readonly_allows_verb(&cmd.verb) {
                        // Readonly skips the operation; the spoken answer is the say/done text.
                    } else if !matches!(cmd.verb.as_str(), "noop") {
                        self.emit_step(&cmd.raw, Some(frame_path.clone()));
                    }
                }
                if let Some(reply) = step_reply {
                    if let Some(emitted) = outcome.say_emitted.clone() {
                        // say 已在执行时即时播报，步终不重复（覆盖 done 文本时同理）。
                        spoken_reply = Some(emitted);
                    } else {
                        let line = format!("{}{}", self.reply_prefix(outcome.any_gui), reply);
                        self.emit_step(&line, Some(frame_path.clone()));
                        spoken_reply = Some(line);
                    }
                }
                for (cmd, res) in outcome.commands.iter().zip(outcome.results.iter()) {
                    burst_lines.push(format!(
                        "{} -> {}",
                        cmd.raw,
                        if res.ok {
                            "ok".to_string()
                        } else {
                            format!("error: {}", res.error)
                        }
                    ));
                }
                if outcome.batch_aborted {
                    burst_lines.push(
                        "batch aborted: screen unchanged after an action; remaining planned actions were not executed"
                            .to_string(),
                    );
                }
                if self.readonly_qa()
                    && !outcome.commands.iter().any(|cmd| {
                        (cmd.verb == "say" || cmd.verb == "done")
                            && cmd.arg_str("text").is_some_and(|t| !t.trim().is_empty())
                    })
                    && outcome
                        .commands
                        .iter()
                        .any(|cmd| !readonly_allows_verb(&cmd.verb))
                {
                    self.emit_step("问答：只读问答已开启，未执行操作", Some(frame_path.clone()));
                }

                let pure_wait = !outcome.results.is_empty()
                    && outcome
                        .results
                        .iter()
                        .all(|r| r.verb == "wait")
                        && outcome.results.iter().all(|r| r.ok);
                if pure_wait {
                    consecutive_waits += 1;
                } else {
                    consecutive_waits = 0;
                }
                last_outcome_pure_wait = pure_wait;

                if outcome.escalated {
                    end_reason = EndReason::Escalated;
                    break;
                }
                if outcome.done {
                    end_reason = EndReason::Done;
                    break;
                }
                if outcome.results.is_empty()
                    || (outcome.noop && outcome.results.iter().all(|r| r.verb == "noop"))
                {
                    end_reason = EndReason::EmptyStop;
                    break;
                }
                cycle_len = detect_cycle(&recent_sigs);
                if cycle_len > 0 {
                    end_reason = EndReason::Cycle;
                    break;
                }
                if burst >= self.cfg.fast_burst_max_steps {
                    end_reason = EndReason::BurstEscalated;
                    break;
                }

                // 原项目：这一步没有界面动作时结束 FAST 连续执行，也不重新截图。
                let had_gui = step_had_gui_action(&outcome.results);
                if !had_gui {
                    self.memory.lock().unwrap().append_assistant(
                        &outcome.raw_lines.join("\n"),
                        &format!("step_{step}"),
                    );
                    break;
                }

                // 下一帧按本步动作类型选档（定位全档 / 点击确认档 / 输入确认档）。
                (cur_edge, cur_quality) = next_tier_after(
                    &outcome.commands,
                    &outcome.results,
                    self.capture_edge(),
                    self.cfg.jpeg_quality,
                );

                // 原项目：纯 wait 不等待 settle；其他界面动作先 settle 再取新图。
                if !pure_wait
                    && !self.sleep_cancellable(
                        std::time::Duration::from_millis(self.cfg.post_action_settle_ms),
                        &cancel,
                    )
                {
                    end_reason = EndReason::Stopped;
                    break 'outer;
                }
                let fresh = if pure_wait {
                    match self.capture_fresh(cur_edge, cur_quality) {
                        Ok(f) => {
                            frame_edge = cur_edge;
                            f
                        }
                        Err(_) => {
                            end_reason = EndReason::Stopped;
                            break 'outer;
                        }
                    }
                } else {
                    match self.capture_fresh_with_retry(&cancel, cur_edge, cur_quality) {
                        Some((f, is_fresh)) => {
                            frame_stale = !is_fresh;
                            frame_edge = cur_edge;
                            f
                        }
                        None => {
                            end_reason = EndReason::Stopped;
                            break 'outer;
                        }
                    }
                };
                prev_frame = frame.clone();
                frame = fresh;
                frame_path = self
                    .history
                    .archive_frame(&frame)
                    .to_string_lossy()
                    .to_string();

                let (notes, live_frames) = self.drain_live();
                let prev_summary = prev_step_results_summary(&outcome.commands, &outcome.results);
                let results_block = if prev_summary.is_empty() {
                    String::new()
                } else {
                    format!("Previous step results:\n{prev_summary}\n")
                };
                let mut cont = format!(
                    "[MODE: FAST_ACTION]\nPrevious step {step} actions executed; result screenshot seq={} attached.\n{results_block}{}{}",
                    frame.seq,
                    self.res_note(&frame),
                    self.fast_output()
                );
                if frame_stale {
                    cont.push_str(POST_ACTION_STALE_NOTE);
                }
                if !notes.is_empty() {
                    cont.push_str("\nLive stream updates:\n");
                    for n in &notes {
                        cont.push_str(&format!("- {n}\n"));
                    }
                }
                let mut frames = live_frames;
                frames.push(frame.clone());
                {
                    let mut mem = self.memory.lock().unwrap();
                    mem.append_assistant(&outcome.raw_lines.join("\n"), &format!("step_{step}"));
                    mem.append_user(&cont, frames, &format!("step_{}", step + 1));
                    mem.prune_to_recent_frames(1);
                }
            }

            if matches!(end_reason, EndReason::Stopped | EndReason::Superseded) {
                break;
            }

            // Reflection gate. Completion is announced only after this gate
            // confirms the task; speaking "任务完成" first made unfinished work
            // sound finished.
            let needs_reflect = should_reflect(
                &self.cfg.reflect_mode,
                &end_reason,
                any_gui,
                any_overlay,
                had_error,
            );
            let quick_pass = reflection_quick_pass(
                &end_reason,
                had_error,
                frame_stale,
                self.cfg.local_checkpoint_enabled,
            );
            if quick_pass {
                self.history.log_error(
                    "reflection_quick_pass",
                    "skipped reflection: done without error on a fresh frame",
                );
            }
            confirmed = end_reason == EndReason::Done && !had_error && (!needs_reflect || quick_pass);
            if !needs_reflect || quick_pass {
                break;
            }
            reflect_rounds += 1;
            // 前 3 次核对后仍可按计划继续。第 4 次是最后核对：确认完成才算完成，
            // 否则结束，不再因为次数用尽而跳过画面核对。
            let final_check = reflection_round_is_final(reflect_rounds);
            // Reflection verifies at full tier: if the burst ended on a
            // down-tiered confirm frame, recapture once at full edge.
            if cur_edge < self.capture_edge() {
                if let Ok(f) = self.capture_fresh(self.capture_edge(), self.cfg.jpeg_quality) {
                    prev_frame = frame.clone();
                    frame = f;
                    frame_edge = self.capture_edge();
                    cur_edge = self.capture_edge();
                    cur_quality = self.cfg.jpeg_quality;
                    frame_stale = false;
                    frame_path = self
                        .history
                        .archive_frame(&frame)
                        .to_string_lossy()
                        .to_string();
                }
            }
            let mut loop_note = String::new();
            if cycle_len > 0 {
                let tail = recent_sigs
                    .iter()
                    .rev()
                    .take(cycle_len)
                    .rev()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(" -> ");
                loop_note.push_str(&format!(
                    "Fast executor entered a {cycle_len}-action repeating cycle ({tail}). Abandon this failing sequence and choose a completely different strategy toward the main goal.\n"
                ));
            } else if consecutive_waits >= 6 {
                loop_note.push_str(&format!(
                    "Fast executor waited {consecutive_waits} consecutive steps without acting. Check the latest screen state and decide whether to act now or conclude.\n"
                ));
            }
            if frame_stale {
                loop_note.push_str(POST_ACTION_STALE_NOTE.trim());
                loop_note.push('\n');
            }
            // Record frames while reflection thinks (bounded): thumbnail
            // polls every 200ms; a changed screen keeps only the latest
            // full frame for the continuation step.
            let think_stop = Arc::new(AtomicBool::new(false));
            let think_latest: Arc<std::sync::Mutex<Option<ScreenFrame>>> =
                Arc::new(std::sync::Mutex::new(None));
            let think_task = {
                let engine = self.clone();
                let stop = think_stop.clone();
                let latest = think_latest.clone();
                let task_cancel = cancel.clone();
                let base_hash = frame_hash(&frame);
                tokio::spawn(async move {
                    let mut last_thumb = engine
                        .capture
                        .capture(320, 40, 0)
                        .ok()
                        .map(|f| frame_hash(&f));
                    loop {
                        if stop.load(Ordering::SeqCst) || task_cancel.load(Ordering::SeqCst) {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                        if stop.load(Ordering::SeqCst) || task_cancel.load(Ordering::SeqCst) {
                            break;
                        }
                        if let Ok(t) = engine.capture.capture(320, 40, 0) {
                            let h = frame_hash(&t);
                            if Some(h) != last_thumb {
                                last_thumb = Some(h);
                                if let Ok(full) = engine.capture_fresh(
                                    engine.capture_edge(),
                                    engine.cfg.jpeg_quality,
                                ) {
                                    if frame_hash(&full) != base_hash {
                                        *latest.lock().unwrap() = Some(full);
                                    }
                                }
                            }
                        }
                    }
                })
            };
            let reflect_started = Instant::now();
            let decision = match self
                .run_reflection(&goal, step, &frame, &prev_frame, &burst_lines, &loop_note)
                .await
            {
                Ok(d) => {
                    self.note_model_rtt(reflect_started.elapsed().as_secs_f64() * 1000.0);
                    d
                }
                Err(e) => {
                    self.note_model_rtt(reflect_started.elapsed().as_secs_f64() * 1000.0);
                    self.history.log_error("reflection", &e);
                    self.emit(EngineEvent::error(format!("reflection failed: {e}")));
                    end_reason = EndReason::Error;
                    confirmed = false;
                    break;
                }
            };
            think_stop.store(true, Ordering::SeqCst);
            think_task.abort();
            let think_end = think_latest
                .lock()
                .unwrap()
                .take()
                .filter(|f| frame_hash(f) != frame_hash(&frame));
            burst_lines.clear();
            let cycle_len_at_refusal = cycle_len;
            cycle_len = 0;
            if decision.task_completed {
                // 模型调用已经失败时，不能因为画面上碰巧有旧结果就报完成。
                if had_error && end_reason == EndReason::Error {
                    confirmed = false;
                    break;
                }
                confirmed = true;
                break;
            }
            if final_check || !decision.should_continue {
                confirmed = false;
                let curr_escalate_reason = if end_reason == EndReason::Escalated {
                    segment_escalate_reason.clone()
                } else {
                    None
                };
                let segment_new_signatures =
                    goal_done_sigs.difference(&segment_start_sigs).count();
                let frame_changed = frame_hash(&frame) != segment_start_frame_hash;
                let step_budget_left = (step as usize) < self.cfg.max_steps_per_task;
                if continuation_allowed(
                    &end_reason,
                    self.cfg.max_continuations,
                    continuations_used,
                    segment_new_signatures,
                    frame_changed,
                    cycle_len_at_refusal,
                    cycle_continuation_used,
                    prev_escalate_reason.as_deref(),
                    curr_escalate_reason.as_deref(),
                    any_gui,
                    step_budget_left,
                    cancel.load(Ordering::SeqCst),
                ) {
                    continuations_used += 1;
                    if curr_escalate_reason.is_some() {
                        prev_escalate_reason = curr_escalate_reason.clone();
                    }
                    if end_reason == EndReason::Cycle {
                        cycle_continuation_used = true;
                    }
                    continuation_note = if end_reason == EndReason::Cycle {
                        let tail = recent_sigs
                            .iter()
                            .rev()
                            .take(cycle_len_at_refusal.max(1))
                            .rev()
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(" -> ");
                        format!(
                            "Previous segment stopped on a repeated action ({tail}). Do not repeat that action; continue the same goal from the current screen with a different approach."
                        )
                    } else {
                        match &curr_escalate_reason {
                            Some(reason) if !reason.trim().is_empty() => format!(
                                "Previous segment ended unfinished: {reason}. Continue the same goal from the current screen; do not repeat actions already executed unless the screen shows they had no effect."
                            ),
                            _ => "Previous segment ended unfinished. Continue the same goal from the current screen; do not repeat actions already executed unless the screen shows they had no effect.".to_string(),
                        }
                    };
                    segment_start_sigs = goal_done_sigs.clone();
                    segment_start_frame_hash = frame_hash(&frame);
                    reflect_rounds = 0;
                    // Fall through to the reflect-continue block below.
                } else {
                    if !final_check && !decision.next_action_plan.trim().is_empty() {
                        let line = format!(
                            "{}{}",
                            self.reply_prefix(any_gui),
                            decision.next_action_plan.trim()
                        );
                        self.emit_step(&line, Some(frame_path.clone()));
                        spoken_reply = Some(line);
                    }
                    break;
                }
            }
            // Continue with the plan as the next user turn.
            let plan_raw = decision.next_action_plan.trim().to_string();
            let plan = if plan_raw.is_empty() {
                // Reflection said continue but gave no plan (observed in
                // production): resume toward the goal instead of ending
                // silently with neither action nor completion signal.
                format!("Continue toward the goal and finish it: {goal}")
            } else {
                plan_raw
            };
            let plan = if continuation_note.is_empty() {
                plan
            } else {
                format!("{plan}\n{}", std::mem::take(&mut continuation_note))
            };
            burst = 0;
            recent_sigs.clear();
            if segment_escalate_reason.is_some() {
                prev_escalate_reason = segment_escalate_reason.clone();
            }
            segment_escalate_reason = None;
            segment_start_sigs = goal_done_sigs.clone();
            segment_start_frame_hash = frame_hash(&frame);
            let cont = format!(
                "[MODE: FAST_ACTION]\nReflection plan for the same goal:\n{plan}\n{}{}",
                self.res_note(&frame),
                self.fast_output()
            );
            let mut refl_frames = vec![frame.clone()];
            if let Some(tf) = think_end {
                prev_frame = frame.clone();
                frame = tf.clone();
                frame_edge = self.capture_edge();
                frame_path = self
                    .history
                    .archive_frame(&frame)
                    .to_string_lossy()
                    .to_string();
                refl_frames.push(tf);
            }
            self.memory
                .lock()
                .unwrap()
                .append_user(&cont, refl_frames, "reflect_continue");
            // loop back into burst loop via 'outer
        }
        if task_drew && !matches!(end_reason, EndReason::Stopped) {
            self.emit(EngineEvent::drawing_ready_with_bbox(
                crate::drawing::task_bbox(),
            ));
        }
        if let Some(text) = task_done_event_text(confirmed, spoken_reply.as_deref(), &end_reason) {
            self.emit(EngineEvent::done(text));
        }
        let stopped = matches!(end_reason, EndReason::Stopped) || cancel.load(Ordering::SeqCst);
        // Verified-success learning: only on reflection-confirmed completion
        // (never on stop/cancel/error) and only for open-class first actions.
        {
            let candidate = self.ctx.lock().unwrap().learn_candidate.take();
            if confirmed && !stopped {
                if let Some((verb, arg)) = candidate {
                    let norm = crate::cmd_queue::normalize_cmd(&goal);
                    if crate::learned::should_learn(&norm, &verb) {
                        self.learned.record_success(norm, verb, arg);
                    }
                }
            }
        }
        self.finish_running_goal(stopped, gen);
        let _ = (any_overlay, consecutive_waits);
    }

    async fn run_reflection(
        &self,
        goal: &str,
        step: i64,
        frame: &ScreenFrame,
        prev_frame: &ScreenFrame,
        executed_lines: &[String],
        loop_note: &str,
    ) -> Result<crate::reflector::ReflectionDecision, String> {
        let report = crate::reflector::evaluate(
            &self.llm,
            &self.memory,
            goal,
            step,
            frame,
            std::slice::from_ref(prev_frame),
            executed_lines,
            loop_note,
        )
        .await?;
        self.history.log_reflection(
            step,
            &serde_json::to_value(&report.decision).unwrap_or(Value::Null),
            report.elapsed_ms,
            report.parse_kind,
        );
        let mut decision = report.decision;
        // Bounded slow-tool rounds: recall / bash directives in the plan.
        for round in 0..self.cfg.slow_max_tool_rounds.min(3) {
            if decision.task_completed || !decision.should_continue {
                break;
            }
            let plan = decision.next_action_plan.trim().to_string();
            if let Some(rest) = plan.strip_prefix("run_bash") {
                if !self.cfg.allow_slow_bash {
                    break;
                }
                let command = rest.trim().trim_matches('"');
                if command.is_empty() {
                    break;
                }
                let outcome =
                    crate::bash_tool::run_bash(command, self.cfg.slow_bash_timeout_s, self.history.dir())
                        .await;
                let report = crate::reflector::evaluate_with_bash(
                    &self.llm,
                    &self.memory,
                    goal,
                    step,
                    &outcome.format_text(),
                    round + 1,
                )
                .await?;
                self.history.log_reflection(
                    step,
                    &serde_json::to_value(&report.decision).unwrap_or(Value::Null),
                    report.elapsed_ms,
                    report.parse_kind,
                );
                decision = report.decision;
                continue;
            }
            if plan.starts_with("recall_history") {
                let query = plan.trim_start_matches("recall_history").trim();
                let (text, frames) = self.history.recall_by_query(query, 3);
                let report = crate::reflector::evaluate_with_recall(
                    &self.llm,
                    &self.memory,
                    goal,
                    step,
                    &text,
                    &frames,
                    round + 1,
                )
                .await?;
                self.history.log_reflection(
                    step,
                    &serde_json::to_value(&report.decision).unwrap_or(Value::Null),
                    report.elapsed_ms,
                    report.parse_kind,
                );
                decision = report.decision;
                continue;
            }
            break;
        }
        Ok(decision)
    }

    fn capture_fresh_with_retry(
        &self,
        cancel: &AtomicBool,
        edge: u32,
        quality: u8,
    ) -> Option<(ScreenFrame, bool)> {
        // Poll for a changed frame up to the fresh timeout (upstream
        // post_action_fresh_timeout_ms semantics). Polling uses cheap
        // 320px thumbnails; re-encoding a full-tier frame every 80ms just
        // to hash it burns CPU on static screens. One full capture is taken
        // once the thumbnail changes (or at the deadline). Returns the frame
        // plus whether it actually differs from the pre-action frame.
        let deadline = Instant::now()
            + std::time::Duration::from_millis(self.cfg.post_action_fresh_timeout_ms);
        let prev_hash = self
            .ctx
            .lock()
            .unwrap()
            .last_frame
            .as_ref()
            .map(|f| frame_hash(f));
        let thumb_hash = |seq: u64| -> Option<u64> {
            self.capture
                .capture(320, 40, seq)
                .ok()
                .map(|f| frame_hash(&f))
        };
        let base_thumb = thumb_hash(0);
        loop {
            if cancel.load(Ordering::SeqCst) {
                return None;
            }
            let changed = match thumb_hash(0) {
                Some(h) => base_thumb.map(|b| h != b).unwrap_or(true),
                None => true,
            };
            if changed || Instant::now() >= deadline {
                return match self.capture_fresh(edge, quality) {
                    Ok(f) => {
                        let fresh = prev_hash
                            .as_ref()
                            .map(|h| *h != frame_hash(&f))
                            .unwrap_or(true);
                        Some((f, fresh))
                    }
                    Err(_) => None,
                };
            }
            std::thread::sleep(std::time::Duration::from_millis(80));
        }
    }

    fn thumb_hash(&self) -> Option<u64> {
        self.capture.capture(320, 40, 0).ok().map(|f| frame_hash(&f))
    }

    /// Poll thumbnails until the screen differs from the base thumb hash.
    /// Returns true when a change was observed (or on capture failure /
    /// cancel, where the caller should proceed rather than abort).
    fn wait_thumb_change(&self, base: Option<u64>, cancel: &AtomicBool) -> bool {
        let Some(base) = base else { return true; };
        let deadline = Instant::now()
            + std::time::Duration::from_millis(self.cfg.post_action_fresh_timeout_ms.max(1));
        loop {
            if cancel.load(Ordering::SeqCst) {
                return true;
            }
            match self.thumb_hash() {
                Some(h) if h != base => return true,
                None => return true,
                _ => {}
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(40));
        }
    }

    /// Local unchanged-frame wait: poll thumbnails for up to ~2s for any
    /// change; new user speech or cancellation breaks out immediately with
    /// a fresh full capture. None means the screen stayed unchanged.
    fn poll_until_frame_changes(
        &self,
        cancel: &AtomicBool,
        edge: u32,
        quality: u8,
    ) -> Option<ScreenFrame> {
        let base = self.thumb_hash()?;
        let deadline = Instant::now() + std::time::Duration::from_millis(2000);
        loop {
            if cancel.load(Ordering::SeqCst) {
                return None;
            }
            {
                let c = self.ctx.lock().unwrap();
                if c.pending_final.is_some() || !c.live_notes.is_empty() {
                    return self.capture_fresh(edge, quality).ok();
                }
            }
            match self.thumb_hash() {
                Some(h) if h != base => return self.capture_fresh(edge, quality).ok(),
                None => return self.capture_fresh(edge, quality).ok(),
                _ => {}
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    fn sleep_cancellable(&self, dur: std::time::Duration, cancel: &AtomicBool) -> bool {
        let deadline = Instant::now() + dur;
        while Instant::now() < deadline {
            if cancel.load(Ordering::SeqCst) {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        !cancel.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests;

#[derive(Default)]
struct TurnOutcome {
    commands: Vec<ActionCommand>,
    results: Vec<ActionResult>,
    raw_lines: Vec<String>,
    signatures: Vec<String>,
    ttft_ms: Option<f64>,
    usage: Value,
    done: bool,
    noop: bool,
    escalated: bool,
    batch_aborted: bool,
    stop_streaming: bool,
    any_gui: bool,
    any_overlay: bool,
    had_error: bool,
    stream_error: Option<String>,
    cancelled: bool,
    /// A `say` reply already emitted at execution time (worker), with prefix.
    say_emitted: Option<String>,
}

/// 与原项目 `had_gui_action` 相同：`say` / `done` / `noop` / `escalate` / 标注不算界面动作。
fn step_had_gui_action(results: &[ActionResult]) -> bool {
    results.iter().any(|r| {
        !matches!(
            r.verb.as_str(),
            "say" | "done" | "noop" | "escalate" | "pen" | "marker" | "label" | "caption" | "clear"
        )
    })
}

fn frame_hash(f: &ScreenFrame) -> u64 {
    // FNV-1a over jpeg bytes (cheap change detection).
    let mut h: u64 = 0xcbf29ce484222325;
    for b in &f.jpeg {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn detect_cycle(sigs: &[String]) -> usize {
    for k in 1..=3usize {
        if sigs.len() >= 2 * k {
            let n = sigs.len();
            if sigs[n - k..] == sigs[n - 2 * k..n - k] {
                return k;
            }
        }
    }
    0
}

/// 反思次数上限仍是 3 次可继续的核对。第 4 次只做最后完成核对，不再开新一轮动作。
fn reflection_round_is_final(reflect_rounds: usize) -> bool {
    reflect_rounds > 3
}

/// Batch checkpoint: verbs whose execution should visibly change the screen
/// within one fresh window. Overlay ink verbs are exempt (they render on
/// the transparent overlay, excluded from captures by design); launches
/// are exempt (latency varies beyond one fresh window).
fn checkpoint_expects_change(cmd: &ActionCommand) -> bool {
    match cmd.verb.as_str() {
        "click" | "click_desc" | "double_click" | "right_click" | "drag" | "type"
        | "press" | "hotkey" | "scroll" | "mouse_down" | "mouse_up" | "stroke" => true,
        "circle" | "ellipse" => cmd.args.get("color").is_none(),
        _ => false,
    }
}

/// Reflection quick-pass: model already emitted done, no errors anywhere in
/// the turn, and the last captured frame was confirmed fresh (changed).
/// Any doubt falls back to the reflection model.
fn reflection_quick_pass(
    end: &EndReason,
    had_error: bool,
    frame_stale: bool,
    enabled: bool,
) -> bool {
    enabled && *end == EndReason::Done && !had_error && !frame_stale
}

/// Bounded auto-continuation after a reflection refusal. All inputs are
/// structured turn state (end reason, budget, segment progress, escalate
/// reasons, cancel/step ceilings); never task text. Config is hard-capped
/// at 5 so a misconfigured large value cannot spin the goal forever.
#[allow(clippy::too_many_arguments)]
fn continuation_allowed(
    end: &EndReason,
    max_continuations: usize,
    continuations_used: usize,
    segment_new_signatures: usize,
    frame_changed: bool,
    cycle_len: usize,
    cycle_continuation_used: bool,
    prev_escalate_reason: Option<&str>,
    curr_escalate_reason: Option<&str>,
    had_gui_action: bool,
    step_budget_left: bool,
    cancelled: bool,
) -> bool {
    let max = max_continuations.min(5);
    if max == 0
        || continuations_used >= max
        || cancelled
        || !had_gui_action
        || !step_budget_left
    {
        return false;
    }
    if matches!(end, EndReason::Cycle) {
        // One-shot only, and only for a single repeated signature: the
        // continuation must produce a genuinely new action (a frame change
        // alone does not count; it may just be the wrong app opening).
        return cycle_len == 1 && !cycle_continuation_used && segment_new_signatures > 0;
    }
    if !matches!(
        end,
        EndReason::Escalated
            | EndReason::Done
            | EndReason::BurstEscalated
            | EndReason::MaxSteps
    ) {
        return false;
    }
    if segment_new_signatures == 0 && !frame_changed {
        return false;
    }
    let norm = |s: &str| s.trim().to_lowercase();
    if let (Some(prev), Some(curr)) = (prev_escalate_reason, curr_escalate_reason) {
        let (prev_n, curr_n) = (norm(prev), norm(curr));
        if !prev_n.is_empty() && prev_n == curr_n {
            return false;
        }
    }
    true
}

fn unfinished_task_text(end: &EndReason) -> &'static str {
    if matches!(end, EndReason::Cycle) {
        "任务停在重复动作，未确认完成"
    } else {
        "任务未确认完成"
    }
}

fn is_incomplete_partial_prefix(text: &str) -> bool {
    // Bare greeting/lead-in exact matches (upstream `_INCOMPLETE_PARTIAL_PREFIXES`):
    // speculating on these wastes a model call before any intent lands.
    let compact: String = text
        .chars()
        .filter(|c| {
            !c.is_whitespace()
                && !matches!(
                    c,
                    '，' | '。' | '！' | '？' | ',' | '.' | '!' | '?' | '…' | '~' | '～' | '、'
                )
        })
        .collect();
    const EXACT_LEAD_INS: &[&str] = &[
        "你好", "你好帮", "你好帮我", "你好帮我把", "你好请", "你好请帮我", "帮我", "帮我把",
        "帮我看", "帮我看看", "请帮我", "请帮我把", "请问", "我说的是", "我说", "我想", "那个",
        "就是",
    ];
    if EXACT_LEAD_INS.contains(&compact.as_str()) {
        return true;
    }
    let t = text.trim_end();
    // Sentence still expecting a complement (heuristic mirror of upstream
    // `_is_incomplete_partial_prefix` for CJK partials).
    const TRAILING: &[&str] = &[
        "的", "了", "是", "在", "和", "与", "及", "被", "把", "让", "向", "从", "到", "然后", "再",
    ];
    TRAILING.iter().any(|w| t.ends_with(w))
}

fn queue_summary(items: &[crate::cmd_queue::QueueItem]) -> String {
    let texts: Vec<&str> = items.iter().map(|item| item.text.as_str()).collect();
    format!("排队：{}", texts.join("；"))
}

fn parse_keep_ids(text: &str) -> Option<Vec<u64>> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    let v: Value = serde_json::from_str(&text[start..=end]).ok()?;
    let arr = v.get("keep")?.as_array()?;
    let mut ids = Vec::new();
    for item in arr {
        ids.push(item.as_u64()?);
    }
    Some(ids)
}

/// 断流且本步还没有任何动作行时，允许把同一步再请求一次。
pub(crate) fn stall_retry_allowed(err: Option<&str>, raw_empty: bool) -> bool {
    raw_empty && err.is_some_and(|e| e.contains("stall timeout"))
}

/// 模型调用已经失败时不再追加反思。反思走同一条模型连接，失败后只会再堵一轮，
/// 队列里的下一条指令要等这轮结束才能开始。
fn model_configured(model: &str) -> bool {
    !model.trim().is_empty()
}

/// Close the task for history/HUD. "任务完成" is only the receipt when the
/// task was confirmed and the model did not already give a spoken reply.
fn task_done_event_text(
    confirmed: bool,
    spoken_reply: Option<&str>,
    end: &EndReason,
) -> Option<String> {
    if matches!(end, EndReason::Stopped | EndReason::Error | EndReason::Superseded) {
        return None;
    }
    if confirmed {
        if spoken_reply.map(str::trim).is_some_and(|text| !text.is_empty()) {
            // The spoken reply already went out as a step. An empty done closes
            // history without saying the same sentence, or "任务完成", again.
            return Some(String::new());
        }
        return Some("回复：任务完成".to_string());
    }
    // 未确认完成时必须给出可见说明。空结束会被界面丢掉，HUD 会停在最后一条按键上。
    Some(unfinished_task_text(end).to_string())
}

/// Warning attached when a post-action frame could not be confirmed fresh
/// within the settle window (upstream stale-frame note): the model must not
/// blindly repeat a toggle against a possibly pre-action screenshot.
const POST_ACTION_STALE_NOTE: &str = "\nIMPORTANT: the post-action screenshot could NOT be confirmed as fresh (screen lagged behind the last action). Do NOT blindly repeat a toggle action such as pressing space or clicking play/pause; emit `wait 600` and re-check first.\n";

/// Structured edit-mode navigation target. Parsed JS-side from whole
/// utterances; executed here as plain key sequences (no document reading,
/// so it works in any editable surface honoring standard shortcuts).
/// After a delete variant the caret rests at the selection start; no
/// position is ever cached anywhere — every command runs against the
/// live editor state, and absolute targets re-anchor at Ctrl+Home first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditNav {
    Line(usize),
    Sentence(usize),
    Paragraph(usize),
    Page(usize),
    PrevLine(usize),
    NextLine(usize),
    PrevSentence(usize),
    NextSentence(usize),
    PrevParagraph(usize),
    NextParagraph(usize),
    PrevPage(usize),
    NextPage(usize),
    NewLine,
    DeleteLine(usize),
    DeleteSentence(usize),
    DeleteParagraph(usize),
    DeletePage(usize),
}

impl EditNav {
    /// Map the JS wire kind (`line`, `prev-line`, `delete-line`, …) plus a
    /// 1-based index to a target. Index 0 is rejected.
    pub fn from_kind_index(kind: &str, index: usize) -> Option<Self> {
        if index == 0 {
            return None;
        }
        Some(match kind {
            "line" => Self::Line(index),
            "sentence" => Self::Sentence(index),
            "paragraph" => Self::Paragraph(index),
            "page" => Self::Page(index),
            "prev-line" => Self::PrevLine(index),
            "next-line" => Self::NextLine(index),
            "prev-sentence" => Self::PrevSentence(index),
            "next-sentence" => Self::NextSentence(index),
            "prev-paragraph" => Self::PrevParagraph(index),
            "next-paragraph" => Self::NextParagraph(index),
            "prev-page" => Self::PrevPage(index),
            "next-page" => Self::NextPage(index),
            "new-line" => Self::NewLine,
            "delete-line" => Self::DeleteLine(index),
            "delete-sentence" => Self::DeleteSentence(index),
            "delete-paragraph" => Self::DeleteParagraph(index),
            "delete-page" => Self::DeletePage(index),
            _ => return None,
        })
    }
}

fn nav_hotkey(keys: &[&str]) -> ActionCommand {
    ActionCommand {
        verb: "hotkey".to_string(),
        args: serde_json::json!({"keys": keys}),
        raw: format!("hotkey {}", keys.join("+")),
    }
}

fn nav_press(key: &str) -> ActionCommand {
    ActionCommand {
        verb: "press".to_string(),
        args: serde_json::json!({"key": key}),
        raw: format!("press {key}"),
    }
}

fn nav_repeat(cmd: &ActionCommand, times: usize) -> Vec<ActionCommand> {
    (0..times).map(|_| cmd.clone()).collect()
}

/// Key sequence for one edit navigation/delete target. Absolute targets
/// anchor at Ctrl+Home then step down; landings end on the unit's last
/// line/segment end via End where the unit is line-shaped. Sentence
/// targets approximate with paragraph stops (no standard sentence key).
/// Logical line count of document text (split on \n; empty doc = 1 line).
fn count_lines(text: &str) -> usize {
    // Clipboard text from select-all usually ends with one terminator; it
    // closes the last line rather than creating a navigable extra line.
    let t = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .or_else(|| text.strip_suffix('\r'))
        .unwrap_or(text);
    if t.is_empty() {
        1
    } else {
        t.split('\n').count()
    }
}

#[cfg(windows)]
const CF_UNICODETEXT_CLIP: u32 = 13;
#[cfg(windows)]
const CF_BITMAP_CLIP: u32 = 2;

#[cfg(windows)]
struct ClipboardGuard;
#[cfg(windows)]
impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::System::DataExchange::CloseClipboard();
        }
    }
}

/// One saved clipboard format: raw bytes for memory-backed formats,
/// a cloned GDI handle for bitmap/metafile formats (the system takes
/// ownership of the handle on successful restore).
#[cfg(windows)]
enum ClipboardEntry {
    Mem { format: u32, bytes: Vec<u8> },
    Bitmap { format: u32, handle: usize },
    EnhMeta { handle: usize },
}

#[cfg(windows)]
struct ClipboardSaved {
    entries: Vec<ClipboardEntry>,
}

/// Hard cap on total snapshotted clipboard bytes; larger clipboards
/// skip verification instead of risking memory pressure.
#[cfg(windows)]
const MAX_CLIPBOARD_SNAPSHOT_BYTES: usize = 256 * 1024 * 1024;

/// Win32 clipboard format ids with no named constant in scope.
#[cfg(windows)]
const CF_PALETTE_VALUE: u32 = 9;
#[cfg(windows)]
const CF_ENHMETAFILE_VALUE: u32 = 14;

/// Open the clipboard with brief retries: other apps hold it open
/// transiently (clipboard viewer chains, Office), and a single failed
/// attempt would otherwise disable line-count verification.
#[cfg(windows)]
fn open_clipboard_retry() -> Option<()> {
    use windows::Win32::System::DataExchange::*;
    for attempt in 0..10 {
        if unsafe { OpenClipboard(None) }.is_ok() {
            return Some(());
        }
        if attempt < 9 {
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
    }
    None
}

#[cfg(windows)]
fn drop_clipboard_entry_handles(entries: &[ClipboardEntry]) {
    use windows::Win32::Graphics::Gdi::{DeleteEnhMetaFile, DeleteObject, HENHMETAFILE, HGDIOBJ};
    for e in entries {
        match e {
            ClipboardEntry::Bitmap { handle, .. } => unsafe {
                let _ = DeleteObject(HGDIOBJ(*handle as *mut _));
            },
            ClipboardEntry::EnhMeta { handle } => unsafe {
                let _ = DeleteEnhMetaFile(Some(HENHMETAFILE(*handle as *mut _)));
            },
            ClipboardEntry::Mem { .. } => {}
        }
    }
}

/// Snapshot every clipboard format so verification can borrow the
/// clipboard without destroying non-text content (screenshot bitmaps,
/// file drops). None = cannot operate safely (open failed, a format
/// could not be read/cloned, or the byte cap was exceeded) — caller
/// must skip line-count verification entirely.
#[cfg(windows)]
fn clipboard_snapshot() -> Option<ClipboardSaved> {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::Graphics::Gdi::{CopyEnhMetaFileW, HENHMETAFILE};
    use windows::Win32::System::DataExchange::*;
    use windows::Win32::System::Memory::*;
    use windows::Win32::UI::WindowsAndMessaging::{CopyImage, IMAGE_BITMAP};
    unsafe {
        open_clipboard_retry()?;
        let _guard = ClipboardGuard;
        let mut entries: Vec<ClipboardEntry> = Vec::new();
        let mut total: usize = 0;
        let built = (|| -> Option<()> {
            let mut format = EnumClipboardFormats(0);
            while format != 0 {
                // Per-format best effort: one delayed/unrenderable format
                // (common after copying from browsers/Office) must not
                // abandon the whole snapshot — that silently disabled
                // line-count verification for absolute navigation.
                if format == CF_BITMAP_CLIP {
                    if let Ok(h) = GetClipboardData(format) {
                        if let Ok(clone) = CopyImage(h, IMAGE_BITMAP, 0, 0, Default::default()) {
                            entries.push(ClipboardEntry::Bitmap {
                                format,
                                handle: clone.0 as usize,
                            });
                        }
                    }
                } else if format == CF_ENHMETAFILE_VALUE {
                    if let Ok(h) = GetClipboardData(format) {
                        let clone = CopyEnhMetaFileW(
                            HENHMETAFILE(h.0),
                            windows::core::PCWSTR::from_raw(std::ptr::null()),
                        );
                        if !clone.is_invalid() {
                            entries.push(ClipboardEntry::EnhMeta {
                                handle: clone.0 as usize,
                            });
                        }
                    }
                } else if format == CF_PALETTE_VALUE {
                    // Cosmetic only: best-effort clone, never fatal.
                    if let Ok(h) = GetClipboardData(format) {
                        if let Ok(clone) = CopyImage(h, IMAGE_BITMAP, 0, 0, Default::default()) {
                            entries.push(ClipboardEntry::Bitmap {
                                format,
                                handle: clone.0 as usize,
                            });
                        }
                    }
                } else if let Ok(h) = GetClipboardData(format) {
                    let hmem = HGLOBAL(h.0);
                    let ptr = GlobalLock(hmem);
                    if !ptr.is_null() {
                        let size = GlobalSize(hmem);
                        if total + size <= MAX_CLIPBOARD_SNAPSHOT_BYTES {
                            total += size;
                            let bytes =
                                std::slice::from_raw_parts(ptr as *const u8, size).to_vec();
                            entries.push(ClipboardEntry::Mem { format, bytes });
                        }
                        let _ = GlobalUnlock(hmem);
                    }
                }
                format = EnumClipboardFormats(format);
            }
            Some(())
        })();
        match built {
            Some(()) => Some(ClipboardSaved { entries }),
            None => {
                drop_clipboard_entry_handles(&entries);
                None
            }
        }
    }
}

#[cfg(windows)]
unsafe fn clipboard_read_locked(hmem: windows::Win32::Foundation::HGLOBAL) -> Option<String> {
    use windows::Win32::System::Memory::*;
    let ptr = GlobalLock(hmem);
    if ptr.is_null() {
        return None;
    }
    let size = GlobalSize(hmem);
    let units = std::slice::from_raw_parts(ptr as *const u16, size / 2);
    let text = String::from_utf16_lossy(units);
    let _ = GlobalUnlock(hmem);
    Some(text.trim_end_matches('\0').to_string())
}

#[cfg(windows)]
fn clipboard_get_text() -> Option<String> {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::*;
    unsafe {
        open_clipboard_retry()?;
        let _guard = ClipboardGuard;
        if IsClipboardFormatAvailable(CF_UNICODETEXT_CLIP).is_err() {
            return None;
        }
        let h = GetClipboardData(CF_UNICODETEXT_CLIP).ok()?;
        clipboard_read_locked(HGLOBAL(h.0))
    }
}

#[cfg(windows)]
fn clipboard_clear() {
    use windows::Win32::System::DataExchange::*;
    unsafe {
        if open_clipboard_retry().is_some() {
            let _guard = ClipboardGuard;
            let _ = EmptyClipboard();
        }
    }
}

#[cfg(windows)]
fn clipboard_restore(saved: &ClipboardSaved) {
    use windows::Win32::Foundation::{GlobalFree, HANDLE};
    use windows::Win32::Graphics::Gdi::{DeleteEnhMetaFile, DeleteObject, HENHMETAFILE, HGDIOBJ};
    use windows::Win32::System::DataExchange::*;
    use windows::Win32::System::Memory::*;
    unsafe {
        if open_clipboard_retry().is_none() {
            drop_clipboard_entry_handles(&saved.entries);
            return;
        }
        let _guard = ClipboardGuard;
        let _ = EmptyClipboard();
        for entry in &saved.entries {
            match entry {
                ClipboardEntry::Mem { format, bytes } => {
                    if bytes.is_empty() {
                        continue;
                    }
                    if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, bytes.len()) {
                        let ptr = GlobalLock(hmem);
                        if ptr.is_null() {
                            let _ = GlobalFree(Some(hmem));
                            continue;
                        }
                        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
                        let _ = GlobalUnlock(hmem);
                        // On success the system owns the handle; only free on failure.
                        if SetClipboardData(*format, Some(HANDLE(hmem.0))).is_err() {
                            let _ = GlobalFree(Some(hmem));
                        }
                    }
                }
                ClipboardEntry::Bitmap { format, handle } => {
                    // On success the system owns the handle; only free on failure.
                    if SetClipboardData(*format, Some(HANDLE(*handle as *mut _))).is_err() {
                        let _ = DeleteObject(HGDIOBJ(*handle as *mut _));
                    }
                }
                ClipboardEntry::EnhMeta { handle } => {
                    if SetClipboardData(CF_ENHMETAFILE_VALUE, Some(HANDLE(*handle as *mut _)))
                        .is_err()
                    {
                        let _ = DeleteEnhMetaFile(Some(HENHMETAFILE(*handle as *mut _)));
                    }
                }
            }
        }
    }
}

fn edit_nav_commands(nav: &EditNav) -> Vec<ActionCommand> {
    let home = || nav_hotkey(&["ctrl", "home"]);
    let end = || nav_press("end");
    match *nav {
        EditNav::Line(n) => {
            let mut v = vec![home()];
            v.extend(nav_repeat(&nav_press("down"), n.saturating_sub(1)));
            v.push(end());
            v
        }
        EditNav::Paragraph(n) | EditNav::Sentence(n) => {
            let mut v = vec![home()];
            v.extend(nav_repeat(&nav_hotkey(&["ctrl", "down"]), n.saturating_sub(1)));
            v.push(end());
            v
        }
        EditNav::Page(n) => {
            let mut v = vec![home()];
            v.extend(nav_repeat(&nav_press("pagedown"), n.saturating_sub(1)));
            v.push(end());
            v
        }
        EditNav::PrevLine(n) => {
            let mut v = nav_repeat(&nav_press("up"), n);
            v.push(end());
            v
        }
        EditNav::NextLine(n) => {
            let mut v = nav_repeat(&nav_press("down"), n);
            v.push(end());
            v
        }
        EditNav::PrevParagraph(n) | EditNav::PrevSentence(n) => {
            let mut v = nav_repeat(&nav_hotkey(&["ctrl", "up"]), n);
            v.push(end());
            v
        }
        EditNav::NextParagraph(n) | EditNav::NextSentence(n) => {
            let mut v = nav_repeat(&nav_hotkey(&["ctrl", "down"]), n);
            v.push(end());
            v
        }
        EditNav::PrevPage(n) => {
            let mut v = nav_repeat(&nav_press("pageup"), n);
            v.push(end());
            v
        }
        EditNav::NextPage(n) => {
            let mut v = nav_repeat(&nav_press("pagedown"), n);
            v.push(end());
            v
        }
        EditNav::NewLine => vec![nav_press("enter")],
        EditNav::DeleteLine(n) => {
            let mut v = vec![home()];
            v.extend(nav_repeat(&nav_press("down"), n.saturating_sub(1)));
            v.push(nav_press("home"));
            v.push(nav_hotkey(&["shift", "end"]));
            v.push(nav_press("delete"));
            v
        }
        EditNav::DeleteParagraph(n) | EditNav::DeleteSentence(n) => {
            let mut v = vec![home()];
            v.extend(nav_repeat(&nav_hotkey(&["ctrl", "down"]), n.saturating_sub(1)));
            v.push(nav_hotkey(&["ctrl", "shift", "down"]));
            v.push(nav_press("delete"));
            v
        }
        EditNav::DeletePage(n) => {
            let mut v = vec![home()];
            v.extend(nav_repeat(&nav_press("pagedown"), n.saturating_sub(1)));
            v.push(nav_hotkey(&["shift", "pagedown"]));
            v.push(nav_press("delete"));
            v
        }
    }
}

/// Unit kinds for partial-delete targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditUnit {
    Line,
    Sentence,
    Paragraph,
    Page,
}

/// Partial-delete target parsed JS-side from whole utterances such as
/// 「删除第一行最后三个字」「第二行前面两个字删除」「删除第三个字」
/// (relative forms delete around the caret). Counts are capped at 500.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditDelete {
    Span {
        unit: EditUnit,
        unit_index: usize,
        tail: bool,
        count: usize,
    },
    CharAt {
        unit: EditUnit,
        unit_index: usize,
        char_index: usize,
    },
    Before {
        count: usize,
    },
    After {
        count: usize,
    },
}

impl EditDelete {
    /// Parse the wire spec forwarded by the HUD (`{kind, unit, unitIndex,
    /// side, count, charIndex}`), rejecting zero/oversized counts.
    pub fn from_wire(spec: &serde_json::Value) -> Option<Self> {
        let kind = spec.get("kind")?.as_str()?;
        let count_of = |key: &str| -> Option<usize> {
            let n = spec.get(key)?.as_u64()? as usize;
            (1..=500).contains(&n).then_some(n)
        };
        let unit_of = |key: &str| -> Option<EditUnit> {
            match spec.get(key)?.as_str()? {
                "line" => Some(EditUnit::Line),
                "sentence" => Some(EditUnit::Sentence),
                "paragraph" => Some(EditUnit::Paragraph),
                "page" => Some(EditUnit::Page),
                _ => None,
            }
        };
        let unit_index = |key: &str| -> Option<usize> {
            let n = spec.get(key)?.as_u64()? as usize;
            (n >= 1).then_some(n)
        };
        match kind {
            "delete-span" => Some(Self::Span {
                unit: unit_of("unit")?,
                unit_index: unit_index("unitIndex")?,
                tail: spec.get("side")?.as_str()? == "tail",
                count: count_of("count")?,
            }),
            "delete-char" => Some(Self::CharAt {
                unit: unit_of("unit")?,
                unit_index: unit_index("unitIndex")?,
                char_index: count_of("charIndex")?,
            }),
            "delete-before" => Some(Self::Before {
                count: count_of("count")?,
            }),
            "delete-after" => Some(Self::After {
                count: count_of("count")?,
            }),
            _ => None,
        }
    }
}

/// Caret at the start of the target unit (absolute anchor, live document).
fn edit_unit_anchor(unit: EditUnit, unit_index: usize) -> Vec<ActionCommand> {
    let mut v = vec![nav_hotkey(&["ctrl", "home"])];
    match unit {
        EditUnit::Line => {
            v.extend(nav_repeat(&nav_press("down"), unit_index.saturating_sub(1)));
            v.push(nav_press("home"));
        }
        EditUnit::Paragraph | EditUnit::Sentence => {
            v.extend(nav_repeat(
                &nav_hotkey(&["ctrl", "down"]),
                unit_index.saturating_sub(1),
            ));
        }
        EditUnit::Page => {
            v.extend(nav_repeat(
                &nav_press("pagedown"),
                unit_index.saturating_sub(1),
            ));
            v.push(nav_press("home"));
        }
    }
    v
}

/// Key sequence for one partial-delete target. Span/CharAt land on the
/// unit first, select the exact character range, then delete; caret ends
/// at the selection start (the deletion point), never cached anywhere.
fn edit_delete_commands(spec: &EditDelete) -> Vec<ActionCommand> {
    match *spec {
        EditDelete::Span {
            unit,
            unit_index,
            tail,
            count,
        } => {
            let mut v = edit_unit_anchor(unit, unit_index);
            if tail {
                match unit {
                    EditUnit::Line | EditUnit::Page => v.push(nav_press("end")),
                    EditUnit::Paragraph | EditUnit::Sentence => {
                        v.push(nav_hotkey(&["ctrl", "down"]));
                        v.push(nav_press("left"));
                    }
                }
                v.extend(nav_repeat(&nav_hotkey(&["shift", "left"]), count));
            } else {
                v.extend(nav_repeat(&nav_hotkey(&["shift", "right"]), count));
            }
            v.push(nav_press("delete"));
            v
        }
        EditDelete::CharAt {
            unit,
            unit_index,
            char_index,
        } => {
            let mut v = edit_unit_anchor(unit, unit_index);
            v.extend(nav_repeat(
                &nav_press("right"),
                char_index.saturating_sub(1),
            ));
            v.push(nav_hotkey(&["shift", "right"]));
            v.push(nav_press("delete"));
            v
        }
        EditDelete::Before { count } => nav_repeat(&nav_press("backspace"), count),
        EditDelete::After { count } => nav_repeat(&nav_press("delete"), count),
    }
}

/// Whole-utterance app-open fast path: `打开X` / `open X` with a short,
/// separator-free remainder and no second verb. Returns the app name as
/// spoken (executor resolution decides); None falls through to the model.
fn fast_open_app_name(goal: &str) -> Option<String> {
    let t = goal
        .trim()
        .trim_end_matches(|c: char| matches!(c, '。' | '！' | '？' | '.' | '!' | '?' | ' '));
    let lower = t.to_lowercase();
    const PREFIXES: &[&str] = &[
        "请打开", "打开", "请开启", "开启", "启动", "运行", "open ", "launch ", "start ",
    ];
    let mut rest: Option<&str> = None;
    for p in PREFIXES {
        if let Some(r) = t.strip_prefix(p) {
            rest = Some(r);
            break;
        }
        if lower.starts_with(p) {
            rest = Some(&t[p.len()..]);
            break;
        }
    }
    let rest = rest?.trim();
    if rest.is_empty() || rest.chars().count() > 20 {
        return None;
    }
    if rest.contains(|c: char| {
        matches!(c, '，' | '、' | ';' | ':' | '？' | '！' | ',' | '"' | '\\' | '/')
    }) {
        return None;
    }
    // 第二动词出现说明是复合指令（打开X写/画/搜索…），交给模型路径。
    const SECOND_VERBS: &[&str] = &["写", "画", "搜索", "查找", "下载", "播放", "然后", "并且"];
    if SECOND_VERBS.iter().any(|v| rest.contains(v)) {
        return None;
    }
    Some(rest.to_string())
}

/// Whole-utterance show-desktop phrases (structural OS commands).
fn show_desktop_command(goal: &str) -> bool {
    let t = goal
        .trim()
        .trim_end_matches(|c: char| matches!(c, '。' | '！' | '？' | '.' | '!' | '?' | ' '));
    matches!(t, "返回桌面" | "回到桌面" | "显示桌面" | "回桌面")
        || matches!(
            t.to_lowercase().as_str(),
            "show desktop" | "back to desktop" | "return to desktop" | "go to desktop"
        )
}

fn show_desktop_action(target: &str) -> ActionCommand {
    match target {
        "macos" => ActionCommand {
            verb: "press".to_string(),
            args: serde_json::json!({"key": "f11"}),
            raw: "press f11".to_string(),
        },
        "android" => ActionCommand {
            verb: "press".to_string(),
            args: serde_json::json!({"key": "home"}),
            raw: "press home".to_string(),
        },
        _ => ActionCommand {
            verb: "hotkey".to_string(),
            args: serde_json::json!({"keys": ["win", "d"]}),
            raw: "hotkey win+d".to_string(),
        },
    }
}

/// True for commands that draw overlay ink (vs in-app drags): pen/marker/
/// label/caption always, circle/ellipse/stroke only with `color=` (overlay
/// surface). Drives the ink lifecycle flags.
fn is_overlay_ink(cmd: &ActionCommand) -> bool {
    match cmd.verb.as_str() {
        "pen" | "marker" | "label" | "caption" => true,
        "circle" | "ellipse" | "stroke" => cmd.args.get("color").is_some(),
        _ => false,
    }
}

/// New-utterance auto-clear decision (upstream session parity): wipe the
/// previous round's ink unless it was just drawn mid-speech during this
/// exact utterance (recent partial), or the new text is itself an instant
/// clear (which clears on its own path).
fn should_auto_clear_ink(
    ink_emitted: bool,
    ink_this_utterance: bool,
    recent_partial: bool,
    instant_clear: bool,
) -> bool {
    let keep_utterance_ink = ink_this_utterance && recent_partial;
    ink_emitted && !keep_utterance_ink && !instant_clear
}

/// Anchor point for the on-screen AI cursor badge, for actions that really
/// move the OS pointer. Overlay-only ink (pen/marker, `color=` shapes) never
/// moves the mouse, so it gets no badge; drags anchor at their end point
/// (where the pointer rests when the action completes).
fn cursor_badge_point(cmd: &ActionCommand) -> Option<(i64, i64)> {
    let xy = || match (cmd.arg_i64("x"), cmd.arg_i64("y")) {
        (Some(x), Some(y)) => Some((x, y)),
        _ => None,
    };
    match cmd.verb.as_str() {
        "click" | "double_click" | "right_click" | "move" | "scroll" | "mouse_down"
        | "mouse_up" => xy(),
        "drag" => match (cmd.arg_i64("x2"), cmd.arg_i64("y2")) {
            (Some(x), Some(y)) => Some((x, y)),
            _ => xy(),
        },
        "circle" | "ellipse" => {
            if cmd.args.get("color").is_some() {
                None
            } else {
                xy()
            }
        }
        "stroke" => {
            if cmd.args.get("color").is_some() {
                return None;
            }
            let pts = cmd.args.get("points").and_then(|v| v.as_array())?;
            Some((pts.first()?.as_i64()?, pts.get(1)?.as_i64()?))
        }
        _ => None,
    }
}

/// Compact per-action outcome lines for the FAST continuation prompt, so the
/// model sees which lines of the previous step landed and which failed
/// (upstream `pending_fast_summary`). Capped at 8 lines: first two, an
/// omission marker, then the last six.
fn prev_step_results_summary(commands: &[ActionCommand], results: &[ActionResult]) -> String {
    let mut lines: Vec<String> = Vec::new();
    for (cmd, res) in commands.iter().zip(results.iter()) {
        let mut line = format!(
            "{} -> {}",
            cmd.raw,
            if res.ok {
                "OK".to_string()
            } else {
                format!("ERR({})", res.error)
            }
        );
        if matches!(cmd.verb.as_str(), "click" | "double_click" | "right_click" | "drag") {
            if let (Some(x), Some(y)) = (cmd.arg_i64("x"), cmd.arg_i64("y")) {
                line.push_str(&format!(" @({x},{y})"));
            }
        }
        lines.push(line);
    }
    if lines.len() > 8 {
        let tail_start = lines.len() - 6;
        format!(
            "{}\n… (+{} more)\n{}",
            lines[..2].join("\n"),
            lines.len() - 8,
            lines[tail_start..].join("\n")
        )
    } else {
        lines.join("\n")
    }
}

/// Image tier for the frame captured after a step, by what the step did:
/// locate steps keep the full tier, click landings confirm at ~76%/q55,
/// input/scroll-dominated steps confirm at ~65%/q55. Any error forces the
/// full tier back on so the failure stays visible at full resolution.
fn next_tier_after(
    commands: &[ActionCommand],
    results: &[ActionResult],
    full_edge: u32,
    full_quality: u8,
) -> (u32, u8) {
    if results.iter().any(|r| !r.ok) {
        return (full_edge, full_quality);
    }
    let has_typed = commands
        .iter()
        .any(|c| matches!(c.verb.as_str(), "type" | "scroll"));
    let has_clicked = commands.iter().any(|c| {
        matches!(
            c.verb.as_str(),
            "click" | "double_click" | "right_click" | "drag"
        )
    });
    if has_typed && !has_clicked {
        (((full_edge as f64 * 0.65) as u32).max(640).min(full_edge), 55)
    } else if has_clicked {
        (((full_edge as f64 * 0.76) as u32).max(640).min(full_edge), 55)
    } else {
        (full_edge, full_quality)
    }
}

/// One spoken answer per step. Prefer `say` when both `say` and `done` carry text.
fn step_reply_text(commands: &[ActionCommand], results: &[ActionResult]) -> Option<String> {
    let mut say = None;
    let mut done = None;
    for (cmd, res) in commands.iter().zip(results.iter()) {
        if !res.ok {
            continue;
        }
        let Some(text) = cmd.arg_str("text").map(str::trim).filter(|text| !text.is_empty()) else {
            continue;
        };
        if cmd.verb == "say" {
            say = Some(text.to_string());
        } else if cmd.verb == "done" {
            done = Some(text.to_string());
        }
    }
    say.or(done)
}

fn should_reflect(
    reflect_mode: &str,
    end: &EndReason,
    any_gui: bool,
    any_overlay: bool,
    had_error: bool,
) -> bool {
    if matches!(end, EndReason::Error) {
        return false;
    }
    if any_overlay && !any_gui && !had_error && !matches!(end, EndReason::Cycle | EndReason::BurstEscalated)
    {
        return false;
    }
    reflect_mode.eq_ignore_ascii_case("always")
        || any_gui
        || had_error
        || matches!(
            end,
            EndReason::Cycle
                | EndReason::BurstEscalated
                | EndReason::Escalated
                | EndReason::EmptyStop
        )
}

/// Safety verb set re-exported for embedders/tests.
pub fn early_safe_verbs() -> HashSet<&'static str> {
    EARLY_SAFE_VERBS.iter().copied().collect()
}

#[allow(dead_code)]
fn _json_marker() -> Value {
    json!({})
}
