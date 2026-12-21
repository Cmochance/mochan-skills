//! Low-level `orca computer` AX ops for `Gemini.app` (`com.google.GeminiMacOS`) and lock-free
//! `web-wait` / in-flight `PreClick` / `SendUnconfirmed` recovery helpers.

use std::path::Path;
use std::time::Duration;

use serde_json::Value;

use crate::config::WebConfig;
use crate::file_hook::{
    DEFAULT_HANDOFF_REPORT_MAX_BYTES, FileHookWaitContext, FileHookWaitUiProbe,
    ParsedHandoffReport, handoff_partial_progress_bytes, resolve_validated_turn_dir,
    try_harvest_verified_handoff_file, wait_for_file_hook_report,
};
use crate::gemini_app_ax::{
    SidebarThreadLookup, find_node_label_by_index, is_forbidden_click_label, parse_gemini_app_frame,
};
use crate::orca_exec::{BrowserLockGuard, WebDriverError, WebSessionState, run_orca_json};
use crate::router::ReviewTier;
use crate::web_gemini::WebReviewOutcome;
use crate::web_state::{
    SessionState, now_epoch_secs, read_persisted_last_model, write_session_state_with_handoff,
};
use crate::web_state_handoff::{
    HandoffMetaAction, HandoffPhase, HandoffStateMeta, read_handoff_meta_strict,
};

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

/// Recover or wait on an existing `Gemini.app` handoff session (used by both `web-wait` and
/// same/cross-driver in-flight `web-review` re-entry).
pub fn wait_gemini_app_review_session(
    cfg: &WebConfig,
    spath: &Path,
    state: &mut SessionState,
    round: &str,
    tier: ReviewTier,
) -> Result<WebReviewOutcome, WebDriverError> {
    let Some(meta) = read_handoff_meta_strict(spath)? else {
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
    recover_or_wait_gemini_app_handoff(cfg, spath, state, round, tier, &meta)
}

pub(crate) fn recover_or_wait_gemini_app_handoff(
    cfg: &WebConfig,
    spath: &Path,
    state: &mut SessionState,
    round: &str,
    tier: ReviewTier,
    meta: &HandoffStateMeta,
) -> Result<WebReviewOutcome, WebDriverError> {
    let mount_folder_name = meta
        .mount_root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();
    let cu_session = format!("ar-gemini-app-{}-{}", state.project, state.task);
    let last_model = read_persisted_last_model(spath);
    let turn_dir = resolve_validated_turn_dir(&meta.inbox_dir, &meta.turn_dir_name)?;

    let mut effective_meta = meta.clone();
    if matches!(
        meta.phase,
        HandoffPhase::PreClick | HandoffPhase::SendUnconfirmed
    ) {
        let already_complete = matches!(
            try_harvest_verified_handoff_file(
                &turn_dir,
                &meta.turn_token,
                DEFAULT_HANDOFF_REPORT_MAX_BYTES,
            ),
            Ok(Some(ParsedHandoffReport::Complete { .. }))
        );
        if !already_complete {
            let probe = probe_gemini_app_ui_once(
                cfg,
                &state.project,
                &mount_folder_name,
                meta.window_id.as_deref(),
                &cu_session,
            );
            match probe {
                FileHookWaitUiProbe::Active {
                    approval_banner: Some(banner),
                    ..
                } => {
                    return Err(WebDriverError::new(
                        "WEB_INTERACTIVE_APPROVAL_REQUIRED",
                        format!("Gemini.app requires manual approval ('{banner}')"),
                    )
                    .with_session(
                        WebSessionState::FailedVerified,
                        Some(state.session_url.clone()),
                        state.browser_page_id.clone(),
                    ));
                }
                FileHookWaitUiProbe::Active {
                    has_stop,
                    cur_turns,
                    ..
                } => {
                    let turns_advanced =
                        matches!((meta.baseline_turns, cur_turns), (Some(b), Some(c)) if c > b);
                    if has_stop
                        || turns_advanced
                        || handoff_partial_progress_bytes(&turn_dir).is_some()
                    {
                        let _lock =
                            BrowserLockGuard::acquire(&cfg.state_dir, Duration::from_secs(60))?;
                        effective_meta.phase = HandoffPhase::SubmittedWaiting;
                        state.archive_action = None;
                        state.updated_at_epoch_secs = now_epoch_secs();
                        let _ = write_session_state_with_handoff(
                            spath,
                            state,
                            last_model.as_deref(),
                            HandoffMetaAction::Set(effective_meta.clone()),
                        );
                    } else {
                        return Err(WebDriverError::new(
                            "GEMINI_APP_SEND_UNCONFIRMED",
                            "previous Gemini.app submission click was unconfirmed and window appears idle; refusing to duplicate click",
                        )
                        .with_session(
                            WebSessionState::FailedVerified,
                            Some(state.session_url.clone()),
                            state.browser_page_id.clone(),
                        ));
                    }
                }
                FileHookWaitUiProbe::WindowNotFound | FileHookWaitUiProbe::TransientError(_) => {
                    if handoff_partial_progress_bytes(&turn_dir).is_none() {
                        return Err(WebDriverError::new(
                            "GEMINI_APP_SEND_UNCONFIRMED",
                            "previous Gemini.app submission click was unconfirmed and window state could not be verified; refusing to duplicate click",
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
