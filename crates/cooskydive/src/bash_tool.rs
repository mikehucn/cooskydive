//! Controlled shell execution for the slow reflection loop
//! (upstream `actions/bash_tool.py` equivalent). Runs with a hard timeout,
//! output capped, temp-file capture so a killed child still yields output.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct BashOutcome {
    pub command: String,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub elapsed_ms: f64,
}

const MAX_OUTPUT_CHARS: usize = 8000;

fn cap(s: &str) -> String {
    let mut out: String = s.chars().take(MAX_OUTPUT_CHARS).collect();
    if s.chars().count() > MAX_OUTPUT_CHARS {
        out.push_str("\n…(truncated)");
    }
    out
}

impl BashOutcome {
    pub fn format_text(&self) -> String {
        format!(
            "exit_code={}\ntimed_out={}\n[stdout]\n{}\n[stderr]\n{}",
            self.exit_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "null".to_string()),
            self.timed_out,
            self.stdout,
            self.stderr
        )
    }
}

/// Run `command` in `cwd` with timeout; output capped at 8000 chars each.
pub async fn run_bash(command: &str, timeout_s: f64, cwd: &Path) -> BashOutcome {
    let cmd_owned = command.to_string();
    let cwd_owned = cwd.to_path_buf();
    tokio::task::spawn_blocking(move || run_bash_blocking(&cmd_owned, timeout_s, &cwd_owned))
        .await
        .unwrap_or_else(|_| BashOutcome {
            command: command.to_string(),
            exit_code: None,
            stdout: String::new(),
            stderr: "bash task panicked".to_string(),
            timed_out: false,
            elapsed_ms: 0.0,
        })
}

fn run_bash_blocking(command: &str, timeout_s: f64, cwd: &Path) -> BashOutcome {
    let t0 = Instant::now();
    let unique = format!(
        "cooskydive-bash-{}-{}",
        std::process::id(),
        t0.elapsed().as_nanos()
    );
    let out_path = std::env::temp_dir().join(format!("{unique}.out"));
    let err_path = std::env::temp_dir().join(format!("{unique}.err"));
    let out_file = match std::fs::File::create(&out_path) {
        Ok(f) => f,
        Err(e) => {
            return BashOutcome {
                command: command.to_string(),
                exit_code: None,
                stdout: String::new(),
                stderr: format!("tempfile create failed: {e}"),
                timed_out: false,
                elapsed_ms: 0.0,
            }
        }
    };
    let err_file = match std::fs::File::create(&err_path) {
        Ok(f) => f,
        Err(_) => {
            return BashOutcome {
                command: command.to_string(),
                exit_code: None,
                stdout: String::new(),
                stderr: "tempfile create failed".to_string(),
                timed_out: false,
                elapsed_ms: 0.0,
            }
        }
    };
    let mut cmd = build_command(command, cwd);
    cmd.stdout(Stdio::from(out_file));
    cmd.stderr(Stdio::from(err_file));
    cmd.stdin(Stdio::null());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = std::fs::remove_file(&out_path);
            let _ = std::fs::remove_file(&err_path);
            return BashOutcome {
                command: command.to_string(),
                exit_code: None,
                stdout: String::new(),
                stderr: format!("spawn failed: {e}"),
                timed_out: false,
                elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
            };
        }
    };
    let deadline = Instant::now() + Duration::from_secs_f64(timeout_s.max(0.1));
    let mut timed_out = false;
    let exit_code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(30));
            }
            Err(_) => break None,
        }
    };
    let stdout = std::fs::read_to_string(&out_path).unwrap_or_default();
    let stderr = std::fs::read_to_string(&err_path).unwrap_or_default();
    let _ = std::fs::remove_file(&out_path);
    let _ = std::fs::remove_file(&err_path);
    BashOutcome {
        command: command.to_string(),
        exit_code,
        stdout: cap(&stdout),
        stderr: cap(&stderr),
        timed_out,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
    }
}

#[cfg(windows)]
fn build_command(command: &str, cwd: &Path) -> Command {
    use std::os::windows::process::CommandExt;
    let mut c = Command::new("cmd.exe");
    c.args(["/C", command]).current_dir(cwd);
    c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    c
}

#[cfg(not(windows))]
fn build_command(command: &str, cwd: &Path) -> Command {
    let mut c = Command::new("sh");
    c.args(["-c", command]).current_dir(cwd);
    c
}
