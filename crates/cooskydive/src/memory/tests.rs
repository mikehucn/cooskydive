//! Tests for [`super`] (memory).

use super::*;
use crate::config::EngineConfig;
use crate::types::ScreenFrame;

fn frame(seq: u64, fill: u8) -> ScreenFrame {
    ScreenFrame {
        seq,
        width: 10,
        height: 10,
        orig_width: 10,
        orig_height: 10,
        display_origin: (0, 0),
        display_index: 0,
        jpeg: vec![fill; 16],
        ts_str: String::new(),
    }
}

#[test]
fn token_estimate_counts_cjk() {
    assert_eq!(estimate_tokens("记事本"), 3);
    assert!(estimate_tokens("hello world this is english") < 10);
}

#[test]
fn compaction_keeps_pinned_goal() {
    let cfg = EngineConfig {
        memory_max_tokens: 200,
        ..Default::default()
    };
    let mut mem = Memory::new("sys".to_string(), &cfg);
    mem.append_user("打开记事本并写一篇周报", vec![], "goal");
    mem.append_assistant("已打开", "reply");
    for i in 0..40 {
        mem.append_user(&format!("第{i}步继续操作：{}", "内容".repeat(20)), vec![], "step");
        mem.append_assistant(&"完成".repeat(10), "reply");
    }
    let msgs = mem.messages();
    assert_eq!(msgs[0]["role"], "system");
    let joined: String = msgs
        .iter()
        .map(|m| m["content"].as_str().unwrap_or("").to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("打开记事本并写一篇周报"));
    assert!(mem.total_tokens() <= cfg.memory_max_tokens + 400);
}

#[test]
fn compaction_summary_skips_prompt_boilerplate() {
    let cfg = EngineConfig {
        memory_max_tokens: 200,
        ..Default::default()
    };
    let mut mem = Memory::new("sys".to_string(), &cfg);
    mem.append_user("打开记事本", vec![], "goal");
    mem.append_assistant("已打开", "reply");
    for i in 0..40 {
        mem.append_user(
            &format!(
                "[MODE: FAST_ACTION]\nUser request (voice): 第{i}步打开第{i}个文件\nEmit exactly one GUI command, or stream actions. No thinking.\nScreenshot resolution: 1920x1200 pixels.\nStep: {i}/36\n{}{}",
                "内容".repeat(10),
                "x".repeat(30)
            ),
            vec![],
            "step",
        );
        mem.append_assistant(&"完成".repeat(10), "reply");
    }
    // 摘要轮保留真实目标行，样板三行不入摘要（只看摘要轮本身，轮外正常轮次仍带样板）。
    let summary = mem
        .messages()
        .iter()
        .filter_map(|m| m["content"].as_str())
        .find(|c| c.starts_with("Archived earlier turns"))
        .expect("compaction summary turn present")
        .to_string();
    assert!(summary.contains("打开第"), "summary missing goal lines: {summary}");
    assert!(!summary.contains("[MODE:"), "summary leaked mode banner: {summary}");
    assert!(!summary.contains("Emit exactly one GUI command"));
    assert!(!summary.contains("Screenshot resolution:"));
}

#[test]
fn server_clamp_only_lowers_never_raises() {
    let cfg = EngineConfig::default();
    let mut mem = Memory::new("sys".to_string(), &cfg);
    assert_eq!(mem.effective_max_tokens(), 32000);
    // 小于配置时生效；大于配置时不放大；过小值视为无效保持原钳制。
    assert_eq!(mem.set_server_max_model_len(Some(8192)), 8192);
    assert_eq!(mem.set_server_max_model_len(Some(131072)), 32000);
    assert_eq!(mem.set_server_max_model_len(Some(1024)), 32000);
    assert_eq!(mem.set_server_max_model_len(None), 32000);
}

#[test]
fn compaction_marks_needs_prefill_until_marked() {
    let cfg = EngineConfig {
        memory_max_tokens: 200,
        ..Default::default()
    };
    let mut mem = Memory::new("sys".to_string(), &cfg);
    assert!(!mem.needs_prefill());
    mem.append_user("打开记事本并写一篇周报", vec![], "goal");
    mem.append_assistant("已打开", "reply");
    for _ in 0..40 {
        mem.append_user(&"内容".repeat(20), vec![], "step");
        mem.append_assistant(&"完成".repeat(10), "reply");
    }
    assert!(mem.needs_prefill());
    mem.mark_prefilled();
    assert!(!mem.needs_prefill());
}

#[test]
fn ephemeral_probe_not_committed() {
    let cfg = EngineConfig::default();
    let mut mem = Memory::new("sys".to_string(), &cfg);
    mem.append_user("第一句", vec![], "goal");
    let probed = mem.messages_with_ephemeral_user("投机探针", &[frame(1, 7)]);
    assert_eq!(mem.messages().len(), 2);
    assert_eq!(probed.len(), 3);
    assert!(format!("{probed:?}").contains("投机探针"));
    assert!(!format!("{:?}", mem.messages()).contains("投机探针"));
}

#[test]
fn prune_keeps_recent_frames_inline() {
    let cfg = EngineConfig::default();
    let mut mem = Memory::new("sys".to_string(), &cfg);
    for i in 1..=5u64 {
        mem.append_user("goal", vec![frame(i, i as u8)], "step");
    }
    mem.prune_old_images(1);
    let msgs = mem.messages();
    // Only the last user turn still carries image_url parts.
    let with_images = msgs
        .iter()
        .filter(|m| {
            m.get("content")
                .and_then(|c| c.as_array())
                .map(|a| a.iter().any(|p| p.get("type").and_then(|t| t.as_str()) == Some("image_url")))
                .unwrap_or(false)
        })
        .count();
    assert_eq!(with_images, 1);
}

fn inline_image_messages(mem: &Memory) -> usize {
    mem.messages()
        .iter()
        .filter(|m| {
            m.get("content")
                .and_then(|c| c.as_array())
                .map(|a| {
                    a.iter()
                        .any(|p| p.get("type").and_then(|t| t.as_str()) == Some("image_url"))
                })
                .unwrap_or(false)
        })
        .count()
}

#[test]
fn new_screenshot_drops_earlier_inline_images() {
    let cfg = EngineConfig::default();
    let mut mem = Memory::new("sys".to_string(), &cfg);
    mem.append_user("打开设置", vec![frame(1, 1)], "goal");
    mem.append_user("返回桌面", vec![frame(2, 2)], "goal");
    assert_eq!(inline_image_messages(&mem), 1);
    let first_user = &mem.messages()[1];
    let first_has_image = first_user
        .get("content")
        .and_then(|c| c.as_array())
        .map(|a| {
            a.iter()
                .any(|p| p.get("type").and_then(|t| t.as_str()) == Some("image_url"))
        })
        .unwrap_or(false);
    assert!(!first_has_image);
}

#[test]
fn ordinary_phrase_does_not_keep_extra_screenshots() {
    // 负例：裁剪只看有没有新截图，不看指令里的具体词。
    let cfg = EngineConfig::default();
    let mut mem = Memory::new("sys".to_string(), &cfg);
    mem.append_user("打开记事本", vec![frame(1, 1)], "goal");
    mem.append_user("继续写周报", vec![frame(2, 2)], "goal");
    assert_eq!(inline_image_messages(&mem), 1);
}
