//! Tests for [`super`] (`cmd_queue`).

use super::*;

fn item(id: u64, text: &str) -> QueueItem {
    QueueItem {
        id,
        text: text.to_string(),
        source: "voice".to_string(),
        norm: normalize_cmd(text),
        enqueued_at: Instant::now(),
    }
}

fn aged_item(id: u64, text: &str, age: Duration) -> QueueItem {
    QueueItem {
        enqueued_at: Instant::now() - age,
        ..item(id, text)
    }
}

#[test]
fn exact_duplicate_is_dropped() {
    let q = vec![item(1, "打开画图。")];
    let got = classify(
        "打开画图",
        None,
        &q,
        None,
        None,
        None,
        None,
        Instant::now(),
    );
    assert_eq!(got, Intake::Drop);
}

#[test]
fn containment_replaces_shorter_queued_text() {
    let q = vec![item(7, "窗口最大化。")];
    let got = classify(
        "当前窗口最大化。",
        Some("回到桌面"),
        &q,
        None,
        None,
        None,
        None,
        Instant::now(),
    );
    assert_eq!(got, Intake::Replace { id: 7 });
}

#[test]
fn one_character_edit_replaces_queued_text() {
    let q = vec![item(3, "打开画图。")];
    let got = classify(
        "打开话图。",
        Some("回到桌面"),
        &q,
        None,
        None,
        None,
        None,
        Instant::now(),
    );
    assert_eq!(got, Intake::Replace { id: 3 });
}

#[test]
fn different_command_enqueues_while_running() {
    let got = classify(
        "点击每日签到。",
        Some(&normalize_cmd("窗口最大化。")),
        &[],
        None,
        None,
        None,
        None,
        Instant::now(),
    );
    assert_eq!(got, Intake::Enqueue);
}

#[test]
fn echo_of_recent_reply_is_dropped() {
    let now = Instant::now();
    let got = classify(
        "弹窗已关闭，现在显示的是用量统计页面。",
        None,
        &[],
        None,
        None,
        Some("弹窗已关闭，现在显示的是用量统计页面。"),
        Some(now),
        now,
    );
    assert_eq!(got, Intake::Drop);
}

#[test]
fn business_words_alone_do_not_merge_different_commands() {
    // 负例：两句都含业务词，但文本既不相同也不包含、也不只差一字。
    let q = vec![item(1, "打开浏览器搜索日期")];
    let got = classify(
        "点击每日签到",
        Some(&normalize_cmd("打开浏览器搜索日期")),
        &q,
        None,
        None,
        None,
        None,
        Instant::now(),
    );
    assert_eq!(got, Intake::Enqueue);
}

#[test]
fn compact_starts_only_when_estimated_wait_exceeds_one_round_trip() {
    assert!(!should_compact(1, Some(2000.0), Some(800.0)));
    assert!(!should_compact(2, Some(200.0), Some(800.0)));
    assert!(should_compact(2, Some(2000.0), Some(800.0)));
    assert!(!should_compact(3, None, Some(800.0)));
}

#[test]
fn meaningless_voice_fragments_are_not_commands() {
    assert!(!voice_utterance_ready("The."));
    assert!(!voice_utterance_ready("But."));
    assert!(!voice_utterance_ready("Okayh."));
    assert!(!voice_utterance_ready("停。"));
    assert!(!voice_utterance_ready("系统。"));
    assert!(!voice_utterance_ready("system"));
}

#[test]
fn system_settings_phrase_stays_a_voice_command() {
    // 负例：句子里出现「系统」二字，不能按静音碎片丢掉。
    assert!(voice_utterance_ready("打开系统设置"));
}

#[test]
fn action_words_and_longer_phrases_stay_voice_commands() {
    assert!(voice_utterance_ready("close"));
    assert!(voice_utterance_ready("Close."));
    assert!(voice_utterance_ready("打开"));
    assert!(voice_utterance_ready("返回桌面。"));
    assert!(voice_utterance_ready("open paint"));
    // 负例：the 出现在完整短语里时，不能按单个废词丢掉。
    assert!(voice_utterance_ready("The desktop"));
}

#[test]
fn interrupt_mode_does_not_treat_a_new_command_as_queued() {
    assert!(crate::cmd_queue::queue_waits(false, true));
    assert!(!crate::cmd_queue::queue_waits(true, true));
    assert!(!crate::cmd_queue::queue_waits(true, false));
}

#[test]
fn short_non_core_script_noise_is_not_a_command() {
    // 背景乐/静音被离线识别成异脚本短碎片时，引擎门与前端 JS 同口径挡下。
    assert!(!voice_utterance_ready("हैलो"));
    assert!(!voice_utterance_ready("สวัสดี"));
    // 负例：含中文或拉丁字母的短指令不受脚本门影响。
    assert!(voice_utterance_ready("打开"));
    assert!(voice_utterance_ready("open paint"));
}

#[test]
fn pop_fresh_front_skips_expired_and_returns_first_fresh() {
    let now = Instant::now();
    let ttl = Duration::from_secs(20);
    let mut items = vec![
        aged_item(1, "打开画图", Duration::from_secs(60)),
        aged_item(2, "打开记事本", Duration::from_secs(30)),
        aged_item(3, "回到桌面", Duration::from_secs(1)),
    ];
    let (fresh, expired) = pop_fresh_front(&mut items, now, ttl);
    assert_eq!(fresh.map(|i| i.id), Some(3));
    assert_eq!(expired, vec!["打开画图".to_string(), "打开记事本".to_string()]);
    assert!(items.is_empty());
}

#[test]
fn pop_fresh_front_all_expired_or_empty() {
    let now = Instant::now();
    let ttl = Duration::from_secs(20);
    let mut items = vec![aged_item(1, "旧指令", Duration::from_secs(21))];
    let (fresh, expired) = pop_fresh_front(&mut items, now, ttl);
    assert!(fresh.is_none());
    assert_eq!(expired, vec!["旧指令".to_string()]);
    // 负例：空队列不panic、不凭空造过期项。
    let mut empty: Vec<QueueItem> = Vec::new();
    let (fresh, expired) = pop_fresh_front(&mut empty, now, ttl);
    assert!(fresh.is_none() && expired.is_empty());
}

#[test]
fn keep_ids_reject_unknown_or_duplicate() {
    let q = vec![item(1, "回到桌面"), item(2, "打开画图")];
    assert!(apply_keep_ids(&q, &[2, 1]).is_some());
    assert!(apply_keep_ids(&q, &[9]).is_none());
    assert!(apply_keep_ids(&q, &[1, 1]).is_none());
    assert!(apply_keep_ids(&q, &[]).is_none());
}
