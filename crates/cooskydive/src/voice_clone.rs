//! Named clone voices shared by the desktop host and the standalone HUD.
//!
//! Built-in speakers keep ids below [`CLONE_SID_BASE`]. Each saved clone
//! gets a stable id at or above that base so the voice dropdown can select
//! it without colliding with a built-in speaker.

use serde::{Deserialize, Serialize};

/// First speaker id reserved for a saved clone voice.
pub const CLONE_SID_BASE: i32 = 1000;

const MAX_CLONE_NAME_CHARS: usize = 32;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CloneVoice {
    pub id: String,
    pub name: String,
    pub path: String,
    pub sid: i32,
}

pub fn is_clone_sid(sid: i32) -> bool {
    sid >= CLONE_SID_BASE
}

pub fn clean_clone_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("请填写克隆声音名称".into());
    }
    if trimmed.chars().count() > MAX_CLONE_NAME_CHARS {
        return Err("克隆声音名称最多 32 个字".into());
    }
    Ok(trimmed.to_string())
}

pub fn next_clone_sid(clones: &[CloneVoice]) -> i32 {
    clones
        .iter()
        .map(|clone| clone.sid)
        .max()
        .unwrap_or(CLONE_SID_BASE - 1)
        .max(CLONE_SID_BASE - 1)
        + 1
}

pub fn find_clone(clones: &[CloneVoice], sid: i32) -> Option<&CloneVoice> {
    clones.iter().find(|clone| clone.sid == sid)
}

/// Turn a legacy single reference path into one named clone.
/// Returns true when the catalog or selection changed.
pub fn migrate_legacy_clone(
    clones: &mut Vec<CloneVoice>,
    clone_ref_path: &str,
    clone_enabled: bool,
    tts_sid: &mut i32,
    legacy_name: &str,
) -> bool {
    let path = clone_ref_path.trim();
    if path.is_empty() || !clones.is_empty() {
        return false;
    }
    if !std::path::Path::new(path).is_file() {
        return false;
    }
    let sid = CLONE_SID_BASE;
    clones.push(CloneVoice {
        id: format!("clone-{sid}"),
        name: legacy_name.to_string(),
        path: path.to_string(),
        sid,
    });
    if clone_enabled {
        *tts_sid = sid;
    }
    true
}

#[cfg(test)]
mod tests;
