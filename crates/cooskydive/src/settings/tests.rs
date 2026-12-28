//! Tests for [`super`] (settings).

use super::*;

#[test]
fn defaults_match_original_agent_config() {
    let s = CooskydiveSettings::default();
    assert_eq!(s.agent.max_steps_per_task, 36);
    assert_eq!(s.agent.fast_burst_max_steps, 12);
    assert_eq!(s.agent.post_action_settle_ms, 250);
    assert_eq!(s.agent.post_action_fresh_timeout_ms, 400);
    assert_eq!(s.agent.watch_max_edge, 1470);
    assert_eq!(s.agent.jpeg_quality, 65);
    assert_eq!(s.agent.early_action_min_chars, 3);
    assert_eq!(s.agent.early_action_max_per_utterance, 5);
    assert_eq!(s.context.memory_max_tokens, 32_000);
    assert_eq!(s.server.port, 8790);
    assert!(!s.hud.voice_reply);
    assert_eq!(s.hud.tts_sid, crate::tts::SID_AUTO);
    assert!(!s.hud.clone_enabled);
    assert!(s.hud.clones.is_empty());
    assert!(s.hud.wake_enabled);
    assert!(s.hud.wake_word.is_empty());
}

#[test]
fn toml_roundtrip_preserves_values() {
    let mut s = CooskydiveSettings::default();
    s.llm.base_url = "https://example.com/v1".to_string();
    s.llm.model = "vision-model-x".to_string();
    s.agent.allow_slow_bash = false;
    s.hud.voice_reply = true;
    s.hud.tts_sid = 58;
    let text = s.to_toml_string();
    let back: CooskydiveSettings = toml::from_str(&text).expect("parse roundtrip");
    assert_eq!(back.llm.model, "vision-model-x");
    assert!(!back.agent.allow_slow_bash);
    assert!(back.hud.voice_reply);
    assert_eq!(back.hud.tts_sid, 58);
}

#[test]
fn dialect_auto_follows_wire_model() {
    let mut s = CooskydiveSettings::default();
    s.llm.model = "deepseek-v4-flash".to_string();
    assert_eq!(s.to_vision_config().dialect, Dialect::DeepSeek);
    s.llm.model = "qwen-vl".to_string();
    assert_eq!(s.to_vision_config().dialect, Dialect::OpenAi);
    s.llm.dialect = "deepseek".to_string();
    assert_eq!(s.to_vision_config().dialect, Dialect::DeepSeek);
}

#[test]
fn partial_toml_fills_defaults() {
    let s: CooskydiveSettings =
        toml::from_str("[llm]\nmodel = \"m1\"\n").expect("partial parse");
    assert_eq!(s.llm.model, "m1");
    assert_eq!(s.agent.max_steps_per_task, 36);
    assert_eq!(s.hud.tts_sid, crate::tts::SID_AUTO);
    assert!(s.hud.wake_enabled);
}

#[test]
fn history_dir_defaults_under_config() {
    let s = CooskydiveSettings::default();
    let dir = s.history_dir(std::path::Path::new("/tmp/cfg"));
    assert!(dir.ends_with("runs/desktop"));
}
