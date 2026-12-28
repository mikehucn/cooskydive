//! Tests for [`super`] (`llm`).

use super::*;
use serde_json::json;

#[test]
fn reasoning_delta_counts_as_stream_activity() {
    assert!(delta_has_reasoning(&json!({"reasoning_content": "先看画布"})));
    assert!(delta_has_reasoning(&json!({"reasoning": "look"})));
}

#[test]
fn empty_or_content_only_delta_is_not_reasoning() {
    // 负例：只有动作正文、或思考字段为空时，不能当成思考心跳。
    assert!(!delta_has_reasoning(&json!({"content": "drag 1 2 3 4"})));
    assert!(!delta_has_reasoning(&json!({"reasoning_content": ""})));
    assert!(!delta_has_reasoning(&json!({})));
}

#[test]
fn set_config_replaces_live_model_id() {
    let client = LlmClient::new(VisionModelConfig {
        base_url: "https://example.com/v1".into(),
        api_key: String::new(),
        wire_model: "old-model".into(),
        dialect: Dialect::OpenAi,
        session_id: "desktop".into(),
        fallback_base_url: String::new(),
        fallback_model: String::new(),
        fallback_api_key: String::new(),
    });
    client.set_config(VisionModelConfig {
        base_url: "https://example.com/v1".into(),
        api_key: String::new(),
        wire_model: "new-model".into(),
        dialect: Dialect::OpenAi,
        session_id: "desktop".into(),
        fallback_base_url: String::new(),
        fallback_model: String::new(),
        fallback_api_key: String::new(),
    });
    assert_eq!(client.model(), "new-model");
}

#[test]
fn reflect_max_tokens_stays_within_endpoint_limit() {
    let client = LlmClient::new(VisionModelConfig {
        base_url: "https://example.com/v1".into(),
        api_key: String::new(),
        wire_model: "vision-model".into(),
        dialect: Dialect::OpenAi,
        session_id: "desktop".into(),
        fallback_base_url: String::new(),
        fallback_model: String::new(),
        fallback_api_key: String::new(),
    });
    let payload = client.build_reflect_payload(vec![json!({"role": "user", "content": "核对"})]);
    let max_tokens = payload["max_tokens"].as_u64().expect("max_tokens");
    assert!((1..=4096).contains(&max_tokens));
}

#[test]
fn reflect_budget_is_independent_of_user_wording() {
    // 负例：预算不随指令措辞变化。
    let client = LlmClient::new(VisionModelConfig {
        base_url: "https://example.com/v1".into(),
        api_key: String::new(),
        wire_model: "vision-model".into(),
        dialect: Dialect::OpenAi,
        session_id: "desktop".into(),
        fallback_base_url: String::new(),
        fallback_model: String::new(),
        fallback_api_key: String::new(),
    });
    let a = client.build_reflect_payload(vec![json!({"role": "user", "content": "返回桌面"})]);
    let b = client.build_reflect_payload(vec![json!({"role": "user", "content": "打开记事本"})]);
    assert_eq!(a["max_tokens"], b["max_tokens"]);
}

fn test_client() -> LlmClient {
    LlmClient::new(VisionModelConfig {
        base_url: "https://example.com/v1".into(),
        api_key: String::new(),
        wire_model: "vision-model".into(),
        dialect: Dialect::OpenAi,
        session_id: "desktop".into(),
        fallback_base_url: String::new(),
        fallback_model: String::new(),
        fallback_api_key: String::new(),
    })
}

#[test]
fn rescue_payload_is_small_json_only_and_keeps_reasoning_tail() {
    let client = test_client();
    let reasoning = format!("{}TAIL-END", "r".repeat(3000));
    let payload = client.rescue_payload(
        vec![json!({"role": "user", "content": "goal"})],
        &reasoning,
    );
    assert_eq!(payload["stream"], json!(false));
    assert_eq!(payload["max_tokens"], json!(512));
    assert_eq!(payload["response_format"]["type"], json!("json_object"));
    assert!(payload.get("stream_options").is_none());
    let last = payload["messages"]
        .as_array()
        .and_then(|a| a.last())
        .and_then(|m| m["content"].as_str())
        .expect("rescue prompt");
    assert!(last.contains("Output ONLY the final valid JSON object"));
    assert!(last.ends_with("TAIL-END\n\nOutput ONLY the final valid JSON object with exact keys: task_completed, should_continue, next_action_plan."));
    let excerpt = last
        .split("[Completed reasoning excerpt]\n")
        .nth(1)
        .and_then(|s| s.split("\n\nOutput ONLY").next())
        .expect("excerpt");
    assert_eq!(excerpt.chars().count(), 2000);
}

#[test]
fn parse_max_model_len_prefers_exact_model_then_first_field() {
    let v = json!({"data": [
        {"id": "other", "max_model_len": 8192},
        {"id": "vision-model", "max_model_len": 131072},
    ]});
    assert_eq!(parse_max_model_len(&v, "vision-model"), Some(131072));
    assert_eq!(parse_max_model_len(&v, "missing-model"), Some(8192));
    // 负例：没有任何条目带字段时保持 None，调用方维持配置窗口。
    let v2 = json!({"data": [{"id": "a"}]});
    assert_eq!(parse_max_model_len(&v2, "a"), None);
}

#[test]
fn fallback_stays_disabled_without_configured_endpoint() {
    let client = test_client();
    client.activate_fallback("HTTP 503");
    let cfg = client.config();
    assert_eq!(cfg.base_url, "https://example.com/v1");
    assert_eq!(cfg.wire_model, "vision-model");
    assert!(!client.dedup.lock().unwrap().fallback_active);
}

#[test]
fn fallback_switches_once_to_configured_endpoint() {
    let client = LlmClient::new(VisionModelConfig {
        base_url: "https://primary.example.com/v1".into(),
        api_key: "primary-key".into(),
        wire_model: "primary-model".into(),
        dialect: Dialect::OpenAi,
        session_id: "desktop".into(),
        fallback_base_url: "https://backup.example.com".into(),
        fallback_model: "backup-model".into(),
        fallback_api_key: "backup-key".into(),
    });
    client.activate_fallback("HTTP 503");
    let cfg = client.config();
    assert_eq!(cfg.base_url, "https://backup.example.com/v1");
    assert_eq!(cfg.wire_model, "backup-model");
    assert_eq!(cfg.api_key, "backup-key");
    assert!(client.dedup.lock().unwrap().fallback_active);
    // 只切换一次：再次触发不回切、不重复改写。
    client.activate_fallback("HTTP 502");
    assert_eq!(client.config().base_url, "https://backup.example.com/v1");
}
