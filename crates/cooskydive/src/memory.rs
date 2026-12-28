//! Append-only sliding-window memory with KV-prefix stability, ported from
//! upstream `context/memory.py` (Apache-2.0). The system prompt is the
//! pinned prefix (turn 0); the first user/assistant pair is also pinned.
//! Older turns are compacted into a summary turn when over budget.
//! Speculative probes use `messages_with_ephemeral_user`, which never
//! mutates committed memory.

use std::sync::Mutex;

use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde_json::{json, Value};

use crate::config::EngineConfig;
use crate::types::ScreenFrame;

#[cfg(test)]
mod tests;

/// Rough token estimate: CJK chars ≈ 1 token, others ≈ 4 chars/token.
pub fn estimate_tokens(text: &str) -> usize {
    let mut total = 0usize;
    let mut ascii_run = 0usize;
    for ch in text.chars() {
        let cp = ch as u32;
        let cjk = (0x3400..=0x9FFF).contains(&cp)
            || (0xF900..=0xFAFF).contains(&cp)
            || (0x20000..=0x2FA1F).contains(&cp);
        if cjk {
            total += (ascii_run + 3) / 4;
            ascii_run = 0;
            total += 1;
        } else {
            ascii_run += 1;
        }
    }
    total + (ascii_run + 3) / 4
}

fn compact_snippet(text: &str) -> String {
    let t: String = text.chars().take(120).collect();
    if text.chars().count() > 120 {
        format!("{t}…")
    } else {
        t
    }
}

/// Source text for compaction summaries: drop per-turn prompt boilerplate
/// (mode banner, fixed output contract, resolution/step scaffolding) so the
/// 120-char snippet budget carries goals, plans and action lines instead of
/// repeated template text. Falls back to the raw text when nothing survives.
fn summary_source(text: &str) -> String {
    let kept: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .filter(|l| !l.starts_with("[MODE:"))
        .filter(|l| !l.starts_with("Emit exactly one GUI command"))
        .filter(|l| !l.starts_with("Screenshot resolution:"))
        .filter(|l| !l.starts_with("Coordinates:"))
        .filter(|l| !l.starts_with("Step:"))
        .collect();
    if kept.is_empty() {
        text.to_string()
    } else {
        kept.join("\n")
    }
}

#[derive(Debug, Clone)]
struct Turn {
    role: String,
    text: String,
    frames: Vec<ScreenFrame>,
    #[allow(dead_code)]
    tag: String,
}

#[derive(Debug)]
pub struct Memory {
    system_prompt: String,
    max_tokens: usize,
    server_clamp: Option<usize>,
    needs_prefill: bool,
    turns: Vec<Turn>,
    usage: Value,
}

impl Memory {
    pub fn new(system_prompt: String, cfg: &EngineConfig) -> Self {
        Self {
            system_prompt,
            max_tokens: cfg.memory_max_tokens,
            server_clamp: None,
            needs_prefill: false,
            turns: Vec::new(),
            usage: Value::Null,
        }
    }

    pub fn set_system_prompt(&mut self, prompt: String) -> bool {
        if prompt == self.system_prompt {
            return false;
        }
        self.system_prompt = prompt;
        self.needs_prefill = true;
        true
    }

    /// Effective token budget: the configured window, optionally clamped
    /// down to the deployed server's `max_model_len`. Never raised above
    /// the configured window.
    pub fn effective_max_tokens(&self) -> usize {
        match self.server_clamp {
            Some(c) => self.max_tokens.min(c),
            None => self.max_tokens,
        }
    }

    /// Record the server-reported context limit (upstream auto-clamp).
    /// Values below 4096 are ignored as bogus.
    pub fn set_server_max_model_len(&mut self, server_len: Option<usize>) -> usize {
        if let Some(len) = server_len {
            if len >= 4096 {
                self.server_clamp = Some(len);
            }
        }
        self.effective_max_tokens()
    }

    pub fn needs_prefill(&self) -> bool {
        self.needs_prefill
    }

    pub fn mark_prefilled(&mut self) {
        self.needs_prefill = false;
    }

    pub fn record_usage(&mut self, usage: Value) {
        if usage.is_object() {
            self.usage = usage;
        }
    }

    pub fn usage(&self) -> &Value {
        &self.usage
    }

    fn turn_tokens(turn: &Turn) -> usize {
        estimate_tokens(&turn.text) + turn.frames.len() * 1024
    }

    pub fn total_tokens(&self) -> usize {
        estimate_tokens(&self.system_prompt) + self.turns.iter().map(Self::turn_tokens).sum::<usize>()
    }

    fn pinned_end(&self) -> usize {
        // Pin system-adjacent first user+assistant pair (goal anchor).
        let mut n = 0;
        if !self.turns.is_empty() && self.turns[0].role == "user" {
            n = 1;
            if self.turns.len() > 1 && self.turns[1].role == "assistant" {
                n = 2;
            }
        }
        n
    }

    pub fn append_user(&mut self, text: &str, frames: Vec<ScreenFrame>, tag: &str) {
        let has_frames = !frames.is_empty();
        self.turns.push(Turn {
            role: "user".to_string(),
            text: text.to_string(),
            frames,
            tag: tag.to_string(),
        });
        // 新截图入窗后只留最近一轮画面。失败指令不会走到步进裁剪，
        // 旧图若继续内联，提示词会超过模型窗口。
        if has_frames {
            self.prune_to_recent_frames(1);
        }
        self.maybe_compact();
    }

    pub fn append_assistant(&mut self, text: &str, tag: &str) {
        self.turns.push(Turn {
            role: "assistant".to_string(),
            text: text.to_string(),
            frames: Vec::new(),
            tag: tag.to_string(),
        });
        self.maybe_compact();
    }

    fn maybe_compact(&mut self) {
        // Block-evict oldest unpinned turns into one summary user turn.
        while self.total_tokens() > self.effective_max_tokens() {
            let pin = self.pinned_end();
            if self.turns.len() <= pin + 2 {
                break;
            }
            let evict_end = (pin + 2).min(self.turns.len());
            let evicted: Vec<Turn> = self.turns.drain(pin..evict_end).collect();
            // Migrate a previous summary line-by-line instead of re-snippetting
            // it: truncating the old summary to its first 120 chars each round
            // kept only its header and silently dropped every preserved line.
            let mut summary_lines: Vec<String> = Vec::new();
            for t in &evicted {
                if t.tag == "compaction_summary" {
                    for line in t.text.lines() {
                        let l = line.trim();
                        if l.starts_with("- [") {
                            summary_lines.push(l.to_string());
                        }
                    }
                } else {
                    summary_lines.push(format!(
                        "- [{}] {}",
                        t.role,
                        compact_snippet(&summary_source(&t.text))
                    ));
                }
            }
            // Bound the summary by token budget (10% of the window, clamped):
            // drop oldest lines first so preserved context cannot crowd out
            // the live turns it summarizes.
            let budget = (self.effective_max_tokens() / 10).clamp(200, 2000);
            let mut summary_tokens: usize = summary_lines.iter().map(|l| estimate_tokens(l)).sum();
            while summary_lines.len() > 1 && summary_tokens > budget {
                let dropped = summary_lines.remove(0);
                summary_tokens -= estimate_tokens(&dropped);
            }
            let mut summary = String::from("Archived earlier turns (files may still be recalled):");
            for l in &summary_lines {
                summary.push('\n');
                summary.push_str(l);
            }
            self.turns.insert(
                pin,
                Turn {
                    role: "user".to_string(),
                    text: summary,
                    frames: Vec::new(),
                    tag: "compaction_summary".to_string(),
                },
            );
            self.needs_prefill = true;
        }
    }

    /// Strip inline images from all but the most recent `keep_recent` frames.
    /// Older frames remain referenced by seq text (recall can fetch originals).
    pub fn prune_old_images(&mut self, keep_recent: usize) {
        let mut seen: Vec<usize> = Vec::new(); // turn indexes holding frames, newest last
        for (i, t) in self.turns.iter().enumerate() {
            if !t.frames.is_empty() {
                seen.push(i);
            }
        }
        if seen.len() <= keep_recent {
            return;
        }
        let cut = seen.len() - keep_recent;
        for &i in &seen[..cut] {
            let seqs: Vec<String> = self.turns[i]
                .frames
                .iter()
                .map(|f| format!("seq={}", f.seq))
                .collect();
            let note = format!("[archived frames {}]", seqs.join(","));
            if self.turns[i].text.is_empty() {
                self.turns[i].text = note;
            }
            self.turns[i].frames.clear();
        }
    }

    fn format_message(turn: &Turn) -> Value {
        if turn.frames.is_empty() {
            return json!({ "role": turn.role, "content": turn.text });
        }
        let mut content = Vec::new();
        if !turn.text.is_empty() {
            content.push(json!({ "type": "text", "text": turn.text }));
        }
        for f in &turn.frames {
            content.push(json!({
                "type": "image_url",
                "image_url": { "url": format!("data:image/jpeg;base64,{}", B64.encode(&f.jpeg)) }
            }));
        }
        json!({ "role": turn.role, "content": content })
    }

    pub fn messages(&self) -> Vec<Value> {
        let mut out = Vec::with_capacity(self.turns.len() + 1);
        out.push(json!({ "role": "system", "content": self.system_prompt }));
        for t in &self.turns {
            out.push(Self::format_message(t));
        }
        out
    }

    /// Committed messages plus one ephemeral user probe (never stored).
    pub fn messages_with_ephemeral_user(&self, text: &str, frames: &[ScreenFrame]) -> Vec<Value> {
        let mut out = self.messages();
        let probe = Turn {
            role: "user".to_string(),
            text: text.to_string(),
            frames: frames.to_vec(),
            tag: "ephemeral".to_string(),
        };
        out.push(Self::format_message(&probe));
        out
    }

    pub fn turn_count(&self) -> usize {
        self.turns.len()
    }

    /// Replace frames of older turns with seq placeholders, keeping the
    /// freshest `keep_recent` frames inline (used between FAST steps).
    pub fn prune_to_recent_frames(&mut self, keep_recent: usize) {
        self.prune_old_images(keep_recent);
    }
}

/// Thread-safe handle used by the engine.
pub type SharedMemory = Mutex<Memory>;
