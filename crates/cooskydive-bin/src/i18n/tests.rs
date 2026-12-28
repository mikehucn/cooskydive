//! Tests for [`super`] (`i18n`).

use super::*;

#[test]
fn spoken_mode_and_broadcast_phrases_are_controls() {
    assert!(is_qa_on_word("切换问答模式。"));
    assert!(is_qa_off_word("切换操作模式。"));
    assert!(is_reply_on_word("语音播报。"));
    assert!(is_reply_off_word("语音播报关。"));
}

#[test]
fn nearby_commands_are_not_mode_controls() {
    // 负例：打开面板、只说半句、以及带后续内容的句子都不是开关口令。
    assert!(!is_qa_off_word("打开操作面板"));
    assert!(!is_qa_on_word("问答"));
    assert!(!is_qa_on_word("切换问答模式然后打开画图"));
    assert!(!is_reply_on_word("播报今天的安排"));
    assert!(!is_reply_on_word("打开语音回复一下"));
}
