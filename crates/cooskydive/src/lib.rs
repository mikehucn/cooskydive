//! cooskydive — vision-driven desktop GUI agent loop (host-agnostic core).
//!
//! Derived from MiniSkydive (Apache-2.0, see NOTICE). The desktop app and
//! the `cooskydive-mcp` sidecar are thin hosts around this crate: capture,
//! input execution, event transport and history location are injected via
//! traits, so the loop logic compiles and tests without any host framework.
//!
//! # Loop shape
//!
//! A low-thinking FAST loop streams one model call per step and executes
//! action lines as they generate; a reflection verifier runs only when
//! the fast loop stops. Partial speech gets speculative treatment
//! (zero-LLM instant opens, one-step ephemeral probes, live notes into
//! running tasks, KV prefill warming).
//!
//! # Platform support
//!
//! Windows and macOS executors/capture are included (Linux is not yet
//! supported; Android works through ADB when `device_target="android"`).
//! Overlay annotations (pen/marker/label/caption) are recorded but not
//! yet rendered — see README "Known limitations".

pub mod android;
pub mod asr;
pub mod bash_tool;
pub mod capture;
pub mod cmd_queue;
pub mod config;
pub mod drawing;
pub mod engine;
pub mod executor;
pub mod grounder;
pub mod history;
pub mod learned;
pub mod llm;
pub mod memory;
#[cfg(windows)]
pub mod overlay_windows;
pub mod parser;
pub mod prompts;
pub mod reflector;
pub mod settings;
pub mod moss;
pub mod tts;
pub mod types;
pub mod voice_clone;
pub mod wake;
pub mod window_activate;

pub use config::{Dialect, EngineConfig, VisionModelConfig};
pub use engine::{Engine, EngineEventSink, NoopSink};
pub use types::{
    ActionCommand, ActionResult, DisplayInfo, EngineEvent, PartialOutcome, ScreenFrame,
};
