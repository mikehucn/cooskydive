//! Resident SenseVoice recognition. The websocket server loads the model once;
//! each utterance opens a short connection to that already-running server.

use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

use tungstenite::{connect, Message};

struct Resident {
    /// `None` 表示收养的已有服务（上一个应用进程留下的，本进程不持有句柄）。
    child: Option<Child>,
    port: u16,
    key: String,
}

static RESIDENT: Mutex<Option<Resident>> = Mutex::new(None);

fn hide_console(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

fn server_exe(offline_exe: &Path) -> PathBuf {
    let name = if cfg!(windows) {
        "sherpa-onnx-offline-websocket-server.exe"
    } else {
        "sherpa-onnx-offline-websocket-server"
    };
    offline_exe
        .parent()
        .map(|dir| dir.join(name))
        .unwrap_or_else(|| PathBuf::from(name))
}

fn ensure_server(offline_exe: &str, model_dir: &str) -> Result<u16, String> {
    let key = format!("{offline_exe}|{model_dir}");
    let mut guard = RESIDENT.lock().map_err(|_| "asr lock poisoned".to_string())?;
    if let Some(live) = guard.as_mut() {
        let alive = match live.child.as_mut() {
            Some(child) => child.try_wait().ok().flatten().is_none(),
            None => true,
        };
        if live.key == key && alive {
            return Ok(live.port);
        }
        if let Some(child) = live.child.as_mut() {
            let _ = child.kill();
        }
        *guard = None;
    }
    let exe = server_exe(Path::new(offline_exe));
    if !exe.is_file() {
        return Err(format!("resident asr server missing: {}", exe.display()));
    }
    let model = Path::new(model_dir).join("model.int8.onnx");
    let tokens = Path::new(model_dir).join("tokens.txt");
    if !model.is_file() || !tokens.is_file() {
        return Err("sense-voice model files missing".to_string());
    }
    let port = 17961u16;
    let mut cmd = Command::new(&exe);
    hide_console(&mut cmd);
    cmd.arg(format!("--port={port}"))
        .arg("--num-work-threads=2")
        .arg(format!("--tokens={}", tokens.display()))
        .arg(format!("--sense-voice-model={}", model.display()))
        .arg("--sense-voice-use-itn=1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(dir) = exe.parent() {
        cmd.current_dir(dir);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn resident asr failed: {e}"))?;
    // Model load can take several seconds; wait until the port accepts.
    // 子进程先退出多半是端口被旧实例占用：端口仍在接受连接说明有同协议的
    // 服务在跑（上个应用进程的残留），收养它而不是每次调用都新漏一个。
    let mut ready = false;
    for _ in 0..80 {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            ready = true;
            break;
        }
        if child.try_wait().ok().flatten().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    if !ready {
        // 启动窗口内没就绪：杀掉子进程再报错。旧实现直接返回，子进程
        // 成了无人持柄的孤儿（固定端口下次再撞车，逐次累积到数十个）。
        let _ = child.kill();
        let _ = child.wait();
        return Err("resident asr server did not start".to_string());
    }
    if child.try_wait().ok().flatten().is_some() {
        // 端口通但子进程已退出：收养端口上的既有服务。
        *guard = Some(Resident {
            child: None,
            port,
            key,
        });
        return Ok(port);
    }
    *guard = Some(Resident {
        child: Some(child),
        port,
        key,
    });
    Ok(port)
}

/// 应用退出时关闭常驻服务（无收养句柄时无事可做）。
pub fn shutdown() {
    if let Ok(mut guard) = RESIDENT.lock() {
        if let Some(mut live) = guard.take() {
            if let Some(child) = live.child.as_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

pub fn preload(offline_exe: &str, model_dir: &str) -> Result<(), String> {
    ensure_server(offline_exe, model_dir).map(|_| ())
}

pub fn transcribe_pcm(offline_exe: &str, model_dir: &str, pcm: &[i16], sample_rate: u32) -> Result<String, String> {
    let port = ensure_server(offline_exe, model_dir)?;
    let mut samples = Vec::with_capacity(pcm.len());
    for s in pcm {
        samples.push(*s as f32 / 32768.0);
    }
    let mut buf = Vec::with_capacity(8 + samples.len() * 4);
    buf.extend_from_slice(&(sample_rate as i32).to_le_bytes());
    buf.extend_from_slice(&((samples.len() * 4) as i32).to_le_bytes());
    for s in samples {
        buf.extend_from_slice(&s.to_le_bytes());
    }
    let url = format!("ws://127.0.0.1:{port}");
    let (mut ws, _) = connect(&url).map_err(|e| format!("asr connect failed: {e}"))?;
    let mut offset = 0;
    while offset < buf.len() {
        let end = (offset + 10240).min(buf.len());
        ws.send(Message::Binary(buf[offset..end].to_vec().into()))
            .map_err(|e| format!("asr send failed: {e}"))?;
        offset = end;
    }
    let reply = ws
        .read()
        .map_err(|e| format!("asr read failed: {e}"))?;
    let text = reply.to_text().unwrap_or("").trim().to_string();
    let _ = ws.close(None);
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
        if let Some(t) = v.get("text").and_then(|t| t.as_str()) {
            return Ok(t.to_string());
        }
    }
    Ok(text)
}
