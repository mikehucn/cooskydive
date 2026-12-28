//! Slow reflection (quality gate) after the FAST loop stops.
//! Ported from upstream `agent/reflector.py` (Apache-2.0): `evaluate`,
//! `evaluate_with_recall`, `evaluate_with_bash` share one reflect turn that
//! appends its prompt/reply to shared memory and parses strict JSON.

use std::sync::Mutex;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::llm::LlmClient;
use crate::memory::Memory;
use crate::types::ScreenFrame;

#[derive(Debug, Clone, Default, Deserialize, serde::Serialize)]
pub struct ReflectionDecision {
    #[serde(default)]
    pub task_completed: bool,
    #[serde(default)]
    pub should_continue: bool,
    #[serde(default)]
    pub next_action_plan: String,
}

pub fn parse_reflection_json(raw: &str) -> ReflectionDecision {
    parse_reflection_json_with_kind(raw).0
}

/// Parse plus classify the failure shape for telemetry: `ok`, `empty`,
/// `no_json` (no parseable object), or `missing_fields` (object present but
/// none of the protocol keys). Classification only — the fallback decision
/// keeps the historical continue-on-garbage behavior until telemetry from
/// real runs justifies flipping it.
pub fn parse_reflection_json_with_kind(raw: &str) -> (ReflectionDecision, &'static str) {
    let fallback = ReflectionDecision {
        task_completed: false,
        should_continue: true,
        next_action_plan: String::new(),
    };
    if raw.trim().is_empty() {
        return (fallback, "empty");
    }
    if let Some(start) = raw.find('{') {
        if let Some(end) = raw.rfind('}') {
            if end > start {
                if let Ok(v) = serde_json::from_str::<Value>(&raw[start..=end]) {
                    let has_keys = v.get("task_completed").is_some()
                        || v.get("should_continue").is_some()
                        || v.get("next_action_plan").is_some();
                    if let Ok(d) = serde_json::from_value::<ReflectionDecision>(v) {
                        let kind = if has_keys { "ok" } else { "missing_fields" };
                        return (d, kind);
                    }
                }
            }
        }
    }
    (fallback, "no_json")
}

pub struct ReflectReport {
    pub decision: ReflectionDecision,
    pub elapsed_ms: f64,
    pub usage: Value,
    /// Parse shape of the raw reply: ok / empty / no_json / missing_fields.
    pub parse_kind: &'static str,
}

fn ts_suffix() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("t={secs}")
}

async fn run_reflect_turn(
    llm: &LlmClient,
    memory: &Mutex<Memory>,
    prompt: &str,
    frames: &[ScreenFrame],
    tag_prefix: &str,
) -> Result<ReflectReport, String> {
    let msgs = {
        let mut mem = memory.lock().unwrap();
        mem.append_user(prompt, frames.to_vec(), &format!("{tag_prefix}_prompt"));
        mem.messages()
    };
    let (reply, elapsed_ms, usage) = llm.reflect_low_thinking(msgs).await?;
    {
        let mut mem = memory.lock().unwrap();
        mem.record_usage(usage.clone());
        mem.append_assistant(&reply, &format!("{tag_prefix}_reply"));
    }
    let (decision, parse_kind) = parse_reflection_json_with_kind(&reply);
    Ok(ReflectReport {
        decision,
        elapsed_ms,
        usage,
        parse_kind,
    })
}

/// Verification prompt for the plain reflect turn. Pure builder so the
/// evidence blocks (executed actions, frame facts, loop note) stay testable
/// without a live model call.
fn reflect_prompt(
    goal: &str,
    step: i64,
    frame: &ScreenFrame,
    executed_lines: &[String],
    loop_note: &str,
) -> String {
    let executed = if executed_lines.is_empty() {
        "- (no commands executed)".to_string()
    } else {
        executed_lines
            .iter()
            .map(|l| format!("- {l}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let frame_note = format!(
        "Post-action screenshot seq={} ({}x{} px; use pixel coordinates X in 0..{}, Y in 0..{}) captured at {}.",
        frame.seq, frame.width, frame.height, frame.width, frame.height, frame.ts_str
    );
    let loop_block = if loop_note.trim().is_empty() {
        String::new()
    } else {
        format!("{}\n", loop_note.trim())
    };
    format!(
        "[MODE: LOW_THINK_REFLECT]\nTimestamp: {}\nGoal: {goal}\nCompleted step: {step}\nActions executed:\n{executed}\n{frame_note}\n{loop_block}Verify strictly from the latest screenshot (attached) whether EVERY part of the goal is genuinely achieved. If an executed launch/open action already reported ok but its window is not yet visible in this frame, wait and re-check instead of repeating the same launch. Emit strict JSON with keys task_completed, should_continue, next_action_plan.",
        ts_suffix()
    )
}

#[cfg(test)]
mod tests;

/// Plain verification turn after the fast loop stops.
pub async fn evaluate(
    llm: &LlmClient,
    memory: &Mutex<Memory>,
    goal: &str,
    step: i64,
    frame: &ScreenFrame,
    extra_frames: &[ScreenFrame],
    executed_lines: &[String],
    loop_note: &str,
) -> Result<ReflectReport, String> {
    let prompt = reflect_prompt(goal, step, frame, executed_lines, loop_note);
    let mut frames = vec![frame.clone()];
    frames.extend(extra_frames.iter().cloned());
    run_reflect_turn(
        llm,
        memory,
        &prompt,
        &frames,
        &format!("reflect_step_{step}"),
    )
    .await
}

/// Verification fed with recalled archived history (text + frames).
pub async fn evaluate_with_recall(
    llm: &LlmClient,
    memory: &Mutex<Memory>,
    goal: &str,
    step: i64,
    recalled_text: &str,
    recalled_frames: &[ScreenFrame],
    recall_index: usize,
) -> Result<ReflectReport, String> {
    let prompt = format!(
        "[MODE: LOW_THINK_REFLECT]\nTimestamp: {}\nGoal: {goal}\n[RECALLED HISTORY]\n{recalled_text}\nUse the recalled operations and attached historical screenshots to decide the actual task status, run another `recall_history ...` / `run_bash ...` if needed, or emit a concrete next_action_plan. Keep reasoning concise and emit strict JSON immediately with exact keys: task_completed, should_continue, next_action_plan.",
        ts_suffix()
    );
    let _ = json!({});
    run_reflect_turn(
        llm,
        memory,
        &prompt,
        recalled_frames,
        &format!("reflect_recall_{recall_index}_step_{step}"),
    )
    .await
}

/// Verification fed with slow-model bash tool output.
pub async fn evaluate_with_bash(
    llm: &LlmClient,
    memory: &Mutex<Memory>,
    goal: &str,
    step: i64,
    bash_formatted: &str,
    tool_index: usize,
) -> Result<ReflectReport, String> {
    let prompt = format!(
        "[MODE: LOW_THINK_REFLECT]\nTimestamp: {}\nGoal: {goal}\n[BASH TOOL RESULT]\n{bash_formatted}\nUse the command result above to decide whether the goal is now complete, invoke another `run_bash ...` / `recall_history ...`, or provide the next concrete action plan (including `say \"...\"` if the user needs the result shown on screen). Return strict JSON with exact keys: task_completed, should_continue, next_action_plan.",
        ts_suffix()
    );
    run_reflect_turn(
        llm,
        memory,
        &prompt,
        &[],
        &format!("reflect_bash_{tool_index}_step_{step}"),
    )
    .await
}
