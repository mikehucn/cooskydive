//! Tests for [`super`] (`prompts`).

use super::*;

#[test]
fn fast_output_pins_coocoder_app_identity() {
    // 应用身份以窗口标题为准：本机办公窗口是 CooCoder 内置模块，
    // 播报/叙述不得按图标猜成 WPS 或 Microsoft Office。
    assert!(
        FAST_OUTPUT.contains("CooCoder"),
        "FAST 输出须钉住 CooCoder 应用身份"
    );
    assert!(
        FAST_OUTPUT.contains("never call them WPS"),
        "须明示不得把 CooCoder 模块说成 WPS/Office"
    );
}

#[test]
fn write_text_requests_use_pen_not_label() {
    assert!(
        FAST_OUTPUT.contains("handwrite every character with large `pen` strokes"),
        "每轮追加指令须要求写字用 pen 大写"
    );
    assert!(
        SYSTEM_PROMPT_TEMPLATE.contains("do NOT substitute a `label`/`caption`"),
        "系统提示词须禁止用 label 代替写字"
    );
}

#[test]
fn fast_output_text_switches_batch_rule_with_checkpoint() {
    let legacy = fast_output_text(false, false, false);
    assert!(legacy.contains("exactly one GUI command"));
    assert!(!legacy.contains("Batching enabled"));
    assert!(!legacy.contains("Local grounding is enabled"));
    let batched = fast_output_text(true, false, false);
    assert!(batched.contains("Batching enabled"));
    assert!(!batched.contains("Local grounding is enabled"));
    let grounded = fast_output_text(true, false, true);
    assert!(grounded.contains("Local grounding is enabled"));
    assert!(grounded.contains("click_desc"));
    // The static template never advertises click_desc; only the per-turn
    // appendage does, and only while the sidecar is enabled.
    assert!(!SYSTEM_PROMPT_TEMPLATE.contains("click_desc"));
    let readonly = fast_output_text(false, true, false);
    assert!(readonly.contains("READONLY QA is on"));
}
