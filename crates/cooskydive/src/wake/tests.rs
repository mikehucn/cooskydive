//! Tests for [`super`] (`wake`).

use super::*;

#[test]
fn default_wake_words_follow_locale() {
    assert_eq!(default_wake_word("zh", true), "小天小天");
    assert_eq!(default_wake_word("en", false), "Hi Sky");
    assert_eq!(default_wake_word("auto", false), "小天小天");
    assert_eq!(default_wake_word("auto", true), "Hi Sky");
}

#[test]
fn blank_saved_word_uses_locale_default() {
    assert_eq!(effective_wake_word("  ", "zh", false), "小天小天");
    assert_eq!(effective_wake_word("", "en", false), "Hi Sky");
    assert_eq!(effective_wake_word("你好电脑", "zh", false), "你好电脑");
}

#[test]
fn wake_matches_whole_phrase_and_prefix_command() {
    assert!(wake_matches("小天小天。", "小天小天"));
    assert!(wake_matches("Hi Sky", "Hi Sky"));
    assert!(wake_matches("hi sky, open paint", "Hi Sky"));
    assert!(wake_matches("小天小天打开记事本", "小天小天"));
    assert_eq!(strip_wake_prefix("小天小天，打开记事本", "小天小天"), "打开记事本");
    assert_eq!(strip_wake_prefix("Hi Sky", "Hi Sky"), "");
}

#[test]
fn partial_or_unrelated_speech_does_not_wake() {
    assert!(!wake_matches("小天", "小天小天"));
    assert!(!wake_matches("打开记事本", "小天小天"));
    assert!(!wake_matches("sky", "Hi Sky"));
    assert!(!wake_matches("打开画图", "Hi Sky"));
}

#[test]
fn clear_queue_requires_the_queue_phrase() {
    assert!(is_clear_queue_phrase("清空队列"));
    assert!(is_clear_queue_phrase("清除队列。"));
    assert!(is_clear_queue_phrase("clear queue"));
    assert!(is_clear_queue_phrase("Empty queue!"));
    // 负例：单独的清空仍是画面指令，不能清掉命令队列。
    assert!(!is_clear_queue_phrase("清空"));
    assert!(!is_clear_queue_phrase("清空画布"));
    assert!(!is_clear_queue_phrase("打开记事本"));
}
