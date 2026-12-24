//! Cross-driver shared project & Gemini.app numbered-slot lease persistence with top-level
//! single-turn lock side fields (`pending_project`, `pending_turn_token`, `pending_driver`)
//! and ticket-level cross-round exclusive slot reservation (`reserved_project`, `reserved_task`,
//! `reserved_at_epoch_secs`), without modifying `PendingProjectTurn` or `ProjectThreadRecord`.

#[path = "project_lease_release.rs"]
mod release;
#[path = "project_lease_slots.rs"]
mod slots;

pub use release::{may_need_local_fast_path_slot_release, release_ticket_slot_reservation};
pub use slots::{
    SlotLeaseObservation, SlotLeaseStatus, collect_matching_lease_keys_for_slot,
    gemini_slot_lease_key, inspect_slot_lease_readonly, is_numbered_pool_slot,
    reclaim_and_classify_slot_lease_locked, release_gemini_app_slot_if_owned_with_token,
    reserve_gemini_app_slot_lease_locked,
};

use std::fs;
use std::path::Path;

use serde_json::{Value, json};

use crate::config::{SafariDriverConfig, atomic_write_private};
use crate::orca_exec::{WebDriverError, WebSessionState};
use crate::orca_snapshot::extract_url_slug;
use crate::project_thread::{
    PendingProjectTurn, ProjectThreadRecord, project_thread_file_path, read_project_thread,
    validate_project_thread_routing,
};
use crate::web_state::{now_epoch_secs, read_session_state, state_file_path};
use crate::web_state_handoff::gemini_app_thread_url;

pub const GEMINI_SLOT_LEASE_PREFIX: &str = "@gemini-slot--";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SlotReservationMeta {
    pub reserved_project: Option<String>,
    pub reserved_task: Option<String>,
    pub reserved_at_epoch_secs: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectLeaseSideFields {
    pub pending_project: Option<String>,
    pub pending_turn_token: Option<String>,
    pub pending_driver: Option<String>,
    pub reservation: SlotReservationMeta,
}

pub(super) fn corrupt_lease_err(msg: String) -> WebDriverError {
    WebDriverError::new("WEB_STATE_CORRUPT", msg).with_session(
        WebSessionState::FailedVerified,
        None,
        None,
    )
}

fn parse_opt_str_field(
    v: &Value,
    key: &str,
    path: &Path,
) -> Result<Option<String>, WebDriverError> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(val) => val
            .as_str()
            .map(|s| {
                let t = s.trim();
                (!t.is_empty()).then(|| t.to_string())
            })
            .ok_or_else(|| {
                corrupt_lease_err(format!(
                    "corrupt project thread '{}': field '{key}' must be string or null",
                    path.display()
                ))
            }),
    }
}

pub(super) fn read_lease_file_strict(
    state_dir: &Path,
    lease_key: &str,
) -> Result<Option<(ProjectThreadRecord, ProjectLeaseSideFields)>, WebDriverError> {
    let path = project_thread_file_path(state_dir, lease_key);
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(&path).map_err(|e| {
        corrupt_lease_err(format!(
            "failed reading project thread '{}': {e}",
            path.display()
        ))
    })?;
    let v: Value = serde_json::from_str(&raw).map_err(|e| {
        corrupt_lease_err(format!(
            "invalid JSON in project thread '{}': {e}",
            path.display()
        ))
    })?;
    if !v.is_object() {
        return Err(corrupt_lease_err(format!(
            "project thread '{}' must be a JSON object",
            path.display()
        )));
    }
    let rec = read_project_thread(state_dir, lease_key)
        .map_err(corrupt_lease_err)?
        .ok_or_else(|| {
            corrupt_lease_err(format!("project thread '{}' disappeared", path.display()))
        })?;
    let reserved_at = match v.get("reserved_at_epoch_secs") {
        None | Some(Value::Null) => None,
        Some(val) => Some(val.as_u64().ok_or_else(|| {
            corrupt_lease_err(format!(
                "corrupt project thread '{}': 'reserved_at_epoch_secs' must be unsigned integer or null",
                path.display()
            ))
        })?),
    };
    let side = ProjectLeaseSideFields {
        pending_project: parse_opt_str_field(&v, "pending_project", &path)?,
        pending_turn_token: parse_opt_str_field(&v, "pending_turn_token", &path)?,
        pending_driver: parse_opt_str_field(&v, "pending_driver", &path)?,
        reservation: SlotReservationMeta {
            reserved_project: parse_opt_str_field(&v, "reserved_project", &path)?,
            reserved_task: parse_opt_str_field(&v, "reserved_task", &path)?,
            reserved_at_epoch_secs: reserved_at,
        },
    };
    Ok(Some((rec, side)))
}

/// Read full lease side fields (single-turn lock + cross-round reservation) strictly.
pub fn read_project_lease_full_side_fields(
    state_dir: &Path,
    lease_key: &str,
) -> Result<ProjectLeaseSideFields, WebDriverError> {
    Ok(read_lease_file_strict(state_dir, lease_key)?
        .map(|(_, s)| s)
        .unwrap_or_default())
}

/// Read optional top-level `"pending_turn_token"` and `"pending_driver"` side fields from
/// `<project>.project-thread.json`.
pub fn read_project_lease_side_fields(
    state_dir: &Path,
    project: &str,
) -> Result<(Option<String>, Option<String>), String> {
    let path = project_thread_file_path(state_dir, project);
    if !path.exists() {
        return Ok((None, None));
    }
    let raw = fs::read_to_string(&path)
        .map_err(|e| format!("failed to read project thread '{}': {e}", path.display()))?;
    let v: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("invalid JSON in project thread '{}': {e}", path.display()))?;
    let opt = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    };
    Ok((opt("pending_turn_token"), opt("pending_driver")))
}

/// Atomically persist `<lease_key>.project-thread.json` with all lease side fields.
/// Whenever `rec.pending_turn.is_none()`, `pending_project`, `pending_turn_token`, and
/// `pending_driver` are unconditionally cleared to `null`; `reserved_*` follows `side.reservation`.
pub fn write_project_thread_with_full_lease_meta(
    state_dir: &Path,
    lease_key: &str,
    rec: &ProjectThreadRecord,
    side: &ProjectLeaseSideFields,
) -> Result<(), String> {
    let path = project_thread_file_path(state_dir, lease_key);
    let pending_json = rec.pending_turn.as_ref().map(|p| {
        json!({
            "task": p.task,
            "round": p.round,
            "thread_tag": p.thread_tag,
            "turn_marker": p.turn_marker,
            "baseline_count": p.baseline_count,
            "submitted_at_epoch_secs": p.submitted_at_epoch_secs,
        })
    });
    let (eff_proj, eff_tok, eff_drv) = if rec.pending_turn.is_some() {
        (
            side.pending_project.as_deref(),
            side.pending_turn_token.as_deref(),
            side.pending_driver.as_deref(),
        )
    } else {
        (None, None, None)
    };
    let val = json!({
        "project": rec.project,
        "session_url": rec.session_url,
        "browser_page_id": rec.browser_page_id,
        "mode": rec.mode,
        "pinned_title": rec.pinned_title,
        "known_turn_count": rec.known_turn_count,
        "safari_app_url": rec.safari_app_url,
        "safari_account": rec.safari_account,
        "pending_turn": pending_json,
        "pending_project": eff_proj,
        "pending_turn_token": eff_tok,
        "pending_driver": eff_drv,
        "reserved_project": side.reservation.reserved_project,
        "reserved_task": side.reservation.reserved_task,
        "reserved_at_epoch_secs": side.reservation.reserved_at_epoch_secs,
        "updated_at_epoch_secs": rec.updated_at_epoch_secs,
    });
    let text = serde_json::to_string_pretty(&val)
        .map_err(|e| format!("failed to serialize project thread: {e}"))?;
    atomic_write_private(&path, text.as_bytes())
}

/// Atomically persist `<project>.project-thread.json` together with top-level `"pending_turn_token"`
/// and `"pending_driver"` side fields (backward-compatible wrapper preserving any reservation).
pub fn write_project_thread_with_lease_meta(
    state_dir: &Path,
    rec: &ProjectThreadRecord,
    pending_turn_token: Option<&str>,
    pending_driver: Option<&str>,
) -> Result<(), String> {
    let existing_res = read_project_lease_full_side_fields(state_dir, &rec.project)
        .map(|s| s.reservation)
        .unwrap_or_default();
    let side = ProjectLeaseSideFields {
        pending_project: rec.pending_turn.as_ref().and_then(|_| {
            (!rec.project.starts_with(GEMINI_SLOT_LEASE_PREFIX)).then(|| rec.project.clone())
        }),
        pending_turn_token: pending_turn_token.map(ToOwned::to_owned),
        pending_driver: pending_driver.map(ToOwned::to_owned),
        reservation: existing_res,
    };
    write_project_thread_with_full_lease_meta(state_dir, &rec.project, rec, &side)
}

fn check_pending_turn_busy(
    state_dir: &Path,
    project: &str,
    task: &str,
    round: &str,
    rec_opt: &mut Option<ProjectThreadRecord>,
) -> Result<(), WebDriverError> {
    if let Some(ref mut rec) = *rec_opt
        && let Some(ref pending) = rec.pending_turn
    {
        let same_turn = pending.task == task && pending.round.eq_ignore_ascii_case(round);
        if !same_turn {
            let other_path = state_file_path(state_dir, project, &pending.task);
            let other_still_active = match read_session_state(&other_path) {
                Ok(st) => st.in_progress,
                Err(_) => true,
            };
            if other_still_active {
                return Err(WebDriverError::new(
                    "WEB_PROJECT_THREAD_BUSY",
                    format!(
                        "shared project thread '{project}' has unharvested in-progress turn '{}/{}'; run `ar-route web-wait --project {project} --task {}` first",
                        pending.task, pending.round, pending.task
                    ),
                )
                .with_session(
                    WebSessionState::NotStarted,
                    (!rec.session_url.is_empty()).then(|| rec.session_url.clone()),
                    rec.browser_page_id.clone(),
                ));
            }
            rec.pending_turn = None;
            rec.updated_at_epoch_secs = now_epoch_secs();
            let _ = write_project_thread_with_lease_meta(state_dir, rec, None, None);
        }
    }
    Ok(())
}

fn scan_state_dir_for_active_shared_task(
    state_dir: &Path,
    project: &str,
    task: &str,
    rec_opt: Option<&ProjectThreadRecord>,
) -> Result<(), WebDriverError> {
    let rec_slug = rec_opt
        .map(|r| extract_url_slug(&r.session_url))
        .unwrap_or_default();
    let ga_url = gemini_app_thread_url(project);
    if let Ok(entries) = fs::read_dir(state_dir) {
        for ent in entries.flatten() {
            let p = ent.path();
            if !p
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".state.json"))
            {
                continue;
            }
            if let Ok(st) = read_session_state(&p)
                && st.project == project
                && st.task != task
                && st.in_progress
                && !st.archived
            {
                let same_shared = (!rec_slug.is_empty()
                    && extract_url_slug(&st.session_url) == rec_slug)
                    || st.session_url == ga_url
                    || st
                        .last_mode
                        .as_deref()
                        .is_some_and(|m| m.eq_ignore_ascii_case("Tasks"));
                if same_shared {
                    return Err(WebDriverError::new(
                        "WEB_PROJECT_THREAD_BUSY",
                        format!(
                            "shared project thread '{project}' is actively used by in-progress task '{}'; harvest it via `web-wait` first",
                            st.task
                        ),
                    )
                    .with_session(
                        WebSessionState::NotStarted,
                        Some(st.session_url),
                        st.browser_page_id,
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Cross-driver busy check: checks `pending_turn` and active `state_dir/*.state.json` turns BEFORE
/// driver-specific routing checks, returning `WEB_PROJECT_THREAD_BUSY` with zero UI calls when
/// another task/round holds the project thread on ANY driver (Safari or Gemini.app).
pub fn check_project_lease_busy_cross_driver(
    state_dir: &Path,
    project: &str,
    task: &str,
    round: &str,
) -> Result<Option<ProjectThreadRecord>, WebDriverError> {
    let mut rec_opt = read_project_thread(state_dir, project).map_err(|e| {
        WebDriverError::new("STATE_READ_ERROR", e).with_session(
            WebSessionState::NotStarted,
            None,
            None,
        )
    })?;
    check_pending_turn_busy(state_dir, project, task, round, &mut rec_opt)?;
    scan_state_dir_for_active_shared_task(state_dir, project, task, rec_opt.as_ref())?;
    Ok(rec_opt)
}

/// Safari pre-submit lease check: checks active `pending_turn` cross-driver `BUSY` first, validates
/// Safari slot/account routing when non-empty web routing is present, then scans `state_dir` for
/// any unrecorded active shared turn, and returns `Ok(None)` for idle pure-`Gemini.app` records.
pub fn check_safari_project_lease_before_submit(
    state_dir: &Path,
    project: &str,
    task: &str,
    round: &str,
    scfg: &SafariDriverConfig,
) -> Result<Option<ProjectThreadRecord>, WebDriverError> {
    let mut rec_opt = read_project_thread(state_dir, project).map_err(|e| {
        WebDriverError::new("STATE_READ_ERROR", e).with_session(
            WebSessionState::NotStarted,
            None,
            None,
        )
    })?;
    check_pending_turn_busy(state_dir, project, task, round, &mut rec_opt)?;
    if let Some(ref rec) = rec_opt
        && (!rec.session_url.trim().is_empty() || !rec.safari_app_url.trim().is_empty())
    {
        validate_project_thread_routing(rec, project, scfg)?;
    }
    scan_state_dir_for_active_shared_task(state_dir, project, task, rec_opt.as_ref())?;
    let Some(rec) = rec_opt else {
        return Ok(None);
    };
    if rec.session_url.trim().is_empty() && rec.safari_app_url.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(rec))
}

/// Reserve the shared project lease for a `Gemini.app` turn (legacy un-suffixed helper).
pub fn reserve_gemini_app_project_lease(
    state_dir: &Path,
    project: &str,
    pending: PendingProjectTurn,
    turn_token: &str,
    page_id: &str,
) -> Result<(), WebDriverError> {
    let mut rec = read_project_thread(state_dir, project)
        .ok()
        .flatten()
        .unwrap_or_else(|| ProjectThreadRecord {
            project: project.to_string(),
            session_url: String::new(),
            browser_page_id: Some(page_id.to_string()),
            mode: "Tasks".to_string(),
            pinned_title: project.to_string(),
            known_turn_count: pending.baseline_count,
            safari_app_url: String::new(),
            safari_account: None,
            pending_turn: None,
            updated_at_epoch_secs: now_epoch_secs(),
        });
    rec.known_turn_count = rec.known_turn_count.max(pending.baseline_count);
    rec.pending_turn = Some(pending);
    rec.updated_at_epoch_secs = now_epoch_secs();
    write_project_thread_with_lease_meta(state_dir, &rec, Some(turn_token), Some("gemini-app"))
        .map_err(|e| WebDriverError::new("STATE_WRITE_ERROR", e))
}

/// Release `pending_turn` and top-level lease side fields ONLY when owned by `(task, round)` AND
/// matching `expected_token` (whenever a `"pending_turn_token"` is stored on disk).
pub fn release_project_turn_if_owned_with_token(
    state_dir: &Path,
    project: &str,
    task: &str,
    round: &str,
    expected_token: Option<&str>,
    new_known_count: Option<usize>,
) {
    release_gemini_app_slot_if_owned_with_token(
        state_dir,
        project,
        project,
        task,
        round,
        expected_token,
        new_known_count,
        false,
    );
}
