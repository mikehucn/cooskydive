//! Learned command-pair store: verified (user utterance -> open action)
//! pairs distilled to a bounded local index consulted on the zero-LLM
//! fast path before model inference. Pairs come only from the user's own
//! reflection-confirmed successes; this store is never injected into
//! prompts, and edit-mode dictation never reaches it (that path bypasses
//! the engine). Disk cap 10MB with FIFO trimming; memory holds at most
//! LEARNED_MAX_ENTRIES distilled pairs.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(test)]
mod tests;

pub const LEARNED_MAX_ENTRIES: usize = 4096;
pub const LEARNED_MAX_BYTES: usize = 10 * 1024 * 1024;
pub const LEARNED_MAX_GOAL_CHARS: usize = 40;
pub const LEARNED_TTL_SECS: u64 = 30 * 24 * 3600;
pub const LEARNED_FAIL_EVICT: u32 = 3;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LearnedPair {
    pub norm: String,
    pub verb: String,
    pub arg: String,
    pub ts_ms: u64,
    pub hits: u32,
    pub fails: u32,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Learning gate: short normalized goals and reversible open-class
/// actions only. Callers additionally require reflection-confirmed
/// completion and an ok action result before recording.
pub fn should_learn(goal_norm: &str, verb: &str) -> bool {
    !goal_norm.is_empty()
        && goal_norm.chars().count() <= LEARNED_MAX_GOAL_CHARS
        && matches!(verb, "open_app" | "open_url")
}

/// Oldest-first trimming to both caps (input expected ts-ascending).
pub fn trim_to_caps(entries: &mut Vec<LearnedPair>) {
    while entries.len() > LEARNED_MAX_ENTRIES {
        entries.remove(0);
    }
    while !entries.is_empty() {
        match serde_json::to_vec(&*entries) {
            Ok(bytes) if bytes.len() <= LEARNED_MAX_BYTES => break,
            _ => {
                entries.remove(0);
            }
        }
    }
}

pub struct LearnedStore {
    path: PathBuf,
    enabled: bool,
    map: RwLock<HashMap<String, LearnedPair>>,
}

impl LearnedStore {
    pub fn new(path: PathBuf, enabled: bool) -> Self {
        Self {
            path,
            enabled,
            map: RwLock::new(HashMap::new()),
        }
    }

    /// Background load: startup never waits on the index; lookups miss
    /// (fall through to the model path) until the load lands.
    pub fn load_async(self: &Arc<Self>) {
        if !self.enabled {
            return;
        }
        let store = Arc::clone(self);
        std::thread::spawn(move || {
            if let Err(e) = store.load_from_disk() {
                eprintln!("[learned] index load failed: {e}");
            }
        });
    }

    fn load_from_disk(&self) -> Result<(), String> {
        let raw = match std::fs::read(&self.path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.to_string()),
        };
        let mut entries: Vec<LearnedPair> =
            serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
        let cutoff = now_ms().saturating_sub(LEARNED_TTL_SECS * 1000);
        entries.retain(|p| p.ts_ms >= cutoff);
        entries.sort_by_key(|p| p.ts_ms);
        trim_to_caps(&mut entries);
        let mut map = self.map.write().unwrap();
        *map = entries.into_iter().map(|p| (p.norm.clone(), p)).collect();
        Ok(())
    }

    fn persist(&self) {
        if !self.enabled {
            return;
        }
        let mut entries: Vec<LearnedPair> = self.map.read().unwrap().values().cloned().collect();
        entries.sort_by_key(|p| p.ts_ms);
        trim_to_caps(&mut entries);
        let Ok(json) = serde_json::to_vec(&entries) else {
            return;
        };
        if json.len() > LEARNED_MAX_BYTES {
            return;
        }
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let tmp = self.path.with_extension("json.tmp");
        if std::fs::write(&tmp, &json).is_ok() {
            let _ = std::fs::rename(&tmp, &self.path);
        }
    }

    pub fn lookup(&self, norm: &str) -> Option<LearnedPair> {
        if !self.enabled {
            return None;
        }
        self.map.read().unwrap().get(norm).cloned()
    }

    pub fn record_success(&self, norm: String, verb: String, arg: String) {
        if !self.enabled {
            return;
        }
        let ts = now_ms();
        {
            let mut map = self.map.write().unwrap();
            let entry = map.entry(norm.clone()).or_insert(LearnedPair {
                norm: norm.clone(),
                verb: verb.clone(),
                arg: arg.clone(),
                ts_ms: ts,
                hits: 0,
                fails: 0,
            });
            entry.verb = verb;
            entry.arg = arg;
            entry.ts_ms = ts;
            entry.fails = 0;
        }
        self.persist();
        eprintln!("[learned] pair stored: {norm}");
    }

    pub fn record_hit(&self, norm: &str) {
        if !self.enabled {
            return;
        }
        if let Some(p) = self.map.write().unwrap().get_mut(norm) {
            p.hits += 1;
            p.ts_ms = now_ms();
        }
        self.persist();
    }

    pub fn record_fail(&self, norm: &str) {
        if !self.enabled {
            return;
        }
        let evicted = {
            let mut map = self.map.write().unwrap();
            match map.get_mut(norm) {
                Some(p) => {
                    p.fails += 1;
                    if p.fails >= LEARNED_FAIL_EVICT {
                        map.remove(norm);
                        true
                    } else {
                        false
                    }
                }
                None => false,
            }
        };
        self.persist();
        if evicted {
            eprintln!("[learned] pair evicted after repeated failures: {norm}");
        }
    }
}
