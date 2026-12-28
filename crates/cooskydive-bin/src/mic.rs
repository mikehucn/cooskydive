//! Standalone microphone segment capture (cpal) + sherpa-onnx-offline
//! SenseVoice transcription via settings.asr. Energy-based endpointing:
//! speech when RMS exceeds threshold, segment closes after
//! `vad.endpoint_silence_ms` of trailing quiet. Best-effort v1 (no
//! streaming partials in standalone mode; segment-final only).

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD as B64, Engine};
use cooskydive::settings::{AsrSettings, VadSettings};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

use crate::BinCmd;

pub struct MicHandle {
    running: Arc<AtomicBool>,
}

impl MicHandle {
    fn stop(&self) {
        self.running.store(false, Ordering::SeqCst);
    }
}

impl Drop for MicHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn start_mic(
    asr: AsrSettings,
    vad: VadSettings,
    tx: tokio::sync::mpsc::UnboundedSender<BinCmd>,
    speaking: Arc<AtomicBool>,
) -> Result<MicHandle, String> {
    if !matches!(asr.mode.as_str(), "sherpa_exe" | "whisper_exe")
        || asr.exe_path.trim().is_empty()
        || asr.model_dir.trim().is_empty()
    {
        return Err("asr not configured".to_string());
    }
    let running = Arc::new(AtomicBool::new(true));
    let buffer: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
    let device = cpal::default_host()
        .default_input_device()
        .ok_or("no input device".to_string())?;
    let config = device
        .default_input_config()
        .map_err(|e| format!("input config failed: {e}"))?;
    let sample_rate = config.sample_rate().0;
    let channels = config.channels() as usize;
    let running2 = running.clone();
    let speaking2 = speaking.clone();
    std::thread::spawn(move || {
        // cpal::Stream is !Send: build and own it inside this thread.
        let buffer2 = buffer.clone();
        let stream = match device.build_input_stream(
            &config.into(),
            move |data: &[f32], _| {
                let mut buf = buffer2.lock().unwrap();
                for frame in data.chunks(channels.max(1)) {
                    let v: f32 = frame.iter().sum::<f32>() / frame.len().max(1) as f32;
                    buf.push(v);
                }
            },
            move |_| {},
            None,
        ) {
            Ok(s) => s,
            Err(_) => return,
        };
        if stream.play().is_err() {
            return;
        }
        let _stream = stream; // keep alive in this thread
        let mut segment: Vec<i16> = Vec::new();
        let mut silence_ms: u64 = 0;
        let mut heard = false;
        let mut last_partial_at = Instant::now();
        let mut last_partial_text = String::new();
        let mut barge_voiced_ms: u64 = 0;
        let mut barge_sent = false;
        let mut speaking_since: Option<Instant> = None;
        let mut noise_floor_rms: f32 = 0.0;
        while running2.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(80));
            let chunk: Vec<f32> = {
                let mut buf = buffer.lock().unwrap();
                if buf.is_empty() {
                    Vec::new()
                } else {
                    std::mem::take(&mut *buf)
                }
            };
            if chunk.is_empty() {
                continue;
            }
            let rms = (chunk.iter().map(|v| v * v).sum::<f32>() / chunk.len() as f32).sqrt();
            let window_ms = (chunk.len() as u64 * 1000) / sample_rate.max(1) as u64;
            // While speaking: never transcribe playback (echo), but watch
            // energy — sustained user voice (~240ms) barges in and stops
            // playback via the main loop. Pause keeps the mic open so the
            // wake word can resume either way.
            if speaking2.load(Ordering::SeqCst) {
                // Grace + higher threshold: playback echo must not stop
                // the reply itself (wake ack cut off at its first syllables).
                let since = speaking_since.get_or_insert_with(Instant::now);
                if rms > 0.05 && since.elapsed() >= Duration::from_millis(500) {
                    barge_voiced_ms += window_ms;
                    if barge_voiced_ms >= 300 && !barge_sent {
                        barge_sent = true;
                        let _ = tx.send(BinCmd::BargeIn);
                    }
                } else {
                    barge_voiced_ms = 0;
                }
                segment.clear();
                heard = false;
                silence_ms = 0;
                last_partial_text.clear();
                continue;
            }
            speaking_since = None;
            barge_voiced_ms = 0;
            barge_sent = false;
            // Main-voice gate: must clear both the absolute floor and
            // 2x the adaptive noise floor (TV/ambient rejection, ~0 cost).
            let gate_rms = (noise_floor_rms * 2.0).max(0.02);
            if rms > gate_rms {
                heard = true;
                silence_ms = 0;
            } else if heard {
                silence_ms += window_ms;
            } else {
                noise_floor_rms = if noise_floor_rms == 0.0 {
                    rms
                } else {
                    noise_floor_rms * 0.98 + rms * 0.02
                };
            }
            segment.extend(resample_to_16k(&chunk, sample_rate));
            if heard && silence_ms >= vad.endpoint_silence_ms && segment.len() >= 6400 {
                let pcm = std::mem::take(&mut segment);
                heard = false;
                silence_ms = 0;
                last_partial_text.clear();
                match transcribe(&asr, &pcm, 16_000) {
                    Ok(text) if !text.trim().is_empty() => {
                        let _ = tx.send(BinCmd::SegmentText(text));
                    }
                    Ok(_) => {}
                    Err(e) => {
                        let _ = tx.send(BinCmd::Status(format!("asr failed: {e}")));
                    }
                }
            } else if vad.streaming_partial && heard && segment.len() >= 4800 {
                // Mid-speech partials (opt-in): re-decode the accumulated
                // segment on this thread (single-flight by construction),
                // at most every 250ms, deduped by text. cpal keeps
                // buffering meanwhile, so no samples are lost.
                let now = Instant::now();
                if now.duration_since(last_partial_at) >= Duration::from_millis(250) {
                    last_partial_at = now;
                    if let Ok(text) = transcribe(&asr, &segment, 16_000) {
                        let t = text.trim();
                        if !t.is_empty() && t != last_partial_text {
                            last_partial_text = t.to_string();
                            let _ = tx.send(BinCmd::PartialText(t.to_string()));
                        }
                    }
                }
            } else if segment.len() > 16_000 * 30 {
                segment.clear();
                heard = false;
                silence_ms = 0;
                last_partial_text.clear();
            }
        }
    });
    Ok(MicHandle { running })
}

fn resample_to_16k(samples: &[f32], from_rate: u32) -> Vec<i16> {
    if from_rate == 16_000 {
        return samples
            .iter()
            .map(|v| (v.clamp(-1.0, 1.0) * 32767.0) as i16)
            .collect();
    }
    let ratio = from_rate as f64 / 16_000.0;
    let mut out = Vec::with_capacity((samples.len() as f64 / ratio) as usize);
    let mut i = 0.0f64;
    while (i as usize) < samples.len() {
        let idx = i as usize;
        let next = (idx + 1).min(samples.len() - 1);
        let frac = i - idx as f64;
        let v = samples[idx] as f64 * (1.0 - frac) + samples[next] as f64 * frac;
        out.push((v.clamp(-1.0, 1.0) * 32767.0) as i16);
        i += ratio;
    }
    out
}

fn write_wav(path: &std::path::Path, pcm: &[i16], sample_rate: u32) {
    let data_len = (pcm.len() * 2) as u32;
    let mut f = std::fs::File::create(path).expect("wav temp");
    let _ = f.write_all(b"RIFF");
    let _ = f.write_all(&data_len.wrapping_add(36).to_le_bytes());
    let _ = f.write_all(b"WAVEfmt ");
    let _ = f.write_all(&16u32.to_le_bytes());
    let _ = f.write_all(&1u16.to_le_bytes()); // PCM
    let _ = f.write_all(&1u16.to_le_bytes()); // mono
    let _ = f.write_all(&sample_rate.to_le_bytes());
    let _ = f.write_all(&(sample_rate * 2).to_le_bytes());
    let _ = f.write_all(&2u16.to_le_bytes());
    let _ = f.write_all(&16u16.to_le_bytes());
    let _ = f.write_all(b"data");
    let _ = f.write_all(&data_len.to_le_bytes());
    for s in pcm {
        let _ = f.write_all(&s.to_le_bytes());
    }
}

pub(crate) fn append_asr_log(step: &str, detail: &str) {
    let dir = cooskydive::settings::config_dir().join("logs");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("asr.log");
    let line = format!(
        "{} step={} {}\n",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0),
        step,
        detail.replace('\n', " ")
    );
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = std::io::Write::write_all(&mut file, line.as_bytes());
    }
}

pub(crate) fn transcribe(asr: &AsrSettings, pcm: &[i16], sample_rate: u32) -> Result<String, String> {
    let started = std::time::Instant::now();
    append_asr_log(
        "offline_start",
        &format!("mode={} samples={} rate={}", asr.mode, pcm.len(), sample_rate),
    );
    let result = match asr.mode.as_str() {
        "whisper_exe" => transcribe_whisper(asr, pcm, sample_rate),
        "sherpa_exe" => {
            if asr.exe_path.trim().is_empty() || asr.model_dir.trim().is_empty() {
                Err(
                    "ASR 未配置 / ASR not configured: set [asr] exe_path + model_dir (mode=sherpa_exe)"
                        .to_string(),
                )
            } else {
                cooskydive::asr::transcribe_pcm(&asr.exe_path, &asr.model_dir, pcm, sample_rate)
            }
        }
        _ => Err(
            "ASR 未配置 / ASR not configured: set [asr] mode=sherpa_exe|whisper_exe with exe_path + model_dir"
                .to_string(),
        ),
    };
    match &result {
        Ok(text) => append_asr_log(
            "offline_done",
            &format!("ms={} text={}", started.elapsed().as_millis(), text),
        ),
        Err(err) => append_asr_log(
            "offline_error",
            &format!("ms={} err={}", started.elapsed().as_millis(), err),
        ),
    }
    result
}

fn transcribe_whisper(asr: &AsrSettings, pcm: &[i16], sample_rate: u32) -> Result<String, String> {
    let wav = std::env::temp_dir().join(format!(
        "cooskydive-seg-w-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let wav_path = wav.with_extension("wav");
    write_wav(&wav_path, pcm, sample_rate);
    // Model: first *.bin file under model_dir (ggml weights layout).
    let mut models: Vec<std::path::PathBuf> = std::fs::read_dir(&asr.model_dir)
        .map_err(|e| format!("read model dir failed: {e}"))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .and_then(|x| x.to_str())
                .map(|x| x.eq_ignore_ascii_case("bin"))
                .unwrap_or(false)
        })
        .collect();
    models.sort();
    let model = models
        .into_iter()
        .next()
        .ok_or("no .bin model in asr.model_dir")?;
    let mut whisper = std::process::Command::new(&asr.exe_path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        whisper.creation_flags(0x0800_0000);
    }
    let out = whisper
        .arg("-m")
        .arg(&model)
        .arg("-f")
        .arg(&wav_path)
        .arg("-l")
        .arg("auto")
        .arg("-nt")
        .output()
        .map_err(|e| format!("spawn whisper failed: {e}"));
    let _ = std::fs::remove_file(&wav_path);
    let out = out?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut parts: Vec<String> = Vec::new();
    for line in text.lines() {
        let l = line.trim();
        if l.is_empty() {
            continue;
        }
        // Strip "[00:00.000 --> 00:01.000]" timestamp prefixes if present.
        let cleaned = if let Some(end) = l.find(']') {
            if l.starts_with('[') {
                l[end + 1..].trim()
            } else {
                l
            }
        } else {
            l
        };
        if !cleaned.is_empty() {
            parts.push(cleaned.to_string());
        }
    }
    Ok(parts.join(" "))
}

/// Transcribe a base64 WAV (frontend segment recorder output, 16k mono
/// PCM16 in practice) through the configured ASR backend.
pub(crate) fn transcribe_wav_base64(asr: &AsrSettings, wav_b64: &str) -> Result<String, String> {
    let bytes = B64
        .decode(wav_b64)
        .map_err(|e| format!("wav base64 decode failed: {e}"))?;
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("invalid wav payload".to_string());
    }
    let mut channels: u16 = 1;
    let mut sample_rate: u32 = 16_000;
    let mut data: Option<&[u8]> = None;
    let mut i = 12usize;
    while i + 8 <= bytes.len() {
        let id = &bytes[i..i + 4];
        let size = u32::from_le_bytes([bytes[i + 4], bytes[i + 5], bytes[i + 6], bytes[i + 7]]) as usize;
        let start = i + 8;
        let end = (start + size).min(bytes.len());
        if id == b"fmt " && end >= start + 16 {
            channels = u16::from_le_bytes([bytes[start + 2], bytes[start + 3]]).max(1);
            sample_rate = u32::from_le_bytes([
                bytes[start + 4],
                bytes[start + 5],
                bytes[start + 6],
                bytes[start + 7],
            ]);
        } else if id == b"data" {
            data = Some(&bytes[start..end]);
            break;
        }
        i = end + (size % 2);
    }
    let raw = data.ok_or("wav data chunk missing")?;
    let ch = channels.max(1) as usize;
    let mut mono_f: Vec<f32> = Vec::new();
    for frame in raw.chunks_exact(2 * ch) {
        let mut sum = 0.0f32;
        for c in 0..ch {
            let v = i16::from_le_bytes([frame[c * 2], frame[c * 2 + 1]]) as f32 / 32767.0;
            sum += v;
        }
        mono_f.push(sum / ch as f32);
    }
    let pcm16k = if sample_rate == 16_000 {
        mono_f
            .iter()
            .map(|v| (v.clamp(-1.0, 1.0) * 32767.0) as i16)
            .collect::<Vec<i16>>()
    } else {
        resample_to_16k(&mono_f, sample_rate)
    };
    transcribe(asr, &pcm16k, 16_000)
}

