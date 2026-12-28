//! Standalone-mode settings schema, mirroring the original MiniSkydive
//! `config.toml` sections (llm / agent / context / vad / asr / server)
//! plus a `hud` section for the standalone HUD window.
//!
//! Hosts that embed the engine (e.g. a desktop host app) do NOT
//! read this file: they construct `EngineConfig` defaults plus their own
//! model-pool entry and pass those directly. This module exists so the
//! standalone `cooskydive` binary can run with its own settings file.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::config::{Dialect, EngineConfig, VisionModelConfig};

#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmSettings {
    #[serde(default = "default_base_url")]
    pub base_url: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub api_key: String,
    /// "auto" | "openai" | "deepseek"
    #[serde(default = "default_dialect")]
    pub dialect: String,
    /// Optional fallback endpoint, switched to once when the primary is
    /// unreachable. Empty (default) disables fallback.
    #[serde(default)]
    pub fallback_base_url: String,
    #[serde(default)]
    pub fallback_model: String,
    #[serde(default)]
    pub fallback_api_key: String,
}

fn default_base_url() -> String {
    "https://api.openai.com/v1".to_string()
}
fn default_dialect() -> String {
    "auto".to_string()
}

impl Default for LlmSettings {
    fn default() -> Self {
        Self {
            base_url: default_base_url(),
            model: String::new(),
            api_key: String::new(),
            dialect: default_dialect(),
            fallback_base_url: String::new(),
            fallback_model: String::new(),
            fallback_api_key: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentSettings {
    #[serde(default = "d_max_steps")]
    pub max_steps_per_task: usize,
    #[serde(default = "d_burst")]
    pub fast_burst_max_steps: usize,
    #[serde(default = "d_reflect_mode")]
    pub reflect_mode: String,
    #[serde(default = "d_coord")]
    pub coord_space: String,
    #[serde(default = "d_target")]
    pub device_target: String,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default = "d_intent_ttl")]
    pub intent_ttl_s: u64,
    #[serde(default = "d_settle")]
    pub post_action_settle_ms: u64,
    #[serde(default = "d_fresh")]
    pub post_action_fresh_timeout_ms: u64,
    #[serde(default = "d_edge")]
    pub watch_max_edge: u32,
    #[serde(default = "d_jpeg")]
    pub jpeg_quality: u8,
    #[serde(default = "d_true")]
    pub early_action_on_partial: bool,
    #[serde(default = "d_early_min")]
    pub early_action_min_chars: usize,
    #[serde(default = "d_early_max")]
    pub early_action_max_per_utterance: usize,
    /// Original default is true; standalone default here keeps parity but
    /// the embedding host overrides to false (see agent doc in config.rs).
    #[serde(default = "d_true")]
    pub allow_slow_bash: bool,
    #[serde(default = "d_bash_timeout")]
    pub slow_bash_timeout_s: f64,
    #[serde(default = "d_bash_rounds")]
    pub slow_max_tool_rounds: usize,
    #[serde(default = "d_continuations")]
    pub max_continuations: usize,
    #[serde(default = "d_true")]
    pub local_checkpoint_enabled: bool,
    #[serde(default)]
    pub grounder_url: Option<String>,
    #[serde(default)]
    pub grounder_server_bin: Option<String>,
    #[serde(default)]
    pub grounder_model_path: Option<String>,
    #[serde(default)]
    pub grounder_mmproj_path: Option<String>,
    /// True only when the configured server binary is a GPU build.
    #[serde(default)]
    pub grounder_server_is_gpu: bool,
}

fn d_max_steps() -> usize { 36 }
fn d_burst() -> usize { 12 }
fn d_reflect_mode() -> String { "smart".to_string() }
fn d_coord() -> String { "pixel".to_string() }
fn d_target() -> String { "auto".to_string() }
fn d_intent_ttl() -> u64 { 20 }
fn d_settle() -> u64 { 250 }
fn d_fresh() -> u64 { 400 }
fn d_edge() -> u32 { 1470 }
fn d_jpeg() -> u8 { 65 }
fn d_true() -> bool { true }
fn d_early_min() -> usize { 3 }
fn d_early_max() -> usize { 5 }
fn d_bash_timeout() -> f64 { 30.0 }
fn d_bash_rounds() -> usize { 12 }
fn d_continuations() -> usize { 2 }

impl Default for AgentSettings {
    fn default() -> Self {
        Self {
            max_steps_per_task: d_max_steps(),
            fast_burst_max_steps: d_burst(),
            reflect_mode: d_reflect_mode(),
            coord_space: d_coord(),
            device_target: d_target(),
            dry_run: false,
            intent_ttl_s: d_intent_ttl(),
            post_action_settle_ms: d_settle(),
            post_action_fresh_timeout_ms: d_fresh(),
            watch_max_edge: d_edge(),
            jpeg_quality: d_jpeg(),
            early_action_on_partial: true,
            early_action_min_chars: d_early_min(),
            early_action_max_per_utterance: d_early_max(),
            allow_slow_bash: true,
            slow_bash_timeout_s: d_bash_timeout(),
            slow_max_tool_rounds: d_bash_rounds(),
            max_continuations: d_continuations(),
            local_checkpoint_enabled: true,
            grounder_url: None,
            grounder_server_bin: None,
            grounder_model_path: None,
            grounder_mmproj_path: None,
            grounder_server_is_gpu: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextSettings {
    #[serde(default = "d_memory_tokens")]
    pub memory_max_tokens: usize,
    /// Empty = default under the config directory (`runs/<id>`).
    #[serde(default)]
    pub runs_dir: String,
    #[serde(default = "d_true")]
    pub persistent_desktop_memory: bool,
    #[serde(default = "d_desktop_id")]
    pub desktop_memory_id: String,
    #[serde(default = "d_frame_retention")]
    pub frame_retention_max: usize,
}

fn d_memory_tokens() -> usize { 32_000 }
fn d_desktop_id() -> String { "desktop".to_string() }
fn d_frame_retention() -> usize { 200 }

impl Default for ContextSettings {
    fn default() -> Self {
        Self {
            memory_max_tokens: d_memory_tokens(),
            runs_dir: String::new(),
            persistent_desktop_memory: true,
            desktop_memory_id: d_desktop_id(),
            frame_retention_max: d_frame_retention(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VadSettings {
    #[serde(default = "d_sample_rate")]
    pub sample_rate: u32,
    /// Trailing-silence endpoint threshold for standalone mic segments.
    #[serde(default = "d_endpoint_ms")]
    pub endpoint_silence_ms: u64,
    /// Stream partial transcripts while speaking and feed speculative
    /// steps (default off: repeated whole-segment decode costs CPU).
    #[serde(default)]
    pub streaming_partial: bool,
}

fn d_sample_rate() -> u32 { 16_000 }
fn d_endpoint_ms() -> u64 { 800 }

impl Default for VadSettings {
    fn default() -> Self {
        Self {
            sample_rate: d_sample_rate(),
            endpoint_silence_ms: d_endpoint_ms(),
            streaming_partial: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AsrSettings {
    /// "sherpa_exe" | "whisper_exe" | "none"
    #[serde(default = "d_asr_mode")]
    pub mode: String,
    /// Transcription executable path (sherpa-onnx-offline or whisper-cli).
    #[serde(default)]
    pub exe_path: String,
    /// Model directory: SenseVoice (model.int8.onnx + tokens.txt) for
    /// sherpa_exe, or the ggml *.bin weights directory for whisper_exe.
    #[serde(default)]
    pub model_dir: String,
    #[serde(default = "d_asr_lang")]
    pub language: String,
}

fn d_asr_mode() -> String { "none".to_string() }
fn d_asr_lang() -> String { "auto".to_string() }

impl Default for AsrSettings {
    fn default() -> Self {
        Self {
            mode: d_asr_mode(),
            exe_path: String::new(),
            model_dir: String::new(),
            language: d_asr_lang(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerSettings {
    #[serde(default = "d_host")]
    pub host: String,
    #[serde(default = "d_port")]
    pub port: u16,
}

fn d_host() -> String { "127.0.0.1".to_string() }
fn d_port() -> u16 { 8790 }

impl Default for ServerSettings {
    fn default() -> Self {
        Self {
            host: d_host(),
            port: d_port(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HudSettings {
    /// Speak reply lines instead of showing them (standalone HUD).
    #[serde(default)]
    pub voice_reply: bool,
    #[serde(default = "d_true")]
    pub always_on_top: bool,
    /// UI language: "auto" | "zh" | "en" (auto = OS UI language).
    #[serde(default = "d_locale")]
    pub locale: String,
    /// Built-in MOSS voice index. `-1` uses the first built-in voice.
    #[serde(default = "d_tts_sid")]
    pub tts_sid: i32,
    /// When true and `clone_ref_path` exists, speak with the cloned voice.
    #[serde(default)]
    pub clone_enabled: bool,
    #[serde(default)]
    pub clone_ref_path: String,
    /// Saved clone voices shown in the speaker dropdown.
    #[serde(default)]
    pub clones: Vec<crate::voice_clone::CloneVoice>,
    /// Listen for the wake word, including while paused.
    #[serde(default = "d_true")]
    pub wake_enabled: bool,
    /// Custom wake word. Empty uses the locale default.
    #[serde(default)]
    pub wake_word: String,
}

fn d_locale() -> String {
    "auto".to_string()
}

fn d_tts_sid() -> i32 {
    crate::tts::SID_AUTO
}

impl Default for HudSettings {
    fn default() -> Self {
        Self {
            voice_reply: false,
            always_on_top: true,
            locale: d_locale(),
            tts_sid: d_tts_sid(),
            clone_enabled: false,
            clone_ref_path: String::new(),
            clones: Vec::new(),
            wake_enabled: true,
            wake_word: String::new(),
        }
    }
}

impl HudSettings {
    /// Promote a legacy single reference file into the clone catalog.
    pub fn migrate_clones(&mut self) -> bool {
        crate::voice_clone::migrate_legacy_clone(
            &mut self.clones,
            &self.clone_ref_path,
            self.clone_enabled,
            &mut self.tts_sid,
            "克隆声音",
        )
    }

    /// Keep the active clone path aligned with the selected speaker id.
    pub fn sync_clone_selection(&mut self) {
        if let Some(clone) = crate::voice_clone::find_clone(&self.clones, self.tts_sid) {
            self.clone_enabled = true;
            self.clone_ref_path = clone.path.clone();
        } else {
            self.clone_enabled = false;
        }
    }
}

/// Full standalone settings file (mirrors original `config.toml` sections).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CooskydiveSettings {
    #[serde(default)]
    pub llm: LlmSettings,
    #[serde(default)]
    pub agent: AgentSettings,
    #[serde(default)]
    pub context: ContextSettings,
    #[serde(default)]
    pub vad: VadSettings,
    #[serde(default)]
    pub asr: AsrSettings,
    #[serde(default)]
    pub server: ServerSettings,
    #[serde(default)]
    pub hud: HudSettings,
}

impl CooskydiveSettings {
    pub fn load_from_file(path: &std::path::Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("read settings {} failed: {e}", path.display()))?;
        toml::from_str(&text).map_err(|e| format!("parse settings failed: {e}"))
    }

    pub fn to_toml_string(&self) -> String {
        toml::to_string_pretty(self).unwrap_or_default()
    }

    pub fn to_vision_config(&self) -> VisionModelConfig {
        let dialect = match self.llm.dialect.trim().to_ascii_lowercase().as_str() {
            "deepseek" => Dialect::DeepSeek,
            "openai" => Dialect::OpenAi,
            _ => Dialect::from_wire_model(&self.llm.model),
        };
        VisionModelConfig {
            base_url: self.llm.base_url.clone(),
            api_key: self.llm.api_key.clone(),
            wire_model: self.llm.model.clone(),
            dialect,
            session_id: self.context.desktop_memory_id.clone(),
            fallback_base_url: self.llm.fallback_base_url.clone(),
            fallback_model: self.llm.fallback_model.clone(),
            fallback_api_key: self.llm.fallback_api_key.clone(),
        }
    }

    pub fn to_engine_config(&self) -> EngineConfig {
        let a = &self.agent;
        EngineConfig {
            max_steps_per_task: a.max_steps_per_task,
            fast_burst_max_steps: a.fast_burst_max_steps,
            reflect_mode: a.reflect_mode.clone(),
            coord_space: a.coord_space.clone(),
            device_target: a.device_target.clone(),
            post_action_settle_ms: a.post_action_settle_ms,
            post_action_fresh_timeout_ms: a.post_action_fresh_timeout_ms,
            watch_max_edge: a.watch_max_edge,
            jpeg_quality: a.jpeg_quality,
            early_action_on_partial: a.early_action_on_partial,
            early_action_min_chars: a.early_action_min_chars,
            early_action_max_per_utterance: a.early_action_max_per_utterance,
            allow_slow_bash: a.allow_slow_bash,
            slow_bash_timeout_s: a.slow_bash_timeout_s,
            slow_max_tool_rounds: a.slow_max_tool_rounds,
            max_continuations: a.max_continuations,
            local_checkpoint_enabled: a.local_checkpoint_enabled,
            grounder_url: a.grounder_url.clone(),
            grounder_server_bin: a.grounder_server_bin.clone(),
            grounder_model_path: a.grounder_model_path.clone(),
            grounder_mmproj_path: a.grounder_mmproj_path.clone(),
            grounder_server_is_gpu: a.grounder_server_is_gpu,
            gpu_vram_bytes: None,
            dry_run: a.dry_run,
            intent_ttl_s: a.intent_ttl_s,
            memory_max_tokens: self.context.memory_max_tokens,
            frame_retention_max: self.context.frame_retention_max,
            adb_serial: String::new(),
            adb_path: "adb".to_string(),
            app_open_wait_ms: 200,
            learned_memory: true,
        }
    }

    /// History archive directory for the standalone binary.
    pub fn history_dir(&self, config_dir: &std::path::Path) -> PathBuf {
        if !self.context.runs_dir.trim().is_empty() {
            let p = PathBuf::from(&self.context.runs_dir);
            if p.is_absolute() {
                return p.join(&self.context.desktop_memory_id);
            }
            return config_dir.join(p).join(&self.context.desktop_memory_id);
        }
        config_dir
            .join("runs")
            .join(&self.context.desktop_memory_id)
    }
}

/// Default standalone config location:
/// `$COOSKYDIVE_CONFIG` > OS config dir `cooskydive/config.toml`.
pub fn default_config_path() -> PathBuf {
    if let Ok(p) = std::env::var("COOSKYDIVE_CONFIG") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    config_dir().join("config.toml")
}

pub fn config_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(v) = std::env::var("APPDATA") {
            return PathBuf::from(v).join("cooskydive");
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(v) = std::env::var("HOME") {
            return PathBuf::from(v)
                .join("Library/Application Support/cooskydive");
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        if let Ok(v) = std::env::var("XDG_CONFIG_HOME") {
            if !v.trim().is_empty() {
                return PathBuf::from(v).join("cooskydive");
            }
        }
        if let Ok(v) = std::env::var("HOME") {
            return PathBuf::from(v).join(".config/cooskydive");
        }
    }
    PathBuf::from(".cooskydive")
}
