//! In-memory command queue: normalize, layered dedup, and compact apply.
//! Hosts only submit text; this module decides drop, replace, or enqueue.

use std::time::{Duration, Instant};

pub const ECHO_MIN_CHARS: usize = 4;
pub const RECENT_SAME_WINDOW: Duration = Duration::from_secs(8);
pub const ECHO_WINDOW: Duration = Duration::from_secs(8);

#[derive(Debug, Clone)]
pub struct QueueItem {
    pub id: u64,
    pub text: String,
    pub source: String,
    pub norm: String,
    pub enqueued_at: Instant,
}

/// Pop the front item unless it (and any before it) is stale: expired
/// front entries are dropped and returned as texts so the caller can
/// surface them instead of executing a command against a changed world.
pub fn pop_fresh_front(
    items: &mut Vec<QueueItem>,
    now: Instant,
    ttl: Duration,
) -> (Option<QueueItem>, Vec<String>) {
    let mut expired: Vec<String> = Vec::new();
    while let Some(front) = items.first() {
        if now.duration_since(front.enqueued_at) > ttl {
            expired.push(items.remove(0).text);
        } else {
            break;
        }
    }
    let fresh = if items.is_empty() {
        None
    } else {
        Some(items.remove(0))
    };
    (fresh, expired)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Intake {
    Drop,
    Start,
    Enqueue,
    Replace { id: u64 },
}

pub fn normalize_cmd(text: &str) -> String {
    text.chars()
        .filter(|c| {
            !c.is_whitespace()
                && !matches!(
                    c,
                    '，' | '。' | '！' | '？' | ',' | '.' | '!' | '?' | '…' | '~' | '～' | '、' | '；' | ';' | ':'
                )
        })
        .flat_map(|c| c.to_lowercase())
        .collect()
}

pub fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = if ca == cb { 0 } else { 1 };
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

fn char_len(s: &str) -> usize {
    s.chars().count()
}

pub fn same_command(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    let (short, long) = if char_len(a) <= char_len(b) { (a, b) } else { (b, a) };
    if char_len(short) >= ECHO_MIN_CHARS && long.contains(short) {
        return true;
    }
    char_len(a) >= ECHO_MIN_CHARS && char_len(b) >= ECHO_MIN_CHARS && edit_distance(a, b) == 1
}

pub fn is_echo(heard: &str, reply: &str) -> bool {
    let h = normalize_cmd(heard);
    let r = normalize_cmd(reply);
    if char_len(&h) < ECHO_MIN_CHARS || r.is_empty() {
        return false;
    }
    r.contains(&h) || h.contains(&r)
}

pub fn classify(
    text: &str,
    running_norm: Option<&str>,
    queue: &[QueueItem],
    recent_norm: Option<&str>,
    recent_at: Option<Instant>,
    last_reply: Option<&str>,
    last_reply_at: Option<Instant>,
    now: Instant,
) -> Intake {
    let norm = normalize_cmd(text);
    if norm.is_empty() {
        return Intake::Drop;
    }
    if let (Some(reply), Some(at)) = (last_reply, last_reply_at) {
        if now.duration_since(at) <= ECHO_WINDOW && is_echo(text, reply) {
            return Intake::Drop;
        }
    }
    if let Some(running) = running_norm {
        if same_command(&norm, running) {
            return Intake::Drop;
        }
    }
    if let (Some(recent), Some(at)) = (recent_norm, recent_at) {
        if now.duration_since(at) <= RECENT_SAME_WINDOW && same_command(&norm, recent) {
            return Intake::Drop;
        }
    }
    if let Some(item) = queue.iter().find(|item| same_command(&norm, &item.norm)) {
        if norm != item.norm {
            return Intake::Replace { id: item.id };
        }
        return Intake::Drop;
    }
    if running_norm.is_some() {
        Intake::Enqueue
    } else {
        Intake::Start
    }
}

/// Queue mode waits when a task is already running. Interrupt mode never waits.
pub fn queue_waits(interrupt_mode: bool, running: bool) -> bool {
    !interrupt_mode && running
}

fn is_command_punct(c: char) -> bool {
    matches!(
        c,
        '，' | '。' | '！' | '？' | ',' | '.' | '!' | '?' | '…' | '~' | '～' | '、' | '；' | ';' | ':'
    )
}

/// Single Latin words that are themselves an action. Other single Latin words are ASR noise.
const VOICE_ACTION_WORDS: &[&str] = &[
    "close", "open", "stop", "save", "quit", "exit", "pause", "resume", "undo", "redo", "copy",
    "paste", "cut", "delete", "remove", "launch", "start", "kill", "shutdown", "minimize",
    "maximize", "refresh", "back", "cancel", "confirm",
];

/// Voice finals: fewer than two characters, or one non-action Latin word, are not commands.
/// Typed input does not use this gate.
pub fn voice_utterance_ready(text: &str) -> bool {
    let words: Vec<String> = text
        .split_whitespace()
        .map(|word| {
            word.trim_matches(|c: char| is_command_punct(c) || c.is_whitespace())
                .to_ascii_lowercase()
        })
        .filter(|word| !word.is_empty())
        .collect();
    let chars = text
        .chars()
        .filter(|c| !c.is_whitespace() && !is_command_punct(*c))
        .count();
    if chars < 2 {
        return false;
    }
    // Whole-utterance ASR of a quiet segment. A longer command that merely
    // contains the same characters still goes through.
    let compact: String = text
        .chars()
        .filter(|c| !c.is_whitespace() && !is_command_punct(*c))
        .flat_map(|c| c.to_lowercase())
        .collect();
    if compact == "系统" || compact == "system" || compact == "係" {
        return false;
    }
    // Short utterances with no CJK/Latin/digit character at all are ASR
    // hallucinations over music/noise in unrelated scripts (upstream
    // filler rule, already mirrored in the embedded HUD's JS layer; the
    // engine gate covers hosts that feed text straight in).
    let has_core_script = text
        .chars()
        .any(|c| ('\u{3400}'..='\u{9fff}').contains(&c) || c.is_ascii_alphanumeric());
    if text.chars().count() <= 18 && !has_core_script {
        return false;
    }
    if words.len() == 1 && words[0].chars().all(|c| c.is_ascii_alphabetic()) {
        return VOICE_ACTION_WORDS.iter().any(|verb| *verb == words[0]);
    }
    true
}

pub fn should_compact(pending: usize, avg_cmd_ms: Option<f64>, model_rtt_ms: Option<f64>) -> bool {
    let (Some(avg), Some(rtt)) = (avg_cmd_ms, model_rtt_ms) else {
        return false;
    };
    pending >= 2 && (pending as f64) * avg > rtt
}

/// Keep only ids the model named, in the model order. Unknown or duplicate ids reject the whole result.
pub fn apply_keep_ids(queue: &[QueueItem], keep: &[u64]) -> Option<Vec<QueueItem>> {
    if keep.is_empty() {
        return None;
    }
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for id in keep {
        if !seen.insert(*id) {
            return None;
        }
        let item = queue.iter().find(|item| item.id == *id)?;
        out.push(item.clone());
    }
    Some(out)
}

#[cfg(test)]
mod tests;
