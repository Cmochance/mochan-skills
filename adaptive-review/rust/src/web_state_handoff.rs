//! Versioned `handoff_v1` file-hook session metadata, strict deserialization (`WEB_STATE_CORRUPT`),
//! and `gemini-app://thread/<slug>` URL validator.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde_json::{Value, json};

use crate::file_hook::is_safe_single_segment_name;
use crate::orca_exec::{WebDriverError, WebSessionState};

static APPROVAL_WRITE_FAULT_PATHS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

#[doc(hidden)]
pub fn fail_next_approval_state_write_for_test(spath: &Path) {
    let map = APPROVAL_WRITE_FAULT_PATHS.get_or_init(|| Mutex::new(HashSet::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard.insert(spath.to_path_buf());
}

pub(crate) fn take_injected_approval_write_fault(spath: &Path) -> bool {
    let Some(map) = APPROVAL_WRITE_FAULT_PATHS.get() else {
        return false;
    };
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard.remove(spath)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffPhase {
    PreClick,
    SendUnconfirmed,
    SubmittedWaiting,
    ApprovalRequired,
    Completed,
    FailedClosed,
}

impl HandoffPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PreClick => "pre_click",
            Self::SendUnconfirmed => "send_unconfirmed",
            Self::SubmittedWaiting => "submitted_waiting",
            Self::ApprovalRequired => "approval_required",
            Self::Completed => "completed",
            Self::FailedClosed => "failed_closed",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "pre_click" => Some(Self::PreClick),
            "send_unconfirmed" => Some(Self::SendUnconfirmed),
            "submitted_waiting" => Some(Self::SubmittedWaiting),
            "approval_required" => Some(Self::ApprovalRequired),
            "completed" => Some(Self::Completed),
            "failed_closed" => Some(Self::FailedClosed),
            _ => None,
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::FailedClosed)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffStateMeta {
    pub turn_token: String,
    pub phase: HandoffPhase,
    pub mount_root: PathBuf,
    pub inbox_dir: PathBuf,
    pub turn_dir_name: String,
    pub baseline_turns: Option<usize>,
    pub driver: String,
    pub window_id: Option<String>,
    pub snapshot_truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandoffMetaAction {
    Preserve,
    Set(HandoffStateMeta),
    Clear,
}

pub fn is_reusable_gemini_app_url(url: &str) -> bool {
    let trimmed = url.trim();
    let Some(slug) = trimmed.strip_prefix("gemini-app://thread/") else {
        return false;
    };
    !slug.is_empty()
        && !slug.contains('/')
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub fn gemini_app_thread_url(project: &str) -> String {
    format!("gemini-app://thread/{project}")
}

/// Extract the `<slug>` portion from a validated `gemini-app://thread/<slug>` URL.
pub fn extract_gemini_app_thread_slug(url: &str) -> Option<&str> {
    if is_reusable_gemini_app_url(url) {
        url.trim().strip_prefix("gemini-app://thread/")
    } else {
        None
    }
}

/// Return `true` iff `slug` matches `<project>` or one of its numbered pool slots
/// `<project>-1`, `<project>-2`, `<project>-3` (ASCII case-insensitive).
pub fn is_allowed_project_slot_slug(project: &str, slug: &str) -> bool {
    let p = project.trim();
    let s = slug.trim();
    if p.is_empty() || s.is_empty() {
        return false;
    }
    if s.eq_ignore_ascii_case(p) {
        return true;
    }
    for suffix in ["-1", "-2", "-3"] {
        if let Some(stem) = s.strip_suffix(suffix)
            && stem.eq_ignore_ascii_case(p)
        {
            return true;
        }
    }
    false
}

/// Strictly validate that a persisted `session_url` is a valid `gemini-app://thread/<slug>`
/// bound to `project` or one of its `-1/-2/-3` pool slots; rejects empty, non-Gemini.app,
/// cross-project, or illegal suffix URLs with non-downgradable `WEB_STATE_CORRUPT`.
pub fn validate_bound_gemini_thread_for_project(
    project: &str,
    session_url: &str,
) -> Result<String, WebDriverError> {
    let trimmed = session_url.trim();
    let Some(slug) = extract_gemini_app_thread_slug(trimmed) else {
        return Err(WebDriverError::new(
            "WEB_STATE_CORRUPT",
            format!(
                "persisted session_url '{trimmed}' is empty or not a valid gemini-app://thread/<slug> for project '{project}'"
            ),
        )
        .with_session(
            WebSessionState::FailedVerified,
            (!trimmed.is_empty()).then(|| trimmed.to_string()),
            None,
        ));
    };
    if !is_allowed_project_slot_slug(project, slug) {
        return Err(WebDriverError::new(
            "WEB_STATE_CORRUPT",
            format!(
                "persisted Gemini.app thread slug '{slug}' does not belong to project '{project}' or its -1/-2/-3 pool"
            ),
        )
        .with_session(
            WebSessionState::FailedVerified,
            Some(trimmed.to_string()),
            None,
        ));
    }
    Ok(slug.to_string())
}

pub fn handoff_meta_to_json(meta: &HandoffStateMeta) -> Value {
    json!({
        "turn_token": meta.turn_token,
        "phase": meta.phase.as_str(),
        "mount_root": meta.mount_root,
        "inbox_dir": meta.inbox_dir,
        "turn_dir_name": meta.turn_dir_name,
        "baseline_turns": meta.baseline_turns,
        "driver": meta.driver,
        "window_id": meta.window_id,
        "snapshot_truncated": meta.snapshot_truncated,
    })
}

pub fn parse_handoff_meta_value(v: &Value) -> Result<HandoffStateMeta, String> {
    let obj = v
        .as_object()
        .ok_or_else(|| "handoff_v1 must be a JSON object".to_string())?;
    let req_str = |key: &str| -> Result<String, String> {
        let s = obj
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("handoff_v1 missing non-empty string '{key}'"))?;
        Ok(s.to_string())
    };
    let turn_token = req_str("turn_token")?;
    let phase_raw = req_str("phase")?;
    let phase = HandoffPhase::parse(&phase_raw)
        .ok_or_else(|| format!("handoff_v1 has invalid phase '{phase_raw}'"))?;
    let mount_root = PathBuf::from(req_str("mount_root")?);
    let inbox_dir = PathBuf::from(req_str("inbox_dir")?);
    let turn_dir_name = req_str("turn_dir_name")?;
    if !is_safe_single_segment_name(&turn_dir_name) {
        return Err(format!(
            "handoff_v1 has unsafe turn_dir_name '{turn_dir_name}'"
        ));
    }
    let driver = req_str("driver")?;
    let baseline_turns = match obj.get("baseline_turns") {
        None | Some(Value::Null) => None,
        Some(val) => {
            let n = val.as_u64().ok_or_else(|| {
                "handoff_v1.baseline_turns must be unsigned integer or null".to_string()
            })?;
            Some(n as usize)
        }
    };
    let window_id = match obj.get("window_id") {
        None | Some(Value::Null) => None,
        Some(val) => {
            let s = val
                .as_str()
                .ok_or_else(|| "handoff_v1.window_id must be string or null".to_string())?
                .trim();
            (!s.is_empty()).then(|| s.to_string())
        }
    };
    let snapshot_truncated = match obj.get("snapshot_truncated") {
        None | Some(Value::Null) => false,
        Some(val) => val
            .as_bool()
            .ok_or_else(|| "handoff_v1.snapshot_truncated must be boolean".to_string())?,
    };
    Ok(HandoffStateMeta {
        turn_token,
        phase,
        mount_root,
        inbox_dir,
        turn_dir_name,
        baseline_turns,
        driver,
        window_id,
        snapshot_truncated,
    })
}

/// Strictly read `"handoff_v1"` from `<P>-<T>.state.json`.
/// - Missing file or absent/`null` `"handoff_v1"` -> `Ok(None)` (legacy compatible).
/// - Corrupt JSON or malformed `"handoff_v1"` -> `Err(WEB_STATE_CORRUPT)` (never falls back to web polling).
pub fn read_handoff_meta_strict(path: &Path) -> Result<Option<HandoffStateMeta>, WebDriverError> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(path).map_err(|e| {
        WebDriverError::new(
            "WEB_STATE_CORRUPT",
            format!("failed reading state file '{}': {e}", path.display()),
        )
        .with_session(WebSessionState::FailedVerified, None, None)
    })?;
    let val: Value = serde_json::from_str(&raw).map_err(|e| {
        WebDriverError::new(
            "WEB_STATE_CORRUPT",
            format!("corrupt JSON in state file '{}': {e}", path.display()),
        )
        .with_session(WebSessionState::FailedVerified, None, None)
    })?;
    let Some(hv) = val.get("handoff_v1") else {
        return Ok(None);
    };
    if hv.is_null() {
        return Ok(None);
    }
    parse_handoff_meta_value(hv).map(Some).map_err(|reason| {
        WebDriverError::new(
            "WEB_STATE_CORRUPT",
            format!(
                "corrupt handoff_v1 metadata in '{}': {reason}",
                path.display()
            ),
        )
        .with_session(WebSessionState::FailedVerified, None, None)
    })
}

/// Read raw `"handoff_v1"` JSON value for preservation during non-handoff `write_session_state`.
pub(crate) fn read_raw_handoff_v1_value(path: &Path) -> Option<Value> {
    let raw = fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    val.get("handoff_v1").filter(|v| !v.is_null()).cloned()
}
