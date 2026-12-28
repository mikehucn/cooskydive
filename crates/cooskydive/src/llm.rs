//! Model client: streaming FAST action calls, low-thinking reflection
//! calls, image-dedup proxy support. Ported from upstream `llm/client.py`
//! (Apache-2.0): 3 attempts, 409 dedup补传，502–504/连接失败切换 fallback
//! 端点（仅首 token 前），反射空回时 reasoning rescue。

use std::collections::HashSet;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

use crate::config::{Dialect, VisionModelConfig};

#[derive(Debug, Default)]
struct DedupState {
    checked: bool,
    enabled: bool,
    uploaded: HashSet<String>,
    fallback_active: bool,
}

pub struct LlmClient {
    cfg: Mutex<VisionModelConfig>,
    http: reqwest::Client,
    dedup: Mutex<DedupState>,
}

pub struct FastOutcome {
    pub ttft_ms: Option<f64>,
    pub usage: Value,
}

impl LlmClient {
    pub fn new(cfg: VisionModelConfig) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(180))
            .pool_max_idle_per_host(4)
            // Some CDN fronts stall rustls HTTP/2 streams indefinitely
            // (observed on the default model endpoint); payloads here are
            // tiny, so HTTP/1.1 keep-alive is the safer default.
            .http1_only()
            .build()
            .unwrap_or_default();
        Self {
            cfg: Mutex::new(cfg),
            http,
            dedup: Mutex::new(DedupState::default()),
        }
    }

    fn config(&self) -> VisionModelConfig {
        self.cfg.lock().unwrap().clone()
    }

    /// Replace the live endpoint. The next model call uses the new values.
    pub fn set_config(&self, cfg: VisionModelConfig) {
        *self.cfg.lock().unwrap() = cfg;
        *self.dedup.lock().unwrap() = DedupState::default();
    }

    pub fn model(&self) -> String {
        self.config().wire_model
    }

    fn endpoint(&self) -> String {
        format!(
            "{}/chat/completions",
            self.config().base_url.trim_end_matches('/')
        )
    }

    fn base_root(&self) -> String {
        let b = self.config().base_url.trim_end_matches('/').to_string();
        if let Some(stripped) = b.strip_suffix("/v1") {
            stripped.to_string()
        } else {
            b
        }
    }

    fn headers(&self) -> reqwest::header::HeaderMap {
        let mut h = reqwest::header::HeaderMap::new();
        let api_key = self.config().api_key;
        if !api_key.is_empty() {
            if let Ok(v) = reqwest::header::HeaderValue::from_str(&format!("Bearer {api_key}")) {
                h.insert(reqwest::header::AUTHORIZATION, v);
            }
        }
        h
    }

    async fn ensure_dedup(&self) {
        {
            let st = self.dedup.lock().unwrap();
            if st.checked {
                return;
            }
        }
        let mut enabled = false;
        if let Ok(resp) = tokio::time::timeout(
            Duration::from_millis(1500),
            self.http
                .get(format!("{}/_dedup_health", self.base_root()))
                .send(),
        )
        .await
        {
            if let Ok(resp) = resp {
                if resp.status().is_success() {
                    if let Ok(v) = resp.json::<Value>().await {
                        enabled = v.get("image_dedup").and_then(|x| x.as_bool()) == Some(true);
                    }
                }
            }
        }
        let mut st = self.dedup.lock().unwrap();
        st.checked = true;
        st.enabled = enabled;
        if !enabled {
            st.uploaded.clear();
        }
    }

    /// Switch to the configured fallback endpoint once (upstream behavior):
    /// on 502-504 or a pre-first-token connect failure, swap base_url/model/
    /// key to the fallback values and reset dedup state. Without fallback
    /// values this only disables dedup, matching the previous behavior.
    fn activate_fallback(&self, _reason: &str) {
        let mut cfg = self.cfg.lock().unwrap();
        let fb_url = cfg.fallback_base_url.trim().trim_end_matches('/').to_string();
        let mut st = self.dedup.lock().unwrap();
        st.enabled = false;
        st.checked = true;
        st.uploaded.clear();
        if st.fallback_active || fb_url.is_empty() {
            return;
        }
        if fb_url == cfg.base_url.trim_end_matches('/') {
            return;
        }
        cfg.base_url = if fb_url.ends_with("/v1") {
            fb_url
        } else {
            format!("{fb_url}/v1")
        };
        if !cfg.fallback_model.trim().is_empty() {
            cfg.wire_model = cfg.fallback_model.trim().to_string();
        }
        if !cfg.fallback_api_key.trim().is_empty() {
            cfg.api_key = cfg.fallback_api_key.trim().to_string();
        }
        st.fallback_active = true;
    }

    fn is_dedup_enabled(&self) -> bool {
        self.dedup.lock().map(|s| s.enabled).unwrap_or(false)
    }

    /// Replace previously uploaded images with `cache://<sha256>` references.
    /// Returns (wire messages, keys newly sent raw in this request).
    fn compress_images(
        &self,
        messages: &[Value],
        force_keys: &HashSet<String>,
    ) -> (Vec<Value>, Vec<String>) {
        if !self.is_dedup_enabled() {
            return (messages.to_vec(), Vec::new());
        }
        let uploaded = self
            .dedup
            .lock()
            .map(|s| s.uploaded.clone())
            .unwrap_or_default();
        let mut newly: Vec<String> = Vec::new();
        let mut wire = Vec::with_capacity(messages.len());
        for msg in messages {
            let Some(content) = msg.get("content").and_then(|c| c.as_array()) else {
                wire.push(msg.clone());
                continue;
            };
            let mut new_content = Vec::with_capacity(content.len());
            for part in content {
                let is_image = part.get("type").and_then(|t| t.as_str()) == Some("image_url");
                if is_image {
                    if let Some(url) = part
                        .get("image_url")
                        .and_then(|i| i.get("url"))
                        .and_then(|u| u.as_str())
                    {
                        if let Some(b64) = url.strip_prefix("data:image/jpeg;base64,") {
                            let key = sha256_hex(b64.as_bytes());
                            let already = uploaded.contains(&key) || newly.contains(&key);
                            if already && !force_keys.contains(&key) {
                                new_content.push(json!({
                                    "type": "image_url",
                                    "image_url": { "url": format!("cache://{key}") }
                                }));
                                continue;
                            }
                            if !newly.contains(&key) {
                                newly.push(key);
                            }
                        }
                    }
                }
                new_content.push(part.clone());
            }
            let mut m = msg.clone();
            m["content"] = Value::Array(new_content);
            wire.push(m);
        }
        (wire, newly)
    }

    fn supports_template_kwargs(&self) -> bool {
        // Upstream `_supports_template_kwargs`: thinking kwargs only for
        // non-OpenAI/Gemini dialects on self-hosted OpenAI-compatible
        // endpoints (DeepSeek included).
        let cfg = self.config();
        match cfg.dialect {
            Dialect::OpenAi => false,
            Dialect::DeepSeek => {
                let u = cfg.base_url.to_ascii_lowercase();
                !(u.contains("api.openai.com")
                    || u.contains("generativelanguage.googleapis.com")
                    || u.contains("opencode.ai")
                    || cfg.api_key.starts_with("oc_sk_"))
            }
        }
    }

    fn build_fast_action_payload(&self, messages: Vec<Value>) -> Value {
        let cfg = self.config();
        let mut payload = json!({
            "model": cfg.wire_model,
            "messages": messages,
            "stream": true,
            "stream_options": {"include_usage": true},
            "max_tokens": 768,
            "temperature": 0.1,
        });
        if self.supports_template_kwargs() {
            let mut kw = json!({ "enable_thinking": false });
            if cfg.dialect == Dialect::DeepSeek {
                kw["thinking_mode"] = json!("chat");
            }
            payload["chat_template_kwargs"] = kw;
        }
        payload
    }

    fn build_reflect_payload(&self, messages: Vec<Value>) -> Value {
        let cfg = self.config();
        let mut payload = json!({
            "model": cfg.wire_model,
            "messages": messages,
            "stream": false,
            "temperature": 0.2,
            // 复核只要结构化短 JSON。6144 曾被接口以超出 [1,4096] 拒绝。
            "max_tokens": 4096,
            "response_format": {"type": "json_object"},
        });
        if self.supports_template_kwargs() {
            let mut kw = json!({ "enable_thinking": true, "reasoning_effort": "low" });
            if cfg.dialect == Dialect::DeepSeek {
                kw["thinking_mode"] = json!("thinking");
            } else {
                payload["reasoning_effort"] = json!("low");
            }
            payload["chat_template_kwargs"] = kw;
        }
        payload
    }

    /// Stream a FAST action response, forwarding content chunks to `tx`.
    pub async fn stream_fast_action(
        &self,
        messages: Vec<Value>,
        tx: mpsc::Sender<String>,
    ) -> Result<FastOutcome, String> {
        self.ensure_dedup().await;
        let t0 = Instant::now();
        let mut ttft_ms: Option<f64> = None;
        let mut usage = Value::Null;
        let mut force_keys: HashSet<String> = HashSet::new();
        for attempt in 0..3 {
            let (wire, newly) = self.compress_images(&messages, &force_keys);
            let payload = self.build_fast_action_payload(wire);
            let send_res = self
                .http
                .post(self.endpoint())
                .headers(self.headers())
                .json(&payload)
                .send()
                .await;
            let mut resp = match send_res {
                Ok(r) => r,
                Err(e) => {
                    if ttft_ms.is_none() && attempt == 0 {
                        self.activate_fallback(&e.to_string());
                        force_keys.clear();
                        continue;
                    }
                    return Err(format!("fast action connect error: {e}"));
                }
            };
            let status = resp.status();
            if status.as_u16() == 409 && attempt == 0 {
                let body = resp.text().await.unwrap_or_default();
                let mut missing: HashSet<String> = HashSet::new();
                if let Ok(v) = serde_json::from_str::<Value>(&body) {
                    if let Some(arr) = v.get("missing_keys").and_then(|x| x.as_array()) {
                        for x in arr {
                            if let Some(s) = x.as_str() {
                                missing.insert(s.to_string());
                            }
                        }
                    }
                }
                if let Ok(mut st) = self.dedup.lock() {
                    for k in &missing {
                        st.uploaded.remove(k);
                    }
                    if missing.is_empty() {
                        missing = st.uploaded.clone();
                    }
                }
                force_keys = missing;
                continue;
            }
            if [502, 503, 504].contains(&status.as_u16()) && attempt == 0 {
                self.activate_fallback(&format!("HTTP {status}"));
                force_keys.clear();
                continue;
            }
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                let snippet: String = body.chars().take(300).collect();
                return Err(format!("Fast action LLM HTTP {status}: {snippet}"));
            }
            {
                let mut st = self.dedup.lock().unwrap();
                for k in &newly {
                    st.uploaded.insert(k.clone());
                }
            }
            let mut yielded_any = false;
            let mut buf = String::new();
            let mut stream_err: Option<String> = None;
            loop {
                match tokio::time::timeout(std::time::Duration::from_secs(60), resp.chunk()).await {
                    Ok(Ok(Some(bytes))) => {
                        buf.push_str(&String::from_utf8_lossy(&bytes));
                        while let Some(pos) = buf.find('\n') {
                            let line: String = buf.drain(..=pos).collect();
                            let line = line.trim_end();
                            if !line.starts_with("data:") {
                                continue;
                            }
                            let data = line[5..].trim();
                            if data == "[DONE]" {
                                break;
                            }
                            let Ok(ev) = serde_json::from_str::<Value>(data) else {
                                continue;
                            };
                            if ev.get("error").is_some_and(|x| !x.is_null()) {
                                stream_err = Some("Fast action LLM stream error".to_string());
                                break;
                            }
                            if let Some(u) = ev.get("usage") {
                                if u.is_object() {
                                    usage = u.clone();
                                }
                            }
                            let delta = ev
                                .get("choices")
                                .and_then(|c| c.as_array())
                                .and_then(|a| a.first())
                                .and_then(|c| c.get("delta"));
                            let content = delta
                                .and_then(|d| d.get("content"))
                                .and_then(|c| c.as_str())
                                .unwrap_or("");
                            if !content.is_empty() {
                                if ttft_ms.is_none() {
                                    ttft_ms = Some(t0.elapsed().as_secs_f64() * 1000.0);
                                }
                                yielded_any = true;
                                if tx.send(content.to_string()).await.is_err() {
                                    return Ok(FastOutcome { ttft_ms, usage });
                                }
                            } else if delta.is_some_and(delta_has_reasoning) {
                                // 思考增量不是动作，但说明流还活着。不转发的话，
                                // 上层 25 秒收不到 content 就会把仍在思考的请求掐掉。
                                if tx.send("\n".to_string()).await.is_err() {
                                    return Ok(FastOutcome { ttft_ms, usage });
                                }
                            }
                        }
                        if stream_err.is_some() {
                            break;
                        }
                    }
                    Ok(Ok(None)) => break,
                    Err(_) => {
                        stream_err = Some("model stream stall timeout (60s)".to_string());
                        break;
                    }
                    Ok(Err(e)) => {
                        if !yielded_any && attempt == 0 {
                            self.activate_fallback(&e.to_string());
                            force_keys.clear();
                            stream_err = Some("__RETRY__".to_string());
                        } else {
                            stream_err = Some(format!("fast action stream error: {e}"));
                        }
                        break;
                    }
                }
            }
            if stream_err.as_deref() == Some("__RETRY__") {
                continue;
            }
            if let Some(err) = stream_err {
                return Err(err);
            }
            return Ok(FastOutcome { ttft_ms, usage });
        }
        Err("Fast action LLM failed after retries".to_string())
    }

    /// Non-streaming reflect call. Returns (content, reasoning_content, usage)
    /// so the caller can rescue an empty-content reply whose reasoning ate
    /// the whole reflect budget.
    pub async fn call_text(
        &self,
        messages: Vec<Value>,
    ) -> Result<(String, String, Value), String> {
        self.ensure_dedup().await;
        let mut force_keys: HashSet<String> = HashSet::new();
        for attempt in 0..2 {
            let (wire, newly) = self.compress_images(&messages, &force_keys);
            let payload = self.build_reflect_payload(wire);
            let resp = match self
                .http
                .post(self.endpoint())
                .headers(self.headers())
                .json(&payload)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    if attempt == 0 {
                        self.activate_fallback(&e.to_string());
                        continue;
                    }
                    return Err(format!("llm connect error: {e}"));
                }
            };
            let status = resp.status();
            if status.as_u16() == 409 && attempt == 0 {
                let body = resp.text().await.unwrap_or_default();
                if let Ok(v) = serde_json::from_str::<Value>(&body) {
                    if let Some(arr) = v.get("missing_keys").and_then(|x| x.as_array()) {
                        force_keys = arr
                            .iter()
                            .filter_map(|x| x.as_str().map(|s| s.to_string()))
                            .collect();
                    }
                }
                continue;
            }
            if [502, 503, 504].contains(&status.as_u16()) && attempt == 0 {
                self.activate_fallback(&format!("HTTP {status}"));
                continue;
            }
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                let snippet: String = body.chars().take(300).collect();
                return Err(format!("LLM HTTP {status}: {snippet}"));
            }
            {
                let mut st = self.dedup.lock().unwrap();
                for k in &newly {
                    st.uploaded.insert(k.clone());
                }
            }
            let v: Value = resp
                .json()
                .await
                .map_err(|e| format!("llm decode error: {e}"))?;
            let message = v
                .get("choices")
                .and_then(|c| c.as_array())
                .and_then(|a| a.first())
                .and_then(|c| c.get("message"));
            let content = message
                .and_then(|m| m.get("content"))
                .and_then(|c| c.as_str())
                .unwrap_or("")
                .to_string();
            let reasoning = message
                .and_then(|m| {
                    m.get("reasoning_content")
                        .or_else(|| m.get("reasoning"))
                })
                .and_then(|r| r.as_str())
                .unwrap_or("")
                .to_string();
            let usage = v.get("usage").cloned().unwrap_or(Value::Null);
            return Ok((content, reasoning, usage));
        }
        Err("LLM call failed after retries".to_string())
    }

    /// Low-thinking reflection call with elapsed measurement. When the
    /// reply content is empty but reasoning survived (reasoning spent the
    /// whole reflect budget inside `<think>`), rescue the JSON verdict with
    /// one thinking-off call (upstream behavior, 512-token budget).
    pub async fn reflect_low_thinking(
        &self,
        messages: Vec<Value>,
    ) -> Result<(String, f64, Value), String> {
        let t0 = Instant::now();
        let (text, reasoning, usage) = self.call_text(messages.clone()).await?;
        if text.trim().is_empty() && !reasoning.trim().is_empty() {
            if let Ok((rescued, _)) = self.rescue_json(&messages, &reasoning).await {
                if !rescued.trim().is_empty() {
                    return Ok((rescued, t0.elapsed().as_secs_f64() * 1000.0, usage));
                }
            }
        }
        Ok((text, t0.elapsed().as_secs_f64() * 1000.0, usage))
    }

    fn rescue_payload(&self, messages: Vec<Value>, reasoning: &str) -> Value {
        let tail: String = reasoning
            .chars()
            .rev()
            .take(2000)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        let mut msgs = messages;
        msgs.push(json!({
            "role": "user",
            "content": format!(
                "[Completed reasoning excerpt]\n{tail}\n\nOutput ONLY the final valid JSON object with exact keys: task_completed, should_continue, next_action_plan."
            )
        }));
        let mut payload = self.build_fast_action_payload(msgs);
        payload["stream"] = json!(false);
        if let Some(obj) = payload.as_object_mut() {
            obj.remove("stream_options");
        }
        payload["max_tokens"] = json!(512);
        payload["response_format"] = json!({"type": "json_object"});
        payload
    }

    async fn rescue_json(
        &self,
        messages: &[Value],
        reasoning: &str,
    ) -> Result<(String, Value), String> {
        self.ensure_dedup().await;
        // Images in the rescue prefix go through the same dedup proxy; the
        // appended excerpt is text-only, so compress first, then build.
        let (wire, newly) = self.compress_images(messages, &HashSet::new());
        let payload = self.rescue_payload(wire, reasoning);
        let resp = self
            .http
            .post(self.endpoint())
            .headers(self.headers())
            .json(&payload)
            .send()
            .await
            .map_err(|e| format!("llm rescue connect error: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("rescue HTTP {}", resp.status()));
        }
        {
            let mut st = self.dedup.lock().unwrap();
            for k in &newly {
                st.uploaded.insert(k.clone());
            }
        }
        let v: Value = resp
            .json()
            .await
            .map_err(|e| format!("rescue decode error: {e}"))?;
        let content = v
            .get("choices")
            .and_then(|c| c.as_array())
            .and_then(|a| a.first())
            .and_then(|c| c.get("message"))
            .and_then(|m| m.get("content"))
            .and_then(|c| c.as_str())
            .unwrap_or("")
            .to_string();
        let usage = v.get("usage").cloned().unwrap_or(Value::Null);
        Ok((content, usage))
    }

    /// Best-effort `/models` probe for the deployed server's context limit.
    /// Returns None on any failure; callers keep their configured window.
    pub async fn detect_max_model_len(&self) -> Option<usize> {
        let cfg = self.config();
        let url = format!("{}/models", cfg.base_url.trim_end_matches('/'));
        let resp = self
            .http
            .get(&url)
            .headers(self.headers())
            .timeout(Duration::from_secs(3))
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let v: Value = resp.json().await.ok()?;
        parse_max_model_len(&v, &cfg.wire_model)
    }

    /// Warm-up requests so the next FAST (and, for DeepSeek, reflect) call
    /// hits the provider KV/prefix cache. Payloads are built by the same
    /// builders as the real calls — a hand-rolled payload warms neither
    /// template tree. DeepSeek uses distinct chat/thinking prefixes, so
    /// both get a max_tokens=1 warm-up (upstream behavior).
    pub async fn prefill(&self, messages: Vec<Value>) {
        self.ensure_dedup().await;
        let mut req_msgs = messages;
        let last_is_user = req_msgs
            .last()
            .and_then(|m| m.get("role"))
            .and_then(|r| r.as_str())
            == Some("user");
        if !last_is_user {
            req_msgs.push(json!({"role": "user", "content": "[PREFILL]"}));
        }
        let (wire, newly) = self.compress_images(&req_msgs, &HashSet::new());
        let dialect = self.config().dialect;
        let endpoint = self.endpoint();
        let headers = self.headers();
        let mut fast = self.build_fast_action_payload(wire.clone());
        fast["stream"] = json!(false);
        if let Some(obj) = fast.as_object_mut() {
            obj.remove("stream_options");
        }
        fast["max_tokens"] = json!(1);
        let _ = tokio::time::timeout(
            Duration::from_secs(10),
            self.http
                .post(&endpoint)
                .headers(headers.clone())
                .json(&fast)
                .send(),
        )
        .await;
        if dialect == Dialect::DeepSeek {
            let mut slow = self.build_reflect_payload(wire);
            slow["max_tokens"] = json!(1);
            if let Some(obj) = slow.as_object_mut() {
                obj.remove("response_format");
            }
            let _ = tokio::time::timeout(
                Duration::from_secs(10),
                self.http
                    .post(&endpoint)
                    .headers(headers)
                    .json(&slow)
                    .send(),
            )
            .await;
        }
        {
            let mut st = self.dedup.lock().unwrap();
            for k in &newly {
                st.uploaded.insert(k.clone());
            }
        }
    }

    /// Best-effort cleanup of the dedup proxy bucket for this session.
    pub async fn release_remote_session(&self) {
        if !self.is_dedup_enabled() {
            return;
        }
        let session_id = self.config().session_id;
        let sid = if session_id.is_empty() {
            "desktop".to_string()
        } else {
            session_id
        };
        let _ = self
            .http
            .request(
                reqwest::Method::DELETE,
                format!("{}/_dedup_session/{sid}", self.base_root()),
            )
            .headers(self.headers())
            .send()
            .await;
    }
}

fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Extract a deployed `max_model_len` from an OpenAI-compatible `/models`
/// payload: exact wire-model id match first, otherwise the first entry that
/// carries the field. Pure parsing, unit-tested without a server.
fn parse_max_model_len(v: &Value, wire_model: &str) -> Option<usize> {
    let data = v.get("data")?.as_array()?;
    let pick = |e: &Value| {
        e.get("max_model_len")
            .and_then(|m| m.as_u64())
            .map(|n| n as usize)
    };
    for e in data {
        if e.get("id").and_then(|i| i.as_str()) == Some(wire_model) {
            if let Some(n) = pick(e) {
                return Some(n);
            }
        }
    }
    data.iter().find_map(pick)
}

/// 思考字段有字，表示模型还在出流，只是还没给出动作正文。
pub(crate) fn delta_has_reasoning(delta: &Value) -> bool {
    ["reasoning_content", "reasoning"].iter().any(|key| {
        delta
            .get(*key)
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.is_empty())
    })
}

/// Helper used by memory image formatting parity (exported for embedders).
pub fn data_url_jpeg(bytes: &[u8]) -> String {
    format!("data:image/jpeg;base64,{}", B64.encode(bytes))
}

#[allow(dead_code)]
fn _dialect_check(d: Dialect) -> bool {
    matches!(d, Dialect::DeepSeek)
}

#[cfg(test)]
mod tests;
