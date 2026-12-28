//! Tests for [`super`] (`window_activate`).

use super::*;

fn win(title: &str, process: &str) -> WindowIdentity {
    WindowIdentity {
        title: title.to_string(),
        process: process.to_string(),
    }
}

#[test]
fn activate_keyword_reads_document_sheet_and_slide() {
    assert_eq!(activate_keyword("激活文档").as_deref(), Some("文档"));
    assert_eq!(activate_keyword("激活文档窗口").as_deref(), Some("文档"));
    assert_eq!(activate_keyword("激活窗 文档 窗口").as_deref(), Some("文档"));
    assert_eq!(activate_keyword("请激活表格。").as_deref(), Some("表格"));
    assert_eq!(activate_keyword("激活幻灯片").as_deref(), Some("幻灯片"));
    assert_eq!(activate_keyword("激活浏览器窗口").as_deref(), Some("浏览器"));
}

#[test]
fn activate_keyword_rejects_open_and_followup() {
    assert_eq!(activate_keyword("打开文档"), None);
    assert_eq!(activate_keyword("激活"), None);
    assert_eq!(activate_keyword("激活文档然后保存"), None);
    assert_eq!(activate_keyword("把文档激活"), None);
}

#[test]
fn document_keyword_hits_only_the_builtin_document_window() {
    let document = win("CooCoder 文档", "CooCoder");
    let notepad = win("新建 文本文档.txt - Notepad", "Notepad");
    let sheet = win("CooCoder 表格", "CooCoder");
    assert!(window_matches("文档", &document));
    assert!(window_matches("Word", &document));
    // 记事本标题含「文档」二字，不能被「激活文档」切走。
    assert!(!window_matches("文档", &notepad));
    assert!(!window_matches("文档", &sheet));
    assert!(window_matches("表格", &sheet));
    assert!(window_matches("幻灯片", &win("CooCoder 幻灯片", "CooCoder")));
    assert!(!window_matches("表格", &win("Book1 - Excel", "EXCEL")));
}

#[test]
fn browser_and_notepad_match_process_when_title_lacks_the_spoken_name() {
    let edge = win(
        "TArk元舟 | 下一代 AI 服务引擎 - 个人 - Microsoft Edge",
        "msedge",
    );
    let notepad = win("新建 文本文档.txt - Notepad", "Notepad");
    assert!(window_matches("浏览器", &edge));
    assert!(!window_matches("浏览器", &notepad));
    assert!(window_matches("记事本", &notepad));
    assert!(window_matches("终端", &win("管理员: 命令提示符", "WindowsTerminal")));
}

#[test]
fn unknown_business_word_does_not_match_a_browser_window() {
    let edge = win("Example - Microsoft Edge", "msedge");
    assert!(!window_matches("记账软件2026", &edge));
    assert!(!window_matches("项目周报工具", &edge));
    let windows = [edge, win("CooCoder 文档", "CooCoder")];
    assert!(first_match("文档", &windows).is_some());
    assert!(first_match("记账软件2026", &windows).is_none());
}

#[test]
fn fuzzy_match_tolerates_one_char_asr_error_on_pinned_modules() {
    // 实测：流式识别把「幻灯片」听成「幻症片」（症/灯 一字之差）。
    let sheet = win("CooCoder 表格", "CooCoder");
    let slide = win("CooCoder 幻灯片", "CooCoder");
    let windows = [sheet.clone(), slide.clone()];
    assert_eq!(first_match("幻症片", &windows), Some(&slide));
    assert_eq!(first_match("表挌", &windows), Some(&sheet));
    // 两字皆错（距正确答案 2）不猜。
    assert_eq!(first_match("幻症上", &windows), None);
    // 远词不被模糊拉过去（既有负例不回退）。
    assert_eq!(first_match("记账软件2026", &windows), None);
}

#[test]
fn fuzzy_match_refuses_a_tie() {
    let a = win("CooCoder 幻灯片", "CooCoder");
    let b = win("CooCoder 幻灯片", "CooCoder");
    assert_eq!(first_match("幻症片", &[a, b]), None);
}

#[test]
fn opened_reply_tells_the_user_how_to_activate_again() {
    assert_eq!(
        opened_reply("Word"),
        "回复：已打开文档。通过说激活文档可再次激活"
    );
    assert_eq!(
        opened_reply("记事本"),
        "回复：已打开记事本。通过说激活记事本可再次激活"
    );
    assert_eq!(
        opened_reply("表格"),
        "回复：已打开表格。通过说激活表格可再次激活"
    );
}
