//! Tests for [`super`] (`voice_clone`).

use super::*;

#[test]
fn clone_sid_starts_at_the_reserved_base() {
    assert!(!is_clone_sid(-1));
    assert!(!is_clone_sid(0));
    assert!(!is_clone_sid(102));
    assert!(is_clone_sid(CLONE_SID_BASE));
    assert_eq!(next_clone_sid(&[]), CLONE_SID_BASE);
}

#[test]
fn next_sid_follows_the_highest_saved_clone() {
    let clones = vec![CloneVoice {
        id: "clone-1000".into(),
        name: "desk".into(),
        path: "a.wav".into(),
        sid: 1000,
    }];
    assert_eq!(next_clone_sid(&clones), 1001);
}

#[test]
fn empty_clone_name_is_rejected() {
    assert!(clean_clone_name("   ").is_err());
    assert_eq!(clean_clone_name("  客厅  ").unwrap(), "客厅");
}

#[test]
fn legacy_reference_becomes_a_named_clone_without_forcing_selection() {
    let dir = std::env::temp_dir().join(format!("clone-migrate-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let wav = dir.join("reference.wav");
    std::fs::write(&wav, b"RIFF").unwrap();
    let mut clones = Vec::new();
    let mut sid = -1;
    let changed = migrate_legacy_clone(
        &mut clones,
        wav.to_str().unwrap(),
        false,
        &mut sid,
        "克隆声音",
    );
    assert!(changed);
    assert_eq!(clones.len(), 1);
    assert_eq!(clones[0].sid, CLONE_SID_BASE);
    assert_eq!(sid, -1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn enabled_legacy_clone_is_selected_after_migration() {
    let dir = std::env::temp_dir().join(format!("clone-migrate-on-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let wav = dir.join("reference.wav");
    std::fs::write(&wav, b"RIFF").unwrap();
    let mut clones = Vec::new();
    let mut sid = 3;
    assert!(migrate_legacy_clone(
        &mut clones,
        wav.to_str().unwrap(),
        true,
        &mut sid,
        "克隆声音",
    ));
    assert_eq!(sid, CLONE_SID_BASE);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sample_sentence_is_not_a_clone_name_rule() {
    assert!(clean_clone_name("已打开浏览器").is_ok());
}
