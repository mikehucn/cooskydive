//! Tests for [`super`] (`reflector` prompt building).

use super::*;
use crate::types::ScreenFrame;

fn frame() -> ScreenFrame {
    ScreenFrame {
        seq: 7,
        width: 1470,
        height: 919,
        orig_width: 1920,
        orig_height: 1200,
        display_origin: (0, 0),
        display_index: 0,
        jpeg: Vec::new(),
        ts_str: "2026-12-25 23:00:00".to_string(),
    }
}

#[test]
fn reflect_prompt_carries_executions_frame_facts_and_loop_note() {
    let prompt = reflect_prompt(
        "open notepad and type hello",
        3,
        &frame(),
        &["click 10 20 -> ok".to_string(), "type \"hello\" -> error: timeout".to_string()],
        "Fast executor entered a 1-action repeating cycle (click 10 20).",
    );
    assert!(prompt.contains("Completed step: 3"));
    assert!(prompt.contains("Actions executed:\n- click 10 20 -> ok\n- type \"hello\" -> error: timeout"));
    assert!(prompt.contains("seq=7 (1470x919 px; use pixel coordinates X in 0..1470, Y in 0..919)"));
    assert!(prompt.contains("repeating cycle"));
    assert!(prompt.contains("Emit strict JSON with keys task_completed, should_continue, next_action_plan"));
    // 防重复 launch：已报告 ok 但窗口未可见时先 wait 复核，不重复启动。
    assert!(prompt.contains("wait and re-check instead of repeating the same launch"));
}

#[test]
fn reflect_prompt_without_executions_says_so() {
    let prompt = reflect_prompt("say hi", 1, &frame(), &[], "");
    assert!(prompt.contains("- (no commands executed)"));
    assert!(!prompt.contains("repeating cycle"));
}

#[test]
fn parse_kinds_classify_failure_shapes() {
    let (_, kind) = parse_reflection_json_with_kind("");
    assert_eq!(kind, "empty");
    let (_, kind) = parse_reflection_json_with_kind("no json here");
    assert_eq!(kind, "no_json");
    let (_, kind) = parse_reflection_json_with_kind("{\"done\": true}");
    assert_eq!(kind, "missing_fields");
    let (d, kind) =
        parse_reflection_json_with_kind("{\"task_completed\": true, \"should_continue\": false}");
    assert_eq!(kind, "ok");
    assert!(d.task_completed);
    // 行为不变：旧入口仍是同一回退决策（信分类只是加遥测，不改裁决）。
    assert!(parse_reflection_json("").should_continue);
}
