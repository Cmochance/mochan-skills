//! Curator delivery via headless `orca automations` with inherited process group,
//! shared monotonic deadline, bounded `mpsc` stdout/stderr draining, prompt truncation,
//! and strict zero-echo error sanitization.

#[cfg(unix)]
use crate::path_guard::{LeafObservation, observe_utf8_leaf};
use std::io::Read;
use std::path::Path;
#[cfg(unix)]
use std::process::{Command, Stdio};
#[cfg(unix)]
use std::sync::mpsc;
#[cfg(unix)]
use std::thread;
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
const MAX_CLI_STREAM_BYTES: usize = 65_536;
#[cfg(unix)]
const MAX_BODY_FILE_BYTES: usize = 2_621_440;
const MAX_AUTOMATION_PROMPT_BYTES: usize = 28_672;
const TRUNCATE_PROMPT_PREFIX_BYTES: usize = 26_200;
#[cfg(unix)]
const MAX_ERROR_SUMMARY_CHARS: usize = 160;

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

impl SendOutcome {
    pub(crate) fn definite(code: &'static str, detail: impl Into<String>) -> Self {
        Self::DefiniteFailure {
            code,
            detail: detail.into(),
        }
    }

    #[cfg(unix)]
    pub(crate) fn unknown(detail: impl Into<String>) -> Self {
        Self::UnknownOutcome {
            code: "orca_ambiguous_or_timeout",
            detail: detail.into(),
        }
    }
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

#[cfg(unix)]
#[derive(Debug, Clone)]
pub(crate) enum CmdJsonResult {
    OkJson(serde_json::Map<String, serde_json::Value>),
    RejectedJson {
        error_code: Option<String>,
        summary: String,
    },
    SpawnError(String),
    DeadlineBeforeSpawn(String),
    Ambiguous(String),
}

fn parse_bot_recipient(raw: &str) -> Result<&str, &'static str> {
    let name = raw.trim().strip_prefix("bot:").ok_or("config_invalid")?;
    let b = name.as_bytes();
    let valid = !b.is_empty()
        && b.len() <= 64
        && b[0].is_ascii_alphanumeric()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'));
    if valid {
        Ok(name)
    } else {
        Err("config_invalid")
    }
}

pub(crate) fn build_safe_automation_prompt(body: &str) -> String {
    if body.len() <= MAX_AUTOMATION_PROMPT_BYTES {
        return body.to_string();
    }
    let mut end = TRUNCATE_PROMPT_PREFIX_BYTES.min(body.len());
    while end > 0 && !body.is_char_boundary(end) {
        end -= 1;
    }
    let prefix = &body[..end];
    let in_fence = prefix.lines().filter(|l| l.starts_with("```")).count() % 2 == 1;
    let mut out = String::with_capacity(end + 200);
    out.push_str(prefix);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    if in_fence {
        out.push_str("...\n```\n");
    }
    if body.contains("- **diff_artifact**:") {
        if body.contains("- **budget_artifact**:") {
            out.push_str("\n> Note: Prompt truncated at 28 KiB limit. Read the full unified diff from `diff_artifact` and full rule byte-budget JSON from `budget_artifact` listed above.\n");
        } else {
            out.push_str("\n> Note: Prompt truncated at 28 KiB limit. Read the full unified diff from `diff_artifact` listed above.\n");
        }
    } else {
        out.push_str("\n> Note: Prompt truncated at 28 KiB limit. Read the full rule byte-budget JSON from `budget_artifact` listed above.\n");
    }
    out
}

fn read_bounded_and_drain<R: Read>(mut reader: R, limit: usize) -> (Vec<u8>, bool) {
    let (mut buf, mut truncated, mut drained) = (Vec::new(), false, 0usize);
    let mut chunk = [0u8; 4096];
    const HARD_DRAIN_CAP: usize = 4 * 1024 * 1024;
    loop {
        let n = match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        drained = drained.saturating_add(n);
        if buf.len() < limit {
            let take = n.min(limit - buf.len());
            buf.extend_from_slice(&chunk[..take]);
            truncated |= take < n;
        } else {
            truncated = true;
        }
        if drained >= HARD_DRAIN_CAP {
            break;
        }
    }
    (buf, truncated)
}

#[cfg(unix)]
fn spawn_pipe_reader<R: Read + Send + 'static>(pipe: Option<R>) -> mpsc::Receiver<(Vec<u8>, bool)> {
    let (tx, rx) = mpsc::sync_channel(1);
    if let Some(r) = pipe {
        thread::spawn(move || {
            let _ = tx.send(read_bounded_and_drain(r, MAX_CLI_STREAM_BYTES));
        });
    } else {
        let _ = tx.send((Vec::new(), false));
    }
    rx
}

#[cfg(unix)]
fn cleanup_group_grandchildren_if_leader() {
    // SAFETY: `getpgrp` and `getpid` have no preconditions and cannot fail.
    if unsafe { libc::getpgrp() != libc::getpid() } {
        return;
    }
    // SAFETY: Temporarily ignore SIGTERM in self while signaling our process group so
    // grandchildren spawned by `<orca_bin>` are cleaned up without killing this probe.
    unsafe {
        let prev = libc::signal(libc::SIGTERM, libc::SIG_IGN);
        let _ = libc::kill(0, libc::SIGTERM);
        let _ = libc::signal(libc::SIGTERM, prev);
    }
}

#[cfg(unix)]
fn sanitize_single_line(raw: &str, max_chars: usize) -> String {
    let s: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max_chars)
        .collect()
}

#[cfg(unix)]
fn extract_structured_error(
    obj: &serde_json::Map<String, serde_json::Value>,
    exit_code: i32,
) -> (Option<String>, String) {
    let clean = |s: &str| {
        let cut = s.find("--prompt").map_or(s, |i| &s[..i]);
        let m = sanitize_single_line(cut, MAX_ERROR_SUMMARY_CHARS);
        (!m.is_empty()).then_some(m)
    };
    let (ecode, emsg) = match obj.get("error") {
        Some(serde_json::Value::Object(eo)) => (
            eo.get("code")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from),
            eo.get("message").and_then(|v| v.as_str()).and_then(clean),
        ),
        Some(serde_json::Value::String(s)) => (None, clean(s)),
        _ => (None, None),
    };
    let summary = match (&ecode, &emsg) {
        (Some(c), Some(m)) => sanitize_single_line(&format!("{c}: {m}"), MAX_ERROR_SUMMARY_CHARS),
        (Some(c), None) => sanitize_single_line(c, MAX_ERROR_SUMMARY_CHARS),
        (None, Some(m)) => m.clone(),
        (None, None) => format!("orca exited with code {exit_code}"),
    };
    let final_msg = if summary.is_empty() {
        format!("orca exited with code {exit_code}")
    } else {
        summary
    };
    (ecode, final_msg)
}

#[cfg(unix)]
pub(crate) fn run_orca_json_cmd(orca_bin: &str, args: &[&str], deadline: Instant) -> CmdJsonResult {
    if Instant::now() >= deadline {
        return CmdJsonResult::DeadlineBeforeSpawn(
            "orca command deadline exceeded before spawn".into(),
        );
    }
    // Intentionally do NOT call `process_group(0)` so `<orca_bin>` inherits probe's group.
    let mut child = match Command::new(orca_bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            return CmdJsonResult::SpawnError(sanitize_single_line(
                &format!("spawn failed: {}", e.kind()),
                MAX_ERROR_SUMMARY_CHARS,
            ));
        }
    };
    let out_rx = spawn_pipe_reader(child.stdout.take());
    let err_rx = spawn_pipe_reader(child.stderr.take());
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if Instant::now() < deadline => {
                let rem = deadline.saturating_duration_since(Instant::now());
                thread::sleep(rem.min(Duration::from_millis(15)));
            }
            _ => {
                let _ = child.kill();
                cleanup_group_grandchildren_if_leader();
                let _ = child.wait();
                break None;
            }
        }
    };
    let Some(status) = status else {
        return CmdJsonResult::Ambiguous("orca command timed out".into());
    };
    let recv = |rx: mpsc::Receiver<(Vec<u8>, bool)>| {
        let rem = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(20));
        rx.recv_timeout(rem).ok()
    };
    let (Some((stdout_bytes, out_trunc)), Some((_, err_trunc))) = (recv(out_rx), recv(err_rx))
    else {
        cleanup_group_grandchildren_if_leader();
        return CmdJsonResult::Ambiguous("orca stdio pipe held open past deadline".into());
    };
    if out_trunc || err_trunc {
        return CmdJsonResult::Ambiguous("cli output exceeded 64 KiB cap".into());
    }
    let Some(code) = status.code() else {
        return CmdJsonResult::Ambiguous("cli terminated by signal".into());
    };
    let parsed = serde_json::from_slice::<serde_json::Value>(&stdout_bytes)
        .ok()
        .and_then(|v| v.as_object().cloned());
    match (code, parsed) {
        (0, Some(obj)) if obj.get("ok").and_then(|v| v.as_bool()) == Some(true) => {
            CmdJsonResult::OkJson(obj)
        }
        (0, _) => CmdJsonResult::Ambiguous("exit 0 without structured ok:true JSON".into()),
        (c, Some(obj)) if obj.get("ok").and_then(|v| v.as_bool()) == Some(false) => {
            let (error_code, summary) = extract_structured_error(&obj, c);
            CmdJsonResult::RejectedJson {
                error_code,
                summary,
            }
        }
        (c, _) => CmdJsonResult::Ambiguous(format!("exit {c} without structured ok:false JSON")),
    }
}

impl CuratorSender for OrcaCliSender {
    fn send(&self, req: &SendRequest<'_>) -> SendOutcome {
        if req.orca_bin.trim().is_empty() {
            return SendOutcome::definite("orca_spawn_failed", "empty orca binary path");
        }
        let bot_name = match parse_bot_recipient(req.recipient) {
            Ok(name) => name,
            Err(code) => return SendOutcome::definite(code, "invalid curator recipient"),
        };
        #[cfg(not(unix))]
        {
            let _ = (
                bot_name,
                build_safe_automation_prompt,
                read_bounded_and_drain::<&[u8]>,
            );
            SendOutcome::definite(
                "unsupported_platform",
                "agents-sync requires macOS or Linux",
            )
        }
        #[cfg(unix)]
        {
            let observed = match observe_utf8_leaf(req.body_file, MAX_BODY_FILE_BYTES) {
                LeafObservation::Valid(f) => f,
                LeafObservation::Missing { .. } => {
                    return SendOutcome::definite("orca_body_missing", "handoff body file missing");
                }
                LeafObservation::Rejected(code) => {
                    return SendOutcome::definite(code, format!("handoff body rejected: {code}"));
                }
            };
            let prompt = build_safe_automation_prompt(&observed.text);
            let subj = sanitize_single_line(req.subject, MAX_ERROR_SUMMARY_CHARS);
            let subject = if subj.is_empty() {
                "[agents-sync] Sync AGENTS.md"
            } else {
                &subj
            };
            let deadline = Instant::now() + Duration::from_millis(self.timeout_ms);
            crate::orca_automation::dispatch_via_automation(
                req.orca_bin,
                bot_name,
                subject,
                &prompt,
                req.body_file,
                req.handoff_id,
                deadline,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_safe_automation_prompt_adapts_truncation_note_to_present_artifacts() {
        let pad = "x".repeat(30_000);
        let diff_only = format!("- **diff_artifact**: `/tmp/d.diff`\n{pad}");
        let p1 = build_safe_automation_prompt(&diff_only);
        assert!(p1.contains("`diff_artifact`"));
        assert!(!p1.contains("`budget_artifact`"));

        let diff_and_budget = format!(
            "- **diff_artifact**: `/tmp/d.diff`\n- **budget_artifact**: `/tmp/b.json`\n{pad}"
        );
        let p2 = build_safe_automation_prompt(&diff_and_budget);
        assert!(p2.contains("`diff_artifact`"));
        assert!(p2.contains("`budget_artifact`"));

        let budget_only = format!("- **budget_artifact**: `/tmp/b.json`\n{pad}");
        let p3 = build_safe_automation_prompt(&budget_only);
        assert!(!p3.contains("`diff_artifact`"));
        assert!(p3.contains("`budget_artifact`"));
    }
}
