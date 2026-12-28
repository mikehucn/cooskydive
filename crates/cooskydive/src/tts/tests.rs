//! Tests for [`super`] (`tts`).

use super::*;
use std::fs;

#[test]
fn model_complete_requires_kokoro_files() {
    let dir = std::env::temp_dir().join(format!("cooskydive-tts-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("espeak-ng-data")).unwrap();
    assert!(!model_complete(&dir));
    for name in [
        "model.int8.onnx",
        "voices.bin",
        "tokens.txt",
        "lexicon-us-en.txt",
        "lexicon-zh.txt",
        "date-zh.fst",
        "number-zh.fst",
        "phone-zh.fst",
    ] {
        fs::write(dir.join(name), b"x").unwrap();
    }
    assert!(model_complete(&dir));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn pick_sid_matches_dominant_script() {
    assert_eq!(pick_sid("你好，今天深圳多云"), SID_ZH);
    assert_eq!(pick_sid("Hello, the weather is fine today"), SID_EN);
    assert_eq!(pick_sid(""), SID_EN);
    // Mixed text with more Han characters uses the Chinese voice.
    assert_eq!(pick_sid("我觉得这个 feature 很好用"), SID_ZH);
}

#[test]
fn speaker_table_covers_official_ids() {
    // Built-in MOSS voices are loaded from the local model pack. When the pack
    // is absent the list is empty; when present every sid is its index.
    let list = speakers();
    for (index, speaker) in list.iter().enumerate() {
        assert_eq!(speaker.sid, index as i32);
        assert!(!speaker.name.is_empty());
    }
}

#[test]
fn resolve_sid_honors_fixed_choice() {
    assert_eq!(resolve_sid_with("你好，今天深圳多云", SID_AUTO), SID_ZH);
    assert_eq!(resolve_sid_with("Hello, the weather is fine today", SID_AUTO), SID_EN);
    assert_eq!(resolve_sid_with("你好，今天深圳多云", 58), 58);
    assert_eq!(normalize_sid(200), SID_AUTO);
    assert_eq!(normalize_sid(crate::voice_clone::CLONE_SID_BASE), crate::voice_clone::CLONE_SID_BASE);
    assert_eq!(
        resolve_sid_with("你好，今天深圳多云", crate::voice_clone::CLONE_SID_BASE),
        SID_ZH
    );
    assert_eq!(preview_text(0), "Hello, I am listening.");
    assert_eq!(preview_text(3), "我在听，您请说，我来做。");
    assert_eq!(preview_text(SID_AUTO), "我在听，您请说，我来做。");
}

#[test]
fn split_sentences_keeps_terminators_and_drops_blanks() {
    assert_eq!(
        split_sentences("你好，世界。今天天气很好！我们去散步吧？"),
        vec!["你好，世界。", "今天天气很好！", "我们去散步吧？"]
    );
    assert_eq!(
        split_sentences("Hello world. Let's go!"),
        vec!["Hello world.", "Let's go!"]
    );
    assert_eq!(split_sentences(""), Vec::<String>::new());
    assert_eq!(split_sentences("  \n  "), Vec::<String>::new());
    assert_eq!(split_sentences("没有标点的整段话"), vec!["没有标点的整段话"]);
}

#[test]
fn split_sentences_merges_single_char_fragments() {
    // 数字/碎片单字不成句，粘回上一句，避免微型合成块。
    assert_eq!(
        split_sentences("评分五点五。嗯。不好看。"),
        vec!["评分五点五。嗯。", "不好看。"]
    );
    assert_eq!(split_sentences("嗯"), vec!["嗯"]);
}

#[test]
fn incomplete_model_dir_is_not_selected() {
    let dir = std::env::temp_dir().join(format!("cooskydive-tts-miss-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("model.int8.onnx"), b"x").unwrap();
    assert!(first_model(&[dir.clone()]).is_none());
    let _ = fs::remove_dir_all(&dir);
}
