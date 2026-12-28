//! Session archive on disk: `history.txt`, `events.jsonl`, `frames/`.
//! Schema mirrors upstream `HistoryStore` so recall and debugging tooling
//! keep working unchanged.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::types::{ActionResult, ScreenFrame};

pub struct HistoryStore {
    dir: PathBuf,
    retention_max: usize,
}

impl HistoryStore {
    /// `dir` is the session directory (contains the three artifacts).
    pub fn new(dir: impl AsRef<Path>, retention_max: usize) -> std::io::Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(dir.join("frames"))?;
        Ok(Self {
            dir,
            retention_max,
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn append_line(&self, file: &str, line: &str) {
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join(file))
        {
            let _ = writeln!(f, "{line}");
        }
    }

    fn event(&self, mut obj: Value) {
        let ts = chrono_like_now();
        if let Some(m) = obj.as_object_mut() {
            m.insert("ts".into(), json!(ts));
        }
        if let Ok(s) = serde_json::to_string(&obj) {
            self.append_line("events.jsonl", &s);
        }
    }

    pub fn log_user_input(&self, text: &str, source: &str) {
        self.append_line("history.txt", &format!("[USER {source}] {text}"));
        self.event(json!({ "kind": "user_input", "text": text, "source": source }));
    }

    pub fn archive_frame(&self, frame: &ScreenFrame) -> PathBuf {
        let p = self
            .dir
            .join("frames")
            .join(format!("seq{:06}.jpg", frame.seq));
        let _ = std::fs::write(&p, &frame.jpeg);
        self.prune_frames();
        p
    }

    fn prune_frames(&self) {
        if self.retention_max == 0 {
            return;
        }
        let Ok(rd) = std::fs::read_dir(self.dir.join("frames")) else {
            return;
        };
        let mut files: Vec<PathBuf> = rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.extension()
                    .and_then(|x| x.to_str())
                    .map(|x| x.eq_ignore_ascii_case("jpg"))
                    .unwrap_or(false)
            })
            .collect();
        if files.len() <= self.retention_max {
            return;
        }
        files.sort();
        let excess = files.len() - self.retention_max;
        for f in files.iter().take(excess) {
            let _ = std::fs::remove_file(f);
        }
    }

    pub fn log_actions(
        &self,
        step: i64,
        raw: &str,
        results: &[ActionResult],
        ttft_ms: Option<f64>,
        reflection: Option<Value>,
        frame_bytes: Option<usize>,
        tier_edge: Option<u32>,
    ) {
        let results_json: Vec<Value> = results
            .iter()
            .map(|r| {
                json!({
                    "verb": r.verb,
                    "ok": r.ok,
                    "error": r.error,
                    "args": r.args,
                })
            })
            .collect();
        self.append_line(
            "history.txt",
            &format!("[ACTION step={step}] {raw} -> {}", results_json.len()),
        );
        let mut obj = json!({
            "kind": "fast_action",
            "step": step,
            "raw": raw,
            "results": results_json,
        });
        if let Some(t) = ttft_ms {
            obj["ttft_ms"] = json!(t);
        }
        if let Some(r) = reflection {
            obj["reflection"] = r;
        }
        if let Some(n) = frame_bytes {
            obj["frame_bytes"] = json!(n);
        }
        if let Some(e) = tier_edge {
            obj["tier_edge"] = json!(e);
        }
        self.event(obj);
    }

    pub fn log_reflection(&self, step: i64, decision: &Value, elapsed_ms: f64, parse_kind: &str) {
        self.event(json!({
            "kind": "reflection",
            "step": step,
            "decision": decision,
            "elapsed_ms": elapsed_ms,
            "parse_kind": parse_kind,
        }));
    }

    pub fn log_error(&self, stage: &str, message: &str) {
        self.event(json!({ "kind": "error", "stage": stage, "message": message }));
    }

    /// Keyword recall over `history.txt` plus up to `max_frames` newest frames.
    /// Returns (text, frames). Used by reflection `recall_history`.
    pub fn recall(&self, keywords: &[String], max_frames: usize) -> (String, Vec<ScreenFrame>) {
        let mut text = String::new();
        if let Ok(all) = std::fs::read_to_string(self.dir.join("history.txt")) {
            let lower_keys: Vec<String> = keywords.iter().map(|k| k.to_ascii_lowercase()).collect();
            let mut hits: Vec<&str> = all
                .lines()
                .filter(|l| {
                    if lower_keys.is_empty() {
                        return true;
                    }
                    let ll = l.to_ascii_lowercase();
                    lower_keys.iter().any(|k| ll.contains(k))
                })
                .collect();
            hits.truncate(40);
            text = hits.join("\n");
        }
        let mut frames = Vec::new();
        if let Ok(rd) = std::fs::read_dir(self.dir.join("frames")) {
            let mut files: Vec<PathBuf> = rd
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    p.extension()
                        .and_then(|x| x.to_str())
                        .map(|x| x.eq_ignore_ascii_case("jpg"))
                        .unwrap_or(false)
                })
                .collect();
            files.sort();
            for p in files.iter().rev().take(max_frames) {
                if let Ok(bytes) = std::fs::read(p) {
                    let (w, h) = image::ImageReader::new(std::io::Cursor::new(&bytes))
                        .with_guessed_format()
                        .ok()
                        .and_then(|r| r.into_dimensions().ok())
                        .map(|(w, h)| (w, h))
                        .unwrap_or((0, 0));
                    frames.push(ScreenFrame {
                        seq: p
                            .file_stem()
                            .and_then(|s| s.to_string_lossy().trim_start_matches("seq").parse().ok())
                            .unwrap_or(0),
                        width: w,
                        height: h,
                        orig_width: w,
                        orig_height: h,
                        display_origin: (0, 0),
                        display_index: 0,
                        jpeg: bytes,
                        ts_str: String::new(),
                    });
                }
            }
        }
        (text, frames)
    }
}

impl HistoryStore {
    /// Recall by upstream query forms:
    /// `last 5m`, `turns 1-6`, `seq 2-8`, `HH:MM:SS HH:MM:SS`,
    /// each optionally followed by a `"keyword"`; bare text = keyword search.
    pub fn recall_by_query(&self, query: &str, max_frames: usize) -> (String, Vec<ScreenFrame>) {
        let q = query.trim();
        // Optional quoted keyword filter.
        let (keyword, head) = extract_quoted_keyword(q);
        let head_trim = head.trim();
        let lower = head_trim.to_ascii_lowercase();

        // seq A-B: load frames directly.
        if let Some((a, b)) = parse_range_after(&lower, "seq") {
            let mut frames = Vec::new();
            for seq in a..=b {
                let p = self.dir.join("frames").join(format!("seq{:06}.jpg", seq));
                if let Ok(bytes) = std::fs::read(&p) {
                    let (w, h) = image::ImageReader::new(std::io::Cursor::new(&bytes))
                        .with_guessed_format()
                        .ok()
                        .and_then(|r| r.into_dimensions().ok())
                        .map(|(w, h)| (w, h))
                        .unwrap_or((0, 0));
                    frames.push(ScreenFrame {
                        seq,
                        width: w,
                        height: h,
                        orig_width: w,
                        orig_height: h,
                        display_origin: (0, 0),
                        display_index: 0,
                        jpeg: bytes,
                        ts_str: String::new(),
                    });
                    if frames.len() >= max_frames {
                        break;
                    }
                }
            }
            let text = frames
                .iter()
                .map(|f| format!("[frame seq={}]", f.seq))
                .collect::<Vec<_>>()
                .join("\n");
            return (text, frames);
        }

        // turns A-B: history.txt line slice (1-based inclusive).
        if let Some((a, b)) = parse_range_after(&lower, "turns") {
            if let Ok(all) = std::fs::read_to_string(self.dir.join("history.txt")) {
                let lines: Vec<&str> = all.lines().collect();
                let start = a.saturating_sub(1).min(lines.len() as u64) as usize;
                let end = b.min(lines.len() as u64) as usize;
                let slice = &lines[start..end.max(start)];
                return (apply_keyword(slice.join("\n"), keyword.as_deref()), Vec::new());
            }
            return (String::new(), Vec::new());
        }

        // Time-based filters over events.jsonl (ts = "t<epoch_secs>").
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let window: Option<(u64, u64)> = if let Some(rest) = lower.strip_prefix("last ") {
            let secs = parse_duration_secs(rest.trim());
            secs.map(|s| (now_secs.saturating_sub(s), now_secs))
        } else if let Some((s1, s2)) = parse_clock_range(head_trim) {
            Some((s1, s2))
        } else {
            None
        };
        if let Some((lo, hi)) = window {
            let mut out_lines: Vec<String> = Vec::new();
            if let Ok(all) = std::fs::read_to_string(self.dir.join("events.jsonl")) {
                for line in all.lines() {
                    let Ok(ev) = serde_json::from_str::<serde_json::Value>(line) else {
                        continue;
                    };
                    let ts = ev
                        .get("ts")
                        .and_then(|v| v.as_str())
                        .and_then(|t| t.trim_start_matches('t').parse::<u64>().ok())
                        .unwrap_or(0);
                    let in_window = if hi <= 86_400 && lo <= 86_400 && now_secs > 86_400 {
                        // clock-range form: compare seconds-of-day (UTC)
                        let sod = ts % 86_400;
                        sod >= lo && sod <= hi
                    } else {
                        ts >= lo && ts <= hi
                    };
                    if in_window {
                        if let Some(t) = ev.get("text").and_then(|v| v.as_str()) {
                            out_lines.push(t.to_string());
                        } else if let Some(t) = ev.get("raw").and_then(|v| v.as_str()) {
                            out_lines.push(t.to_string());
                        }
                    }
                }
            }
            out_lines.truncate(40);
            return (
                apply_keyword(out_lines.join("\n"), keyword.as_deref()),
                Vec::new(),
            );
        }

        // Fallback: keyword search (quoted keyword or bare head tokens).
        let keys: Vec<String> = match &keyword {
            Some(k) => vec![k.clone()],
            None => head_trim
                .split_whitespace()
                .map(|s| s.to_string())
                .collect(),
        };
        self.recall(&keys, max_frames)
    }
}

fn extract_quoted_keyword(q: &str) -> (Option<String>, String) {
    if let Some(start) = q.find('"') {
        if let Some(end) = q[start + 1..].find('"') {
            let kw = q[start + 1..start + 1 + end].to_string();
            let head = format!("{}{}", &q[..start], &q[start + 1 + end + 1..]);
            return (Some(kw), head);
        }
    }
    (None, q.to_string())
}

fn apply_keyword(text: String, keyword: Option<&str>) -> String {
    match keyword {
        None => text,
        Some(k) => text
            .lines()
            .filter(|l| l.to_ascii_lowercase().contains(&k.to_ascii_lowercase()))
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

fn parse_range_after(lower: &str, keyword: &str) -> Option<(u64, u64)> {
    let rest = lower.strip_prefix(keyword)?.trim();
    let (a, b) = rest.split_once('-')?;
    Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
}

fn parse_duration_secs(s: &str) -> Option<u64> {
    // forms: "5m", "30s", "2h", bare number = minutes (upstream "last 5m").
    let s = s.trim();
    if let Some(m) = s.strip_suffix('m') {
        m.trim().parse::<u64>().ok().map(|n| n * 60)
    } else if let Some(sec) = s.strip_suffix('s') {
        sec.trim().parse().ok()
    } else if let Some(h) = s.strip_suffix('h') {
        h.trim().parse::<u64>().ok().map(|n| n * 3600)
    } else {
        s.parse::<u64>().ok().map(|n| n * 60)
    }
}

fn parse_clock_range(s: &str) -> Option<(u64, u64)> {
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() != 2 {
        return None;
    }
    let to_secs = |p: &str| -> Option<u64> {
        let mut it = p.split(':');
        let h: u64 = it.next()?.parse().ok()?;
        let m: u64 = it.next()?.parse().ok()?;
        let sec: u64 = it.next().unwrap_or("0").parse().ok()?;
        if it.next().is_some() {
            return None;
        }
        Some(h * 3600 + m * 60 + sec)
    };
    Some((to_secs(parts[0])?, to_secs(parts[1])?))
}

fn chrono_like_now() -> String {
    // Local wall-clock without chrono dependency: seconds since epoch is
    // enough for archive ordering; format as ISO-ish via simple conversion.
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("t{secs}")
}
