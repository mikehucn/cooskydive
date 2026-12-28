//! MOSS-TTS-Nano ONNX CPU synthesis with optional reference-audio cloning.
//!
//! Standalone cooskydive uses this instead of Kokoro. A selected built-in
//! voice or a local reference WAV supplies the prompt audio codes; the text
//! is then generated and decoded on CPU.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde::Deserialize;

const N_VQ: usize = 16;
const ROW_WIDTH: usize = 17;
const AUDIO_PAD: i32 = 1024;
const AUDIO_START: i32 = 6;
const AUDIO_END: i32 = 7;
const AUDIO_USER_SLOT: i32 = 8;
const AUDIO_ASSISTANT_SLOT: i32 = 9;
const MAX_FRAMES: usize = 375;
const CODEBOOK: usize = 1024;

static ENGINE: Mutex<Option<Engine>> = Mutex::new(None);
static ORT_READY: OnceLock<Result<(), String>> = OnceLock::new();

#[derive(Debug, Clone)]
pub struct MossVoice {
    pub sid: i32,
    pub name: String,
    pub group: String,
}

struct Engine {
    tokenizer: sentencepiece::SentencePieceProcessor,
    prefill: ort::session::Session,
    decode: ort::session::Session,
    local: ort::session::Session,
    codec_encode: ort::session::Session,
    codec_decode: ort::session::Session,
    prefix: Vec<i32>,
    after_ref: Vec<i32>,
    assistant: Vec<i32>,
    voices: Vec<BuiltinVoice>,
    /// Last encoded clone reference, keyed by (path, len, modified) so
    /// preview/broadcast utterances do not re-encode on every sentence.
    ref_cache: Option<(PathBuf, u64, std::time::SystemTime, Vec<Vec<i32>>)>,
}

#[derive(Clone, Deserialize)]
struct Manifest {
    prompt_templates: PromptTemplates,
    builtin_voices: Vec<BuiltinVoice>,
}

#[derive(Clone, Deserialize)]
struct PromptTemplates {
    user_prompt_prefix_token_ids: Vec<i32>,
    user_prompt_after_reference_token_ids: Vec<i32>,
    assistant_prompt_prefix_token_ids: Vec<i32>,
}

#[derive(Clone, Deserialize)]
struct BuiltinVoice {
    voice: String,
    #[serde(default)]
    group: String,
    prompt_audio_codes: Vec<Vec<i32>>,
}

pub fn model_root() -> Option<PathBuf> {
    candidates().into_iter().find(|dir| model_complete(dir))
}

fn model_complete(dir: &Path) -> bool {
    let tts = dir.join("MOSS-TTS-Nano-100M-ONNX");
    let codec = dir.join("MOSS-Audio-Tokenizer-Nano-ONNX");
    tts.join("moss_tts_prefill.onnx").is_file()
        && tts.join("moss_tts_decode_step.onnx").is_file()
        && tts.join("moss_tts_local_fixed_sampled_frame.onnx").is_file()
        && tts.join("tokenizer.model").is_file()
        && tts.join("browser_poc_manifest.json").is_file()
        && codec.join("moss_audio_tokenizer_encode.onnx").is_file()
        && codec.join("moss_audio_tokenizer_decode_full.onnx").is_file()
}

fn candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let push = |out: &mut Vec<PathBuf>, path: PathBuf| {
        if !out.iter().any(|p| p == &path) {
            out.push(path);
        }
    };
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            push(&mut out, dir.join("models/moss-tts-nano"));
            push(&mut out, dir.join("meetings/models/moss-tts-nano"));
        }
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        push(
            &mut out,
            PathBuf::from(local).join("CooCoder/data/meetings/models/moss-tts-nano"),
        );
    }
    if let Ok(cwd) = std::env::current_dir() {
        push(&mut out, cwd.join("offline-resources/meeting/engine/models/moss-tts-nano"));
        push(
            &mut out,
            cwd.join("models/moss-tts-nano"),
        );
    }
    out
}

fn ort_lib_name() -> &'static str {
    if cfg!(windows) {
        "onnxruntime.dll"
    } else if cfg!(target_os = "macos") {
        "libonnxruntime.dylib"
    } else {
        "libonnxruntime.so"
    }
}

fn find_ort() -> Option<PathBuf> {
    let name = ort_lib_name();
    let mut dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            dirs.push(dir.to_path_buf());
            dirs.push(dir.join("meetings/bin/sherpa-onnx-v1.13.8/bin"));
        }
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        dirs.push(PathBuf::from(local).join("CooCoder/data/meetings/bin/sherpa-onnx-v1.13.8/bin"));
    }
    dirs.into_iter().map(|d| d.join(name)).find(|p| p.is_file())
}

fn ensure_ort() -> Result<(), String> {
    ORT_READY
        .get_or_init(|| {
            let dll = find_ort().ok_or_else(|| "找不到 ONNX Runtime".to_string())?;
            ort::init_from(&dll)
                .map_err(|e| format!("加载 ONNX Runtime 失败: {e}"))?
                .commit();
            Ok(())
        })
        .clone()
}

fn load_engine() -> Result<std::sync::MutexGuard<'static, Option<Engine>>, String> {
    ensure_ort()?;
    let mut slot = ENGINE.lock().map_err(|_| "MOSS 引擎锁失败".to_string())?;
    if slot.is_none() {
        let root = model_root().ok_or_else(|| "MOSS 模型未安装".to_string())?;
        *slot = Some(Engine::load(&root)?);
    }
    Ok(slot)
}

impl Engine {
    fn load(root: &Path) -> Result<Self, String> {
        let tts = root.join("MOSS-TTS-Nano-100M-ONNX");
        let codec = root.join("MOSS-Audio-Tokenizer-Nano-ONNX");
        let manifest: Manifest = serde_json::from_str(
            &std::fs::read_to_string(tts.join("browser_poc_manifest.json")).map_err(|e| e.to_string())?,
        )
        .map_err(|e| format!("读取 MOSS 清单失败: {e}"))?;
        let tokenizer = sentencepiece::SentencePieceProcessor::open(tts.join("tokenizer.model"))
            .map_err(|e| format!("加载分词器失败: {e}"))?;
        let session = |path: PathBuf| -> Result<ort::session::Session, String> {
            ort::session::Session::builder()
                .map_err(|e| e.to_string())?
                .with_intra_threads(4)
                .map_err(|e| e.to_string())?
                .commit_from_file(path)
                .map_err(|e| e.to_string())
        };
        Ok(Self {
            tokenizer,
            prefill: session(tts.join("moss_tts_prefill.onnx"))?,
            decode: session(tts.join("moss_tts_decode_step.onnx"))?,
            local: session(tts.join("moss_tts_local_fixed_sampled_frame.onnx"))?,
            codec_encode: session(codec.join("moss_audio_tokenizer_encode.onnx"))?,
            codec_decode: session(codec.join("moss_audio_tokenizer_decode_full.onnx"))?,
            prefix: manifest.prompt_templates.user_prompt_prefix_token_ids,
            after_ref: manifest.prompt_templates.user_prompt_after_reference_token_ids,
            assistant: manifest.prompt_templates.assistant_prompt_prefix_token_ids,
            voices: manifest.builtin_voices,
            ref_cache: None,
        })
    }
}

pub fn voices() -> Vec<MossVoice> {
    let Ok(guard) = load_engine() else {
        return Vec::new();
    };
    let Some(engine) = guard.as_ref() else {
        return Vec::new();
    };
    engine
        .voices
        .iter()
        .enumerate()
        .map(|(i, voice)| MossVoice {
            sid: i as i32,
            name: voice.voice.clone(),
            group: if voice.group.to_ascii_lowercase().contains("female") {
                "zh_female".into()
            } else if voice.group.to_ascii_lowercase().contains("male") {
                "zh_male".into()
            } else {
                "en".into()
            },
        })
        .collect()
}

pub fn synthesize(text: &str, sid: i32, clone_ref: Option<&Path>) -> Result<(Vec<f32>, u32), String> {
    let mut guard = load_engine()?;
    let engine = guard.as_mut().ok_or("MOSS 引擎未加载")?;
    let prompt = if let Some(path) = clone_ref {
        encode_reference(engine, path)?
    } else {
        let idx = if sid >= 0 { sid as usize } else { 0 };
        engine
            .voices
            .get(idx)
            .or_else(|| engine.voices.first())
            .ok_or("没有可用音色")?
            .prompt_audio_codes
            .clone()
    };
    let pieces = engine
        .tokenizer
        .encode(text)
        .map_err(|e| format!("分词失败: {e}"))?;
    let text_ids: Vec<i32> = pieces.into_iter().map(|p| p.id as i32).collect();
    let rows = build_rows(engine, &prompt, &text_ids);
    let frames = generate_frames(engine, &rows)?;
    let (samples, rate) = decode_frames(engine, &frames)?;
    Ok((trim_after_utterance(&samples, rate), rate))
}

/// Keep the first spoken phrase. A later burst after a long pause is leftover
/// generation, not part of the reply. Short pauses inside the phrase stay.
fn trim_after_utterance(samples: &[f32], rate: u32) -> Vec<f32> {
    if samples.is_empty() || rate == 0 {
        return samples.to_vec();
    }
    let win = (rate as usize / 50).max(1);
    let mut peak = 0.0f32;
    for sample in samples {
        peak = peak.max(sample.abs());
    }
    let thresh = (peak * 0.06).max(0.012);
    let pause_need = rate as usize * 800 / 1000;
    let pad = rate as usize * 120 / 1000;
    let mut voiced = 0usize;
    let mut silence_at: Option<usize> = None;
    let mut i = 0usize;
    while i < samples.len() {
        let end = (i + win).min(samples.len());
        let mut acc = 0.0f32;
        for sample in &samples[i..end] {
            acc += sample * sample;
        }
        let rms = (acc / (end - i) as f32).sqrt();
        if rms >= thresh {
            voiced += end - i;
            silence_at = None;
        } else if voiced >= rate as usize / 5 {
            let start = *silence_at.get_or_insert(i);
            if i.saturating_sub(start) >= pause_need {
                let cut = (start + pad).min(samples.len());
                return samples[..cut].to_vec();
            }
        }
        i = end;
    }
    samples.to_vec()
}

fn text_row(token: i32) -> Vec<i32> {
    let mut row = vec![AUDIO_PAD; ROW_WIDTH];
    row[0] = token;
    row
}

fn audio_row(codes: &[i32]) -> Vec<i32> {
    let mut row = vec![AUDIO_PAD; ROW_WIDTH];
    row[0] = AUDIO_USER_SLOT;
    for (i, code) in codes.iter().take(N_VQ).enumerate() {
        row[i + 1] = *code;
    }
    row
}

fn build_rows(engine: &Engine, prompt: &[Vec<i32>], text_ids: &[i32]) -> Vec<Vec<i32>> {
    let mut rows = Vec::new();
    for token in engine.prefix.iter().copied().chain(std::iter::once(AUDIO_START)) {
        rows.push(text_row(token));
    }
    for codes in prompt {
        rows.push(audio_row(codes));
    }
    let suffix = std::iter::once(AUDIO_END)
        .chain(engine.after_ref.iter().copied())
        .chain(text_ids.iter().copied())
        .chain(engine.assistant.iter().copied())
        .chain(std::iter::once(AUDIO_START));
    for token in suffix {
        rows.push(text_row(token));
    }
    rows
}

fn generate_frames(engine: &mut Engine, rows: &[Vec<i32>]) -> Result<Vec<Vec<i32>>, String> {
    let seq = rows.len();
    let mut ids = Vec::with_capacity(seq * ROW_WIDTH);
    for row in rows {
        ids.extend_from_slice(row);
    }
    let mask = vec![1i32; seq];
    let id_tensor = ort::value::Tensor::from_array(([1usize, seq, ROW_WIDTH], ids)).map_err(|e| e.to_string())?;
    let mask_tensor = ort::value::Tensor::from_array(([1usize, seq], mask)).map_err(|e| e.to_string())?;
    let outputs = engine
        .prefill
        .run(ort::inputs!["input_ids" => id_tensor, "attention_mask" => mask_tensor])
        .map_err(|e| format!("MOSS prefill 失败: {e}"))?;
    let mut hidden = last_hidden(&outputs)?;
    let mut past = collect_past(&outputs)?;
    drop(outputs);
    let mut past_len = seq as i32;
    let mut seen = vec![vec![false; CODEBOOK]; N_VQ];
    let mut frames = Vec::new();
    let mut rng = 0xC0FFEE_u64;
    for _ in 0..MAX_FRAMES {
        let (cont, frame) = sample_frame(engine, &hidden, &seen, &mut rng)?;
        if !cont {
            break;
        }
        for (ch, token) in frame.iter().enumerate() {
            if *token >= 0 && (*token as usize) < CODEBOOK {
                seen[ch][*token as usize] = true;
            }
        }
        frames.push(frame.clone());
        let mut next = vec![AUDIO_PAD; ROW_WIDTH];
        next[0] = AUDIO_ASSISTANT_SLOT;
        for (i, token) in frame.iter().enumerate() {
            next[i + 1] = *token;
        }
        let step = decode_step(engine, &next, past_len, &past)?;
        hidden = step.0;
        past = step.1;
        past_len += 1;
        // The sampler sometimes keeps going after the sentence and appends
        // unrelated sound. Once speech is followed by a clear pause, stop.
        if frames.len() >= 12 && frames.len() % 4 == 0 {
            let (audio, rate) = decode_frames(engine, &frames)?;
            let kept = trim_after_utterance(&audio, rate);
            if kept.len() + (rate as usize / 3) < audio.len() {
                break;
            }
        }
    }
    if frames.is_empty() {
        return Err("MOSS 没有生成音频帧".into());
    }
    Ok(frames)
}

fn last_hidden(outputs: &ort::session::SessionOutputs) -> Result<Vec<f32>, String> {
    let value = outputs.get("global_hidden").ok_or("缺少 global_hidden")?;
    let (shape, data) = value.try_extract_tensor::<f32>().map_err(|e| e.to_string())?;
    if data.len() < 768 {
        return Err("hidden 太短".into());
    }
    let _ = shape;
    Ok(data[data.len() - 768..].to_vec())
}

fn collect_past(outputs: &ort::session::SessionOutputs) -> Result<Vec<(String, Vec<usize>, Vec<f32>)>, String> {
    let mut past = Vec::new();
    for (name, value) in outputs.iter() {
        if let Some(rest) = name.strip_prefix("present_") {
            let (shape, data) = value.try_extract_tensor::<f32>().map_err(|e| e.to_string())?;
            past.push((
                format!("past_{rest}"),
                shape.iter().map(|d| *d as usize).collect(),
                data.to_vec(),
            ));
        }
    }
    if past.len() != 24 {
        return Err(format!("KV 数量不对: {}", past.len()));
    }
    Ok(past)
}

fn sample_frame(
    engine: &mut Engine,
    hidden: &[f32],
    seen: &[Vec<bool>],
    rng: &mut u64,
) -> Result<(bool, Vec<i32>), String> {
    let mut mask = vec![0i32; N_VQ * CODEBOOK];
    for ch in 0..N_VQ {
        for tok in 0..CODEBOOK {
            if seen[ch][tok] {
                mask[ch * CODEBOOK + tok] = 1;
            }
        }
    }
    let hidden_t = ort::value::Tensor::from_array(([1usize, 768], hidden.to_vec())).map_err(|e| e.to_string())?;
    let mask_t = ort::value::Tensor::from_array(([1usize, N_VQ, CODEBOOK], mask)).map_err(|e| e.to_string())?;
    let assist = ort::value::Tensor::from_array(([1usize], vec![rand_u(rng)])).map_err(|e| e.to_string())?;
    let audio_u: Vec<f32> = (0..N_VQ).map(|_| rand_u(rng)).collect();
    let audio_t = ort::value::Tensor::from_array(([1usize, N_VQ], audio_u)).map_err(|e| e.to_string())?;
    let outputs = engine
        .local
        .run(ort::inputs![
            "global_hidden" => hidden_t,
            "repetition_seen_mask" => mask_t,
            "assistant_random_u" => assist,
            "audio_random_u" => audio_t
        ])
        .map_err(|e| format!("采样音频帧失败: {e}"))?;
    let cont = outputs
        .get("should_continue")
        .ok_or("缺少 should_continue")?
        .try_extract_tensor::<i32>()
        .map_err(|e| e.to_string())?
        .1
        .first()
        .copied()
        .unwrap_or(0)
        != 0;
    let frame = outputs
        .get("frame_token_ids")
        .ok_or("缺少 frame_token_ids")?
        .try_extract_tensor::<i32>()
        .map_err(|e| e.to_string())?
        .1
        .to_vec();
    Ok((cont, frame))
}

fn decode_step(
    engine: &mut Engine,
    row: &[i32],
    past_len: i32,
    past: &[(String, Vec<usize>, Vec<f32>)],
) -> Result<(Vec<f32>, Vec<(String, Vec<usize>, Vec<f32>)>), String> {
    let id_t = ort::value::Tensor::from_array(([1usize, 1, ROW_WIDTH], row.to_vec())).map_err(|e| e.to_string())?;
    let len_t = ort::value::Tensor::from_array(([1usize], vec![past_len])).map_err(|e| e.to_string())?;
    // Named inputs after the first two are the KV cache. ort inputs! needs a
    // fixed list, so build the session input map explicitly.
    let mut feeds: Vec<(String, ort::session::SessionInputValue)> = Vec::new();
    feeds.push(("input_ids".into(), id_t.into()));
    feeds.push(("past_valid_lengths".into(), len_t.into()));
    for (name, shape, data) in past {
        let tensor = ort::value::Tensor::from_array((shape.clone(), data.clone())).map_err(|e| e.to_string())?;
        feeds.push((name.clone(), tensor.into()));
    }
    let outputs = engine.decode.run(feeds).map_err(|e| format!("MOSS decode 失败: {e}"))?;
    let hidden = last_hidden(&outputs)?;
    let next_past = collect_past(&outputs)?;
    Ok((hidden, next_past))
}

fn encode_reference(engine: &mut Engine, path: &Path) -> Result<Vec<Vec<i32>>, String> {
    // Re-encoding the reference on every utterance costs seconds; reuse the
    // cached prompt while the file identity (path+len+modified) is unchanged.
    let cache_key = std::fs::metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok().map(|modified| (meta.len(), modified)));
    if let (Some((len, modified)), Some((cached_path, cached_len, cached_modified, prompt))) =
        (&cache_key, &engine.ref_cache)
    {
        if cached_path == path && cached_len == len && cached_modified == modified {
            return Ok(prompt.clone());
        }
    }
    let (mono, rate) = read_wav_mono(path)?;
    let wav = resample_linear(&mono, rate, 48000);
    let mut stereo = Vec::with_capacity(wav.len() * 2);
    stereo.extend_from_slice(&wav);
    stereo.extend_from_slice(&wav);
    // encode expects [1, 2, T]
    let wave_t = ort::value::Tensor::from_array(([1usize, 2, wav.len()], stereo)).map_err(|e| e.to_string())?;
    let len_t = ort::value::Tensor::from_array(([1usize], vec![wav.len() as i32])).map_err(|e| e.to_string())?;
    let outputs = engine
        .codec_encode
        .run(ort::inputs!["waveform" => wave_t, "input_lengths" => len_t])
        .map_err(|e| format!("参考音频编码失败: {e}"))?;
    let codes = outputs
        .get("audio_codes")
        .ok_or("缺少 audio_codes")?
        .try_extract_tensor::<i32>()
        .map_err(|e| e.to_string())?;
    let lens = outputs
        .get("audio_code_lengths")
        .ok_or("缺少 audio_code_lengths")?
        .try_extract_tensor::<i32>()
        .map_err(|e| e.to_string())?;
    let frames = lens.1.first().copied().unwrap_or(0).max(0) as usize;
    let mut prompt = Vec::with_capacity(frames);
    for t in 0..frames {
        let mut row = Vec::with_capacity(N_VQ);
        for q in 0..N_VQ {
            row.push(codes.1[t * N_VQ + q]);
        }
        prompt.push(row);
    }
    if prompt.is_empty() {
        return Err("参考音频太短".into());
    }
    if let Some((len, modified)) = cache_key {
        engine.ref_cache = Some((path.to_path_buf(), len, modified, prompt.clone()));
    }
    Ok(prompt)
}

fn decode_frames(engine: &mut Engine, frames: &[Vec<i32>]) -> Result<(Vec<f32>, u32), String> {
    let mut codes = Vec::with_capacity(frames.len() * N_VQ);
    for frame in frames {
        for q in 0..N_VQ {
            codes.push(*frame.get(q).unwrap_or(&0));
        }
    }
    let code_t = ort::value::Tensor::from_array(([1usize, frames.len(), N_VQ], codes)).map_err(|e| e.to_string())?;
    let len_t = ort::value::Tensor::from_array(([1usize], vec![frames.len() as i32])).map_err(|e| e.to_string())?;
    let outputs = engine
        .codec_decode
        .run(ort::inputs!["audio_codes" => code_t, "audio_code_lengths" => len_t])
        .map_err(|e| format!("音频解码失败: {e}"))?;
    let audio = outputs
        .get("audio")
        .ok_or("缺少 audio")?
        .try_extract_tensor::<f32>()
        .map_err(|e| e.to_string())?;
    let lens = outputs
        .get("audio_lengths")
        .ok_or("缺少 audio_lengths")?
        .try_extract_tensor::<i32>()
        .map_err(|e| e.to_string())?;
    let samples = lens.1.first().copied().unwrap_or(0).max(0) as usize;
    let channels = if audio.0.len() >= 2 { audio.0[1] as usize } else { 1 };
    let mut mono = Vec::with_capacity(samples);
    for i in 0..samples {
        let mut acc = 0.0f32;
        for ch in 0..channels.max(1) {
            acc += audio.1.get(ch * samples + i).copied().unwrap_or(0.0);
        }
        mono.push(acc / channels.max(1) as f32);
    }
    Ok((mono, 48000))
}

fn rand_u(state: &mut u64) -> f32 {
    *state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
    // Use the high 32 bits. Shifting by 33 only kept 31 bits, so every draw
    // landed in [0, 0.5] and short replies ran until the 375-frame cap.
    let bits = (*state >> 32) as u32;
    ((bits as f32) / (u32::MAX as f32)).clamp(0.0, 0.99999994)
}

fn resample_linear(input: &[f32], from: u32, to: u32) -> Vec<f32> {
    if input.is_empty() || from == 0 || to == 0 || from == to {
        return input.to_vec();
    }
    let ratio = from as f64 / to as f64;
    let out_len = ((input.len() as f64) / ratio).floor() as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let pos = i as f64 * ratio;
        let idx = pos.floor() as usize;
        let frac = (pos - idx as f64) as f32;
        let a = input[idx.min(input.len() - 1)];
        let b = input[(idx + 1).min(input.len() - 1)];
        out.push(a + (b - a) * frac);
    }
    out
}

fn read_wav_mono(path: &Path) -> Result<(Vec<f32>, u32), String> {
    let wav = std::fs::read(path).map_err(|e| e.to_string())?;
    if wav.len() < 44 || &wav[0..4] != b"RIFF" {
        return Err("参考音频不是 WAV".into());
    }
    let mut rate = 0u32;
    let mut channels = 1u16;
    let mut data: Option<&[u8]> = None;
    let mut pos = 12usize;
    while pos + 8 <= wav.len() {
        let size = u32::from_le_bytes(wav[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let start = pos + 8;
        let end = (start + size).min(wav.len());
        if &wav[pos..pos + 4] == b"fmt " && end - start >= 16 {
            channels = u16::from_le_bytes([wav[start + 2], wav[start + 3]]).max(1);
            rate = u32::from_le_bytes([wav[start + 4], wav[start + 5], wav[start + 6], wav[start + 7]]);
        } else if &wav[pos..pos + 4] == b"data" {
            data = Some(&wav[start..end]);
        }
        pos += 8 + size + (size % 2);
    }
    let data = data.ok_or("WAV 缺少 data")?;
    let frame = 2 * channels as usize;
    let samples = data
        .chunks_exact(frame)
        .map(|chunk| {
            let mut acc = 0.0f32;
            for ch in 0..channels as usize {
                acc += i16::from_le_bytes([chunk[ch * 2], chunk[ch * 2 + 1]]) as f32 / 32768.0;
            }
            acc / channels as f32
        })
        .collect();
    Ok((samples, rate.max(1)))
}

pub fn write_wav(path: &Path, samples: &[f32], rate: u32) -> Result<(), String> {
    let mut bytes = Vec::with_capacity(44 + samples.len() * 2);
    let data_len = (samples.len() * 2) as u32;
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&rate.to_le_bytes());
    bytes.extend_from_slice(&(rate * 2).to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    for sample in samples {
        let v = (sample.clamp(-1.0, 1.0) * 32767.0) as i16;
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    std::fs::write(path, bytes).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests;
