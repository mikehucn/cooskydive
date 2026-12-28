//! Tests for [`super`] (`learned`).

use super::*;

#[test]
fn should_learn_gates() {
    assert!(should_learn("打开浏览器", "open_app"));
    assert!(should_learn("打开浏览器", "open_url"));
    assert!(!should_learn("打开浏览器", "click"));
    assert!(!should_learn("", "open_app"));
    let long = "打开".repeat(30);
    assert!(!should_learn(&long, "open_app"));
}

fn pair(norm: &str, ts_ms: u64) -> LearnedPair {
    LearnedPair {
        norm: norm.into(),
        verb: "open_app".into(),
        arg: "X".into(),
        ts_ms,
        hits: 0,
        fails: 0,
    }
}

#[test]
fn trim_caps_by_count_oldest_first() {
    let mut entries: Vec<_> = (0..LEARNED_MAX_ENTRIES as u64 + 5)
        .map(|i| pair(&format!("n{i}"), i))
        .collect();
    trim_to_caps(&mut entries);
    assert_eq!(entries.len(), LEARNED_MAX_ENTRIES);
    assert_eq!(entries[0].norm, "n5");
}

#[test]
fn trim_caps_by_bytes() {
    let big = "x".repeat(1024 * 1024);
    let mut entries: Vec<_> = (0..12)
        .map(|i| {
            let mut p = pair(&format!("n{i}"), i);
            p.arg = big.clone();
            p
        })
        .collect();
    trim_to_caps(&mut entries);
    let bytes = serde_json::to_vec(&entries).unwrap();
    assert!(bytes.len() <= LEARNED_MAX_BYTES);
    assert!(!entries.is_empty());
}

fn temp_store(name: &str) -> (std::path::PathBuf, LearnedStore) {
    let dir = std::env::temp_dir().join(format!("learned-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("learned_index.json");
    let _ = std::fs::remove_file(&path);
    (path.clone(), LearnedStore::new(path, true))
}

#[test]
fn store_roundtrip_and_eviction() {
    let (path, store) = temp_store("roundtrip");
    assert!(store.lookup("打开浏览器").is_none());
    store.record_success(
        "打开浏览器".into(),
        "open_app".into(),
        "Microsoft Edge".into(),
    );
    let got = store.lookup("打开浏览器").expect("stored");
    assert_eq!(got.arg, "Microsoft Edge");
    let store2 = LearnedStore::new(path.clone(), true);
    store2.load_from_disk().unwrap();
    assert!(store2.lookup("打开浏览器").is_some());
    store.record_fail("打开浏览器");
    store.record_fail("打开浏览器");
    assert!(store.lookup("打开浏览器").is_some());
    store.record_fail("打开浏览器");
    assert!(store.lookup("打开浏览器").is_none());
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn expired_entries_dropped_on_load() {
    let (path, store) = temp_store("expire");
    std::fs::write(&path, serde_json::to_vec(&[pair("旧口令", 0)]).unwrap()).unwrap();
    store.load_from_disk().unwrap();
    assert!(store.lookup("旧口令").is_none());
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn disabled_store_is_inert() {
    let store = LearnedStore::new(PathBuf::from("unused.json"), false);
    store.record_success("打开浏览器".into(), "open_app".into(), "X".into());
    assert!(store.lookup("打开浏览器").is_none());
}
