//! Tests for [`super`] (`moss`).

use super::*;

#[test]
fn incomplete_model_dir_is_rejected() {
    let dir = std::env::temp_dir().join(format!("moss-miss-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    assert!(!model_complete(&dir));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn text_row_puts_token_in_first_slot() {
    let row = text_row(42);
    assert_eq!(row.len(), ROW_WIDTH);
    assert_eq!(row[0], 42);
    assert!(row[1..].iter().all(|v| *v == AUDIO_PAD));
}

#[test]
fn synthesize_short_reply_when_models_are_installed() {
    let Some(_) = model_root() else {
        return;
    };
    let (samples, rate) = synthesize("我在听。", 0, None).expect("moss synth");
    assert_eq!(rate, 48000);
    let seconds = samples.len() as f32 / rate as f32;
    assert!(samples.len() > 4800, "expected more than 0.1s, got {}", samples.len());
    assert!(seconds < 12.0, "short reply ran long: {seconds:.2}s");
    let peak = samples.iter().copied().fold(0.0f32, |a, b| a.max(b.abs()));
    assert!(peak > 0.01, "silent moss output peak {peak}");
}

#[test]
fn rand_u_covers_the_upper_half() {
    let mut state = 0xC0FFEE_u64;
    let mut max = 0.0f32;
    for _ in 0..64 {
        let v = rand_u(&mut state);
        assert!((0.0..1.0).contains(&v), "rand_u out of range: {v}");
        max = max.max(v);
    }
    assert!(max > 0.5, "rand_u never exceeded 0.5, max={max}");
}

#[test]
fn trim_drops_a_later_burst_after_the_phrase_pause() {
    let rate = 1000u32;
    let mut samples = vec![0.2f32; 400];
    samples.extend(std::iter::repeat(0.0f32).take(1000));
    samples.extend(std::iter::repeat(0.3f32).take(400));
    let kept = trim_after_utterance(&samples, rate);
    assert!(kept.len() < 700, "kept {}", kept.len());
    assert!(kept.len() > 400, "kept {}", kept.len());
}

#[test]
fn trim_keeps_a_short_pause_inside_one_phrase() {
    let rate = 1000u32;
    let mut samples = vec![0.2f32; 300];
    samples.extend(std::iter::repeat(0.0f32).take(200));
    samples.extend(std::iter::repeat(0.2f32).take(300));
    let kept = trim_after_utterance(&samples, rate);
    assert_eq!(kept.len(), samples.len());
}

#[test]
fn trim_does_not_key_off_a_spoken_phrase() {
    let rate = 1000u32;
    let samples = vec![0.25f32; 800];
    let kept = trim_after_utterance(&samples, rate);
    assert_eq!(kept.len(), samples.len());
}

#[test]
fn wake_ack_phrase_can_be_measured() {
    let Some(_) = model_root() else {
        return;
    };
    let (samples, rate) = synthesize("我在听，您说。", 0, None).expect("moss wake synth");
    let seconds = samples.len() as f32 / rate as f32;
    assert!(seconds > 0.4 && seconds < 6.0, "wake phrase duration {seconds:.2}s");
}

#[test]
fn completion_phrase_stops_before_leftover_audio() {
    let Some(_) = model_root() else {
        return;
    };
    let (samples, rate) = synthesize("任务完成", 0, None).expect("moss synth");
    let seconds = samples.len() as f32 / rate as f32;
    assert!(seconds < 4.0, "completion phrase ran long: {seconds:.2}s");
    assert!(seconds > 0.4, "completion phrase too short: {seconds:.2}s");
}

#[test]
fn sample_sentence_does_not_change_row_layout() {
    let a = text_row(7);
    let b = text_row(7);
    assert_eq!(a, b);
    assert_ne!(text_row(7)[0], text_row(8)[0]);
}
