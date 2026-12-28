//! Action-line parser and instant-prep matching, ported from upstream
//! `actions/parser.py` (Apache-2.0). Regexes are expressed as substring /
//! word-token checks (no regex dependency): the upstream patterns are
//! alternations of literal phrases plus a few `\s*` joins, which the helper
//! matchers below reproduce.

use serde_json::{json, Map, Value};

use crate::prompts::{resolve_target, TargetKind};
use crate::types::ActionCommand;

#[cfg(test)]
mod tests;

fn cmd(verb: &str, args: Map<String, Value>, raw: &str) -> ActionCommand {
    ActionCommand {
        verb: verb.to_string(),
        args: Value::Object(args),
        raw: raw.to_string(),
    }
}

fn parse_quoted(s: &str) -> String {
    let s = s.trim();
    if let Some(rest) = s.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\\' {
                if let Some(n) = chars.next() {
                    match n {
                        'n' => out.push('\n'),
                        't' => out.push('\t'),
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        other => {
                            out.push('\\');
                            out.push(other);
                        }
                    }
                }
            } else if c == '"' {
                break;
            } else {
                out.push(c);
            }
        }
        out
    } else {
        s.to_string()
    }
}

fn ints(s: &str) -> Vec<i64> {
    s.split_whitespace()
        .filter_map(|w| w.parse::<i64>().ok())
        .collect()
}

/// Parse one action line. Returns None for empty/comment/unknown lines.
pub fn parse_action_line(line: &str) -> Option<ActionCommand> {
    let raw = line.trim();
    if raw.is_empty() || raw.starts_with('#') {
        return None;
    }
    let (verb_raw, rest) = match raw.find(char::is_whitespace) {
        Some(i) => (&raw[..i], raw[i..].trim()),
        None => (raw, ""),
    };
    let verb = verb_raw.to_ascii_lowercase();
    let mut args = Map::new();
    let nums = ints(rest);
    match verb.as_str() {
        "say" | "done" | "escalate" | "click_desc" => {
            args.insert("text".into(), json!(parse_quoted(rest)));
        }
        "caption" => {
            args.insert("text".into(), json!(parse_quoted(rest)));
        }
        "type" => {
            args.insert("text".into(), json!(parse_quoted(rest)));
        }
        "open_app" => {
            args.insert("text".into(), json!(parse_quoted(rest)));
        }
        "open_url" => {
            args.insert("text".into(), json!(parse_quoted(rest)));
        }
        "click" | "double_click" | "right_click" | "move" | "mouse_down" | "mouse_up" => {
            if nums.len() < 2 {
                return None;
            }
            args.insert("x".into(), json!(nums[0]));
            args.insert("y".into(), json!(nums[1]));
            let btn = rest
                .split_whitespace()
                .nth(2)
                .unwrap_or("")
                .to_ascii_lowercase();
            let button = match verb.as_str() {
                "right_click" => "right",
                _ if ["left", "right", "middle"].contains(&btn.as_str()) => btn.as_str(),
                _ => "left",
            };
            args.insert("button".into(), json!(button));
        }
        "drag" => {
            if nums.len() < 4 {
                return None;
            }
            args.insert("x".into(), json!(nums[0]));
            args.insert("y".into(), json!(nums[1]));
            args.insert("x2".into(), json!(nums[2]));
            args.insert("y2".into(), json!(nums[3]));
        }
        "pen" | "marker" | "stroke" | "poly" => {
            let pts: Vec<i64> = nums.clone();
            args.insert("points".into(), json!(pts));
            parse_options(rest, &mut args);
        }
        "circle" => {
            if nums.len() < 3 {
                return None;
            }
            args.insert("x".into(), json!(nums[0]));
            args.insert("y".into(), json!(nums[1]));
            args.insert("r".into(), json!(nums[2]));
            if nums.len() > 3 {
                args.insert("segments".into(), json!(nums[3]));
            }
            parse_options(rest, &mut args);
        }
        "ellipse" => {
            if nums.len() < 4 {
                return None;
            }
            args.insert("x".into(), json!(nums[0]));
            args.insert("y".into(), json!(nums[1]));
            args.insert("rx".into(), json!(nums[2]));
            args.insert("ry".into(), json!(nums[3]));
            if nums.len() > 4 {
                args.insert("angle".into(), json!(nums[4]));
            }
            parse_options(rest, &mut args);
        }
        "label" => {
            if nums.len() < 2 {
                return None;
            }
            args.insert("x".into(), json!(nums[0]));
            args.insert("y".into(), json!(nums[1]));
            // text is the quoted segment if present, else the remainder.
            let text = if let Some(q) = rest.find('"') {
                parse_quoted(&rest[q..])
            } else {
                rest.to_string()
            };
            args.insert("text".into(), json!(text));
            parse_options(rest, &mut args);
        }
        "scroll" => {
            if nums.len() < 4 {
                return None;
            }
            args.insert("x".into(), json!(nums[0]));
            args.insert("y".into(), json!(nums[1]));
            args.insert("dx".into(), json!(nums[2]));
            args.insert("dy".into(), json!(nums[3]));
        }
        "press" => {
            let key = rest.split_whitespace().next().unwrap_or("").to_string();
            if key.is_empty() {
                return None;
            }
            args.insert("key".into(), json!(key));
        }
        "hotkey" => {
            let keys: Vec<&str> = rest
                .split('+')
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .collect();
            if keys.is_empty() {
                return None;
            }
            args.insert("keys".into(), json!(keys));
        }
        "wait" => {
            let ms = nums.first().copied().unwrap_or(0);
            args.insert("ms".into(), json!(ms));
        }
        "clear" | "noop" => {}
        "recall_history" => {
            args.insert("text".into(), json!(rest));
        }
        "run_bash" => {
            args.insert("command".into(), json!(rest));
        }
        _ => return None,
    }
    Some(cmd(&verb, args, raw))
}

fn parse_options(rest: &str, args: &mut Map<String, Value>) {
    for tok in rest.split_whitespace() {
        if let Some((k, v)) = tok.split_once('=') {
            match k {
                "color" => {
                    args.insert("color".into(), json!(v));
                }
                "width" => {
                    if let Ok(n) = v.parse::<i64>() {
                        args.insert("width".into(), json!(n));
                    }
                }
                "ttl" => {
                    if let Ok(n) = v.parse::<i64>() {
                        args.insert("ttl".into(), json!(n));
                    }
                }
                "bg" => {
                    args.insert("bg".into(), json!(v));
                }
                _ => {}
            }
        }
    }
}

/// Parse a multi-line action block, skipping blanks and `#` comments.
pub fn parse_action_lines(block: &str) -> Vec<ActionCommand> {
    block
        .lines()
        .filter_map(|l| parse_action_line(l))
        .collect()
}

// ---------------------------------------------------------------------------
// Instant prep matching (upstream `_INSTANT_CLEAR_RE`,
// `_DESTRUCTIVE_PARTIAL_RE`, `_OPEN_VERB_RE`, `_INSTANT_SITES`,
// `_INSTANT_APP_KEYWORDS`).
// ---------------------------------------------------------------------------

fn strip_edge_punct(s: &str) -> &str {
    s.trim()
        .trim_matches(|c: char| {
            matches!(c, '。' | '，' | '！' | '？' | ',' | '.' | '!' | '?' | '…' | '~' | '～' | '、' | ' ' | '\t')
        })
}

fn word_tokens(lower: &str) -> Vec<String> {
    lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.to_string())
        .collect()
}

fn contains_word(lower: &str, word: &str) -> bool {
    word_tokens(lower).iter().any(|t| t == word)
}

const DESTRUCTIVE_CJK: &[&str] = &[
    "删", "清空", "卸载", "发送", "发出", "提交", "付款", "支付", "关闭", "退出", "重启", "关机",
];
const DESTRUCTIVE_EN: &[&str] = &[
    "delete", "remove", "rm", "send", "submit", "pay", "purchase", "close", "quit", "exit", "kill",
    "shutdown",
];

pub fn destructive_contains(text: &str) -> bool {
    if DESTRUCTIVE_CJK.iter().any(|w| text.contains(w)) {
        return true;
    }
    let lower = text.to_ascii_lowercase();
    DESTRUCTIVE_EN.iter().any(|w| contains_word(&lower, w))
}

const OPEN_VERB_CJK: &[&str] = &[
    "打开", "启动", "切到", "切换", "进入", "回到", "进一下", "开一下",
];
const OPEN_VERB_EN_WORDS: &[&str] = &["open", "launch", "start"];
const OPEN_VERB_EN_PHRASES: &[&str] = &["go to", "visit", "switch to"];

pub fn open_verb_search(text: &str) -> bool {
    if OPEN_VERB_CJK.iter().any(|w| text.contains(w)) {
        return true;
    }
    let lower = text.to_ascii_lowercase();
    OPEN_VERB_EN_WORDS.iter().any(|w| contains_word(&lower, w))
        || OPEN_VERB_EN_PHRASES.iter().any(|p| lower.contains(p))
}

/// Standalone overlay-clear requests only (upstream `match_instant_clear`).
pub fn match_instant_clear(text: &str) -> bool {
    let t = strip_edge_punct(text.trim());
    let lower = t.to_ascii_lowercase();
    // English: [please] clear [the] (ink|drawing|overlay|captions|flower)
    {
        let cleaned = lower.trim().strip_prefix("please ").unwrap_or(lower.trim());
        let toks: Vec<&str> = cleaned.split_whitespace().collect();
        let toks: Vec<&str> = toks
            .iter()
            .filter(|t| **t != "the")
            .copied()
            .collect::<Vec<_>>();
        if toks.len() == 2
            && toks[0] == "clear"
            && ["ink", "drawing", "overlay", "captions", "flower"].contains(&toks[1])
        {
            return true;
        }
    }
    let mut s = t;
    // Upstream: `(?:请?(?:帮我)?verbs)` — 请 and 帮我 stack independently.
    if let Some(r) = s.strip_prefix("请") {
        s = r.trim_start();
    }
    for prefix in ["帮我", "麻烦"] {
        if let Some(r) = s.strip_prefix(prefix) {
            s = r.trim_start();
            break;
        }
    }
    if s == "擦掉画" || s == "擦掉画一下" {
        return true;
    }
    for verb in ["清除", "清空", "清屏", "擦掉", "清掉"] {
        if let Some(rest) = s.strip_prefix(verb) {
            let rest = rest.strip_prefix("一下").unwrap_or(rest);
            if rest.is_empty() {
                return true;
            }
            for obj in ["这朵花", "这幅画", "屏幕上的画", "画笔", "涂鸦", "字幕", "标注", "画"] {
                let r2 = rest.strip_prefix(obj).unwrap_or(rest);
                if r2.is_empty() || r2 == "一下" {
                    return true;
                }
            }
        }
    }
    false
}

#[derive(Debug, Clone, Copy)]
enum Pat {
    Sub(&'static str),
    Word(&'static str),
}

fn pat_matches(lower: &str, orig: &str, pat: Pat) -> bool {
    match pat {
        Pat::Sub(s) => orig.contains(s) || lower.contains(&s.to_ascii_lowercase()),
        Pat::Word(w) => contains_word(lower, w),
    }
}

const INSTANT_SITES: &[(&[Pat], &str)] = &[
    (
        &[
            Pat::Word("bilibili"),
            Pat::Sub("b站"),
            Pat::Sub("哔哩哔哩"),
            Pat::Sub("belibeli"),
            Pat::Sub("beli beli"),
        ],
        "https://www.bilibili.com",
    ),
    (&[Pat::Word("github")], "https://github.com"),
    (&[Pat::Word("arxiv")], "https://arxiv.org"),
    (
        &[Pat::Word("youtube"), Pat::Sub("油管")],
        "https://www.youtube.com",
    ),
    (
        &[Pat::Word("google"), Pat::Sub("谷歌搜索")],
        "https://www.google.com",
    ),
    (&[Pat::Word("baidu"), Pat::Sub("百度")], "https://www.baidu.com"),
];

const APPS_WINDOWS: &[(&[Pat], &str)] = &[
    (
        &[Pat::Sub("vscode"), Pat::Sub("vs code"), Pat::Sub("visual studio code")],
        "Visual Studio Code",
    ),
    (
        &[Pat::Sub("谷歌浏览器"), Pat::Sub("浏览器"), Pat::Word("chrome")],
        "Google Chrome",
    ),
    (&[Pat::Sub("终端"), Pat::Word("terminal")], "Terminal"),
    (
        &[
            Pat::Sub("记事本"),
            Pat::Sub("备忘录"),
            Pat::Word("notepad"),
            Pat::Word("notes"),
        ],
        "Notepad",
    ),
    (
        &[Pat::Sub("计算器"), Pat::Word("calculator")],
        "Calculator",
    ),
    (&[Pat::Sub("微信"), Pat::Word("wechat")], "WeChat"),
    (
        &[Pat::Sub("飞书"), Pat::Word("lark"), Pat::Word("feishu")],
        "Lark",
    ),
    (
        &[
            Pat::Sub("画板"),
            Pat::Sub("白板"),
            Pat::Sub("画图"),
            Pat::Word("mspaint"),
            Pat::Word("paint"),
        ],
        "Paint",
    ),
    (
        &[Pat::Sub("访达"), Pat::Word("finder")],
        "Explorer",
    ),
    (
        &[Pat::Sub("系统设置"), Pat::Word("settings")],
        "Settings",
    ),
];

const APPS_MACOS: &[(&[Pat], &str)] = &[
    (
        &[Pat::Sub("vscode"), Pat::Sub("vs code"), Pat::Sub("visual studio code")],
        "Visual Studio Code",
    ),
    (
        &[Pat::Sub("谷歌浏览器"), Pat::Sub("浏览器"), Pat::Word("chrome")],
        "Google Chrome",
    ),
    (&[Pat::Word("safari")], "Safari"),
    (&[Pat::Sub("终端"), Pat::Word("terminal")], "Terminal"),
    (
        &[Pat::Sub("备忘录"), Pat::Word("notes")],
        "Notes",
    ),
    (
        &[Pat::Sub("计算器"), Pat::Word("calculator")],
        "Calculator",
    ),
    (&[Pat::Sub("微信"), Pat::Word("wechat")], "WeChat"),
    (
        &[Pat::Sub("飞书"), Pat::Word("lark"), Pat::Word("feishu")],
        "Lark",
    ),
    (
        &[
            Pat::Sub("无边记"),
            Pat::Sub("画板"),
            Pat::Sub("白板"),
            Pat::Word("freeform"),
        ],
        "Freeform",
    ),
    (
        &[Pat::Sub("访达"), Pat::Word("finder")],
        "Finder",
    ),
    (
        &[Pat::Sub("系统设置"), Pat::Word("settings")],
        "System Settings",
    ),
    (&[Pat::Sub("邮件"), Pat::Word("mail")], "Mail"),
    (
        &[Pat::Sub("日历"), Pat::Word("calendar")],
        "Calendar",
    ),
];

const APPS_LINUX: &[(&[Pat], &str)] = &[
    (
        &[Pat::Sub("vscode"), Pat::Sub("vs code"), Pat::Sub("visual studio code")],
        "Visual Studio Code",
    ),
    (
        &[Pat::Sub("谷歌浏览器"), Pat::Sub("浏览器"), Pat::Word("chrome")],
        "Google Chrome",
    ),
    (&[Pat::Sub("终端"), Pat::Word("terminal")], "Terminal"),
    (
        &[Pat::Sub("计算器"), Pat::Word("calculator")],
        "Calculator",
    ),
    (
        &[Pat::Sub("微信"), Pat::Word("wechat")],
        "WeChat",
    ),
    (
        &[Pat::Sub("飞书"), Pat::Word("lark"), Pat::Word("feishu")],
        "Lark",
    ),
    (&[Pat::Sub("访达"), Pat::Word("finder")], "Files"),
    (
        &[Pat::Sub("系统设置"), Pat::Word("settings")],
        "Settings",
    ),
];

const APPS_ANDROID: &[(&[Pat], &str)] = &[
    (
        &[Pat::Sub("谷歌浏览器"), Pat::Sub("浏览器"), Pat::Word("chrome")],
        "Google Chrome",
    ),
    (
        &[Pat::Sub("计算器"), Pat::Word("calculator")],
        "Calculator",
    ),
    (
        &[Pat::Sub("微信"), Pat::Word("wechat")],
        "WeChat",
    ),
    (
        &[Pat::Sub("飞书"), Pat::Word("lark"), Pat::Word("feishu")],
        "Lark",
    ),
    (
        &[Pat::Sub("系统设置"), Pat::Word("settings")],
        "Settings",
    ),
    (
        &[Pat::Sub("日历"), Pat::Word("calendar")],
        "Calendar",
    ),
    (&[Pat::Sub("qq")], "QQ"),
    (
        &[Pat::Sub("淘宝"), Pat::Word("taobao")],
        "Taobao",
    ),
    (&[Pat::Sub("京东")], "JD"),
    (
        &[Pat::Sub("美团"), Pat::Word("meituan")],
        "Meituan",
    ),
    (&[Pat::Sub("抖音"), Pat::Word("douyin")], "Douyin"),
    (&[Pat::Sub("快手")], "快手"),
    (
        &[Pat::Sub("小红书"), Pat::Word("rednote")],
        "RedNote",
    ),
    (
        &[Pat::Sub("高德地图"), Pat::Sub("高德"), Pat::Word("amap")],
        "Amap",
    ),
    (
        &[Pat::Sub("钉钉"), Pat::Word("dingtalk")],
        "DingTalk",
    ),
    (&[Pat::Sub("网易云音乐")], "网易云音乐"),
];

fn apps_for(target: TargetKind) -> &'static [(&'static [Pat], &'static str)] {
    match target {
        TargetKind::Windows => APPS_WINDOWS,
        TargetKind::Macos => APPS_MACOS,
        TargetKind::Linux => APPS_LINUX,
        TargetKind::Android => APPS_ANDROID,
    }
}

/// Zero-LLM speculative prep match (upstream `match_instant_partial_prep`).
/// Returns the command to execute without any model call, or None.
pub fn match_instant_partial_prep(text: &str, target: &str) -> Option<ActionCommand> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    if match_instant_clear(t) {
        return Some(ActionCommand {
            verb: "clear".to_string(),
            args: Value::Object(Map::new()),
            raw: "clear".to_string(),
        });
    }
    if destructive_contains(t) {
        return None;
    }
    if !open_verb_search(t) {
        return None;
    }
    let lower = t.to_ascii_lowercase();
    for (pats, url) in INSTANT_SITES {
        if pats.iter().any(|p| pat_matches(&lower, t, *p)) {
            let mut args = Map::new();
            args.insert("text".into(), json!(url));
            return Some(cmd("open_url", args, &format!("open_url \"{url}\"")));
        }
    }
    let kind = resolve_target(target);
    for (pats, app) in apps_for(kind) {
        if pats.iter().any(|p| pat_matches(&lower, t, *p)) {
            let mut args = Map::new();
            args.insert("text".into(), json!(app));
            return Some(cmd("open_app", args, &format!("open_app \"{app}\"")));
        }
    }
    None
}
