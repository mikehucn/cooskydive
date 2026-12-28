//! Wake-word and clear-queue phrase matching for voice control.
//!
//! Matching is structural: punctuation and case are ignored, and a wake
//! word matches only as the whole utterance or as a prefix. Locale picks
//! the default phrase when the saved wake word is empty.

/// Default Chinese wake phrase.
pub const DEFAULT_WAKE_ZH: &str = "小天小天";
/// Default English wake phrase.
pub const DEFAULT_WAKE_EN: &str = "Hi Sky";

/// Normalize spoken text for phrase comparison.
pub fn normalize_phrase(text: &str) -> String {
    text.chars()
        .filter(|c| {
            !c.is_whitespace()
                && !matches!(
                    c,
                    '，' | '。' | '！' | '？' | ',' | '.' | '!' | '?' | '…' | '~' | '～' | '、' | '；' | ';' | ':'
                )
        })
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// Locale default when the user has not saved a custom wake word.
/// `locale` is `zh`, `en`, or `auto`. `auto` follows `english_ui`.
pub fn default_wake_word(locale: &str, english_ui: bool) -> &'static str {
    let english = match locale.trim().to_ascii_lowercase().as_str() {
        "en" => true,
        "zh" => false,
        _ => english_ui,
    };
    if english {
        DEFAULT_WAKE_EN
    } else {
        DEFAULT_WAKE_ZH
    }
}

/// Saved wake word, or the locale default when the saved value is blank.
pub fn effective_wake_word(saved: &str, locale: &str, english_ui: bool) -> String {
    let trimmed = saved.trim();
    if trimmed.is_empty() {
        default_wake_word(locale, english_ui).to_string()
    } else {
        trimmed.to_string()
    }
}

/// True when `text` is the wake word, or starts with it and then a command.
pub fn wake_matches(text: &str, wake_word: &str) -> bool {
    let spoken = normalize_phrase(text);
    let wake = normalize_phrase(wake_word);
    if spoken.is_empty() || wake.is_empty() {
        return false;
    }
    spoken == wake || spoken.starts_with(&wake)
}

/// Command text after a leading wake word. Empty when the utterance is only the wake word.
pub fn strip_wake_prefix(text: &str, wake_word: &str) -> String {
    if !wake_matches(text, wake_word) {
        return text.trim().to_string();
    }
    let wake = normalize_phrase(wake_word);
    let mut seen = 0usize;
    let mut started = false;
    let mut out = String::new();
    for ch in text.chars() {
        if !started {
            if ch.is_whitespace()
                || matches!(
                    ch,
                    '，' | '。' | '！' | '？' | ',' | '.' | '!' | '?' | '…' | '~' | '～' | '、' | '；' | ';' | ':'
                )
            {
                continue;
            }
            started = true;
        }
        if seen < wake.chars().count() {
            let norm: String = ch.to_lowercase().collect();
            if norm.chars().all(|c| {
                c.is_whitespace()
                    || matches!(
                        c,
                        '，' | '。' | '！' | '？' | ',' | '.' | '!' | '?' | '…' | '~' | '～' | '、' | '；' | ';' | ':'
                    )
            }) {
                continue;
            }
            seen += norm.chars().count();
            continue;
        }
        out.push(ch);
    }
    out.trim()
        .trim_matches(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '，' | '。' | '！' | '？' | ',' | '.' | '!' | '?' | '…' | '~' | '～' | '、' | '；' | ';' | ':'
                )
        })
        .to_string()
}

/// Exact clear-queue phrases. Bare "清空" stays a screen command, not a queue command.
pub fn is_clear_queue_phrase(text: &str) -> bool {
    matches!(
        normalize_phrase(text).as_str(),
        "清空队列" | "清除队列" | "清空指令队列" | "clearqueue" | "emptyqueue" | "clearthequeue"
    )
}

#[cfg(test)]
mod tests;
