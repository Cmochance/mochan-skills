//! Low-level Orca CLI JSON subprocess runner, bounded streaming pipes, deadline-clamped timeout
//! guard, and cross-process browser lock with serialized Unix live-PID protection past 900s.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;

use crate::bounded_io::{
    DEFAULT_PIPE_GRACE, clamp_timeout_to_deadline, collect_pipes_with_shared_grace,
    spawn_bounded_reader, spawn_bounded_stdin,
};
use crate::config::WebConfig;
use crate::orca_poll::GEMINI_APP_URL;
use crate::orca_snapshot::{is_auth_or_captcha_blocked, is_gemini_or_google_auth_origin};

const PER_ORCA_CMD_TIMEOUT_SECS: u64 = 30;
const MAX_ORCA_PIPE_BYTES: u64 = 4 * 1024 * 1024;
const LEGACY_NO_PID_LOCK_STALE_SECS: u64 = 3_900;
const RECLAIM_LOCK_STALE_SECS: u64 = 10;
static RECLAIM_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebSessionState {
    NotStarted,
    StillRunning,
    AuthBlocked,
    FailedVerified,
}

impl WebSessionState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NotStarted => "not_started",
            Self::StillRunning => "still_running",
            Self::AuthBlocked => "auth_blocked",
            Self::FailedVerified => "failed_verified",
        }
    }

    pub fn from_error_code(code: &str) -> Self {
        match code {
            "WEB_SESSION_STILL_RUNNING" => Self::StillRunning,
            "WEB_AUTH_OR_CAPTCHA" => Self::AuthBlocked,
            "WEB_SESSION_FAILED_VERIFIED"
            | "WEB_SESSION_STOPPED_WITHOUT_OUTPUT"
            | "WEB_REVIEW_TIMEOUT"
            | "WEB_TAB_URL_DRIFTED"
            | "WEB_CHAT_SAFETY_REFUSAL"
            | "WEB_TURN_WITHDRAWN"
            | "WEB_STALE_ROUND_HARVESTED"
            | "WEB_INFLIGHT_UNCONFIRMED"
            | "WEB_STATE_CORRUPT"
            | "WEB_INTERACTIVE_APPROVAL_REQUIRED"
            | "WEB_HANDOFF_INCOMPLETE"
            | "WEB_HANDOFF_FILE_MISSING"
            | "GEMINI_APP_SEND_UNCONFIRMED"
            | "GEMINI_APP_STATE_WRITE_ERROR"
            | "SAFARI_SEND_UNCONFIRMED"
            | "WEB_PROJECT_THREAD_OWNERSHIP_LOST" => Self::FailedVerified,
            _ => Self::NotStarted,
        }
    }
}

#[derive(Debug, Clone)]
pub struct WebDriverError {
    pub code: &'static str,
    pub message: String,
    pub session_state: WebSessionState,
    pub session_url: Option<String>,
    pub browser_page_id: Option<String>,
}

impl WebDriverError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            session_state: WebSessionState::from_error_code(code),
            session_url: None,
            browser_page_id: None,
        }
    }

    pub fn with_session(
        mut self,
        state: WebSessionState,
        session_url: Option<String>,
        browser_page_id: Option<String>,
    ) -> Self {
        self.session_state = state;
        if session_url.is_some() {
            self.session_url = session_url;
        }
        if browser_page_id.is_some() {
            self.browser_page_id = browser_page_id;
        }
        self
    }
}

struct ReclaimGuard {
    path: PathBuf,
}

impl Drop for ReclaimGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Exclusive cross-process file lock serializing browser tab interactions.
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
        let reclaim_path = state_dir.join(".orca-browser.lock.reclaim");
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
                    if try_reclaim_dead_or_legacy_lock(&lock_path, &reclaim_path) {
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
                    thread::sleep(Duration::from_millis(50));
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

fn lock_file_age_secs(path: &Path) -> Option<u64> {
    let meta = fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    SystemTime::now()
        .duration_since(modified)
        .ok()
        .map(|d| d.as_secs())
}

#[cfg(unix)]
fn parse_lock_pid(raw: &[u8]) -> Option<u32> {
    let text = std::str::from_utf8(raw).ok()?;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("pid=")
            && let Ok(pid) = rest.trim().parse::<u32>()
            && pid > 1
        {
            return Some(pid);
        }
    }
    None
}

#[cfg(unix)]
fn is_lock_holder_confirmed_dead(raw: &[u8], age_secs: u64) -> bool {
    if let Some(pid) = parse_lock_pid(raw) {
        if pid == std::process::id() || age_secs < 2 {
            return false;
        }
        // Authoritative Unix PID check: alive (exit 0) or cross-user ("operation not permitted")
        // MUST NEVER be reclaimed regardless of lock file age (even > 900s / 3600s).
        let Ok(out) = Command::new("/bin/kill")
            .args(["-0", &pid.to_string()])
            .env("LC_ALL", "C")
            .env("LANG", "C")
            .output()
        else {
            return false;
        };
        if out.status.success() {
            return false;
        }
        let stderr = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
        if stderr.contains("operation not permitted") {
            return false;
        }
        return stderr.contains("no such process");
    }
    // Legacy or corrupted lock file without a valid `pid=<u32>` falls back to > 3900s age.
    age_secs > LEGACY_NO_PID_LOCK_STALE_SECS
}

#[cfg(not(unix))]
fn is_lock_holder_confirmed_dead(_raw: &[u8], age_secs: u64) -> bool {
    age_secs > LEGACY_NO_PID_LOCK_STALE_SECS
}

fn try_reclaim_dead_or_legacy_lock(lock_path: &Path, reclaim_path: &Path) -> bool {
    let Some(pre_age) = lock_file_age_secs(lock_path) else {
        return false;
    };
    if pre_age < 2 {
        return false;
    }

    let _reclaim_guard = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(reclaim_path)
    {
        Ok(mut rf) => {
            let _ = writeln!(rf, "pid={}", std::process::id());
            ReclaimGuard {
                path: reclaim_path.to_path_buf(),
            }
        }
        Err(_) => {
            if lock_file_age_secs(reclaim_path).is_some_and(|a| a > RECLAIM_LOCK_STALE_SECS) {
                let _ = fs::remove_file(reclaim_path);
            }
            return false;
        }
    };

    let Ok(raw_lock) = fs::read(lock_path) else {
        return false;
    };
    let Some(age_secs) = lock_file_age_secs(lock_path) else {
        return false;
    };
    if !is_lock_holder_confirmed_dead(&raw_lock, age_secs) {
        return false;
    }

    // Re-read bytes right before atomic rename so we never remove a freshly acquired lock.
    let Ok(verify_raw) = fs::read(lock_path) else {
        return false;
    };
    if verify_raw != raw_lock {
        return false;
    }

    let seq = RECLAIM_SEQ.fetch_add(1, Ordering::Relaxed);
    let trash_path = lock_path.with_file_name(format!(
        ".orca-browser.lock.trash.{}.{seq}",
        std::process::id()
    ));
    if fs::rename(lock_path, &trash_path).is_ok() {
        let _ = fs::remove_file(&trash_path);
        return true;
    }
    false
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
    run_orca_json_until(orca_bin, args, stdin_bytes, None, "ORCA_COMMAND_TIMEOUT")
}

pub fn run_orca_json_until(
    orca_bin: &Path,
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
    deadline: Option<Instant>,
    timeout_code: &'static str,
) -> Result<Value, WebDriverError> {
    let op_name = args.first().copied().unwrap_or("");
    let timeout = clamp_timeout_to_deadline(
        Duration::from_secs(PER_ORCA_CMD_TIMEOUT_SECS),
        deadline,
        timeout_code,
        op_name,
    )?;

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

    let stdin_w = spawn_bounded_stdin(child.stdin.take(), stdin_bytes);
    let out_r = spawn_bounded_reader(child.stdout.take(), MAX_ORCA_PIPE_BYTES);
    let err_r = spawn_bounded_reader(child.stderr.take(), MAX_ORCA_PIPE_BYTES);

    let wait_deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= wait_deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(WebDriverError::new(
                        timeout_code,
                        format!(
                            "orca {:?} timed out after {}ms",
                            op_name,
                            timeout.as_millis()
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

    let (out_bytes, err_bytes) =
        collect_pipes_with_shared_grace(out_r, err_r, stdin_w, DEFAULT_PIPE_GRACE);

    let stdout_str = String::from_utf8_lossy(&out_bytes);
    let stderr_str = String::from_utf8_lossy(&err_bytes);
    if !status.success() {
        let detail = if let Ok(err_json) = serde_json::from_str::<Value>(stdout_str.trim())
            && let Some(err_detail) = format_orca_json_error(&err_json)
        {
            err_detail
        } else if !stderr_str.trim().is_empty() {
            stderr_str.trim().to_string()
        } else {
            stdout_str.trim().chars().take(240).collect()
        };
        return Err(WebDriverError::new(
            "ORCA_COMMAND_FAILED",
            format!("orca {:?} exited with {}: {}", op_name, status, detail),
        ));
    }

    let parsed: Value = serde_json::from_str(stdout_str.trim()).map_err(|e| {
        WebDriverError::new(
            "ORCA_INVALID_JSON",
            format!("failed parsing orca JSON output: {e}"),
        )
    })?;

    if parsed.get("ok").and_then(Value::as_bool) == Some(false) {
        let msg =
            format_orca_json_error(&parsed).unwrap_or_else(|| "orca returned ok=false".to_string());
        return Err(WebDriverError::new("ORCA_API_ERROR", msg));
    }

    Ok(parsed)
}

fn format_orca_json_error(val: &Value) -> Option<String> {
    let code = val
        .pointer("/error/code")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let msg = val
        .pointer("/error/message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match (code, msg) {
        (Some(c), Some(m)) if !m.starts_with(c) => Some(format!("{c}: {m}")),
        (Some(_), Some(m)) => Some(m.to_string()),
        (Some(c), None) => Some(c.to_string()),
        (None, Some(m)) => Some(m.to_string()),
        (None, None) => None,
    }
}

/// Locate an existing Gemini tab (returning `(page_id, current_url)`), or open a new one.
pub fn ensure_gemini_tab(cfg: &WebConfig) -> Result<(String, String), WebDriverError> {
    if let Some(found) = find_existing_gemini_tab(cfg, None, None)? {
        return Ok(found);
    }

    let created = run_orca_json(
        &cfg.orca_bin,
        &["tab", "create", "--url", GEMINI_APP_URL, "--json"],
        None,
    )?;
    if let Some(id) = created
        .pointer("/result/browserPageId")
        .or_else(|| created.pointer("/result/tab/browserPageId"))
        .and_then(Value::as_str)
        && !id.is_empty()
    {
        return Ok((id.to_string(), GEMINI_APP_URL.to_string()));
    }
    Err(WebDriverError::new(
        "BROWSER_TAB_CREATE_FAILED",
        "orca tab create did not return a browserPageId",
    ))
}

/// Find an existing Gemini tab, preferring `preferred_page_id` or `preferred_url` when present.
pub fn find_existing_gemini_tab(
    cfg: &WebConfig,
    preferred_page_id: Option<&str>,
    preferred_url: Option<&str>,
) -> Result<Option<(String, String)>, WebDriverError> {
    let list_val = run_orca_json(
        &cfg.orca_bin,
        &["tab", "list", "--worktree", "all", "--json"],
        None,
    )?;
    let Some(tabs) = list_val.pointer("/result/tabs").and_then(Value::as_array) else {
        return Ok(None);
    };

    if let Some(want_id) = preferred_page_id.filter(|s| !s.is_empty()) {
        for t in tabs {
            let id = t.get("browserPageId").and_then(Value::as_str).unwrap_or("");
            let url = t.get("url").and_then(Value::as_str).unwrap_or("");
            if id == want_id && is_gemini_or_google_auth_origin(url) {
                return Ok(Some((id.to_string(), url.to_string())));
            }
        }
    }

    if let Some(want_url) = preferred_url
        .map(|u| u.trim().trim_end_matches('/'))
        .filter(|u| !u.is_empty())
    {
        for t in tabs {
            let id = t.get("browserPageId").and_then(Value::as_str).unwrap_or("");
            let url = t.get("url").and_then(Value::as_str).unwrap_or("");
            if !id.is_empty() && url.trim().trim_end_matches('/') == want_url {
                return Ok(Some((id.to_string(), url.to_string())));
            }
        }
    }

    for t in tabs {
        let url = t.get("url").and_then(Value::as_str).unwrap_or("");
        if is_gemini_or_google_auth_origin(url)
            && let Some(id) = t.get("browserPageId").and_then(Value::as_str)
            && !id.is_empty()
        {
            return Ok(Some((id.to_string(), url.to_string())));
        }
    }
    Ok(None)
}

pub fn goto_url(cfg: &WebConfig, page_id: &str, url: &str) -> Result<(), WebDriverError> {
    let res = run_orca_json(
        &cfg.orca_bin,
        &["goto", "--page", page_id, "--url", url, "--json"],
        None,
    )?;
    check_effects_for_auth_block(&res)
}
