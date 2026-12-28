//! Tests for [`super`] (parser).

use super::*;

#[test]
fn parses_basic_verbs() {
    let c = parse_action_line("click 100 200 left").unwrap();
    assert_eq!(c.verb, "click");
    assert_eq!(c.arg_i64("x"), Some(100));
    assert_eq!(c.arg_str("button"), Some("left"));

    let c = parse_action_line("type \"你好 world\"").unwrap();
    assert_eq!(c.arg_str("text"), Some("你好 world"));

    let c = parse_action_line("say \"已打开记事本\"").unwrap();
    assert_eq!(c.verb, "say");
    assert_eq!(c.arg_str("text"), Some("已打开记事本"));

    let c = parse_action_line("hotkey ctrl+s").unwrap();
    assert_eq!(c.verb, "hotkey");
    assert!(c.args["keys"].as_array().unwrap().len() == 2);

    assert!(parse_action_line("").is_none());
    assert!(parse_action_line("# note").is_none());
    assert!(parse_action_line("frobnicate 1").is_none());
}

#[test]
fn instant_clear_only_standalone() {
    assert!(match_instant_clear("清除屏幕上的画"));
    assert!(match_instant_clear("请帮我清屏一下"));
    assert!(match_instant_clear("clear the ink"));
    assert!(!match_instant_clear("把文档里的错字清除掉"));
    assert!(!match_instant_clear("顺便清一下桌子"));
}

#[test]
fn instant_prep_open_app_and_site() {
    let c = match_instant_partial_prep("打开记事本", "windows").unwrap();
    assert_eq!(c.verb, "open_app");
    assert_eq!(c.arg_str("text"), Some("Notepad"));

    let c = match_instant_partial_prep("打开哔哩哔哩", "windows").unwrap();
    assert_eq!(c.verb, "open_url");
    assert_eq!(c.arg_str("text"), Some("https://www.bilibili.com"));

    let c = match_instant_partial_prep("打开微信", "macos").unwrap();
    assert_eq!(c.arg_str("text"), Some("WeChat"));
}

#[test]
fn instant_prep_rejects_destructive_and_non_open() {
    assert!(match_instant_partial_prep("打开记事本并删除第一行", "windows").is_none());
    assert!(match_instant_partial_prep("关闭记事本", "windows").is_none());
    assert!(match_instant_partial_prep("在记事本里写字", "windows").is_none());
    assert!(match_instant_partial_prep("删除文件", "windows").is_none());
}

#[test]
fn sideshow_overlay_options_parsed() {
    let c = parse_action_line("circle 100 100 40 color=coral width=5 ttl=2000").unwrap();
    assert_eq!(c.arg_i64("r"), Some(40));
    assert_eq!(c.arg_str("color"), Some("coral"));
    assert_eq!(c.arg_i64("width"), Some(5));
    assert_eq!(c.arg_i64("ttl"), Some(2000));
}
