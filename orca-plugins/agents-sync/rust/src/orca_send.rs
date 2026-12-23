//! Curator delivery via `orca orchestration send` with inherited process group,
//! dual-thread bounded stdout/stderr reading, internal timeout grandchild cleanup,
//! and strict exit-code x JSON outcome classification.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const MAX_CLI_STREAM_BYTES: usize = 65_536;

#[derive(Debug, Clone)]
pub struct SendRequest<'a> {
    pub orca_bin: &'a str,
    pub recipient: &'a str,
    pub subject: &'a str,
    pub body_file: &'a Path,
    pub handoff_id: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendOutcome {
    Delivered { message_id: Option<String> },
    DefiniteFailure { code: &'static str, detail: String },
    UnknownOutcome { code: &'static str, detail: String },
}

pub trait CuratorSender {
    fn send(&self, req: &SendRequest<'_>) -> SendOutcome;
}

pub struct OrcaCliSender {
    pub timeout_ms: u64,
}

impl Default for OrcaCliSender {
    fn default() -> Self {
        Self { timeout_ms: 15_000 }
    }
}

fn read_bounded_and_drain<R: Read>(mut reader: R, limit: usize) -> (Vec<u8>, bool) {
    let mut buf = Vec::new();
    let mut truncated = false;
    let mut chunk = [0u8; 4096];
    let mut total_drained: usize = 0;
    const HARD_DRAIN_CAP: usize = 4 * 1024 * 1024;
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                total_drained = total_drained.saturating_add(n);
                if buf.len() < limit {
                    let take = n.min(limit - buf.len());
                    buf.extend_from_slice(&chunk[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
                if total_drained >= HARD_DRAIN_CAP {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    (buf, truncated)
}

#[cfg(unix)]
fn cleanup_group_grandchildren_if_leader() {
    // SAFETY: `getpgrp` and `getpid` have no preconditions and cannot fail.
    let is_leader = unsafe { libc::getpgrp() == libc::getpid() };
    if !is_leader {
        return;
    }
    // SAFETY: Temporarily ignore SIGTERM in self while broadcasting SIGTERM to our process group
    // so grandchildren spawned by `<orca_bin>` are cleaned up without killing this probe process.
    unsafe {
        let prev = libc::signal(libc::SIGTERM, libc::SIG_IGN);
        let _ = libc::kill(0, libc::SIGTERM);
        let _ = libc::signal(libc::SIGTERM, prev);
    }
}

#[cfg(not(unix))]
fn cleanup_group_grandchildren_if_leader() {}

fn extract_message_id(obj: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    if let Some(s) = obj.get("messageId").and_then(|v| v.as_str()) {
        return Some(s.to_string());
    }
    if let Some(s) = obj.get("id").and_then(|v| v.as_str()) {
        return Some(s.to_string());
    }
    if let Some(res) = obj.get("result").and_then(|v| v.as_object())
        && let Some(s) = res
            .get("messageId")
            .or_else(|| res.get("id"))
            .and_then(|v| v.as_str())
    {
        return Some(s.to_string());
    }
    if let Some(msg) = obj.get("message").and_then(|v| v.as_object())
        && let Some(s) = msg.get("id").and_then(|v| v.as_str())
    {
        return Some(s.to_string());
    }
    None
}

fn sanitize_single_line(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut prev_ws = false;
    for ch in raw.chars() {
        let mapped = if matches!(ch, '\r' | '\n' | '\t') || ch.is_control() {
            ' '
        } else {
            ch
        };
        if mapped == ' ' {
            if !prev_ws && !out.is_empty() {
                out.push(' ');
            }
            prev_ws = true;
        } else {
            out.push(mapped);
            prev_ws = false;
        }
        if out.chars().count() >= max_chars {
            break;
        }
    }
    out.trim().chars().take(max_chars).collect()
}

fn extract_error_detail(obj: &serde_json::Map<String, serde_json::Value>, code: i32) -> String {
    let raw = if let Some(s) = obj
        .get("error")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    {
        s.to_string()
    } else if let Some(eobj) = obj.get("error").and_then(|v| v.as_object()) {
        let ecode = eobj
            .get("code")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let emsg = eobj
            .get("message")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match (ecode, emsg) {
            (Some(c), Some(m)) => format!("{c}: {m}"),
            (Some(c), None) => c.to_string(),
            (None, Some(m)) => m.to_string(),
            (None, None) => obj
                .get("message")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(String::from)
                .unwrap_or_else(|| format!("orca exited with code {code}")),
        }
    } else if let Some(m) = obj
        .get("message")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    {
        m.to_string()
    } else {
        format!("orca exited with code {code}")
    };
    let clean = sanitize_single_line(&raw, 200);
    if clean.is_empty() {
        format!("orca exited with code {code}")
    } else {
        clean
    }
}

fn classify_exit_and_output(
    exit_code: Option<i32>,
    stdout_bytes: &[u8],
    stdout_truncated: bool,
    stderr_bytes: &[u8],
    stderr_truncated: bool,
) -> SendOutcome {
    if stdout_truncated || stderr_truncated {
        return SendOutcome::UnknownOutcome {
            code: "orca_ambiguous_or_timeout",
            detail: "cli output exceeded 64 KiB cap".to_string(),
        };
    }
    let Some(code) = exit_code else {
        return SendOutcome::UnknownOutcome {
            code: "orca_ambiguous_or_timeout",
            detail: "cli terminated by signal".to_string(),
        };
    };

    let parsed_obj = serde_json::from_slice::<serde_json::Value>(stdout_bytes)
        .ok()
        .and_then(|v| v.as_object().cloned());

    if code == 0 {
        if let Some(obj) = parsed_obj
            && obj.get("ok").and_then(|v| v.as_bool()) == Some(true)
        {
            return SendOutcome::Delivered {
                message_id: extract_message_id(&obj),
            };
        }
        return SendOutcome::UnknownOutcome {
            code: "orca_ambiguous_or_timeout",
            detail: "exit 0 without structured ok:true JSON".to_string(),
        };
    }

    if let Some(obj) = parsed_obj
        && obj.get("ok").and_then(|v| v.as_bool()) == Some(false)
    {
        return SendOutcome::DefiniteFailure {
            code: "orca_rejected",
            detail: extract_error_detail(&obj, code),
        };
    }

    let stderr_preview = String::from_utf8_lossy(stderr_bytes);
    let snippet: String = stderr_preview.chars().take(160).collect();
    SendOutcome::UnknownOutcome {
        code: "orca_ambiguous_or_timeout",
        detail: format!("exit {code} without structured ok:false JSON: {snippet}"),
    }
}

impl CuratorSender for OrcaCliSender {
    fn send(&self, req: &SendRequest<'_>) -> SendOutcome {
        if req.orca_bin.trim().is_empty() {
            return SendOutcome::DefiniteFailure {
                code: "orca_spawn_failed",
                detail: "empty orca binary path".to_string(),
            };
        }
        // Intentionally do NOT call `process_group(0)` so `<orca_bin>` and any grandchildren
        // inherit the probe's process group (created by Node `detached: true`).
        let mut cmd = Command::new(req.orca_bin);
        cmd.arg("orchestration")
            .arg("send")
            .arg("--to")
            .arg(req.recipient)
            .arg("--chat")
            .arg("new")
            .arg("--type")
            .arg("handoff")
            .arg("--subject")
            .arg(req.subject)
            .arg("--body-file")
            .arg(req.body_file)
            .arg("--json")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                return SendOutcome::DefiniteFailure {
                    code: "orca_spawn_failed",
                    detail: format!("spawn failed: {e}"),
                };
            }
        };

        let out_handle = child.stdout.take().map(|stdout| {
            thread::spawn(move || read_bounded_and_drain(stdout, MAX_CLI_STREAM_BYTES))
        });
        let err_handle = child.stderr.take().map(|stderr| {
            thread::spawn(move || read_bounded_and_drain(stderr, MAX_CLI_STREAM_BYTES))
        });

        let deadline = Instant::now() + Duration::from_millis(self.timeout_ms);
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Some(st),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        cleanup_group_grandchildren_if_leader();
                        let _ = child.wait();
                        break None;
                    }
                    thread::sleep(Duration::from_millis(15));
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
        };

        let Some(status) = status else {
            return SendOutcome::UnknownOutcome {
                code: "orca_ambiguous_or_timeout",
                detail: format!("orca send timed out after {}ms", self.timeout_ms),
            };
        };

        let (stdout_bytes, stdout_trunc) = out_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_else(|| (Vec::new(), true));
        let (stderr_bytes, stderr_trunc) = err_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_else(|| (Vec::new(), true));

        classify_exit_and_output(
            status.code(),
            &stdout_bytes,
            stdout_trunc,
            &stderr_bytes,
            stderr_trunc,
        )
    }
}
