//! Voice "activate window" matching. The command only switches an already
//! open window; it never launches an application.

use crate::executor::app_alias_group;

#[cfg(test)]
mod tests;

/// One visible top-level window: title plus process stem (`Notepad`, `msedge`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowIdentity {
    pub title: String,
    pub process: String,
}

/// Spoken activate command → window keyword. `None` when the utterance is
/// not a whole activate command (open verbs, trailing actions, empty name).
pub fn activate_keyword(text: &str) -> Option<String> {
    let compact: String = text
        .chars()
        .filter(|c| !c.is_whitespace() && !is_cmd_punct(*c))
        .collect();
    if compact.is_empty() {
        return None;
    }
    let lower = compact.to_ascii_lowercase();
    let rest = strip_activate_prefix(&compact, &lower)?;
    let rest = strip_window_suffix(rest);
    if rest.is_empty() || rest.chars().count() < 2 || rest.chars().count() > 20 {
        return None;
    }
    if has_followup_action(rest) {
        return None;
    }
    Some(rest.to_string())
}

fn is_cmd_punct(c: char) -> bool {
    matches!(
        c,
        '。' | '，' | '！' | '？' | '.' | '!' | '?' | '…' | '~' | '～' | '、' | '；' | ';' | ':' | '：'
    )
}

fn strip_activate_prefix<'a>(compact: &'a str, lower: &str) -> Option<&'a str> {
    const PREFIXES: &[&str] = &[
        "请帮我激活",
        "请激活",
        "帮我激活",
        "麻烦激活",
        "激活窗口",
        "激活窗",
        "激活",
        "activatewindow",
        "activate",
    ];
    for prefix in PREFIXES {
        if lower.starts_with(prefix) {
            return Some(&compact[prefix.len()..]);
        }
    }
    None
}

fn strip_window_suffix(rest: &str) -> &str {
    rest.strip_suffix("窗口")
        .or_else(|| rest.strip_suffix("窗"))
        .unwrap_or(rest)
}

fn has_followup_action(rest: &str) -> bool {
    const MARKS: &[&str] = &[
        "然后", "并且", "接着", "搜索", "查找", "输入", "打开", "关闭", "删除", "保存",
    ];
    MARKS.iter().any(|mark| rest.contains(mark))
}

/// Built-in office windows share one host process, so these spoken names
/// match the module title only. A title that merely contains「文档」does not.
fn pinned_title(keyword: &str) -> Option<&'static str> {
    match keyword.to_ascii_lowercase().as_str() {
        "文档" | "word" => Some("CooCoder 文档"),
        "表格" | "excel" => Some("CooCoder 表格"),
        "幻灯片" | "ppt" | "powerpoint" | "演示文稿" => Some("CooCoder 幻灯片"),
        "pdf" | "pdf编辑" => Some("CooCoder PDF"),
        _ => None,
    }
}

fn browser_category(keyword: &str) -> bool {
    matches!(keyword.to_ascii_lowercase().as_str(), "浏览器" | "browser")
}

fn browser_process(process: &str) -> bool {
    matches!(
        process.to_ascii_lowercase().as_str(),
        "msedge" | "chrome" | "firefox" | "quark"
    )
}

/// Extra window process stems for tools whose title does not contain the
/// spoken Chinese name. Kept off the open-app alias table so「打开」does
/// not start launching these just because activate can recognize them.
fn extra_processes(keyword: &str) -> &'static [&'static str] {
    match keyword.to_ascii_lowercase().as_str() {
        "计算器" | "calculator" => &["CalculatorApp", "calc"],
        "终端" | "terminal" => &["WindowsTerminal", "wt"],
        "设置" | "系统设置" | "settings" => &["SystemSettings"],
        "照片" | "相册" | "photos" => &["Photos"],
        "应用商店" | "微软商店" => &["WinStore.App", "store"],
        "邮件" | "outlook" => &["outlook", "olk", "HxOutlook"],
        "微信" | "wechat" => &["Weixin", "WeChat"],
        "企业微信" => &["WXWork"],
        "夸克" => &["quark"],
        "wps" => &["wps"],
        "注册表" | "regedit" => &["regedit"],
        "资源监视器" => &["resmon"],
        "性能监视器" => &["perfmon"],
        "系统信息" => &["msinfo32"],
        "远程桌面" => &["mstsc"],
        "屏幕键盘" => &["osk"],
        "放大镜" => &["magnify"],
        "字符映射表" => &["charmap"],
        _ => &[],
    }
}

fn contains_ignore_ascii_case(hay: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    hay.to_lowercase().contains(&needle.to_lowercase())
}

fn process_eq(process: &str, expected: &str) -> bool {
    process.eq_ignore_ascii_case(expected)
}

/// Whether this open window is the one the spoken keyword names.
pub fn window_matches(keyword: &str, window: &WindowIdentity) -> bool {
    let keyword = keyword.trim();
    if keyword.is_empty() || window.title.trim().is_empty() {
        return false;
    }
    if let Some(title) = pinned_title(keyword) {
        return window.title.contains(title);
    }
    if browser_category(keyword) {
        return browser_process(&window.process)
            || contains_ignore_ascii_case(&window.title, "Microsoft Edge")
            || contains_ignore_ascii_case(&window.title, "Google Chrome")
            || contains_ignore_ascii_case(&window.title, "Firefox")
            || window.title.contains("夸克");
    }
    if contains_ignore_ascii_case(&window.title, keyword) {
        return true;
    }
    if extra_processes(keyword)
        .iter()
        .any(|proc| process_eq(&window.process, proc))
    {
        return true;
    }
    if let Some(group) = app_alias_group(keyword) {
        if group
            .names
            .iter()
            .any(|name| contains_ignore_ascii_case(&window.title, name))
        {
            return true;
        }
        if let Some(exe) = group.exe {
            if process_eq(&window.process, exe) {
                return true;
            }
        }
    }
    process_eq(&window.process, keyword)
}

/// Front-most match. `windows` is in Z-order, front first.
pub fn first_match<'a>(keyword: &str, windows: &'a [WindowIdentity]) -> Option<&'a WindowIdentity> {
    if let Some(hit) = windows.iter().find(|window| window_matches(keyword, window)) {
        return Some(hit);
    }
    fuzzy_first_match(keyword, windows)
}

/// Spoken names for the built-in office modules (see `pinned_title`).
const PINNED_ALIASES: &[&str] = &[
    "文档", "word", "表格", "excel", "幻灯片", "ppt", "powerpoint", "演示文稿", "pdf", "pdf编辑",
];

fn edit_distance(a: &[char], b: &[char]) -> usize {
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = if ca == cb { 0 } else { 1 };
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// Closest candidate name distance for one window, over its full title,
/// the `CooCoder `-stripped title, and the pinned module aliases it carries.
fn fuzzy_window_distance(keyword: &str, window: &WindowIdentity) -> Option<usize> {
    let kw: Vec<char> = keyword.to_lowercase().chars().collect();
    if kw.len() < 2 {
        return None;
    }
    let mut names: Vec<String> = vec![window.title.clone()];
    if let Some(stripped) = window.title.strip_prefix("CooCoder ") {
        names.push(stripped.to_string());
    }
    for alias in PINNED_ALIASES {
        if let Some(pinned) = pinned_title(alias) {
            if window.title.contains(pinned) {
                names.push((*alias).to_string());
            }
        }
    }
    names
        .iter()
        .map(|name| {
            let chars: Vec<char> = name.to_lowercase().chars().collect();
            edit_distance(&kw, &chars)
        })
        .min()
}

/// ASR-typo fallback, used only when no window matches exactly: a unique
/// closest window within a bounded edit distance wins (e.g. the ASR of
/// 幻灯片 coming back as 幻症片, one wrong character). Ties refuse to guess.
fn fuzzy_first_match<'a>(keyword: &str, windows: &'a [WindowIdentity]) -> Option<&'a WindowIdentity> {
    let kw_len = keyword.chars().count();
    let max_dist = if kw_len <= 4 { 1 } else { 2 };
    let mut best: Option<(usize, &WindowIdentity)> = None;
    let mut tied = false;
    for window in windows.iter() {
        let Some(dist) = fuzzy_window_distance(keyword, window) else {
            continue;
        };
        if dist == 0 || dist > max_dist {
            continue;
        }
        match best {
            None => {
                best = Some((dist, window));
                tied = false;
            }
            Some((best_dist, _)) if dist < best_dist => {
                best = Some((dist, window));
                tied = false;
            }
            Some((best_dist, _)) if dist == best_dist => {
                tied = true;
            }
            _ => {}
        }
    }
    if tied {
        None
    } else {
        best.map(|(_, window)| window)
    }
}

/// Name to put after「激活」so the same window can be brought back.
/// Office aliases collapse to the module word the activate command matches.
pub fn activate_hint_name(spoken: &str) -> String {
    match spoken.trim().to_ascii_lowercase().as_str() {
        "文档" | "word" | "word文档" => "文档".to_string(),
        "表格" | "excel" => "表格".to_string(),
        "幻灯片" | "ppt" | "powerpoint" | "演示文稿" => "幻灯片".to_string(),
        "pdf" | "pdf编辑" => "PDF".to_string(),
        _ => spoken.trim().to_string(),
    }
}

/// Reply-bar line after an app or office window has been opened.
pub fn opened_reply(spoken: &str) -> String {
    let name = activate_hint_name(spoken);
    format!("回复：已打开{name}。通过说激活{name}可再次激活")
}
