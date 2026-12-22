//! Low-level `orca computer` AX ops for `Gemini.app` (`com.google.GeminiMacOS`) and lock-free
//! `web-wait` / in-flight `PreClick` / `SendUnconfirmed` recovery helpers.

use std::path::Path;
use std::time::Duration;

use serde_json::Value;

use crate::bundle::{
    BundleError, BundleRequest, DEFAULT_FILE_HOOK_SNAPSHOT_BYTES, assemble_verified_bundle_markdown,
};
use crate::config::WebConfig;
use crate::diff::DiffSummary;
use crate::file_hook::{
    FileHookWaitContext, FileHookWaitUiProbe, handoff_partial_progress_bytes,
    resolve_validated_turn_dir, wait_for_file_hook_report,
};
use crate::file_hook_wait::{
    PromoteOutcome, UnconfirmedCheckOutcome, inspect_or_harvest_unconfirmed_locked,
    mark_approval_required_locked, promote_preclick_to_submitted_waiting_locked,
};
use crate::gemini_app_ax::{
    GeminiAppFrame, SidebarThreadLookup, find_node_label_by_index, is_forbidden_click_label,
    parse_gemini_app_frame,
};
use crate::gemini_app_driver::{GeminiAppDriveCall, drive_gemini_app_review_with_overrides};
use crate::orca_exec::{BrowserLockGuard, WebDriverError, WebSessionState, run_orca_json};
use crate::router::ReviewTier;
use crate::scanner::StaticScanResult;
use crate::web_gemini::{
    WebFailureOutcome, WebReviewOutcome, WebReviewOverrides, WebReviewRequest,
};
use crate::web_state::{
    SessionState, handle_web_failure, now_epoch_secs, read_persisted_last_model,
    read_session_state, state_file_path, write_session_state,
};
use crate::web_state_handoff::{HandoffPhase, HandoffStateMeta, read_handoff_meta_strict};

pub const GEMINI_APP_BUNDLE_ID: &str = "com.google.GeminiMacOS";

pub(crate) fn find_gemini_app_window(
    cfg: &WebConfig,
    project: &str,
    preferred_wid: Option<&str>,
) -> Result<String, WebDriverError> {
    let val = run_orca_json(
        &cfg.orca_bin,
        &[
            "computer",
            "list-windows",
            "--app",
            GEMINI_APP_BUNDLE_ID,
            "--json",
        ],
        None,
    )
    .map_err(|e| {
        WebDriverError::new(
            "GEMINI_APP_WINDOW_NOT_FOUND",
            format!("failed listing Gemini.app windows: {}", e.message),
        )
        .with_session(WebSessionState::NotStarted, None, None)
    })?;

    let windows = val
        .pointer("/result/windows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let wid_str = |w: &Value| -> Option<String> {
        w.get("id")
            .and_then(|v| {
                v.as_u64()
                    .map(|n| n.to_string())
                    .or_else(|| v.as_str().map(ToOwned::to_owned))
            })
            .filter(|s| !s.trim().is_empty())
    };

    if let Some(want) = preferred_wid.map(str::trim).filter(|s| !s.is_empty()) {
        for w in &windows {
            if wid_str(w).as_deref() == Some(want) {
                return Ok(want.to_string());
            }
        }
        return Err(WebDriverError::new(
            "GEMINI_APP_WINDOW_NOT_FOUND",
            format!(
                "bound Gemini.app window id '{want}' is no longer open; refusing to switch to another window"
            ),
        )
        .with_session(
            WebSessionState::FailedVerified,
            None,
            Some(format!("gemini-app:{want}")),
        ));
    }

    let proj_lower = project.trim().to_ascii_lowercase();
    if !proj_lower.is_empty() {
        for w in &windows {
            let title = w
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if title.contains(&proj_lower)
                && let Some(id) = wid_str(w)
            {
                return Ok(id);
            }
        }
    }

    for w in &windows {
        if let Some(id) = wid_str(w) {
            return Ok(id);
        }
    }

    Err(WebDriverError::new(
        "GEMINI_APP_WINDOW_NOT_FOUND",
        format!("no open Gemini.app ({GEMINI_APP_BUNDLE_ID}) window found"),
    )
    .with_session(WebSessionState::NotStarted, None, None))
}

pub(crate) fn capture_gemini_app_state(
    cfg: &WebConfig,
    wid: &str,
    session_label: &str,
) -> Result<Value, WebDriverError> {
    run_orca_json(
        &cfg.orca_bin,
        &[
            "computer",
            "get-app-state",
            "--app",
            GEMINI_APP_BUNDLE_ID,
            "--window-id",
            wid,
            "--session",
            session_label,
            "--no-screenshot",
            "--json",
        ],
        None,
    )
}

pub(crate) fn click_gemini_app_checked(
    cfg: &WebConfig,
    wid: &str,
    session_label: &str,
    snapshot_val: &Value,
    element_index: u64,
) -> Result<(), WebDriverError> {
    let Some(raw_label) = find_node_label_by_index(snapshot_val, element_index) else {
        return Err(WebDriverError::new(
            "GEMINI_APP_FORBIDDEN_CLICK_TARGET",
            format!("refusing click on unknown element index {element_index}"),
        )
        .with_session(
            WebSessionState::NotStarted,
            None,
            Some(format!("gemini-app:{wid}")),
        ));
    };
    if is_forbidden_click_label(&raw_label) {
        return Err(WebDriverError::new(
            "GEMINI_APP_FORBIDDEN_CLICK_TARGET",
            format!("refusing forbidden Gemini.app click target '{raw_label}'"),
        )
        .with_session(
            WebSessionState::NotStarted,
            None,
            Some(format!("gemini-app:{wid}")),
        ));
    }

    let idx_str = element_index.to_string();
    let _ = run_orca_json(
        &cfg.orca_bin,
        &[
            "computer",
            "click",
            "--app",
            GEMINI_APP_BUNDLE_ID,
            "--window-id",
            wid,
            "--session",
            session_label,
            "--element-index",
            &idx_str,
            "--no-screenshot",
            "--json",
        ],
        None,
    )?;
    Ok(())
}

pub(crate) fn probe_gemini_app_ui_once(
    cfg: &WebConfig,
    project: &str,
    mount_folder_name: &str,
    preferred_wid: Option<&str>,
    session_label: &str,
) -> FileHookWaitUiProbe {
    let Ok(wid) = find_gemini_app_window(cfg, project, preferred_wid) else {
        return FileHookWaitUiProbe::WindowNotFound;
    };
    let state_val = match capture_gemini_app_state(cfg, &wid, session_label) {
        Ok(v) => v,
        Err(e) => {
            if e.message.to_ascii_lowercase().contains("window_not_found")
                || e.message.to_ascii_lowercase().contains("window not found")
            {
                return FileHookWaitUiProbe::WindowNotFound;
            }
            return FileHookWaitUiProbe::TransientError(e.message);
        }
    };
    let frame = parse_gemini_app_frame(&state_val, project, mount_folder_name, "");
    let on_target_thread = matches!(
        frame.sidebar_match,
        SidebarThreadLookup::Found(ref m) if m.is_selected
    );
    FileHookWaitUiProbe::Active {
        has_stop: frame.has_stop,
        approval_banner: frame.approval_banner,
        on_target_thread,
        cur_turns: frame.turn_count,
    }
}

/// Read `(SessionState, Option<HandoffStateMeta>)` consistently while the caller ALREADY holds
/// `BrowserLockGuard`. Verifies `(project, task)` identity and fails strictly with
/// `WEB_STATE_CORRUPT` when an in-progress `gemini-app://` state is missing `handoff_v1`.
pub(crate) fn read_consistent_session_and_handoff_unlocked(
    spath: &Path,
    expected_project: &str,
    expected_task: &str,
) -> Result<Option<(SessionState, Option<HandoffStateMeta>)>, WebDriverError> {
    if !spath.exists() {
        return Ok(None);
    }
    let handoff_meta = read_handoff_meta_strict(spath)?;
    let state = read_session_state(spath).map_err(|e| {
        WebDriverError::new("WEB_STATE_CORRUPT", e).with_session(
            WebSessionState::FailedVerified,
            None,
            None,
        )
    })?;
    if state.project != expected_project || state.task != expected_task {
        return Err(WebDriverError::new(
            "WEB_STATE_CORRUPT",
            format!(
                "state file identity '{}/{}' does not match expected '{}/{}'",
                state.project, state.task, expected_project, expected_task
            ),
        )
        .with_session(
            WebSessionState::FailedVerified,
            Some(state.session_url),
            state.browser_page_id,
        ));
    }
    if state.in_progress
        && !state.archived
        && state.session_url.starts_with("gemini-app://")
        && handoff_meta.is_none()
    {
        return Err(WebDriverError::new(
            "WEB_STATE_CORRUPT",
            "in-progress Gemini.app session state is missing required handoff_v1 metadata",
        )
        .with_session(
            WebSessionState::FailedVerified,
            Some(state.session_url),
            state.browser_page_id,
        ));
    }
    Ok(Some((state, handoff_meta)))
}

/// Lock-protected variant of `read_consistent_session_and_handoff_unlocked` for callers that do
/// not currently hold `BrowserLockGuard`.
pub(crate) fn read_consistent_session_and_handoff_locked(
    state_dir: &Path,
    spath: &Path,
    expected_project: &str,
    expected_task: &str,
) -> Result<Option<(SessionState, Option<HandoffStateMeta>)>, WebDriverError> {
    let _lock = BrowserLockGuard::acquire(state_dir, Duration::from_secs(60))?;
    read_consistent_session_and_handoff_unlocked(spath, expected_project, expected_task)
}

/// Recover or wait on an existing `Gemini.app` handoff session (used by `web-wait` and public callers).
pub fn wait_gemini_app_review_session(
    cfg: &WebConfig,
    spath: &Path,
    state: &mut SessionState,
    round: &str,
    tier: ReviewTier,
) -> Result<WebReviewOutcome, WebDriverError> {
    let Some((disk_state, meta_opt)) = read_consistent_session_and_handoff_locked(
        &cfg.state_dir,
        spath,
        &state.project,
        &state.task,
    )?
    else {
        return Err(WebDriverError::new(
            "WEB_STATE_CORRUPT",
            format!(
                "saved Gemini.app session state '{}' disappeared",
                spath.display()
            ),
        )
        .with_session(
            WebSessionState::FailedVerified,
            Some(state.session_url.clone()),
            state.browser_page_id.clone(),
        ));
    };
    *state = disk_state;
    let Some(meta) = meta_opt else {
        return Err(WebDriverError::new(
            "WEB_STATE_CORRUPT",
            "Gemini.app session state is missing required handoff_v1 metadata",
        )
        .with_session(
            WebSessionState::FailedVerified,
            Some(state.session_url.clone()),
            state.browser_page_id.clone(),
        ));
    };
    wait_gemini_app_review_session_with_meta(cfg, spath, state, round, tier, &meta)
}

pub(crate) fn wait_gemini_app_review_session_with_meta(
    cfg: &WebConfig,
    spath: &Path,
    state: &mut SessionState,
    round: &str,
    tier: ReviewTier,
    meta: &HandoffStateMeta,
) -> Result<WebReviewOutcome, WebDriverError> {
    recover_or_wait_gemini_app_handoff(cfg, spath, state, round, tier, meta)
}

pub(crate) fn recover_or_wait_gemini_app_handoff(
    cfg: &WebConfig,
    spath: &Path,
    state: &mut SessionState,
    round: &str,
    tier: ReviewTier,
    meta: &HandoffStateMeta,
) -> Result<WebReviewOutcome, WebDriverError> {
    let last_model = read_persisted_last_model(spath);
    let mut effective_meta = meta.clone();
    let mount_folder_name = effective_meta
        .mount_root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();
    let cu_session = format!("ar-gemini-app-{}-{}", state.project, state.task);
    let turn_dir =
        resolve_validated_turn_dir(&effective_meta.inbox_dir, &effective_meta.turn_dir_name)?;

    if matches!(
        effective_meta.phase,
        HandoffPhase::PreClick | HandoffPhase::SendUnconfirmed
    ) {
        let ctx = FileHookWaitContext {
            project: &state.project,
            task: &state.task,
            round,
            tier,
            thread_tag: &state.thread_tag,
            bundle_path: state.bundle_path.clone(),
            last_model: last_model.as_deref(),
        };
        match inspect_or_harvest_unconfirmed_locked(cfg, spath, &ctx, &effective_meta, &turn_dir)? {
            UnconfirmedCheckOutcome::Completed(out) => return Ok(out),
            UnconfirmedCheckOutcome::AlreadyAdvanced(pair) => {
                let (new_st, new_meta) = *pair;
                *state = new_st;
                effective_meta = new_meta;
            }
            UnconfirmedCheckOutcome::StillUnconfirmed => {
                let probe = probe_gemini_app_ui_once(
                    cfg,
                    &state.project,
                    &mount_folder_name,
                    effective_meta.window_id.as_deref(),
                    &cu_session,
                );
                if let FileHookWaitUiProbe::Active {
                    on_target_thread: true,
                    approval_banner: Some(banner),
                    ..
                } = probe
                {
                    return mark_approval_required_locked(
                        cfg,
                        spath,
                        &ctx,
                        &effective_meta,
                        &turn_dir,
                        &banner,
                    );
                }

                let confirmed = handoff_partial_progress_bytes(&turn_dir).is_some()
                    || matches!(
                        probe,
                        FileHookWaitUiProbe::Active {
                            on_target_thread: true,
                            has_stop,
                            cur_turns,
                            ..
                        } if has_stop
                            || matches!(
                                (effective_meta.baseline_turns, cur_turns),
                                (Some(b), Some(c)) if c > b
                            )
                    );

                if confirmed {
                    match promote_preclick_to_submitted_waiting_locked(
                        cfg,
                        spath,
                        &ctx,
                        &effective_meta,
                        &turn_dir,
                    )? {
                        PromoteOutcome::Completed(out) => return Ok(out),
                        PromoteOutcome::Promoted(pair) => {
                            let (new_st, new_meta) = *pair;
                            *state = new_st;
                            effective_meta = new_meta;
                        }
                    }
                } else {
                    // Re-check disk inside lock before concluding SendUnconfirmed: another waiter
                    // may have already completed or promoted the turn during our lock-free probe!
                    match inspect_or_harvest_unconfirmed_locked(
                        cfg,
                        spath,
                        &ctx,
                        &effective_meta,
                        &turn_dir,
                    )? {
                        UnconfirmedCheckOutcome::Completed(out) => return Ok(out),
                        UnconfirmedCheckOutcome::AlreadyAdvanced(pair) => {
                            let (new_st, new_meta) = *pair;
                            *state = new_st;
                            effective_meta = new_meta;
                        }
                        UnconfirmedCheckOutcome::StillUnconfirmed => {
                            return Err(WebDriverError::new(
                                "GEMINI_APP_SEND_UNCONFIRMED",
                                "previous Gemini.app submission click was unconfirmed and target thread shows no active turn; refusing to duplicate click",
                            )
                            .with_session(
                                WebSessionState::FailedVerified,
                                Some(state.session_url.clone()),
                                state.browser_page_id.clone(),
                            ));
                        }
                    }
                }
            }
        }
    }

    let ctx = FileHookWaitContext {
        project: &state.project,
        task: &state.task,
        round,
        tier,
        thread_tag: &state.thread_tag,
        bundle_path: state.bundle_path.clone(),
        last_model: last_model.as_deref(),
    };
    let pref_wid = effective_meta.window_id.clone();
    let proj_name = state.project.clone();
    wait_for_file_hook_report(cfg, spath, &ctx, &effective_meta, None, || {
        probe_gemini_app_ui_once(
            cfg,
            &proj_name,
            &mount_folder_name,
            pref_wid.as_deref(),
            &cu_session,
        )
    })
}

/// Lock-safe R1 pre-submit failure marker for `Gemini.app`: acquires `BrowserLockGuard`, re-reads
/// disk state, and ONLY clears `last_round_succeeded` when the state is NOT in-progress, its
/// `handoff_v1.turn_token` still matches `pre_observed_token`, and its phase is not `Completed`.
pub fn maybe_mark_gemini_app_pre_submit_r1_failed_locked(
    state_dir: &Path,
    spath: &Path,
    pre_observed_token: Option<&str>,
) {
    let Ok(_lock) = BrowserLockGuard::acquire(state_dir, Duration::from_secs(60)) else {
        return;
    };
    if !spath.exists() {
        return;
    }
    let Ok(disk_hm) = read_handoff_meta_strict(spath) else {
        return;
    };
    let Ok(mut disk_st) = read_session_state(spath) else {
        return;
    };
    if disk_st.in_progress
        || disk_hm.as_ref().map(|m| m.turn_token.as_str()) != pre_observed_token
        || disk_hm
            .as_ref()
            .is_some_and(|m| m.phase == HandoffPhase::Completed)
    {
        return;
    }
    disk_st.last_round_succeeded = false;
    disk_st.updated_at_epoch_secs = now_epoch_secs();
    let _ = write_session_state(spath, &disk_st);
}

pub(crate) fn resolve_effective_model(
    cfg: &WebConfig,
    round: &str,
    overrides: &WebReviewOverrides,
) -> String {
    let is_r1 = round.trim().is_empty() || round.trim().eq_ignore_ascii_case("R1");
    overrides
        .model_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            if !is_r1 {
                overrides
                    .r2_model_from_config
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
            } else {
                None
            }
        })
        .unwrap_or_else(|| cfg.gemini_model.clone())
}

pub(crate) fn verify_five_way_same_frame(
    frame: &GeminiAppFrame,
    project: &str,
    mount_folder_name: &str,
    effective_model: &str,
    page_id: &str,
    url: &str,
) -> Result<u64, WebDriverError> {
    let err = |code: &'static str, state: WebSessionState, msg: String| {
        WebDriverError::new(code, msg).with_session(
            state,
            Some(url.to_string()),
            Some(page_id.to_string()),
        )
    };
    if let Some(ref banner) = frame.approval_banner {
        return Err(err(
            "WEB_INTERACTIVE_APPROVAL_REQUIRED",
            WebSessionState::FailedVerified,
            format!("Gemini.app displays an approval prompt ('{banner}') before submit"),
        ));
    }
    match &frame.sidebar_match {
        SidebarThreadLookup::Found(m) if m.is_selected => {}
        SidebarThreadLookup::Found(_) => {
            return Err(err(
                "WEB_PROJECT_THREAD_OWNERSHIP_LOST",
                WebSessionState::NotStarted,
                format!(
                    "Gemini.app sidebar project thread '{project}' is no longer selected before submit"
                ),
            ));
        }
        SidebarThreadLookup::NotFound => {
            return Err(err(
                "WEB_PROJECT_THREAD_NOT_FOUND",
                WebSessionState::NotStarted,
                format!("Gemini.app sidebar project thread '{project}' disappeared before submit"),
            ));
        }
        SidebarThreadLookup::Ambiguous(_) => {
            return Err(err(
                "WEB_PROJECT_THREAD_AMBIGUOUS",
                WebSessionState::NotStarted,
                format!(
                    "multiple sidebar threads named '{project}' found in Gemini.app All section"
                ),
            ));
        }
    }
    if frame.mounted_folder_idx.is_none() {
        return Err(err(
            "GEMINI_APP_FOLDER_NOT_MOUNTED",
            WebSessionState::NotStarted,
            format!("mounted folder chip '{mount_folder_name}' disappeared before Submit click"),
        ));
    }
    if !frame.model_matches {
        return Err(err(
            "GEMINI_APP_MODEL_UNAVAILABLE",
            WebSessionState::NotStarted,
            format!("Gemini.app model drifted away from '{effective_model}' before Submit click"),
        ));
    }
    frame.submit_idx.ok_or_else(|| {
        err(
            "GEMINI_APP_SEND_CLICK_FAILED",
            WebSessionState::NotStarted,
            "Gemini.app Submit button is missing or disabled in pre-click frame".to_string(),
        )
    })
}

/// Top-level `web-review` orchestration entry for `BrowserDriver::GeminiApp`: builds the
/// sanitized local snapshot (zero Drive writes), validates `mount_root`, drives or recovers the
/// turn, and routes failures through lock-safe pre-submit marking (never marking recovery exits).
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_gemini_app_web_review_request(
    cfg: &WebConfig,
    req: &WebReviewRequest,
    overrides: &WebReviewOverrides,
    repo_canon: &Path,
    raw_diff: &str,
    summary: &DiffSummary,
    scan: &StaticScanResult,
) -> Result<WebReviewOutcome, Box<WebFailureOutcome>> {
    let snap_req = BundleRequest {
        repo: repo_canon.to_path_buf(),
        source: req.source.clone(),
        project: req.project.clone(),
        task: req.task.clone(),
        round: req.round.clone(),
        tier_override: req.tier_override,
        contract_file: req.contract_file.clone(),
        max_bundle_bytes: overrides
            .max_bundle_bytes
            .unwrap_or(DEFAULT_FILE_HOOK_SNAPSHOT_BYTES),
    };
    let verified_snap =
        match assemble_verified_bundle_markdown(&snap_req, repo_canon, raw_diff, summary, scan) {
            Ok(s) => s,
            Err(BundleError::SecretDetected { details }) => {
                return Err(WebFailureOutcome::plain(
                    3,
                    format!(
                        "hardcoded secret detected; aborting review snapshot: {}",
                        details.join("; ")
                    ),
                ));
            }
            Err(BundleError::Other(msg)) => return Err(WebFailureOutcome::plain(1, msg)),
        };
    let Some(mount_root) = overrides.mount_root_override.as_deref() else {
        return handle_web_failure(
            cfg,
            req.allow_local_fallback,
            verified_snap.tier,
            None,
            WebDriverError::new(
                "WEB_MOUNT_ROOT_MISMATCH",
                "missing mount_root configuration (--mount-root or config 'mount_root') for gemini-app file-hook",
            )
            .with_session(WebSessionState::NotStarted, None, None),
        );
    };
    let default_inbox = mount_root.join(".adaptive-review-handoff");
    let inbox_dir = overrides
        .handoff_inbox_dir_override
        .as_deref()
        .unwrap_or(default_inbox.as_path());
    match drive_gemini_app_review_with_overrides(
        cfg,
        req,
        overrides,
        repo_canon,
        &verified_snap,
        mount_root,
        inbox_dir,
    ) {
        GeminiAppDriveCall::InflightRecovery(Ok(outcome))
        | GeminiAppDriveCall::NewSubmission {
            result: Ok(outcome),
            ..
        } => Ok(outcome),
        GeminiAppDriveCall::InflightRecovery(Err(err)) => {
            handle_web_failure(cfg, req.allow_local_fallback, verified_snap.tier, None, err)
        }
        GeminiAppDriveCall::NewSubmission {
            pre_observed_token,
            result: Err(err),
        } => {
            if req.round.eq_ignore_ascii_case("R1")
                && err.session_state != WebSessionState::StillRunning
                && !matches!(
                    err.code,
                    "GEMINI_APP_SEND_UNCONFIRMED"
                        | "WEB_INTERACTIVE_APPROVAL_REQUIRED"
                        | "GEMINI_APP_STATE_WRITE_ERROR"
                )
            {
                let spath = state_file_path(&cfg.state_dir, &req.project, &req.task);
                maybe_mark_gemini_app_pre_submit_r1_failed_locked(
                    &cfg.state_dir,
                    &spath,
                    pre_observed_token.as_deref(),
                );
            }
            handle_web_failure(cfg, req.allow_local_fallback, verified_snap.tier, None, err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web_state::write_session_state_clearing_handoff;

    #[test]
    fn consistent_read_rejects_inflight_gemini_app_missing_handoff_and_identity_mismatch() {
        let dir = std::env::temp_dir().join(format!("ar-ga-wait-unit-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let spath = dir.join("proj-T1.state.json");
        let st = SessionState {
            project: "proj".to_string(),
            task: "T1".to_string(),
            session_url: "gemini-app://thread/proj".to_string(),
            thread_tag: "[Review:proj:T1]".to_string(),
            browser_page_id: Some("gemini-app:1".to_string()),
            last_round: "R1".to_string(),
            updated_at_epoch_secs: 1,
            archived: false,
            archive_action: None,
            in_progress: true,
            last_round_succeeded: false,
            baseline_count: 0,
            baseline_last_text: String::new(),
            tier: Some("standard".to_string()),
            bundle_path: None,
            last_mode: Some("Tasks".to_string()),
            safari_app_url: None,
            safari_account: None,
        };
        write_session_state_clearing_handoff(&spath, &st, None).unwrap();
        let e1 = read_consistent_session_and_handoff_unlocked(&spath, "proj", "T1").unwrap_err();
        assert_eq!(e1.code, "WEB_STATE_CORRUPT");
        let e2 = read_consistent_session_and_handoff_unlocked(&spath, "other", "T1").unwrap_err();
        assert_eq!(e2.code, "WEB_STATE_CORRUPT");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
