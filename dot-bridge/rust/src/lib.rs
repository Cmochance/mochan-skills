//! Core library for `dot-bridge`: Orca to OpenAI Dot bridge CLI.

pub mod ax_tree;
pub mod cli;
pub mod config;
pub mod git_verify;
pub mod linear_watch;
#[cfg(target_os = "macos")]
pub mod macos_ax;
pub mod orca_computer;
pub mod prompt;
pub mod scanner;
pub mod state;

use std::fmt;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_PIPE_BYTES: u64 = 16 * 1024 * 1024;

/// Structured CLI/bridge error with stable machine code and exit status.
#[derive(Debug, Clone)]
pub struct BridgeError {
    pub code: &'static str,
    pub exit_code: i32,
    pub message: String,
    pub details: Option<Value>,
}

impl BridgeError {
    pub fn new(code: &'static str, exit_code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            exit_code,
            message: message.into(),
            details: None,
        }
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    pub fn to_json(&self) -> Value {
        let mut obj = json!({
            "ok": false,
            "code": self.code,
            "exit_code": self.exit_code,
            "message": self.message,
        });
        if let (Some(map), Some(extra)) = (obj.as_object_mut(), &self.details) {
            map.insert("details".to_string(), extra.clone());
        }
        obj
    }
}

impl fmt::Display for BridgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for BridgeError {}

/// Output of an external command invocation.
#[derive(Debug, Clone)]
pub struct CmdOutput {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

impl CmdOutput {
    pub fn ok(stdout: impl Into<String>) -> Self {
        Self {
            status: 0,
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    pub fn err(status: i32, stderr: impl Into<String>) -> Self {
        Self {
            status,
            stdout: String::new(),
            stderr: stderr.into(),
        }
    }
}

/// External process and clock abstraction for deterministic testing.
pub trait ExternalRunner {
    fn run_cmd(
        &self,
        program: &str,
        args: &[String],
        cwd: Option<&Path>,
        stdin_bytes: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<CmdOutput, BridgeError>;

    fn sleep(&self, duration: Duration);

    fn now_epoch_secs(&self) -> u64;

    fn ax_backend(&self) -> Option<&dyn crate::ax_tree::AxBackend> {
        None
    }
}

/// Real OS process runner with timeout and bounded stdout/stderr pipes.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemRunner;

fn fallback_program_path(program: &str) -> Option<std::path::PathBuf> {
    if program == "orca" && cfg!(target_os = "macos") {
        let p = Path::new("/Applications/Orca.app/Contents/Resources/bin/orca");
        if p.is_file() {
            return Some(p.to_path_buf());
        }
    } else if program == "linear-idx"
        && let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        let p = Path::new(&home).join(".local/bin/linear-idx");
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

impl ExternalRunner for SystemRunner {
    fn run_cmd(
        &self,
        program: &str,
        args: &[String],
        cwd: Option<&Path>,
        stdin_bytes: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<CmdOutput, BridgeError> {
        let build_cmd = |prog: &Path| {
            let mut c = Command::new(prog);
            c.args(args)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .stdin(if stdin_bytes.is_some() {
                    Stdio::piped()
                } else {
                    Stdio::null()
                });
            if let Some(dir) = cwd {
                c.current_dir(dir);
            }
            c
        };
        let mut child = match build_cmd(Path::new(program)).spawn() {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Some(alt) = fallback_program_path(program) {
                    build_cmd(&alt).spawn().map_err(|e2| {
                        BridgeError::new(
                            "CMD_SPAWN_FAILED",
                            4,
                            format!("failed spawning '{program}': {e2}"),
                        )
                    })?
                } else {
                    return Err(BridgeError::new(
                        "CMD_SPAWN_FAILED",
                        4,
                        format!("failed spawning '{program}': {e}"),
                    ));
                }
            }
            Err(e) => {
                return Err(BridgeError::new(
                    "CMD_SPAWN_FAILED",
                    4,
                    format!("failed spawning '{program}': {e}"),
                ));
            }
        };

        if let Some(data) = stdin_bytes
            && let Some(mut stdin) = child.stdin.take()
        {
            let owned = data.to_vec();
            thread::spawn(move || {
                let _ = stdin.write_all(&owned);
            });
        }

        let stdout_handle = child.stdout.take().map(|out| {
            thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = out.take(MAX_PIPE_BYTES).read_to_end(&mut buf);
                buf
            })
        });
        let stderr_handle = child.stderr.take().map(|err| {
            thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = err.take(MAX_PIPE_BYTES).read_to_end(&mut buf);
                buf
            })
        });

        let start = Instant::now();
        let exit_code = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status.code().unwrap_or(1),
                Ok(None) => {
                    if start.elapsed() >= timeout {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(BridgeError::new(
                            "CMD_TIMEOUT",
                            4,
                            format!("command '{program}' timed out after {}s", timeout.as_secs()),
                        ));
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                Err(e) => {
                    let _ = child.kill();
                    return Err(BridgeError::new(
                        "CMD_WAIT_FAILED",
                        4,
                        format!("failed waiting on '{program}': {e}"),
                    ));
                }
            }
        };

        let stdout = stdout_handle
            .and_then(|h| h.join().ok())
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default();
        let stderr = stderr_handle
            .and_then(|h| h.join().ok())
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default();

        Ok(CmdOutput {
            status: exit_code,
            stdout,
            stderr,
        })
    }

    fn sleep(&self, duration: Duration) {
        thread::sleep(duration);
    }

    fn now_epoch_secs(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    #[cfg(target_os = "macos")]
    fn ax_backend(&self) -> Option<&dyn crate::ax_tree::AxBackend> {
        Some(&crate::macos_ax::MACOS_AX_BACKEND)
    }
}

pub fn normalize_text(s: &str) -> String {
    s.replace("\r\n", "\n").trim().to_string()
}

pub fn run_json_cmd(
    runner: &dyn ExternalRunner,
    program: &str,
    args: &[String],
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
    err_code: &'static str,
    err_exit: i32,
) -> Result<Value, BridgeError> {
    let out = runner.run_cmd(program, args, None, stdin_bytes, timeout)?;
    if out.status != 0 {
        return Err(BridgeError::new(
            err_code,
            err_exit,
            format!(
                "{program} failed (exit {}): {}",
                out.status,
                out.stderr.trim()
            ),
        ));
    }
    let val: Value = serde_json::from_str(&out.stdout).map_err(|e| {
        BridgeError::new(
            err_code,
            err_exit,
            format!("invalid JSON from {program}: {e}"),
        )
    })?;
    if val.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(BridgeError::new(
            err_code,
            err_exit,
            format!("{program} returned ok=false"),
        ));
    }
    Ok(val)
}
