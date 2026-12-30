#![cfg_attr(windows, windows_subsystem = "windows")]

//! Standalone cooskydive application.
//!
//! Independent mode: reads its own settings file (original settings
//! schema), runs the cooskydive core engine in-process, and shows the
//! CooCoder HUD frontend (the exact `CuaOverlayApp` build, loaded in a
//! WebView with Tauri-API shims forwarding IPC to this binary).
//! When embedded into a host application, the host does NOT use this
//! binary or its settings file — it constructs the core directly with
//! host settings (model pool etc.) and its own HUD window.

mod i18n;
mod mic;

#[cfg(windows)]
mod hud_web;

use std::io::Write;
use std::process::Child;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use cooskydive::config::EngineConfig;
use cooskydive::engine::{Engine, EngineEventSink};
use cooskydive::parser::match_instant_partial_prep;
use cooskydive::settings::{default_config_path, CooskydiveSettings};
use cooskydive::types::{EngineEvent, PartialOutcome};
use serde_json::{json, Value};
use tokio::sync::mpsc;

use i18n::{
    is_filler, is_pause_word, is_qa_off_word, is_qa_on_word, is_reply_off_word, is_reply_on_word,
    is_resume_word, resolve_locale, strings, Locale, Strings,
};

#[derive(Debug)]
pub enum BinCmd {
    Submit(String),
    SegmentText(String),
    PartialText(String),
    BargeIn,
    Stop,
    TogglePause,
    ToggleVoiceReply,
    SetVoiceReply(bool),
    OpenSettings,
    Status(String),
    IpcInvoke {
        id: u64,
        cmd: String,
        args: Value,
        reply: std::sync::mpsc::Sender<(bool, Value)>,
    },
}

pub struct HudState {
    pub strings: Strings,
    pub locale: Locale,
    pub voice_reply: bool,
    pub paused: bool,
    pub mic_on: bool,
    pub transcript: String,
    pub reply: String,
    pub status: String,
    pub input: String,
    pub focus_input: bool,
    pub pending_surrogate: Option<u16>,
}

struct Sink {
    state: Arc<Mutex<HudState>>,
    voice_reply: Arc<AtomicBool>,
    tts_child: Arc<Mutex<Option<Child>>>,
    speaking: Arc<AtomicBool>,
    #[cfg(windows)]
    web_slot: Arc<Mutex<Option<hud_web::WebPoster>>>,
}

fn kill_tts(slot: &Arc<Mutex<Option<Child>>>, speaking: &Arc<AtomicBool>) {
    if let Some(mut child) = slot.lock().unwrap().take() {
        let _ = child.kill();
        let _ = child.wait();
    }
    speaking.store(false, Ordering::SeqCst);
}

fn speak(slot: &Arc<Mutex<Option<Child>>>, text: &str, speaking: &Arc<AtomicBool>) {
    kill_tts(slot, speaking);
    speaking.store(true, Ordering::SeqCst);
    let text = text.to_string();
    let flag = speaking.clone();
    std::thread::spawn(move || {
        let _ = cooskydive::tts::speak(&text);
        flag.store(false, Ordering::SeqCst);
    });
}

fn localize_error(text: &str) -> String {
    for (en, zh) in [
        ("model call failed:", "模型调用失败："),
        ("reflection failed:", "复核失败："),
        ("capture failed:", "抓屏失败："),
    ] {
        if let Some(rest) = text.strip_prefix(en) {
            return format!("{zh}{}", rest.trim_start());
        }
    }
    text.to_string()
}

impl EngineEventSink for Sink {
    fn on_event(&self, ev: EngineEvent) {
        // Web mode: mirror the desktop main window — dynamics line is the
        // single display channel; the HUD frontend itself handles voice
        // reply speaking when its toggle is on.
        #[cfg(windows)]
        {
            let poster = self.web_slot.lock().unwrap().clone();
            if let Some(p) = poster {
                if ev.kind == "drawing" {
                    p.emit_dynamics(&ev.text);
                    return;
                }
                let line = if ev.kind == "error" {
                    localize_error(&ev.text)
                } else {
                    ev.text.clone()
                };
                {
                    let mut st = self.state.lock().unwrap();
                    match ev.kind.as_str() {
                        "user_input" => st.transcript = ev.text.clone(),
                        "step" => {
                            if line.starts_with("回复：") {
                                st.reply = line.clone();
                            } else {
                                st.status = line.clone();
                            }
                        }
                        "done" if !line.trim().is_empty() => st.reply = line.clone(),
                        "error" => st.status = line.clone(),
                        _ => {}
                    }
                }
                if !(ev.kind == "done" && line.trim().is_empty()) {
                    p.emit_dynamics(&line);
                }
                return;
            }
        }
        let mut st = self.state.lock().unwrap();
        match ev.kind.as_str() {
            "user_input" => {
                st.transcript = ev.text.clone();
            }
            "step" => {
                let qa = ev.text.strip_prefix("问答：");
                if let Some(reply) = qa.or_else(|| ev.text.strip_prefix("回复：")) {
                    let reply = reply.trim().to_string();
                    if qa.is_some() || self.voice_reply.load(Ordering::SeqCst) {
                        drop(st);
                        speak(&self.tts_child, &reply, &self.speaking);
                        return;
                    }
                    st.reply = format!("回复：{reply}");
                } else {
                    st.status = ev.text.clone();
                }
            }
            "done" => {
                let raw = ev.text.trim();
                if raw.is_empty() {
                    return;
                }
                let reply = raw
                    .strip_prefix("回复：")
                    .map(|s| s.trim().to_string())
                    .unwrap_or_else(|| raw.to_string());
                if reply.is_empty() {
                    return;
                }
                let already = st.reply.trim().trim_start_matches("回复：").trim() == reply;
                if already {
                    return;
                }
                if self.voice_reply.load(Ordering::SeqCst) {
                    drop(st);
                    speak(&self.tts_child, &reply, &self.speaking);
                    return;
                }
                st.reply = format!("回复：{reply}");
            }
            "error" => {
                st.status = localize_error(&ev.text);
            }
            _ => {}
        }
    }
}

/// Best-effort discovery of a locally installed sherpa-onnx SenseVoice
/// stack (e.g. left behind by a desktop host install) so a freshly
/// generated standalone config can recognize speech out of the box.
fn autodetect_asr_defaults(settings: &mut CooskydiveSettings) {
    fn find_shallow(dir: &std::path::Path, name: &str, depth: usize) -> Option<std::path::PathBuf> {
        if depth == 0 || !dir.is_dir() {
            return None;
        }
        let rd = std::fs::read_dir(dir).ok()?;
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in &entries {
            let p = e.path();
            if p.is_file() && p.file_name().and_then(|n| n.to_str()) == Some(name) {
                return Some(p);
            }
        }
        for e in &entries {
            let p = e.path();
            if p.is_dir() {
                if let Some(hit) = find_shallow(&p, name, depth - 1) {
                    return Some(hit);
                }
            }
        }
        None
    }
    let mut roots: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(v) = std::env::var("APPDATA") {
        roots.push(std::path::PathBuf::from(&v).join("com.coocoder.ide"));
        roots.push(std::path::PathBuf::from(&v).join("CooCoder"));
    }
    if let Ok(v) = std::env::var("LOCALAPPDATA") {
        roots.push(std::path::PathBuf::from(&v).join("CooCoder"));
        roots.push(std::path::PathBuf::from(&v).join("com.coocoder.ide"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            roots.push(dir.join("resources"));
        }
    }
    for root in &roots {
        if settings.asr.exe_path.is_empty() {
            if let Some(exe) = find_shallow(root, "sherpa-onnx-offline.exe", 5) {
                settings.asr.exe_path = exe.to_string_lossy().into_owned();
                settings.asr.mode = "sherpa_exe".to_string();
            }
        }
        if settings.asr.model_dir.is_empty() {
            if let Some(model) = find_shallow(root, "model.int8.onnx", 5) {
                if let Some(parent) = model.parent() {
                    if parent.join("tokens.txt").is_file() {
                        settings.asr.model_dir = parent.to_string_lossy().into_owned();
                    }
                }
            }
        }
        if !settings.asr.exe_path.is_empty() && !settings.asr.model_dir.is_empty() {
            break;
        }
    }
}

fn open_config_file(path: &std::path::Path) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = std::process::Command::new("cmd");
        cmd.args(["/C", "start", "", &path.to_string_lossy()]);
        cmd.creation_flags(0x0800_0000);
        let _ = cmd.spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("/usr/bin/open").arg(path).spawn();
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(path).spawn();
    }
}

/// Load `.env.local` next to the config file (parity with upstream
/// `config.py` `_load_local_env`): KEY=value lines set env vars that are
/// not already present in the process environment.
fn load_dotenv_local(config_path: &std::path::Path) {
    let Some(dir) = config_path.parent() else {
        return;
    };
    let env_path = dir.join(".env.local");
    let Ok(text) = std::fs::read_to_string(&env_path) else {
        return;
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let k = k.trim();
            let v = v.trim().trim_matches('"').trim_matches('\'');
            if !k.is_empty() && std::env::var(k).is_err() {
                std::env::set_var(k, v);
            }
        }
    }
}

fn resolve_hud_dir(explicit: Option<String>) -> Option<std::path::PathBuf> {
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Some(p) = explicit {
        candidates.push(std::path::PathBuf::from(p));
    }
    if let Ok(p) = std::env::var("COOSKYDIVE_HUD_DIR") {
        if !p.trim().is_empty() {
            candidates.push(std::path::PathBuf::from(p));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("hud-dist"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("hud-dist"));
    }
    candidates.push(std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("hud-dist"));
    candidates
        .into_iter()
        .find(|d| d.join("hud-standalone.html").is_file())
}

fn tts_speakers_json(hud: &cooskydive::settings::HudSettings) -> Value {
    let mut speakers: Vec<Value> = cooskydive::tts::speakers()
        .iter()
        .map(|speaker| {
            json!({
                "sid": speaker.sid,
                "name": speaker.name,
                "group": speaker.group,
            })
        })
        .collect();
    for clone in &hud.clones {
        speakers.push(json!({
            "sid": clone.sid,
            "name": clone.name,
            "group": "clone",
        }));
    }
    json!(speakers)
}

fn load_hud_settings(
    config_path: &std::path::Path,
    fallback: &CooskydiveSettings,
) -> CooskydiveSettings {
    let mut loaded = CooskydiveSettings::load_from_file(config_path).unwrap_or_else(|_| fallback.clone());
    if loaded.hud.migrate_clones() {
        let _ = std::fs::write(config_path, loaded.to_toml_string());
    }
    loaded
}

/// 覆膜层右下角保存/删除图标按钮的宿主回调（Windows overlay buttons）；
/// 结果文本写入 HUD 状态行。
#[cfg(windows)]
fn register_bin_drawing_callbacks(engine: Arc<Engine>, state: Arc<Mutex<HudState>>) {
    let engine_del = engine.clone();
    let state_save = state.clone();
    let save: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let text = match engine.save_drawing_png() {
            Ok(path) => format!("已保存：{path}"),
            Err(e) => format!("保存失败：{e}"),
        };
        state_save.lock().unwrap().status = text;
    });
    let state_del = state.clone();
    let delete: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        engine_del.delete_drawing();
        state_del.lock().unwrap().status = "已删除画面".to_string();
    });
    cooskydive::overlay_windows::set_drawing_action_callbacks(save, delete);
}

fn apply_clone_runtime(hud: &cooskydive::settings::HudSettings) {
    cooskydive::tts::set_fixed_sid(hud.tts_sid);
    if hud.clone_enabled && !hud.clone_ref_path.trim().is_empty() {
        cooskydive::tts::set_clone_ref(Some(std::path::PathBuf::from(hud.clone_ref_path.trim())));
    } else {
        cooskydive::tts::set_clone_ref(None);
    }
}

fn clone_save_json(hud: &cooskydive::settings::HudSettings) -> Value {
    json!({
        "cloneRefPath": hud.clone_ref_path,
        "ttsSid": hud.tts_sid,
        "cloneEnabled": hud.clone_enabled,
        "clones": hud.clones,
        "ttsSpeakers": tts_speakers_json(hud),
    })
}

fn sid_allowed(hud: &cooskydive::settings::HudSettings, sid: i32) -> bool {
    sid == cooskydive::tts::SID_AUTO
        || (0..=102).contains(&sid)
        || cooskydive::voice_clone::find_clone(&hud.clones, sid).is_some()
}

async fn handle_ipc(
    engine: &Arc<Engine>,
    settings: &CooskydiveSettings,
    history_dir: &std::path::Path,
    config_path: &std::path::Path,
    voice_reply: &Arc<AtomicBool>,
    state: &Arc<Mutex<HudState>>,
    cmd: &str,
    args: &Value,
) -> Result<Value, String> {
    match cmd {
        "miniskydide_ensure_started" => Ok(json!(0)),
        "miniskydide_send_text" => {
            let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
            let source = args.get("source").and_then(|v| v.as_str()).unwrap_or("voice");
            engine.submit_text(text, source)?;
            Ok(Value::Null)
        }
        "miniskydide_set_readonly_qa" => {
            let enabled = args.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
            engine.set_readonly_qa(enabled);
            Ok(json!(engine.readonly_qa()))
        }
        "miniskydide_set_interrupt" => {
            let enabled = args.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
            engine.set_interrupt_mode(enabled);
            Ok(json!(engine.interrupt_mode()))
        }
        "miniskydide_set_soft_pause" => {
            let paused = args.get("paused").and_then(|v| v.as_bool()).unwrap_or(false);
            engine.set_hud_paused(paused);
            Ok(Value::Null)
        }
        "miniskydide_edit_type" => {
            let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
            engine.edit_type(text)?;
            Ok(Value::Null)
        }
        "miniskydide_edit_navigate" => {
            let kind = args.get("kind").and_then(|v| v.as_str()).unwrap_or("");
            let index = args.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            let nav = cooskydive::engine::EditNav::from_kind_index(kind, index)
                .ok_or_else(|| format!("unknown edit navigation: {kind} {index}"))?;
            engine.edit_navigate(nav)?;
            Ok(Value::Null)
        }
        "miniskydide_edit_delete" => {
            let spec = args.get("spec").cloned().unwrap_or(Value::Null);
            let delete = cooskydive::engine::EditDelete::from_wire(&spec)
                .ok_or_else(|| format!("unknown edit delete spec: {spec}"))?;
            engine.edit_delete(delete)?;
            Ok(Value::Null)
        }
        "miniskydide_edit_mode" => {
            let enabled = args.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
            engine.set_edit_active(enabled);
            Ok(json!(engine.edit_active()))
        }
        "miniskydide_clear_pending_queue" => {
            engine.clear_pending_queue();
            Ok(Value::Null)
        }
        "miniskydide_send_partial" => {
            let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
            let outcome = engine.submit_partial_speech(text, true).await;
            Ok(json!(match outcome {
                PartialOutcome::InstantActed { verb } => format!("instant_acted:{verb}"),
                PartialOutcome::EarlyActed { verb } => format!("early_acted:{verb}"),
                PartialOutcome::AlreadyActed { verb } => format!("already_acted:{verb}"),
                PartialOutcome::QueuedAsNote => "queued".to_string(),
                PartialOutcome::Skipped { reason } => format!("skipped:{reason}"),
            }))
        }
        "miniskydide_stop_session" | "cua_overlay_stop_task" => {
            engine.cancel_current();
            Ok(Value::Null)
        }
        "cua_dictation_start" | "cua_dictation_feed" | "cua_dictation_stop" => {
            Err("streaming dictation unavailable in standalone (segment mode used)".to_string())
        }
        "computer_voice_transcribe" => {
            let b64 = args
                .get("wavBase64")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let asr = settings.asr.clone();
            let text = tokio::task::spawn_blocking(move || mic::transcribe_wav_base64(&asr, &b64))
                .await
                .map_err(|e| e.to_string())??;
            Ok(json!(text))
        }
        "recorder_window_open" => {
            Err("技能录制只在 CooCoder 桌面端可用".to_string())
        }
        "voice_asr_log" => {
            let step = args.get("step").and_then(|v| v.as_str()).unwrap_or("");
            let detail = args.get("detail").and_then(|v| v.as_str()).unwrap_or("");
            mic::append_asr_log(step, detail);
            Ok(Value::Null)
        }
        "cua_history_open" => {
            #[cfg(windows)]
            {
                if let Some(poster) = HISTORY_POSTER.lock().unwrap().clone() {
                    poster.open_history();
                    return Ok(Value::Null);
                }
            }
            open_config_file(history_dir);
            Ok(Value::Null)
        }
        "cua_history_list" => Ok(history_records(history_dir, args)),
        "cua_history_close" => {
            #[cfg(windows)]
            {
                if let Some(poster) = HISTORY_POSTER.lock().unwrap().clone() {
                    poster.close_history();
                }
            }
            Ok(Value::Null)
        }
        "cua_history_start_drag" => {
            #[cfg(windows)]
            {
                if let Some(poster) = HISTORY_POSTER.lock().unwrap().clone() {
                    poster.start_drag_history();
                }
            }
            Ok(Value::Null)
        }
        "cua_settings_start_drag" => {
            #[cfg(windows)]
            {
                if let Some(poster) = HISTORY_POSTER.lock().unwrap().clone() {
                    poster.start_drag_settings();
                }
            }
            Ok(Value::Null)
        }
        "cua_overlay_fit" => {
            #[cfg(windows)]
            {
                if let Some(poster) = HISTORY_POSTER.lock().unwrap().clone() {
                    poster.fit_hud(
                        args.get("chipWidth").and_then(|v| v.as_f64()).unwrap_or(0.0),
                        args.get("chipHeight").and_then(|v| v.as_f64()).unwrap_or(0.0),
                        args.get("lineWidth").and_then(|v| v.as_f64()).unwrap_or(0.0),
                        args.get("lineHeight").and_then(|v| v.as_f64()).unwrap_or(0.0),
                    );
                }
            }
            Ok(Value::Null)
        }
        "cua_overlay_collapse" => {
            #[cfg(windows)]
            {
                if let Some(poster) = HISTORY_POSTER.lock().unwrap().clone() {
                    poster.collapse_hud();
                }
            }
            Ok(Value::Null)
        }
        "cua_overlay_expand" => {
            #[cfg(windows)]
            {
                if let Some(poster) = HISTORY_POSTER.lock().unwrap().clone() {
                    poster.expand_hud();
                }
            }
            Ok(Value::Null)
        }
        "cua_overlay_start_drag" => {
            #[cfg(windows)]
            {
                if let Some(poster) = HISTORY_POSTER.lock().unwrap().clone() {
                    poster.start_drag();
                }
            }
            Ok(Value::Null)
        }
        "cua_settings_open" => {
            #[cfg(windows)]
            {
                if let Some(poster) = HISTORY_POSTER.lock().unwrap().clone() {
                    poster.open_settings();
                    return Ok(Value::Null);
                }
            }
            open_config_file(config_path);
            Ok(Value::Null)
        }
        "cua_settings_close" => {
            #[cfg(windows)]
            {
                if let Some(poster) = HISTORY_POSTER.lock().unwrap().clone() {
                    poster.close_settings();
                }
            }
            Ok(Value::Null)
        }
        "cua_settings_open_file" => {
            open_config_file(config_path);
            Ok(Value::Null)
        }
        "cua_settings_get" => {
            let loaded = load_hud_settings(config_path, settings);
            Ok(json!({
                "voiceReply": loaded.hud.voice_reply,
                "alwaysOnTop": loaded.hud.always_on_top,
                "locale": loaded.hud.locale,
                "ttsSid": cooskydive::tts::normalize_sid(loaded.hud.tts_sid),
                "cloneEnabled": loaded.hud.clone_enabled,
                "cloneRefPath": loaded.hud.clone_ref_path,
                "clones": loaded.hud.clones,
                "wakeEnabled": loaded.hud.wake_enabled,
                "wakeWord": loaded.hud.wake_word,
                "ttsSpeakers": tts_speakers_json(&loaded.hud),
                "baseUrl": loaded.llm.base_url,
                "model": loaded.llm.model,
                "dialect": loaded.llm.dialect,
                "apiKeyConfigured": !loaded.llm.api_key.trim().is_empty(),
            }))
        }
        "cua_settings_save_clone_recording" => {
            let wav_b64 = args
                .get("wavBase64")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let name = cooskydive::voice_clone::clean_clone_name(
                args.get("name").and_then(|v| v.as_str()).unwrap_or(""),
            )?;
            let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, wav_b64)
                .map_err(|_| "录音数据无效".to_string())?;
            let (samples, rate) = wav_mono_len(&bytes)?;
            if rate == 0 || (samples as f32 / rate as f32) < 3.0 {
                return Err("参考录音至少需要 3 秒，请按提示朗读后再保存".to_string());
            }
            let dest_dir = config_path
                .parent()
                .unwrap_or_else(|| std::path::Path::new("."))
                .join("voice-clone");
            std::fs::create_dir_all(&dest_dir).map_err(|e| e.to_string())?;
            let mut loaded = load_hud_settings(config_path, settings);
            let sid = cooskydive::voice_clone::next_clone_sid(&loaded.hud.clones);
            let dest = dest_dir.join(format!("clone-{sid}.wav"));
            std::fs::write(&dest, &bytes).map_err(|e| e.to_string())?;
            loaded.hud.clones.push(cooskydive::voice_clone::CloneVoice {
                id: format!("clone-{sid}"),
                name,
                path: dest.display().to_string(),
                sid,
            });
            loaded.hud.tts_sid = sid;
            loaded.hud.sync_clone_selection();
            std::fs::write(config_path, loaded.to_toml_string()).map_err(|e| e.to_string())?;
            apply_clone_runtime(&loaded.hud);
            Ok(clone_save_json(&loaded.hud))
        }
        "cua_settings_delete_clone" => {
            let sid = args.get("sid").and_then(|v| v.as_i64()).unwrap_or(-1) as i32;
            let mut loaded = load_hud_settings(config_path, settings);
            let Some(index) = loaded.hud.clones.iter().position(|clone| clone.sid == sid) else {
                return Err("没有这条克隆声音".to_string());
            };
            let removed = loaded.hud.clones.remove(index);
            let path = std::path::PathBuf::from(removed.path.trim());
            if path.is_file() {
                let _ = std::fs::remove_file(&path);
            }
            if loaded.hud.tts_sid == sid {
                loaded.hud.tts_sid = cooskydive::tts::SID_AUTO;
            }
            if loaded.hud.clone_ref_path.trim() == removed.path.trim() {
                loaded.hud.clone_ref_path.clear();
            }
            loaded.hud.sync_clone_selection();
            std::fs::write(config_path, loaded.to_toml_string()).map_err(|e| e.to_string())?;
            apply_clone_runtime(&loaded.hud);
            Ok(clone_save_json(&loaded.hud))
        }
        "cua_settings_save" => {
            let mut loaded = load_hud_settings(config_path, settings);
            if let Some(v) = args.get("voiceReply").and_then(|v| v.as_bool()) {
                loaded.hud.voice_reply = v;
            }
            if let Some(v) = args.get("ttsSid").and_then(|v| v.as_i64()) {
                let sid = v as i32;
                if !sid_allowed(&loaded.hud, sid) {
                    return Err("音色只支持自动、内置人声或已保存的克隆声音".to_string());
                }
                loaded.hud.tts_sid = sid;
            }
            if let Some(v) = args.get("cloneEnabled").and_then(|v| v.as_bool()) {
                loaded.hud.clone_enabled = v;
            }
            if let Some(v) = args.get("cloneRefPath").and_then(|v| v.as_str()) {
                loaded.hud.clone_ref_path = v.trim().to_string();
            }
            if cooskydive::voice_clone::is_clone_sid(loaded.hud.tts_sid) {
                loaded.hud.sync_clone_selection();
            } else if loaded.hud.clone_enabled {
                if let Some(clone) = loaded.hud.clones.first() {
                    loaded.hud.tts_sid = clone.sid;
                    loaded.hud.sync_clone_selection();
                }
            } else {
                loaded.hud.clone_enabled = false;
            }
            if let Some(v) = args.get("wakeEnabled").and_then(|v| v.as_bool()) {
                loaded.hud.wake_enabled = v;
            }
            if let Some(v) = args.get("wakeWord").and_then(|v| v.as_str()) {
                loaded.hud.wake_word = v.trim().to_string();
            }
            if let Some(v) = args.get("alwaysOnTop").and_then(|v| v.as_bool()) {
                loaded.hud.always_on_top = v;
                #[cfg(windows)]
                {
                    if let Some(poster) = HISTORY_POSTER.lock().unwrap().clone() {
                        poster.set_always_on_top(v);
                    }
                }
            }
            if let Some(v) = args.get("locale").and_then(|v| v.as_str()) {
                let locale = v.trim().to_ascii_lowercase();
                if !matches!(locale.as_str(), "auto" | "zh" | "en") {
                    return Err("语言只支持 auto、zh、en".to_string());
                }
                loaded.hud.locale = locale;
            }
            if let Some(v) = args.get("baseUrl").and_then(|v| v.as_str()) {
                let trimmed = v.trim();
                if trimmed.is_empty() {
                    return Err("Base URL 不能为空".to_string());
                }
                loaded.llm.base_url = trimmed.to_string();
            }
            if let Some(v) = args.get("model").and_then(|v| v.as_str()) {
                let trimmed = v.trim();
                if trimmed.is_empty() {
                    return Err("模型 ID 不能为空".to_string());
                }
                loaded.llm.model = trimmed.to_string();
            }
            if let Some(v) = args.get("dialect").and_then(|v| v.as_str()) {
                let dialect = v.trim().to_ascii_lowercase();
                if !matches!(dialect.as_str(), "auto" | "openai" | "deepseek") {
                    return Err("协议只支持 auto、openai、deepseek".to_string());
                }
                loaded.llm.dialect = dialect;
            }
            if let Some(v) = args.get("apiKey").and_then(|v| v.as_str()) {
                let trimmed = v.trim();
                if !trimmed.is_empty() {
                    loaded.llm.api_key = trimmed.to_string();
                }
            }
            std::fs::write(config_path, loaded.to_toml_string()).map_err(|e| e.to_string())?;
            engine.set_vision_config(loaded.to_vision_config());
            apply_clone_runtime(&loaded.hud);
            voice_reply.store(loaded.hud.voice_reply, Ordering::SeqCst);
            {
                let mut st = state.lock().unwrap();
                st.voice_reply = loaded.hud.voice_reply;
            }
            if !loaded.hud.voice_reply {
                cooskydive::tts::stop();
            }
            sync_ui_locale(&loaded.hud.locale);
            Ok(Value::Null)
        }
        "cua_settings_set_locale" => {
            let mut loaded = CooskydiveSettings::load_from_file(config_path).unwrap_or_else(|_| settings.clone());
            let locale = args
                .get("locale")
                .and_then(|v| v.as_str())
                .unwrap_or("auto")
                .trim()
                .to_ascii_lowercase();
            if !matches!(locale.as_str(), "auto" | "zh" | "en") {
                return Err("语言只支持 auto、zh、en".to_string());
            }
            loaded.hud.locale = locale.clone();
            std::fs::write(config_path, loaded.to_toml_string()).map_err(|e| e.to_string())?;
            sync_ui_locale(&locale);
            Ok(Value::Null)
        }
        "cua_settings_preview_tts" => {
            let sid = args
                .get("ttsSid")
                .and_then(|v| v.as_i64())
                .map(|v| v as i32)
                .unwrap_or(cooskydive::tts::SID_AUTO);
            let loaded = load_hud_settings(config_path, settings);
            if !sid_allowed(&loaded.hud, sid) {
                return Err("音色只支持自动、内置人声或已保存的克隆声音".to_string());
            }
            let clone_enabled = args
                .get("cloneEnabled")
                .and_then(|v| v.as_bool())
                .unwrap_or(loaded.hud.clone_enabled)
                || cooskydive::voice_clone::is_clone_sid(sid);
            let clone_ref_path = cooskydive::voice_clone::find_clone(&loaded.hud.clones, sid)
                .map(|clone| clone.path.clone())
                .unwrap_or_else(|| {
                    args.get("cloneRefPath")
                        .and_then(|v| v.as_str())
                        .unwrap_or(loaded.hud.clone_ref_path.as_str())
                        .trim()
                        .to_string()
                });
            if clone_enabled {
                if clone_ref_path.is_empty() || !std::path::Path::new(&clone_ref_path).is_file() {
                    return Err("请先录制并保存参考人声，再试听克隆声音".to_string());
                }
                cooskydive::tts::set_clone_ref(Some(std::path::PathBuf::from(&clone_ref_path)));
            } else {
                cooskydive::tts::set_clone_ref(None);
            }
            let text = cooskydive::tts::preview_text(sid).to_string();
            emit_voice_reply_state(true);
            // Detached: multi-second synthesis must not stall the serial IPC
            // loop (settings interactions queue behind it otherwise). The
            // invoke replies immediately; failure surfaces via HUD status.
            let hud_state = loaded.hud.clone();
            let state2 = state.clone();
            tokio::spawn(async move {
                let spoken = tokio::task::spawn_blocking(move || {
                    cooskydive::tts::speak_with_sid(&text, sid).is_ok()
                })
                .await
                .unwrap_or(false);
                apply_clone_runtime(&hud_state);
                emit_voice_reply_state(false);
                if !spoken {
                    if let Ok(mut st) = state2.lock() {
                        st.status = "试听失败".to_string();
                    }
                }
            });
            Ok(json!(true))
        }
        "voice_reply_ready" => {
            // Preload detached: first-load model init takes seconds and must
            // not stall the IPC loop.
            tokio::spawn(async move {
                let _ = tokio::task::spawn_blocking(cooskydive::tts::preload).await;
            });
            Ok(json!(cooskydive::tts::ready()))
        }
        "voice_reply_speaking" => Ok(json!(cooskydive::tts::speaking())),
        "voice_reply_stop" => {
            REPLY_GEN.fetch_add(1, Ordering::SeqCst);
            cooskydive::tts::stop();
            emit_voice_reply_state(false);
            Ok(Value::Null)
        }
        "voice_reply_speak" => {
            let text = args
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let generation = REPLY_GEN.fetch_add(1, Ordering::SeqCst) + 1;
            emit_voice_reply_state(true);
            // Detached like preview: broadcast synthesis must not stall the
            // serial IPC loop (commands and partials queue behind it).
            // Sentence-by-sentence into the frontend WebAudio queue (same
            // contract as the desktop host): first audio starts after the
            // first sentence synth, and sentences never cancel each other —
            // only a new generation supersedes the rest of this batch.
            tokio::spawn(async move {
                let gen = generation;
                let _ = tokio::task::spawn_blocking(move || {
                    for (seq, sentence) in
                        cooskydive::tts::split_sentences(&text).into_iter().enumerate()
                    {
                        if REPLY_GEN.load(Ordering::SeqCst) != gen {
                            return;
                        }
                        match cooskydive::tts::synthesize_wav_bytes(&sentence) {
                            Ok(wav) => emit_reply_audio(gen, seq as u32, &wav),
                            Err(_) => return,
                        }
                    }
                })
                .await;
                if REPLY_GEN.load(Ordering::SeqCst) == gen {
                    emit_voice_reply_state(false);
                }
            });
            Ok(json!(true))
        }
        "miniskydide_save_drawing" => engine.save_drawing_png().map(|p| json!(p)),
        "miniskydide_delete_drawing" => {
            engine.delete_drawing();
            Ok(Value::Null)
        }
        "miniskydide_set_drawing_mode" => {
            let enabled = args.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
            engine.set_drawing_mode(enabled);
            Ok(json!(enabled))
        }
        _ => Ok(Value::Null),
    }
}

#[cfg(windows)]
static HISTORY_POSTER: Mutex<Option<hud_web::WebPoster>> = Mutex::new(None);

/// Voice-reply batch generation, mirroring the desktop host: every new
/// `voice_reply_speak` supersedes the previous batch (frontend drops
/// stale queued audio by generation), stop invalidates in-flight synth.
static REPLY_GEN: AtomicU64 = AtomicU64::new(0);

fn resolved_ui_locale(pref: &str) -> &'static str {
    match resolve_locale(pref) {
        Locale::En => "en",
        Locale::Zh => "zh",
    }
}

fn sync_ui_locale(pref: &str) {
    #[cfg(windows)]
    {
        if let Some(poster) = HISTORY_POSTER.lock().unwrap().clone() {
            poster.sync_locale(resolved_ui_locale(pref));
        }
    }
    #[cfg(not(windows))]
    {
        let _ = pref;
    }
}

fn emit_voice_reply_state(speaking: bool) {
    #[cfg(windows)]
    {
        if let Some(poster) = HISTORY_POSTER.lock().unwrap().clone() {
            poster.emit_event("voice-reply-state", &json!({ "speaking": speaking }));
        }
    }
    #[cfg(not(windows))]
    {
        let _ = speaking;
    }
}

/// Ship one synthesized sentence to the HUD frontend for WebAudio queue
/// playback (same contract as the desktop host's `voice-reply-audio`).
/// Routing playback through the webview lets Chromium's echo canceller
/// use it as the far-end reference — native direct-out playback is
/// invisible to capture AEC and leaks echo back into ASR.
fn emit_reply_audio(generation: u64, seq: u32, wav: &[u8]) {
    #[cfg(windows)]
    {
        if let Some(poster) = HISTORY_POSTER.lock().unwrap().clone() {
            poster.emit_event(
                "voice-reply-audio",
                &json!({
                    "wavBase64": base64::Engine::encode(
                        &base64::engine::general_purpose::STANDARD,
                        wav
                    ),
                    "generation": generation,
                    "seq": seq,
                }),
            );
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (generation, seq, wav);
    }
}

fn wav_mono_len(wav: &[u8]) -> Result<(usize, u32), String> {
    if wav.len() < 44 || &wav[0..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return Err("参考音频不是 WAV".to_string());
    }
    let mut rate = 0u32;
    let mut channels = 1u16;
    let mut bits = 16u16;
    let mut data_len = 0usize;
    let mut pos = 12usize;
    while pos + 8 <= wav.len() {
        let size = u32::from_le_bytes(wav[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let start = pos + 8;
        let end = (start + size).min(wav.len());
        if &wav[pos..pos + 4] == b"fmt " && end - start >= 16 {
            channels = u16::from_le_bytes([wav[start + 2], wav[start + 3]]).max(1);
            rate = u32::from_le_bytes([wav[start + 4], wav[start + 5], wav[start + 6], wav[start + 7]]);
            bits = u16::from_le_bytes([wav[start + 14], wav[start + 15]]);
        } else if &wav[pos..pos + 4] == b"data" {
            data_len = end - start;
        }
        pos += 8 + size + (size % 2);
    }
    if rate == 0 || bits != 16 {
        return Err("只支持 16-bit WAV".to_string());
    }
    let frame = 2 * channels as usize;
    Ok((data_len / frame.max(1), rate))
}

fn history_records(history_dir: &std::path::Path, args: &Value) -> Value {
    let keyword = args
        .get("keyword")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_lowercase();
    let path = history_dir.join("events.jsonl");
    let Ok(raw) = std::fs::read_to_string(path) else {
        return json!([]);
    };
    let mut records = Vec::new();
    let mut current: Option<Value> = None;
    for line in raw.lines() {
        let Ok(ev) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let kind = ev.get("kind").and_then(|v| v.as_str()).unwrap_or("");
        if kind == "user_input" {
            if let Some(prev) = current.take() {
                records.push(prev);
            }
            let text = ev.get("text").and_then(|v| v.as_str()).unwrap_or("");
            let ts = ev
                .get("ts")
                .and_then(|v| v.as_str())
                .and_then(|s| s.strip_prefix('t'))
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0)
                * 1000;
            current = Some(json!({
                "id": format!("h{ts}"),
                "ts_ms": ts,
                "source": ev.get("source").and_then(|v| v.as_str()).unwrap_or("voice"),
                "text": text,
                "engine": "cooskydive",
                "target": "desktop",
                "status": "completed",
                "reply": Value::Null,
                "finished_ts_ms": ts,
                "steps": 0
            }));
        } else if kind == "fast_action" {
            if let Some(rec) = current.as_mut() {
                let steps = rec.get("steps").and_then(|v| v.as_u64()).unwrap_or(0) + 1;
                rec["steps"] = json!(steps);
                let raw_action = ev.get("raw").and_then(|v| v.as_str()).unwrap_or("");
                if raw_action.starts_with("say ") || raw_action.starts_with("done ") {
                    rec["reply"] = json!(raw_action);
                }
            }
        }
    }
    if let Some(prev) = current.take() {
        records.push(prev);
    }
    if !keyword.is_empty() {
        records.retain(|rec| {
            rec.get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_lowercase()
                .contains(&keyword)
        });
    }
    records.reverse();
    json!(records)
}

/// HUD mode is a GUI process and must not open a console. Terminal mode,
/// `--help`, and `--init-config` still need stdout, so attach the parent
/// console or allocate one only for those paths.
fn attach_console_for_cli() {
    #[cfg(windows)]
    {
        let terminal = std::env::var("COOSKYDIVE_TERMINAL")
            .map(|v| v.trim() == "1")
            .unwrap_or(false);
        let cli = std::env::args().any(|arg| arg == "--help" || arg == "-h" || arg == "--init-config");
        if !terminal && !cli {
            return;
        }
        unsafe {
            use windows::Win32::System::Console::{AllocConsole, AttachConsole, ATTACH_PARENT_PROCESS};
            if AttachConsole(ATTACH_PARENT_PROCESS).is_err() {
                let _ = AllocConsole();
            }
        }
    }
}

/// 退出时关掉常驻转写服务：子进程句柄在进程退出时不会自动被杀，
/// 历史上每次启动超时漏一个孤儿，累积到数十个占着固定端口。
struct AsrShutdownGuard;

impl Drop for AsrShutdownGuard {
    fn drop(&mut self) {
        cooskydive::asr::shutdown();
    }
}

fn main() {
    let _asr_guard = AsrShutdownGuard;
    attach_console_for_cli();
    let args: Vec<String> = std::env::args().collect();
    let mut config_path = default_config_path();
    let mut hud_dir_arg: Option<String> = None;
    let mut init_only = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--config" => {
                if i + 1 < args.len() {
                    config_path = std::path::PathBuf::from(&args[i + 1]);
                    i += 1;
                }
            }
            "--hud-dir" => {
                if i + 1 < args.len() {
                    hud_dir_arg = Some(args[i + 1].clone());
                    i += 1;
                }
            }
            "--init-config" => init_only = true,
            "--help" | "-h" => {
                println!("cooskydive standalone\n  --config <path>   settings file (default: {})\n  --hud-dir <path>  HUD frontend dist dir (default: ./hud-dist)\n  --init-config     write default settings file and exit", config_path.display());
                return;
            }
            _ => {}
        }
        i += 1;
    }

    if init_only || !config_path.exists() {
        if let Some(parent) = config_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let header = "# cooskydive settings (standalone mode)\n# 独立模式设置文件；合入宿主程序时不读取本文件。\n# Keys mirror the original MiniSkydive config.toml sections.\n\n";
        let mut defaults = CooskydiveSettings::default();
        autodetect_asr_defaults(&mut defaults);
        let body = defaults.to_toml_string();
        let _ = std::fs::write(&config_path, format!("{header}{body}"));
        if init_only {
            println!("{}: {}", strings(resolve_locale("auto")).config_created, config_path.display());
            return;
        }
    }

    load_dotenv_local(&config_path);
    let load_result = CooskydiveSettings::load_from_file(&config_path);
    let load_failed = load_result.is_err();
    let mut settings = match load_result {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            CooskydiveSettings::default()
        }
    };
    if let Ok(key) = std::env::var("COOSKYDIVE_API_KEY") {
        if !key.trim().is_empty() {
            settings.llm.api_key = key;
        }
    }
    if settings.hud.migrate_clones() {
        let _ = std::fs::write(&config_path, settings.to_toml_string());
    }
    let locale = resolve_locale(&settings.hud.locale);
    let strs = strings(locale);
    if load_failed {
        eprintln!("{}", strs.config_load_failed);
    }

    let config_dir = config_path
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let history_dir = settings.history_dir(&config_dir);

    let state = Arc::new(Mutex::new(HudState {
        strings: strs.clone(),
        locale,
        voice_reply: settings.hud.voice_reply,
        paused: false,
        mic_on: false,
        transcript: strs.listening.to_string(),
        reply: String::new(),
        status: strs.ready_hint.to_string(),
        input: String::new(),
        focus_input: false,
        pending_surrogate: None,
    }));
    let voice_reply_flag = Arc::new(AtomicBool::new(settings.hud.voice_reply));
    let tts_child: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
    let speaking_flag = Arc::new(AtomicBool::new(false));
    #[cfg(windows)]
    let web_slot: Arc<Mutex<Option<hud_web::WebPoster>>> = Arc::new(Mutex::new(None));
    let sink = Arc::new(Sink {
        state: state.clone(),
        voice_reply: voice_reply_flag.clone(),
        tts_child: tts_child.clone(),
        speaking: speaking_flag.clone(),
        #[cfg(windows)]
        web_slot: web_slot.clone(),
    });

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let mut engine_cfg = settings.to_engine_config();
    if let Ok(v) = std::env::var("COOSKYDIVE_GPU_VRAM_BYTES") {
        if let Ok(n) = v.trim().parse::<u64>() {
            engine_cfg.gpu_vram_bytes = Some(n);
        }
    }
    let engine: Arc<Engine> = runtime
        .block_on(async {
            Engine::new(
                settings.to_vision_config(),
                engine_cfg,
                &history_dir,
                sink,
                "cooskydive",
            )
        })
        .expect("engine init");
    #[cfg(windows)]
    register_bin_drawing_callbacks(engine.clone(), state.clone());
    // History is display-only. A new process starts with an empty command queue
    // and does not replay unfinished commands from the previous session.

    let (tx, mut rx) = mpsc::unbounded_channel::<BinCmd>();

    // Web HUD is available only on Windows in v1 (wry/WebView2); macOS and
    // Linux use the terminal loop. In web mode the frontend records audio
    // itself (getUserMedia), so the cpal segment mic stays off.
    #[cfg(windows)]
    let hud_dir = resolve_hud_dir(hud_dir_arg.clone());
    #[cfg(windows)]
    let web_mode = hud_dir.is_some()
        && std::env::var("COOSKYDIVE_TERMINAL").map(|v| v.trim() != "1").unwrap_or(true);

    #[cfg(not(windows))]
    let web_mode = false;

    if settings.asr.mode == "sherpa_exe" {
        let exe = settings.asr.exe_path.clone();
        let model = settings.asr.model_dir.clone();
        std::thread::spawn(move || {
            let _ = cooskydive::asr::preload(&exe, &model);
        });
    }
    apply_clone_runtime(&settings.hud);
    std::thread::spawn(|| {
        cooskydive::tts::preload();
    });

    let _mic_handle = if web_mode {
        None
    } else {
        match mic::start_mic(
            settings.asr.clone(),
            settings.vad.clone(),
            tx.clone(),
            speaking_flag.clone(),
        ) {
            Ok(m) => {
                state.lock().unwrap().mic_on = true;
                Some(m)
            }
            Err(_) => {
                state.lock().unwrap().status = strs.asr_not_configured.to_string();
                None
            }
        }
    };
    let paused_flag = Arc::new(AtomicBool::new(false));

    let engine2 = engine.clone();
    let state2 = state.clone();
    let settings2 = settings.clone();
    let strs2 = strs.clone();
    let tx_cmd = tx.clone();
    let speaking_flag2 = speaking_flag.clone();
    let history_dir2 = history_dir.clone();
    let config_path2 = config_path.clone();
    let runtime_handle = runtime.handle().clone();
    std::thread::spawn(move || {
        runtime_handle.block_on(async move {
            while let Some(cmd) = rx.recv().await {
                match cmd {
                    BinCmd::Submit(text) | BinCmd::SegmentText(text) => {
                        let live = load_hud_settings(&config_path2, &CooskydiveSettings::default());
                        handle_text(&engine2, &state2, &live, &strs2, &paused_flag, &tx_cmd, text).await;
                    }
                    BinCmd::PartialText(text) => {
                        if paused_flag.load(Ordering::SeqCst) {
                            continue;
                        }
                        if engine2.is_running() {
                            engine2.set_soft_pause(true);
                        }
                        let trimmed = text.trim();
                        if trimmed.is_empty() || is_filler(trimmed) {
                            continue;
                        }
                        let live = load_hud_settings(&config_path2, &CooskydiveSettings::default());
                        let guided = if live.hud.wake_enabled {
                            let wake_word = cooskydive::wake::effective_wake_word(
                                &live.hud.wake_word,
                                &live.hud.locale,
                                matches!(resolve_locale(&live.hud.locale), Locale::En),
                            );
                            cooskydive::wake::strip_wake_prefix(trimmed, &wake_word)
                        } else {
                            trimmed.to_string()
                        };
                        if guided.is_empty() {
                            continue;
                        }
                        let outcome = engine2.submit_partial_speech(&guided, true).await;
                        if matches!(
                            outcome,
                            PartialOutcome::InstantActed { .. } | PartialOutcome::EarlyActed { .. }
                        ) {
                            state2.lock().unwrap().transcript = guided;
                        }
                    }
                    BinCmd::BargeIn => {
                        kill_tts(&tts_child, &speaking_flag2);
                        cooskydive::tts::stop();
                    }
                    BinCmd::Stop => {
                        engine2.cancel_current();
                        state2.lock().unwrap().status = strs2.stop.to_string();
                    }
                    BinCmd::TogglePause => {
                        let now_paused = !paused_flag.load(Ordering::SeqCst);
                        paused_flag.store(now_paused, Ordering::SeqCst);
                        engine2.set_hud_paused(now_paused);
                        // Keep the microphone listening while paused so the wake word can resume.
                        let mut st = state2.lock().unwrap();
                        st.paused = now_paused;
                        st.status = if now_paused {
                            strs2.paused_text.to_string()
                        } else {
                            strs2.resumed_text.to_string()
                        };
                    }
                    BinCmd::ToggleVoiceReply => {
                        let now = !voice_reply_flag.load(Ordering::SeqCst);
                        voice_reply_flag.store(now, Ordering::SeqCst);
                        state2.lock().unwrap().voice_reply = now;
                        if !now {
                            kill_tts(&tts_child, &speaking_flag2);
                            cooskydive::tts::stop();
                        }
                    }
                    BinCmd::SetVoiceReply(now) => {
                        voice_reply_flag.store(now, Ordering::SeqCst);
                        state2.lock().unwrap().voice_reply = now;
                        if !now {
                            kill_tts(&tts_child, &speaking_flag2);
                            cooskydive::tts::stop();
                        }
                    }
                    BinCmd::OpenSettings => {
                        open_config_file(&config_path);
                        state2.lock().unwrap().status = strs2.config_opened.to_string();
                    }
                    BinCmd::Status(s) => {
                        state2.lock().unwrap().status = s;
                    }
                    BinCmd::IpcInvoke { id, cmd, args, reply } => {
                        let result = handle_ipc(
                            &engine2,
                            &settings2,
                            &history_dir2,
                            &config_path2,
                            &voice_reply_flag,
                            &state2,
                            &cmd,
                            &args,
                        )
                        .await;
                        let _ = reply.send(match result {
                            Ok(v) => (true, v),
                            Err(e) => (false, json!(e)),
                        });
                        let _ = id;
                    }
                }
            }
        });
    });

    #[cfg(windows)]
    {
        let mut ran_web = false;
        if web_mode {
            if let Some(dir) = hud_dir.clone() {
            match hud_web::run(
                dir,
                &strs.title,
                settings.hud.always_on_top,
                settings.hud.voice_reply,
                resolved_ui_locale(&settings.hud.locale),
                tx.clone(),
                state.clone(),
                web_slot.clone(),
                settings.llm.model.trim().is_empty(),
            ) {
                Ok(()) => ran_web = true,
                Err(e) => {
                    eprintln!("{e}; falling back to terminal mode");
                }
            }
            }
        }
        if !ran_web {
            run_terminal(tx.clone(), &strs, settings.llm.model.trim().is_empty());
        }
    }
    #[cfg(not(windows))]
    {
        run_terminal(tx.clone(), &strs, settings.llm.model.trim().is_empty());
    }
    let _ = write!(std::io::stdout(), "");
    engine.cancel_current();
}

fn run_terminal(tx: mpsc::UnboundedSender<BinCmd>, strs: &Strings, model_missing: bool) {
    println!("{}\n{}", strs.title, strs.terminal_help);
    if model_missing {
        println!("请先设置模型");
    }
    println!("{}", strs.ready_hint);
    let stdin = std::io::stdin();
    let mut locked = stdin.lock();
    use std::io::BufRead;
    loop {
        let mut raw = String::new();
        match locked.read_line(&mut raw) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => continue,
        }
        let line = raw.trim().to_string();
        if line.is_empty() {
            continue;
        }
        match line.as_str() {
            "/quit" | "/exit" => break,
            "/stop" => {
                let _ = tx.send(BinCmd::Stop);
            }
            "/pause" => {
                let _ = tx.send(BinCmd::TogglePause);
            }
            "/config" => {
                let _ = tx.send(BinCmd::OpenSettings);
            }
            _ => {
                let _ = tx.send(BinCmd::Submit(line));
            }
        }
    }
}

async fn handle_text(
    engine: &Arc<Engine>,
    state: &Arc<Mutex<HudState>>,
    settings: &CooskydiveSettings,
    strs: &Strings,
    paused: &Arc<AtomicBool>,
    tx: &mpsc::UnboundedSender<BinCmd>,
    text: String,
) {
    let trimmed = text.trim().to_string();
    if trimmed.is_empty() {
        return;
    }
    if is_pause_word(&trimmed) {
        let _ = tx.send(BinCmd::TogglePause);
        return;
    }
    if is_resume_word(&trimmed) {
        if paused.load(Ordering::SeqCst) {
            let _ = tx.send(BinCmd::TogglePause);
        }
        return;
    }
    let english_ui = matches!(resolve_locale(&settings.hud.locale), Locale::En);
    let wake_word = cooskydive::wake::effective_wake_word(
        &settings.hud.wake_word,
        &settings.hud.locale,
        english_ui,
    );
    let mut command = trimmed.clone();
    if settings.hud.wake_enabled && cooskydive::wake::wake_matches(&trimmed, &wake_word) {
        if paused.load(Ordering::SeqCst) {
            paused.store(false, Ordering::SeqCst);
            engine.set_hud_paused(false);
            let mut st = state.lock().unwrap();
            st.paused = false;
            st.status = strs.resumed_text.to_string();
        }
        // 唤醒后打开语音播报，后续回复也走语音。
        let _ = tx.send(BinCmd::SetVoiceReply(true));
        command = cooskydive::wake::strip_wake_prefix(&trimmed, &wake_word);
        if command.is_empty() {
            let ack = if english_ui {
                "I'm listening. Go ahead."
            } else {
                "我在听，您说。"
            };
            state.lock().unwrap().status = ack.to_string();
            let ack = ack.to_string();
            std::thread::spawn(move || {
                let _ = cooskydive::tts::speak(&ack);
            });
            return;
        }
    }
    if is_qa_on_word(&command) {
        engine.set_readonly_qa(true);
        state.lock().unwrap().status = if english_ui {
            "Question mode on".to_string()
        } else {
            "已进入问答模式".to_string()
        };
        return;
    }
    if is_qa_off_word(&command) {
        engine.set_readonly_qa(false);
        state.lock().unwrap().status = if english_ui {
            "Operation mode on".to_string()
        } else {
            "已进入操作模式".to_string()
        };
        return;
    }
    if is_reply_on_word(&command) {
        let _ = tx.send(BinCmd::SetVoiceReply(true));
        return;
    }
    if is_reply_off_word(&command) {
        let _ = tx.send(BinCmd::SetVoiceReply(false));
        return;
    }
    if cooskydive::wake::is_clear_queue_phrase(&command) {
        engine.clear_pending_queue();
        state.lock().unwrap().status = if english_ui {
            "Queue cleared".to_string()
        } else {
            "已清空队列".to_string()
        };
        return;
    }
    if is_filler(&command) {
        return;
    }
    if !cooskydive::cmd_queue::voice_utterance_ready(&command) {
        return;
    }
    if paused.load(Ordering::SeqCst) {
        return;
    }
    let trimmed = command;
    {
        let mut st = state.lock().unwrap();
        st.transcript = trimmed.clone();
        st.status = strs.listening.to_string();
    }
    if match_instant_partial_prep(&trimmed, &settings.agent.device_target).is_some() {
        let outcome = engine.submit_partial_speech(&trimmed, true).await;
        match outcome {
            PartialOutcome::InstantActed { .. } | PartialOutcome::EarlyActed { .. } => return,
            _ => {}
        }
    }
    if let Err(e) = engine.submit_text(&trimmed, "voice") {
        state.lock().unwrap().status = e;
    }
}

#[allow(dead_code)]
fn _engine_cfg_default() -> EngineConfig {
    EngineConfig::default()
}
