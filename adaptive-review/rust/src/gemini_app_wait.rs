//! Low-level `orca computer` AX ops for `Gemini.app` (`com.google.GeminiMacOS`) and lock-free
//! `web-wait` / in-flight `PreClick` / `SendUnconfirmed` recovery helpers with pre-mounted
//! `TriSourceWakeupWatcher` handoff.

#[path = "gemini_app_orchestrate.rs"]
mod orchestrate;

use std::path::Path;
use std::time::Duration;

use serde_json::Value;

use crate::config::{WebConfig, resolve_effective_diag_log_dir};
use crate::file_hook::{
    FileHookWaitContext, FileHookWaitUiProbe, resolve_validated_turn_dir,
    wait_for_file_hook_report_with_tri_wakeup,
};
use crate::file_hook_wait::{
    PromoteOutcome, UnconfirmedCheckOutcome, inspect_or_harvest_unconfirmed_locked,
    mark_approval_required_locked, promote_preclick_to_submitted_waiting_locked,
    try_harvest_and_commit_locked,
};
use crate::gemini_app_ax::{
    SidebarThreadLookup, find_node_label_by_index, is_forbidden_click_label, parse_gemini_app_frame,
};
use crate::gemini_app_wakeup::TriSourceWakeupWatcher;
use crate::orca_exec::{BrowserLockGuard, WebDriverError, WebSessionState, run_orca_json};
use crate::router::ReviewTier;
use crate::web_gemini::WebReviewOutcome;
use crate::web_state::{SessionState, read_persisted_last_model, read_session_state};
use crate::web_state_handoff::{
    HandoffPhase, HandoffStateMeta, extract_gemini_app_thread_slug, read_handoff_meta_strict,
};

pub use orchestrate::maybe_mark_gemini_app_pre_submit_r1_failed_locked;
pub(crate) use orchestrate::{
    check_sidebar_match_pre_submit_state, confirm_and_wait_gemini_app_submission,
    probe_approval_reason, probe_confirms_submission, resolve_effective_model,
    run_gemini_app_web_review_request_with_pool_options, verify_five_way_same_frame,
};

pub const GEMINI_APP_BUNDLE_ID: &str = "com.google.GeminiMacOS";

pub(crate) enum WindowLookupOutcome {
    Found { wid: String, app_pid: Option<u32> },
    WindowNotFound(String),
    OrcaTransientError(WebDriverError),
}

fn is_orca_window_or_app_missing_err(msg: &str) -> bool {
    let low = msg.to_ascii_lowercase();
    if low.contains("runtime_unavailable") || low.contains("timed out") {
        return false;
    }
    low.contains("app_not_found")
        || low.contains("window_not_found")
        || low.contains("window not found")
        || low.contains("not running")
}

pub(crate) fn lookup_gemini_app_window_and_pid(
    cfg: &WebConfig,
    project: &str,
    preferred_wid: Option<&str>,
) -> WindowLookupOutcome {
    let val = match run_orca_json(
        &cfg.orca_bin,
        &[
            "computer",
            "list-windows",
            "--app",
            GEMINI_APP_BUNDLE_ID,
            "--json",
        ],
        None,
    ) {
        Ok(v) => v,
        Err(e) => {
            if is_orca_window_or_app_missing_err(&e.message) {
                return WindowLookupOutcome::WindowNotFound(e.message);
            }
            return WindowLookupOutcome::OrcaTransientError(e);
        }
    };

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
    let extract_pid = |w: &Value| -> Option<u32> {
        w.pointer("/app/pid")
            .or_else(|| val.pointer("/result/app/pid"))
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&p| p > 0)
    };

    if let Some(want) = preferred_wid.map(str::trim).filter(|s| !s.is_empty()) {
        for w in &windows {
            if wid_str(w).as_deref() == Some(want) {
                return WindowLookupOutcome::Found {
                    wid: want.to_string(),
                    app_pid: extract_pid(w),
                };
            }
        }
        return WindowLookupOutcome::WindowNotFound(format!(
            "bound Gemini.app window id '{want}' is no longer open; refusing to switch to another window"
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
                return WindowLookupOutcome::Found {
                    wid: id,
                    app_pid: extract_pid(w),
                };
            }
        }
    }

    for w in &windows {
        if let Some(id) = wid_str(w) {
            return WindowLookupOutcome::Found {
                wid: id,
                app_pid: extract_pid(w),
            };
        }
    }

    WindowLookupOutcome::WindowNotFound(format!(
        "no open Gemini.app ({GEMINI_APP_BUNDLE_ID}) window found"
    ))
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

fn probe_gemini_app_ui_from_lookup(
    cfg: &WebConfig,
    project: &str,
    mount_folder_name: &str,
    lookup: WindowLookupOutcome,
    session_label: &str,
) -> FileHookWaitUiProbe {
    let wid = match lookup {
        WindowLookupOutcome::Found { wid, .. } => wid,
        WindowLookupOutcome::WindowNotFound(_) => return FileHookWaitUiProbe::WindowNotFound,
        WindowLookupOutcome::OrcaTransientError(e) => {
            return FileHookWaitUiProbe::TransientError(e.message);
        }
    };
    let state_val = match capture_gemini_app_state(cfg, &wid, session_label) {
        Ok(v) => v,
        Err(e) => {
            if is_orca_window_or_app_missing_err(&e.message) {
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
    let target_task_state = match &frame.sidebar_match {
        SidebarThreadLookup::Found(m) => m.task_state(),
        SidebarThreadLookup::NotFound | SidebarThreadLookup::Ambiguous(_) => None,
    };
    FileHookWaitUiProbe::ActiveWithSidebar {
        has_stop: frame.has_stop,
        approval_banner: frame.approval_banner,
        on_target_thread,
        cur_turns: frame.turn_count,
        target_task_state,
    }
}

pub(crate) fn probe_gemini_app_ui_once(
    cfg: &WebConfig,
    project: &str,
    mount_folder_name: &str,
    preferred_wid: Option<&str>,
    session_label: &str,
) -> FileHookWaitUiProbe {
    let lookup = lookup_gemini_app_window_and_pid(cfg, project, preferred_wid);
    probe_gemini_app_ui_from_lookup(cfg, project, mount_folder_name, lookup, session_label)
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
    wait_gemini_app_review_session_with_log_dir(cfg, spath, state, round, tier, None)
}

pub(crate) fn wait_gemini_app_review_session_with_log_dir(
    cfg: &WebConfig,
    spath: &Path,
    state: &mut SessionState,
    round: &str,
    tier: ReviewTier,
    gemini_app_log_dir_override: Option<&Path>,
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
    wait_gemini_app_review_session_with_meta_and_log_dir(
        cfg,
        spath,
        state,
        round,
        tier,
        &meta,
        gemini_app_log_dir_override,
    )
}

pub(crate) fn wait_gemini_app_review_session_with_meta_and_log_dir(
    cfg: &WebConfig,
    spath: &Path,
    state: &mut SessionState,
    round: &str,
    tier: ReviewTier,
    meta: &HandoffStateMeta,
    gemini_app_log_dir_override: Option<&Path>,
) -> Result<WebReviewOutcome, WebDriverError> {
    recover_or_wait_gemini_app_handoff(
        cfg,
        spath,
        state,
        round,
        tier,
        meta,
        gemini_app_log_dir_override,
    )
}

pub(crate) fn recover_or_wait_gemini_app_handoff(
    cfg: &WebConfig,
    spath: &Path,
    state: &mut SessionState,
    round: &str,
    tier: ReviewTier,
    meta: &HandoffStateMeta,
    gemini_app_log_dir_override: Option<&Path>,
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
    let slot_thread = extract_gemini_app_thread_slug(&state.session_url)
        .unwrap_or(&state.project)
        .to_string();
    let turn_dir =
        resolve_validated_turn_dir(&effective_meta.inbox_dir, &effective_meta.turn_dir_name)?;
    let diag_log_dir = resolve_effective_diag_log_dir(cfg, gemini_app_log_dir_override);

    let mut carried_watcher: Option<TriSourceWakeupWatcher> = None;
    let mut carried_probe: Option<FileHookWaitUiProbe> = None;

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
                let lookup = lookup_gemini_app_window_and_pid(
                    cfg,
                    &state.project,
                    effective_meta.window_id.as_deref(),
                );
                let app_pid = match &lookup {
                    WindowLookupOutcome::Found { app_pid, .. } => *app_pid,
                    _ => None,
                };

                // Mount TriSourceWakeupWatcher BEFORE the entry UI probe so signals appended
                // during `get-app-state` are never missed!
                let watcher = match TriSourceWakeupWatcher::new(
                    &turn_dir,
                    app_pid,
                    diag_log_dir.as_deref(),
                ) {
                    Ok(w) => w,
                    Err(msg) => {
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
                                // Fall through to SubmittedWaiting branch below
                                return recover_or_wait_gemini_app_handoff(
                                    cfg,
                                    spath,
                                    state,
                                    round,
                                    tier,
                                    &effective_meta,
                                    gemini_app_log_dir_override,
                                );
                            }
                            UnconfirmedCheckOutcome::StillUnconfirmed => {
                                return Err(WebDriverError::new("WEB_HANDOFF_INBOX_INVALID", msg)
                                    .with_session(
                                        WebSessionState::FailedVerified,
                                        Some(state.session_url.clone()),
                                        state.browser_page_id.clone(),
                                    ));
                            }
                        }
                    }
                };

                // Post-mount check for already-landed report.md before touching UI.
                if let Some(out) = try_harvest_and_commit_locked(
                    cfg,
                    spath,
                    &ctx,
                    &effective_meta,
                    &turn_dir,
                    None,
                )? {
                    return Ok(out);
                }

                let entry_probe = probe_gemini_app_ui_from_lookup(
                    cfg,
                    &slot_thread,
                    &mount_folder_name,
                    lookup,
                    &cu_session,
                );
                if let Some(banner) = probe_approval_reason(&entry_probe) {
                    return mark_approval_required_locked(
                        cfg,
                        spath,
                        &ctx,
                        &effective_meta,
                        &turn_dir,
                        &banner,
                    );
                }

                let confirmed = probe_confirms_submission(
                    &entry_probe,
                    &turn_dir,
                    effective_meta.baseline_turns,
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
                            carried_watcher = Some(watcher);
                            carried_probe = Some(entry_probe);
                        }
                    }
                } else {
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
                            carried_watcher = Some(watcher);
                            carried_probe = Some(entry_probe);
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

    if carried_watcher.is_none() {
        // 1) Immediate lock-checked harvest (also reuses concurrent Waiter A's completion).
        if let Some(out) =
            try_harvest_and_commit_locked(cfg, spath, &ctx, &effective_meta, &turn_dir, None)?
        {
            return Ok(out);
        }

        // 2) Window + PID lookup (confirmed WindowNotFound returns fast after report recheck).
        let lookup = lookup_gemini_app_window_and_pid(
            cfg,
            &state.project,
            effective_meta.window_id.as_deref(),
        );
        let app_pid = match &lookup {
            WindowLookupOutcome::Found { app_pid, .. } => *app_pid,
            WindowLookupOutcome::WindowNotFound(msg) => {
                if let Some(out) = try_harvest_and_commit_locked(
                    cfg,
                    spath,
                    &ctx,
                    &effective_meta,
                    &turn_dir,
                    None,
                )? {
                    return Ok(out);
                }
                return Err(
                    WebDriverError::new("GEMINI_APP_WINDOW_NOT_FOUND", msg.clone()).with_session(
                        WebSessionState::FailedVerified,
                        Some(state.session_url.clone()),
                        state.browser_page_id.clone(),
                    ),
                );
            }
            WindowLookupOutcome::OrcaTransientError(_) => None,
        };

        // 3) Mount TriSourceWakeupWatcher BEFORE entry UI probe.
        let watcher =
            match TriSourceWakeupWatcher::new(&turn_dir, app_pid, diag_log_dir.as_deref()) {
                Ok(w) => w,
                Err(msg) => {
                    if let Some(out) = try_harvest_and_commit_locked(
                        cfg,
                        spath,
                        &ctx,
                        &effective_meta,
                        &turn_dir,
                        None,
                    )? {
                        return Ok(out);
                    }
                    return Err(WebDriverError::new("WEB_HANDOFF_INBOX_INVALID", msg)
                        .with_session(
                            WebSessionState::FailedVerified,
                            Some(state.session_url.clone()),
                            state.browser_page_id.clone(),
                        ));
                }
            };

        // 4) Post-mount report check + single entry probe.
        if let Some(out) =
            try_harvest_and_commit_locked(cfg, spath, &ctx, &effective_meta, &turn_dir, None)?
        {
            return Ok(out);
        }
        let entry_probe = probe_gemini_app_ui_from_lookup(
            cfg,
            &slot_thread,
            &mount_folder_name,
            lookup,
            &cu_session,
        );
        if matches!(entry_probe, FileHookWaitUiProbe::WindowNotFound) {
            if let Some(out) =
                try_harvest_and_commit_locked(cfg, spath, &ctx, &effective_meta, &turn_dir, None)?
            {
                return Ok(out);
            }
            return Err(WebDriverError::new(
                "GEMINI_APP_WINDOW_NOT_FOUND",
                "Gemini.app window disappeared during entry probe; preserving in-progress state and project lease",
            )
            .with_session(
                WebSessionState::FailedVerified,
                Some(state.session_url.clone()),
                state.browser_page_id.clone(),
            ));
        }

        carried_watcher = Some(watcher);
        carried_probe = Some(entry_probe);
    }

    let pref_wid = effective_meta.window_id.clone();
    wait_for_file_hook_report_with_tri_wakeup(
        cfg,
        spath,
        &ctx,
        &effective_meta,
        carried_watcher,
        carried_probe,
        None,
        || {
            probe_gemini_app_ui_once(
                cfg,
                &slot_thread,
                &mount_folder_name,
                pref_wid.as_deref(),
                &cu_session,
            )
        },
    )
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
