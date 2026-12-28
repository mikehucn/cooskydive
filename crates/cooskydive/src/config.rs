//! Engine configuration. Defaults mirror the original MiniSkydive
//! `AgentConfig`/`ContextConfig` values (see `config.py:150-181` in the
//! vendored tree); deviations are documented where they occur.

/// Which model protocol dialect to speak.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    /// OpenAI-compatible chat completions.
    OpenAi,
    /// DeepSeek-compatible chat completions (reasoning replay conventions).
    DeepSeek,
}

impl Dialect {
    pub fn from_wire_model(wire_model: &str) -> Self {
        if wire_model.to_ascii_lowercase().contains("deepseek") {
            Dialect::DeepSeek
        } else {
            Dialect::OpenAi
        }
    }
}

/// A fully-resolved vision model endpoint, supplied by the host.
#[derive(Debug, Clone)]
pub struct VisionModelConfig {
    pub base_url: String,
    pub api_key: String,
    pub wire_model: String,
    pub dialect: Dialect,
    /// Dedup-proxy session bucket id (default "desktop" when empty).
    pub session_id: String,
    /// Fallback endpoint used once when the primary is unreachable
    /// (502-504 or pre-first-token connect failure). Empty = no fallback.
    pub fallback_base_url: String,
    pub fallback_model: String,
    pub fallback_api_key: String,
}

/// Runtime knobs for the FAST loop. Defaults match upstream.
#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub max_steps_per_task: usize,
    pub fast_burst_max_steps: usize,
    /// "smart" | "always"
    pub reflect_mode: String,
    /// "pixel" | "normalized"
    pub coord_space: String,
    /// Device target: "auto" | "windows" | "macos" | "linux" | "android"
    pub device_target: String,
    pub post_action_settle_ms: u64,
    pub post_action_fresh_timeout_ms: u64,
    pub watch_max_edge: u32,
    pub jpeg_quality: u8,
    pub early_action_on_partial: bool,
    pub early_action_min_chars: usize,
    pub early_action_max_per_utterance: usize,
    /// Slow-model bash tool loop switch. Original default is true; in this
    /// port it defaults OFF because the reflection loop can drive arbitrary
    /// shell commands (see plan: original weakness, optimized).
    /// Dry-run: simulate every action without touching real input
    /// (upstream `agent.dry_run`). Default off.
    pub dry_run: bool,
    /// Intent TTL in seconds: queued/pending commands older than this are
    /// skipped with a visible notice instead of executing stale.
    pub intent_ttl_s: u64,
    pub allow_slow_bash: bool,
    pub slow_bash_timeout_s: f64,
    pub slow_max_tool_rounds: usize,
    /// Bounded auto-continuations after a reflection refusal (0 = off).
    pub max_continuations: usize,
    /// Master switch for host-side checkpoint optimizations (unchanged-frame
    /// gate, batch checkpoints, reflection quick-pass). Off = legacy loop.
    pub local_checkpoint_enabled: bool,
    /// Optional already-running local vision server base URL for grounding.
    pub grounder_url: Option<String>,
    /// llama-server binary / model paths for the grounder to spawn its own.
    pub grounder_server_bin: Option<String>,
    pub grounder_model_path: Option<String>,
    pub grounder_mmproj_path: Option<String>,
    /// True only when `grounder_server_bin` is a GPU-capable build. A CPU
    /// build can never meet the locate deadline, so spawn stays disabled.
    pub grounder_server_is_gpu: bool,
    /// Dedicated VRAM bytes probed by the host at startup (None = unknown).
    pub gpu_vram_bytes: Option<u64>,
    /// Memory token budget (original 32K window).
    pub memory_max_tokens: usize,
    /// Frame archive retention cap (original: unbounded; optimized).
    pub frame_retention_max: usize,
    /// Android target only: adb serial (empty = default device).
    pub adb_serial: String,
    /// Android target only: adb executable path/name.
    pub adb_path: String,
    /// Directory-run default settle for MCP screenshot-after-action paths.
    pub app_open_wait_ms: u64,
    /// Verified command-pair learning for the fast path (default on).
    pub learned_memory: bool,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            max_steps_per_task: 36,
            fast_burst_max_steps: 12,
            reflect_mode: "smart".to_string(),
            coord_space: "pixel".to_string(),
            device_target: "auto".to_string(),
            post_action_settle_ms: 250,
            post_action_fresh_timeout_ms: 400,
            watch_max_edge: 1470,
            jpeg_quality: 65,
            early_action_on_partial: true,
            early_action_min_chars: 3,
            early_action_max_per_utterance: 5,
            dry_run: false,
            intent_ttl_s: 20,
            allow_slow_bash: false,
            slow_bash_timeout_s: 30.0,
            slow_max_tool_rounds: 12,
            max_continuations: 2,
            local_checkpoint_enabled: true,
            grounder_url: None,
            grounder_server_bin: None,
            grounder_model_path: None,
            grounder_mmproj_path: None,
            grounder_server_is_gpu: false,
            gpu_vram_bytes: None,
            memory_max_tokens: 32_000,
            frame_retention_max: 200,
            adb_serial: String::new(),
            adb_path: "adb".to_string(),
            app_open_wait_ms: 200,
            learned_memory: true,
        }
    }
}
