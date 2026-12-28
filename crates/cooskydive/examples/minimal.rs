//! Minimal embedder example: construct an engine with a no-op sink.
//! A real host supplies its own capture executor pairing (platform
//! defaults here), event sink, history directory and model endpoint.

use std::sync::Arc;

use cooskydive::{
    Dialect, Engine, EngineConfig, NoopSink, VisionModelConfig,
};

fn main() -> Result<(), String> {
    let history_dir = std::env::temp_dir().join("cooskydive-example-runs");
    let engine: Arc<Engine> = Engine::new(
        VisionModelConfig {
            base_url: "http://127.0.0.1:11434/v1".to_string(),
            api_key: String::new(),
            wire_model: "vision-model".to_string(),
            dialect: Dialect::OpenAi,
            session_id: "desktop".to_string(),
            fallback_base_url: String::new(),
            fallback_model: String::new(),
            fallback_api_key: String::new(),
        },
        EngineConfig::default(),
        &history_dir,
        Arc::new(NoopSink),
        "cooskydive",
    )?;
    println!("engine ready for model: {}", engine.vision_model());
    println!("history dir: {}", history_dir.display());
    Ok(())
}
