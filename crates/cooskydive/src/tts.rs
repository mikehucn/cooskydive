//! MOSS-TTS-Nano voice reply. Synthesis runs on CPU through ONNX Runtime.
//! Hosts only pass the reply text and stop requests.
//! A built-in voice or a local reference WAV supplies the speaking voice.

use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::Mutex;

static SPEAKING: AtomicBool = AtomicBool::new(false);
static CANCEL: AtomicBool = AtomicBool::new(false);
static CHILD: Mutex<Option<std::process::Child>> = Mutex::new(None);
/// `-1` = pick by text script; `0..=102` = fixed Kokoro speaker.
static FIXED_SID: AtomicI32 = AtomicI32::new(SID_AUTO);

/// Speaker ids in the sherpa kokoro-int8-multi-lang-v1_1 package
/// (103 speakers, 24 kHz): 0 = af_maple (EN female), 3 = zf_001 (ZH female).
pub const SID_AUTO: i32 = -1;
const SID_EN: i32 = 0;
const SID_ZH: i32 = 3;
const SID_MAX: i32 = 102;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TtsSpeaker {
    pub sid: i32,
    pub name: &'static str,
    pub group: &'static str,
}

/// Official sid → name map for kokoro-int8-multi-lang-v1_1.
pub const SPEAKERS: &[TtsSpeaker] = &[
    TtsSpeaker { sid: 0, name: "af_maple", group: "en" },
    TtsSpeaker { sid: 1, name: "af_sol", group: "en" },
    TtsSpeaker { sid: 2, name: "bf_vale", group: "en" },
    TtsSpeaker { sid: 3, name: "zf_001", group: "zh_female" },
    TtsSpeaker { sid: 4, name: "zf_002", group: "zh_female" },
    TtsSpeaker { sid: 5, name: "zf_003", group: "zh_female" },
    TtsSpeaker { sid: 6, name: "zf_004", group: "zh_female" },
    TtsSpeaker { sid: 7, name: "zf_005", group: "zh_female" },
    TtsSpeaker { sid: 8, name: "zf_006", group: "zh_female" },
    TtsSpeaker { sid: 9, name: "zf_007", group: "zh_female" },
    TtsSpeaker { sid: 10, name: "zf_008", group: "zh_female" },
    TtsSpeaker { sid: 11, name: "zf_017", group: "zh_female" },
    TtsSpeaker { sid: 12, name: "zf_018", group: "zh_female" },
    TtsSpeaker { sid: 13, name: "zf_019", group: "zh_female" },
    TtsSpeaker { sid: 14, name: "zf_021", group: "zh_female" },
    TtsSpeaker { sid: 15, name: "zf_022", group: "zh_female" },
    TtsSpeaker { sid: 16, name: "zf_023", group: "zh_female" },
    TtsSpeaker { sid: 17, name: "zf_024", group: "zh_female" },
    TtsSpeaker { sid: 18, name: "zf_026", group: "zh_female" },
    TtsSpeaker { sid: 19, name: "zf_027", group: "zh_female" },
    TtsSpeaker { sid: 20, name: "zf_028", group: "zh_female" },
    TtsSpeaker { sid: 21, name: "zf_032", group: "zh_female" },
    TtsSpeaker { sid: 22, name: "zf_036", group: "zh_female" },
    TtsSpeaker { sid: 23, name: "zf_038", group: "zh_female" },
    TtsSpeaker { sid: 24, name: "zf_039", group: "zh_female" },
    TtsSpeaker { sid: 25, name: "zf_040", group: "zh_female" },
    TtsSpeaker { sid: 26, name: "zf_042", group: "zh_female" },
    TtsSpeaker { sid: 27, name: "zf_043", group: "zh_female" },
    TtsSpeaker { sid: 28, name: "zf_044", group: "zh_female" },
    TtsSpeaker { sid: 29, name: "zf_046", group: "zh_female" },
    TtsSpeaker { sid: 30, name: "zf_047", group: "zh_female" },
    TtsSpeaker { sid: 31, name: "zf_048", group: "zh_female" },
    TtsSpeaker { sid: 32, name: "zf_049", group: "zh_female" },
    TtsSpeaker { sid: 33, name: "zf_051", group: "zh_female" },
    TtsSpeaker { sid: 34, name: "zf_059", group: "zh_female" },
    TtsSpeaker { sid: 35, name: "zf_060", group: "zh_female" },
    TtsSpeaker { sid: 36, name: "zf_067", group: "zh_female" },
    TtsSpeaker { sid: 37, name: "zf_070", group: "zh_female" },
    TtsSpeaker { sid: 38, name: "zf_071", group: "zh_female" },
    TtsSpeaker { sid: 39, name: "zf_072", group: "zh_female" },
    TtsSpeaker { sid: 40, name: "zf_073", group: "zh_female" },
    TtsSpeaker { sid: 41, name: "zf_074", group: "zh_female" },
    TtsSpeaker { sid: 42, name: "zf_075", group: "zh_female" },
    TtsSpeaker { sid: 43, name: "zf_076", group: "zh_female" },
    TtsSpeaker { sid: 44, name: "zf_077", group: "zh_female" },
    TtsSpeaker { sid: 45, name: "zf_078", group: "zh_female" },
    TtsSpeaker { sid: 46, name: "zf_079", group: "zh_female" },
    TtsSpeaker { sid: 47, name: "zf_083", group: "zh_female" },
    TtsSpeaker { sid: 48, name: "zf_084", group: "zh_female" },
    TtsSpeaker { sid: 49, name: "zf_085", group: "zh_female" },
    TtsSpeaker { sid: 50, name: "zf_086", group: "zh_female" },
    TtsSpeaker { sid: 51, name: "zf_087", group: "zh_female" },
    TtsSpeaker { sid: 52, name: "zf_088", group: "zh_female" },
    TtsSpeaker { sid: 53, name: "zf_090", group: "zh_female" },
    TtsSpeaker { sid: 54, name: "zf_092", group: "zh_female" },
    TtsSpeaker { sid: 55, name: "zf_093", group: "zh_female" },
    TtsSpeaker { sid: 56, name: "zf_094", group: "zh_female" },
    TtsSpeaker { sid: 57, name: "zf_099", group: "zh_female" },
    TtsSpeaker { sid: 58, name: "zm_009", group: "zh_male" },
    TtsSpeaker { sid: 59, name: "zm_010", group: "zh_male" },
    TtsSpeaker { sid: 60, name: "zm_011", group: "zh_male" },
    TtsSpeaker { sid: 61, name: "zm_012", group: "zh_male" },
    TtsSpeaker { sid: 62, name: "zm_013", group: "zh_male" },
    TtsSpeaker { sid: 63, name: "zm_014", group: "zh_male" },
    TtsSpeaker { sid: 64, name: "zm_015", group: "zh_male" },
    TtsSpeaker { sid: 65, name: "zm_016", group: "zh_male" },
    TtsSpeaker { sid: 66, name: "zm_020", group: "zh_male" },
    TtsSpeaker { sid: 67, name: "zm_025", group: "zh_male" },
    TtsSpeaker { sid: 68, name: "zm_029", group: "zh_male" },
    TtsSpeaker { sid: 69, name: "zm_030", group: "zh_male" },
    TtsSpeaker { sid: 70, name: "zm_031", group: "zh_male" },
    TtsSpeaker { sid: 71, name: "zm_033", group: "zh_male" },
    TtsSpeaker { sid: 72, name: "zm_034", group: "zh_male" },
    TtsSpeaker { sid: 73, name: "zm_035", group: "zh_male" },
    TtsSpeaker { sid: 74, name: "zm_037", group: "zh_male" },
    TtsSpeaker { sid: 75, name: "zm_041", group: "zh_male" },
    TtsSpeaker { sid: 76, name: "zm_045", group: "zh_male" },
    TtsSpeaker { sid: 77, name: "zm_050", group: "zh_male" },
    TtsSpeaker { sid: 78, name: "zm_052", group: "zh_male" },
    TtsSpeaker { sid: 79, name: "zm_053", group: "zh_male" },
    TtsSpeaker { sid: 80, name: "zm_054", group: "zh_male" },
    TtsSpeaker { sid: 81, name: "zm_055", group: "zh_male" },
    TtsSpeaker { sid: 82, name: "zm_056", group: "zh_male" },
    TtsSpeaker { sid: 83, name: "zm_057", group: "zh_male" },
    TtsSpeaker { sid: 84, name: "zm_058", group: "zh_male" },
    TtsSpeaker { sid: 85, name: "zm_061", group: "zh_male" },
    TtsSpeaker { sid: 86, name: "zm_062", group: "zh_male" },
    TtsSpeaker { sid: 87, name: "zm_063", group: "zh_male" },
    TtsSpeaker { sid: 88, name: "zm_064", group: "zh_male" },
    TtsSpeaker { sid: 89, name: "zm_065", group: "zh_male" },
    TtsSpeaker { sid: 90, name: "zm_066", group: "zh_male" },
    TtsSpeaker { sid: 91, name: "zm_068", group: "zh_male" },
    TtsSpeaker { sid: 92, name: "zm_069", group: "zh_male" },
    TtsSpeaker { sid: 93, name: "zm_080", group: "zh_male" },
    TtsSpeaker { sid: 94, name: "zm_081", group: "zh_male" },
    TtsSpeaker { sid: 95, name: "zm_082", group: "zh_male" },
    TtsSpeaker { sid: 96, name: "zm_089", group: "zh_male" },
    TtsSpeaker { sid: 97, name: "zm_091", group: "zh_male" },
    TtsSpeaker { sid: 98, name: "zm_095", group: "zh_male" },
    TtsSpeaker { sid: 99, name: "zm_096", group: "zh_male" },
    TtsSpeaker { sid: 100, name: "zm_097", group: "zh_male" },
    TtsSpeaker { sid: 101, name: "zm_098", group: "zh_male" },
    TtsSpeaker { sid: 102, name: "zm_100", group: "zh_male" },
];

pub fn speakers() -> Vec<TtsSpeaker> {
    crate::moss::voices()
        .into_iter()
        .map(|voice| TtsSpeaker {
            sid: voice.sid,
            name: Box::leak(voice.name.into_boxed_str()),
            group: Box::leak(voice.group.into_boxed_str()),
        })
        .collect()
}

pub fn normalize_sid(sid: i32) -> i32 {
    if sid == SID_AUTO || (0..=SID_MAX).contains(&sid) || crate::voice_clone::is_clone_sid(sid) {
        sid
    } else {
        SID_AUTO
    }
}

pub fn set_fixed_sid(sid: i32) {
    FIXED_SID.store(normalize_sid(sid), Ordering::SeqCst);
}

pub fn fixed_sid() -> i32 {
    normalize_sid(FIXED_SID.load(Ordering::SeqCst))
}

fn resolve_sid_with(text: &str, fixed: i32) -> i32 {
    let fixed = normalize_sid(fixed);
    if fixed == SID_AUTO || crate::voice_clone::is_clone_sid(fixed) {
        pick_sid(text)
    } else {
        fixed
    }
}

fn resolve_sid(text: &str) -> i32 {
    resolve_sid_with(text, fixed_sid())
}

pub fn preview_text(sid: i32) -> &'static str {
    match SPEAKERS.iter().find(|speaker| speaker.sid == sid) {
        Some(speaker) if speaker.group == "en" => "Hello, I am listening.",
        _ => "我在听，您请说，我来做。",
    }
}

/// Chinese-dominant text gets a Chinese voice; everything else English.
fn pick_sid(text: &str) -> i32 {
    let mut han = 0usize;
    let mut latin = 0usize;
    for ch in text.chars() {
        if ('\u{4e00}'..='\u{9fff}').contains(&ch) {
            han += 1;
        } else if ch.is_ascii_alphabetic() {
            latin += 1;
        }
    }
    if han > 0 && han >= latin {
        SID_ZH
    } else {
        SID_EN
    }
}

fn tts_name() -> &'static str {
    if cfg!(windows) {
        "sherpa-onnx-offline-tts.exe"
    } else {
        "sherpa-onnx-offline-tts"
    }
}

fn model_complete(dir: &Path) -> bool {
    dir.join("model.int8.onnx").is_file()
        && dir.join("voices.bin").is_file()
        && dir.join("tokens.txt").is_file()
        && dir.join("espeak-ng-data").is_dir()
        && dir.join("lexicon-us-en.txt").is_file()
        && dir.join("lexicon-zh.txt").is_file()
        && dir.join("date-zh.fst").is_file()
        && dir.join("number-zh.fst").is_file()
        && dir.join("phone-zh.fst").is_file()
}

fn first_model(paths: &[PathBuf]) -> Option<PathBuf> {
    paths.iter().find(|p| model_complete(p)).cloned()
}

fn first_file(paths: &[PathBuf]) -> Option<PathBuf> {
    paths.iter().find(|p| p.is_file()).cloned()
}

fn push_unique(out: &mut Vec<PathBuf>, path: PathBuf) {
    if !out.iter().any(|existing| existing == &path) {
        out.push(path);
    }
}

fn walk_parents(start: &Path, out: &mut Vec<PathBuf>) {
    let mut cur = Some(start);
    for _ in 0..6 {
        let Some(dir) = cur else { break };
        push_unique(out, dir.to_path_buf());
        cur = dir.parent();
    }
}

fn search_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            walk_parents(dir, &mut roots);
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        walk_parents(&cwd, &mut roots);
    }
    roots
}

fn local_data_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        roots.push(PathBuf::from(local).join("CooCoder/data/meetings"));
    }
    if let Ok(home) = std::env::var("HOME") {
        roots.push(PathBuf::from(home).join("Library/Application Support/CooCoder/data/meetings"));
    }
    roots
}

fn model_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    for root in local_data_roots() {
        push_unique(&mut out, root.join("models/kokoro-82m"));
        push_unique(&mut out, root.join("engine/models/kokoro-82m"));
    }
    for root in search_roots() {
        push_unique(&mut out, root.join("meetings/models/kokoro-82m"));
        push_unique(&mut out, root.join("models/kokoro-82m"));
        push_unique(
            &mut out,
            root.join("offline-resources/meeting/engine/models/kokoro-82m"),
        );
        push_unique(
            &mut out,
            root.join("target/release/meetings/models/kokoro-82m"),
        );
        push_unique(&mut out, root.join("target/debug/meetings/models/kokoro-82m"));
    }
    out
}

fn tts_candidates() -> Vec<PathBuf> {
    let name = tts_name();
    let mut out = Vec::new();
    for root in local_data_roots() {
        push_unique(
            &mut out,
            root.join("bin/sherpa-onnx-v1.13.8/bin").join(name),
        );
        push_unique(
            &mut out,
            root.join("engine/bin/sherpa-onnx-v1.13.8/bin").join(name),
        );
    }
    for root in search_roots() {
        push_unique(
            &mut out,
            root.join("meetings/bin/sherpa-onnx-v1.13.8/bin").join(name),
        );
        push_unique(
            &mut out,
            root.join("offline-resources/meeting/engine/bin/sherpa-onnx-v1.13.8/bin")
                .join(name),
        );
        push_unique(
            &mut out,
            root.join("target/release/meetings/bin/sherpa-onnx-v1.13.8/bin")
                .join(name),
        );
        push_unique(
            &mut out,
            root.join("target/debug/meetings/bin/sherpa-onnx-v1.13.8/bin")
                .join(name),
        );
    }
    out
}

fn runtime_meetings_root() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("meetings")))
}

fn copy_file(src: &Path, dst: &Path) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::copy(src, dst).map_err(|e| e.to_string())?;
    Ok(())
}

fn copy_dir(src: &Path, dst: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| e.to_string())?;
    for entry in std::fs::read_dir(src).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_dir(&from, &to)?;
        } else if entry.file_name() != "kokoro.tar.part" {
            copy_file(&from, &to)?;
        }
    }
    Ok(())
}

/// Copy Kokoro model and TTS sidecar from an existing local install into the
/// directory beside this executable. Does not download.
pub fn ensure_local_copy() -> Result<(), String> {
    let Some(runtime) = runtime_meetings_root() else {
        return Ok(());
    };
    let model_dst = runtime.join("models/kokoro-82m");
    if !model_complete(&model_dst) {
        if let Some(src) = first_model(&model_candidates()) {
            if src != model_dst {
                copy_dir(&src, &model_dst)?;
            }
        }
    }
    let exe_dst = runtime
        .join("bin/sherpa-onnx-v1.13.8/bin")
        .join(tts_name());
    if !exe_dst.is_file() {
        if let Some(src) = first_file(&tts_candidates()) {
            if src != exe_dst {
                copy_file(&src, &exe_dst)?;
                if let (Some(src_dir), Some(dst_dir)) = (src.parent(), exe_dst.parent()) {
                    if let Ok(entries) = std::fs::read_dir(src_dir) {
                        for entry in entries.flatten() {
                            let path = entry.path();
                            let name = entry.file_name();
                            let lower = name.to_string_lossy().to_ascii_lowercase();
                            if path.is_file()
                                && (lower.ends_with(".dll") || lower.ends_with(".dylib") || lower.ends_with(".so"))
                            {
                                let _ = copy_file(&path, &dst_dir.join(name));
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

pub fn preload() {
    let _ = ensure_local_copy();
    // Warm the ONNX sessions too: the first synthesize loads five sessions
    // and would otherwise stall the first reply sentence for seconds.
    let _ = crate::moss::voices();
}

pub fn ready() -> bool {
    crate::moss::model_root().is_some()
}

static CLONE_REF: Mutex<Option<PathBuf>> = Mutex::new(None);

pub fn set_clone_ref(path: Option<PathBuf>) {
    if let Ok(mut slot) = CLONE_REF.lock() {
        *slot = path;
    }
}

fn clone_ref() -> Option<PathBuf> {
    CLONE_REF.lock().ok().and_then(|slot| slot.clone()).filter(|p| p.is_file())
}

pub fn speaking() -> bool {
    SPEAKING.load(Ordering::SeqCst)
}

pub fn stop() {
    CANCEL.store(true, Ordering::SeqCst);
    if let Ok(mut slot) = CHILD.lock() {
        if let Some(child) = slot.as_mut() {
            let _ = child.kill();
        }
        *slot = None;
    }
    SPEAKING.store(false, Ordering::SeqCst);
}

pub fn speak(text: &str) -> Result<(), String> {
    speak_with_sid(text, resolve_sid(text))
}

pub fn speak_with_sid(text: &str, sid: i32) -> Result<(), String> {
    if crate::moss::model_root().is_none() {
        return Err("MOSS 模型未安装".into());
    }
    let sid = normalize_sid(sid);
    stop();
    CANCEL.store(false, Ordering::SeqCst);
    SPEAKING.store(true, Ordering::SeqCst);
    let wav = std::env::temp_dir().join(format!("cooskydive-tts-{}.wav", std::process::id()));
    let clone = clone_ref();
    let synth = crate::moss::synthesize(text, sid, clone.as_deref());
    let (samples, rate) = match synth {
        Ok(v) => v,
        Err(e) => {
            SPEAKING.store(false, Ordering::SeqCst);
            return Err(e);
        }
    };
    if CANCEL.load(Ordering::SeqCst) {
        SPEAKING.store(false, Ordering::SeqCst);
        return Err("cancelled".into());
    }
    crate::moss::write_wav(&wav, &samples, rate)?;
    play_wav(&wav)?;
    let _ = std::fs::remove_file(&wav);
    SPEAKING.store(false, Ordering::SeqCst);
    Ok(())
}


/// Split reply text into speakable sentences, keeping terminators.
/// Fragments shorter than 2 chars (after trim) merge into the previous
/// sentence so numbers/punctuation shards don't become micro-utterances.
/// Mirrors the desktop host's splitter so standalone and desktop chunk
/// replies identically.
pub fn split_sentences(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        cur.push(ch);
        // '.' 只在句末（后跟空白/结尾）切分，避免误切小数点（3.5 之类）。
        let dot_end = ch == '.'
            && match chars.peek() {
                None => true,
                Some(c) => c.is_whitespace(),
            };
        if matches!(ch, '。' | '！' | '？' | '!' | '?' | '；' | ';' | '…' | '\n') || dot_end {
            push_sentence_fragment(&mut out, std::mem::take(&mut cur));
        }
    }
    push_sentence_fragment(&mut out, cur);
    out
}

fn push_sentence_fragment(out: &mut Vec<String>, frag: String) {
    let frag = frag.trim().to_string();
    if frag.is_empty() {
        return;
    }
    // 核心字数 < 2（不含句末标点）的碎片粘回上一句，避免微型合成块。
    let core_len = frag
        .trim_end_matches(|c| matches!(c, '。' | '！' | '？' | '!' | '?' | '；' | ';' | '…' | '.'))
        .chars()
        .count();
    if core_len < 2 {
        if let Some(last) = out.last_mut() {
            last.push_str(&frag);
            return;
        }
    }
    out.push(frag);
}

/// Synthesize one sentence to WAV bytes without playing it. Hosts that
/// stream sentences to a frontend playback queue (gapless, with the
/// rendered audio as the capture AEC far-end reference) use this instead
/// of [`speak`]; cancellation between sentences is the caller's job via
/// its own generation counter.
pub fn synthesize_wav_bytes(text: &str) -> Result<Vec<u8>, String> {
    if crate::moss::model_root().is_none() {
        return Err("MOSS 模型未安装".into());
    }
    let sid = resolve_sid(text);
    let clone = clone_ref();
    let (samples, rate) = crate::moss::synthesize(text, sid, clone.as_deref())?;
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let wav = std::env::temp_dir().join(format!(
        "cooskydive-tts-{}-{}.wav",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::SeqCst)
    ));
    crate::moss::write_wav(&wav, &samples, rate)?;
    let bytes = std::fs::read(&wav).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(&wav);
    Ok(bytes)
}

fn play_wav(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        use windows::Win32::Media::Audio::{PlaySoundW, SND_FILENAME, SND_SYNC};
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let ok = unsafe { PlaySoundW(PCWSTR(wide.as_ptr()), None, SND_FILENAME | SND_SYNC) };
        if ok.as_bool() {
            Ok(())
        } else {
            Err("play kokoro wav failed".to_string())
        }
    }
    #[cfg(target_os = "macos")]
    {
        let status = Command::new("afplay")
            .arg(path)
            .status()
            .map_err(|e| format!("afplay failed: {e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err("afplay failed".to_string())
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = path;
        Err("tts playback unsupported".to_string())
    }
}

#[cfg(test)]
mod tests;
