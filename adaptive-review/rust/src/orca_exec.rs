//! Low-level Orca CLI JSON subprocess runner, 30s timeout guard, and cross-process browser lock.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;

use crate::orca_snapshot::is_auth_or_captcha_blocked;

const PER_ORCA_CMD_TIMEOUT_SECS: u64 = 30;
const MAX_ORCA_PIPE_BYTES: u64 = 4 * 1024 * 1024;
const STALE_BROWSER_LOCK_SECS: u64 = 900;

#[derive(Debug, Clone)]
pub struct WebDriverError {
    pub code: &'static str,
    pub message: String,
}

impl WebDriverError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// Exclusive cross-process file lock serializing Orca embedded browser tab interactions.
pub struct BrowserLockGuard {
    lock_path: PathBuf,
}

impl BrowserLockGuard {
    pub fn acquire(state_dir: &Path, timeout: Duration) -> Result<Self, WebDriverError> {
        fs::create_dir_all(state_dir).map_err(|e| {
            WebDriverError::new(
                "BROWSER_LOCK_ERROR",
                format!("failed creating state_dir '{}': {e}", state_dir.display()),
            )
        })?;
        let lock_path = state_dir.join(".orca-browser.lock");
        let deadline = Instant::now() + timeout;

        loop {
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock_path)
            {
                Ok(mut f) => {
                    let _ = writeln!(f, "pid={}", std::process::id());
                    return Ok(Self { lock_path });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    if is_lock_stale(&lock_path) {
                        let _ = fs::remove_file(&lock_path);
                        continue;
                    }
                    if Instant::now() >= deadline {
                        return Err(WebDriverError::new(
                            "BROWSER_LOCK_TIMEOUT",
                            format!(
                                "timed out waiting for Orca browser lock '{}'",
                                lock_path.display()
                            ),
                        ));
                    }
                    thread::sleep(Duration::from_millis(100));
                }
                Err(e) => {
                    return Err(WebDriverError::new(
                        "BROWSER_LOCK_ERROR",
                        format!("failed acquiring lock '{}': {e}", lock_path.display()),
                    ));
                }
            }
        }
    }
}

impl Drop for BrowserLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.lock_path);
    }
}

fn is_lock_stale(lock_path: &Path) -> bool {
    let Ok(meta) = fs::metadata(lock_path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    SystemTime::now()
        .duration_since(modified)
        .map(|age| age.as_secs() > STALE_BROWSER_LOCK_SECS)
        .unwrap_or(false)
}

pub fn unwrap_eval_payload<'a>(res: &'a Value, parsed_slot: &'a mut Value) -> &'a Value {
    let raw = res
        .pointer("/result/value")
        .or_else(|| res.pointer("/result/result"))
        .or_else(|| res.get("result"))
        .unwrap_or(res);
    if let Some(s) = raw.as_str()
        && let Ok(v) = serde_json::from_str::<Value>(s)
    {
        *parsed_slot = v;
        return parsed_slot;
    }
    raw
}

pub fn check_effects_for_auth_block(val: &Value) -> Result<(), WebDriverError> {
    if val
        .pointer("/result/effects/passkeyRequest")
        .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
    {
        return Err(WebDriverError::new(
            "WEB_AUTH_OR_CAPTCHA",
            "passkey prompt active in Orca browser; human sign-in required",
        ));
    }
    if let Some(url) = val.pointer("/result/effects/url").and_then(Value::as_str)
        && is_auth_or_captcha_blocked(url, "")
    {
        return Err(WebDriverError::new(
            "WEB_AUTH_OR_CAPTCHA",
            format!("redirected to sign-in/challenge URL: {url}"),
        ));
    }
    Ok(())
}

pub fn run_orca_json(
    orca_bin: &Path,
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
) -> Result<Value, WebDriverError> {
    let mut cmd = Command::new(orca_bin);
    cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    if stdin_bytes.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }

    let mut child = cmd.spawn().map_err(|e| {
        WebDriverError::new(
            "ORCA_EXEC_FAILED",
            format!("failed to execute '{}': {e}", orca_bin.display()),
        )
    })?;

    let stdin_handle = match (stdin_bytes, child.stdin.take()) {
        (Some(bytes), Some(mut sin)) => {
            let owned = bytes.to_vec();
            Some(thread::spawn(move || {
                let _ = sin.write_all(&owned);
            }))
        }
        _ => None,
    };

    let stdout_handle = child.stdout.take().map(|out_pipe| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = out_pipe.take(MAX_ORCA_PIPE_BYTES).read_to_end(&mut buf);
            buf
        })
    });
    let stderr_handle = child.stderr.take().map(|err_pipe| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = err_pipe.take(MAX_ORCA_PIPE_BYTES).read_to_end(&mut buf);
            buf
        })
    });

    let deadline = Instant::now() + Duration::from_secs(PER_ORCA_CMD_TIMEOUT_SECS);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(WebDriverError::new(
                        "ORCA_COMMAND_TIMEOUT",
                        format!(
                            "orca {:?} timed out after {}s",
                            args.first().unwrap_or(&""),
                            PER_ORCA_CMD_TIMEOUT_SECS
                        ),
                    ));
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(WebDriverError::new(
                    "ORCA_WAIT_FAILED",
                    format!("failed waiting on orca: {e}"),
                ));
            }
        }
    };

    if let Some(h) = stdin_handle {
        let _ = h.join();
    }
    let out_bytes = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let err_bytes = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    let stdout_str = String::from_utf8_lossy(&out_bytes);
    let stderr_str = String::from_utf8_lossy(&err_bytes);
    if !status.success() {
        let detail = if let Ok(err_json) = serde_json::from_str::<Value>(stdout_str.trim())
            && let Some(msg) = err_json.pointer("/error/message").and_then(Value::as_str)
        {
            msg.to_string()
        } else if !stderr_str.trim().is_empty() {
            stderr_str.trim().to_string()
        } else {
            stdout_str.trim().chars().take(240).collect()
        };
        return Err(WebDriverError::new(
            "ORCA_COMMAND_FAILED",
            format!(
                "orca {:?} exited with {}: {}",
                args.first().unwrap_or(&""),
                status,
                detail
            ),
        ));
    }

    let parsed: Value = serde_json::from_str(stdout_str.trim()).map_err(|e| {
        WebDriverError::new(
            "ORCA_INVALID_JSON",
            format!("failed parsing orca JSON output: {e}"),
        )
    })?;

    if parsed.get("ok").and_then(Value::as_bool) == Some(false) {
        let msg = parsed
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or("orca returned ok=false");
        return Err(WebDriverError::new("ORCA_API_ERROR", msg));
    }

    Ok(parsed)
}
