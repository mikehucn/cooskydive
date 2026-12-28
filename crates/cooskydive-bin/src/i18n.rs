//! Bilingual (zh/en) UI strings for the standalone HUD/terminal.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Locale {
    Zh,
    En,
}

pub fn resolve_locale(pref: &str) -> Locale {
    match pref.trim().to_ascii_lowercase().as_str() {
        "zh" => Locale::Zh,
        "en" => Locale::En,
        _ => detect_system_locale(),
    }
}

#[cfg(windows)]
fn detect_system_locale() -> Locale {
    use windows::Win32::Globalization::GetUserDefaultUILanguage;
    let lang = unsafe { GetUserDefaultUILanguage() };
    if lang & 0x03FF == 0x04 {
        Locale::Zh
    } else {
        Locale::En
    }
}

#[cfg(not(windows))]
fn detect_system_locale() -> Locale {
    let lang = std::env::var("LANG").unwrap_or_default();
    if lang.to_ascii_lowercase().starts_with("zh") {
        Locale::Zh
    } else {
        Locale::En
    }
}

#[derive(Debug, Clone)]
pub struct Strings {
    pub title: &'static str,
    pub mic_on: &'static str,
    pub mic_off: &'static str,
    pub voice_reply_on: &'static str,
    pub voice_reply_off: &'static str,
    pub stop: &'static str,
    pub settings: &'static str,
    pub input_placeholder: &'static str,
    pub listening: &'static str,
    pub paused_text: &'static str,
    pub resumed_text: &'static str,
    pub task_done: &'static str,
    pub asr_not_configured: &'static str,
    pub asr_failed: &'static str,
    pub config_opened: &'static str,
    pub ready_hint: &'static str,
    pub terminal_prompt: &'static str,
    pub terminal_help: &'static str,
    pub config_created: &'static str,
    pub config_load_failed: &'static str,
}

pub fn strings(locale: Locale) -> Strings {
    match locale {
        Locale::Zh => Strings {
            title: "CooSkydive 语音控制",
            mic_on: "麦克风开",
            mic_off: "麦克风关",
            voice_reply_on: "语音回复开",
            voice_reply_off: "语音回复关",
            stop: "停止",
            settings: "设置",
            input_placeholder: "输入指令，回车发送…",
            listening: "我在听，您请说，我来做！",
            paused_text: "已暂停录入",
            resumed_text: "已恢复录入",
            task_done: "任务完成",
            asr_not_configured: "未配置语音识别（settings.asr.mode=sherpa_exe 并填写 exe_path / model_dir）",
            asr_failed: "语音识别失败",
            config_opened: "已打开配置文件",
            ready_hint: "就绪：说话或输入指令回车发送",
            terminal_prompt: "cooskydive> ",
            terminal_help: "输入指令回车发送；输入 /pause 暂停、/stop 停止、/quit 退出。",
            config_created: "已生成默认配置文件",
            config_load_failed: "配置文件加载失败，已使用默认设置",
        },
        Locale::En => Strings {
            title: "CooSkydive Voice Control",
            mic_on: "Mic On",
            mic_off: "Mic Off",
            voice_reply_on: "Voice Reply On",
            voice_reply_off: "Voice Reply Off",
            stop: "Stop",
            settings: "Settings",
            input_placeholder: "Type a command, Enter to send…",
            listening: "I'm listening — speak, and I'll act!",
            paused_text: "Recording paused",
            resumed_text: "Recording resumed",
            task_done: "Task completed",
            asr_not_configured: "ASR not configured (set settings.asr.mode=sherpa_exe with exe_path / model_dir)",
            asr_failed: "Speech recognition failed",
            config_opened: "Opened config file",
            ready_hint: "Ready: speak or type a command and press Enter",
            terminal_prompt: "cooskydive> ",
            terminal_help: "Type a command and press Enter; /pause, /stop, /quit.",
            config_created: "Created default config file",
            config_load_failed: "Config load failed; using defaults",
        },
    }
}

/// Voice/event localization helpers shared by HUD and terminal modes.
pub fn is_pause_word(text: &str) -> bool {
    matches!(
        text.trim(),
        "暂停" | "暂停录入" | "暂停录音" | "pause" | "pause recording"
    )
}

fn clean_control(text: &str) -> String {
    text.trim()
        .trim_matches(|c: char| {
            matches!(
                c,
                '。' | '！' | '？' | '.' | '!' | '?' | '，' | ',' | '、' | ' '
            )
        })
        .to_string()
}

fn strip_control_prefix<'a>(text: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    let lower = text.to_ascii_lowercase();
    for prefix in prefixes {
        if text.len() > prefix.len() && (text.starts_with(prefix) || lower.starts_with(prefix)) {
            return Some(text[prefix.len()..].trim());
        }
    }
    None
}

const CONTROL_ON_PREFIXES: &[&str] = &[
    "请切换到",
    "切换到",
    "请切换",
    "切换",
    "请进入",
    "进入",
    "请打开",
    "打开",
    "请开启",
    "开启",
    "转到",
];
const CONTROL_OFF_PREFIXES: &[&str] = &["请关闭", "关闭", "请退出", "退出", "请取消", "取消", "请关掉", "关掉"];

pub fn is_qa_on_word(text: &str) -> bool {
    let cleaned = clean_control(text);
    if matches!(
        cleaned.as_str(),
        "问答模式"
            | "进入问答模式"
            | "打开问答模式"
            | "开启问答模式"
            | "切换问答模式"
            | "切换到问答模式"
            | "enter qa mode"
            | "enter question mode"
            | "question mode"
    ) {
        return true;
    }
    strip_control_prefix(&cleaned, CONTROL_OFF_PREFIXES).is_none()
        && strip_control_prefix(&cleaned, CONTROL_ON_PREFIXES)
            .is_some_and(|core| core == "问答模式" || core.eq_ignore_ascii_case("question mode"))
}

pub fn is_qa_off_word(text: &str) -> bool {
    let cleaned = clean_control(text);
    if matches!(
        cleaned.as_str(),
        "操作模式"
            | "进入操作模式"
            | "切换操作模式"
            | "切换到操作模式"
            | "退出问答模式"
            | "关闭问答模式"
            | "enter operation mode"
            | "operation mode"
            | "exit qa mode"
            | "leave qa mode"
    ) {
        return true;
    }
    if let Some(core) = strip_control_prefix(&cleaned, CONTROL_OFF_PREFIXES) {
        return matches!(core, "问答模式" | "操作模式")
            || core.eq_ignore_ascii_case("question mode")
            || core.eq_ignore_ascii_case("operation mode");
    }
    strip_control_prefix(&cleaned, CONTROL_ON_PREFIXES).is_some_and(|core| {
        core == "操作模式" || core.eq_ignore_ascii_case("operation mode")
    })
}

pub fn is_reply_on_word(text: &str) -> bool {
    let cleaned = clean_control(text);
    if matches!(
        cleaned.as_str(),
        "语音播报" | "语音回复" | "打开语音回复" | "开启语音回复" | "打开语音播报" | "开启语音播报" | "打开播报" | "开启播报"
    ) {
        return true;
    }
    strip_control_prefix(&cleaned, CONTROL_OFF_PREFIXES).is_none()
        && strip_control_prefix(&cleaned, CONTROL_ON_PREFIXES)
            .is_some_and(|core| matches!(core, "语音播报" | "语音回复" | "播报"))
}

pub fn is_reply_off_word(text: &str) -> bool {
    let cleaned = clean_control(text);
    if matches!(
        cleaned.as_str(),
        "语音播报关"
            | "语音回复关"
            | "关闭语音回复"
            | "关掉语音回复"
            | "取消语音回复"
            | "关闭语音播报"
            | "关掉语音播报"
            | "关闭播报"
            | "关掉播报"
    ) {
        return true;
    }
    strip_control_prefix(&cleaned, CONTROL_OFF_PREFIXES)
        .is_some_and(|core| matches!(core, "语音播报" | "语音回复" | "播报"))
}

pub fn is_resume_word(text: &str) -> bool {
    matches!(
        text.trim(),
        "恢复" | "恢复录入" | "继续录入" | "开始录入" | "resume" | "resume recording"
    )
}

pub fn is_filler(text: &str) -> bool {
    let t = text.trim().trim_matches(|c: char| {
        matches!(c, '。' | '，' | '！' | '？' | ',' | '.' | '!' | '?' | ' ')
    });
    if t.is_empty() {
        return true;
    }
    let lower = t.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "嗯" | "啊" | "呃" | "哦" | "唉" | "喂" | "uh" | "um" | "hm" | "hmm" | "ah" | "oh"
            | "okay" | "ok" | "yeah" | "yep" | "yes" | "no"
    )
}

#[cfg(test)]
mod tests;
