//! Top-level `Gemini.app` review orchestration, same-frame 5-way pre-click verification
//! (including sidebar `NeedsAttention`/`InProgress` guards), and lock-safe R1 failure marking.

use std::path::Path;
use std::time::{Duration, Instant};

use crate::bundle::{
    BundleError, BundleRequest, DEFAULT_FILE_HOOK_SNAPSHOT_BYTES, assemble_verified_bundle_markdown,
};
use crate::config::WebConfig;
use crate::diff::DiffSummary;
use crate::file_hook::{
    DEFAULT_HANDOFF_REPORT_MAX_BYTES, FileHookWaitContext, FileHookWaitUiProbe,
    ParsedHandoffReport, handoff_partial_progress_bytes, try_harvest_verified_handoff_file,
    wait_for_file_hook_report_with_tri_wakeup,
};
use crate::gemini_app_ax::{GeminiAppFrame, SidebarTaskState, SidebarThreadLookup};
use crate::gemini_app_driver::{GeminiAppDriveCall, drive_gemini_app_review_with_pool_options};
use crate::gemini_app_pool::GeminiAppPoolOptions;
use crate::gemini_app_wait::probe_gemini_app_ui_once;
use crate::gemini_app_wakeup::{DiagLifecycleSignal, TriSourceWakeupWatcher};
use crate::orca_exec::{BrowserLockGuard, WebDriverError, WebSessionState};
use crate::router::ReviewTier;
use crate::scanner::StaticScanResult;
use crate::web_gemini::{
    WebFailureOutcome, WebReviewOutcome, WebReviewOverrides, WebReviewRequest,
};
use crate::web_state::{
    SessionState, handle_web_failure, now_epoch_secs, read_session_state, state_file_path,
    write_session_state, write_session_state_with_handoff,
};
use crate::web_state_handoff::{
    HandoffMetaAction, HandoffPhase, HandoffStateMeta, extract_gemini_app_thread_slug,
    read_handoff_meta_strict,
};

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

pub(crate) fn check_sidebar_match_pre_submit_state(
    frame: &GeminiAppFrame,
    matched: &crate::gemini_app_ax::SidebarThreadMatch,
    project: &str,
    page_id: &str,
    url: &str,
) -> Result<(), WebDriverError> {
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
    match matched.task_state() {
        Some(SidebarTaskState::NeedsAttention) => {
            return Err(err(
                "WEB_INTERACTIVE_APPROVAL_REQUIRED",
                WebSessionState::FailedVerified,
                format!(
                    "Gemini.app sidebar thread '{project}' requires attention ('Needs attention') before submit"
                ),
            ));
        }
        Some(SidebarTaskState::InProgress) => {
            return Err(err(
                "WEB_PROJECT_THREAD_BUSY",
                WebSessionState::NotStarted,
                format!(
                    "Gemini.app sidebar thread '{project}' is already running ('In progress'); refusing to interrupt"
                ),
            ));
        }
        _ => {}
    }
    if matched.is_selected && frame.has_stop {
        return Err(err(
            "WEB_PROJECT_THREAD_BUSY",
            WebSessionState::NotStarted,
            format!(
                "Gemini.app project thread '{project}' has an active Stop button; refusing to submit while busy"
            ),
        ));
    }
    Ok(())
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
        SidebarThreadLookup::Found(m) if m.is_selected => {
            check_sidebar_match_pre_submit_state(frame, m, project, page_id, url)?;
        }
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

pub(crate) fn probe_approval_reason(probe: &FileHookWaitUiProbe) -> Option<String> {
    match probe {
        FileHookWaitUiProbe::Active {
            on_target_thread: true,
            approval_banner: Some(b),
            ..
        }
        | FileHookWaitUiProbe::ActiveWithSidebar {
            on_target_thread: true,
            approval_banner: Some(b),
            ..
        } => Some(b.clone()),
        FileHookWaitUiProbe::ActiveWithSidebar {
            target_task_state: Some(SidebarTaskState::NeedsAttention),
            ..
        } => Some("Gemini.app sidebar badge: Needs attention".to_string()),
        _ => None,
    }
}

pub(crate) fn probe_confirms_submission(
    probe: &FileHookWaitUiProbe,
    turn_dir: &Path,
    baseline_turns: Option<usize>,
) -> bool {
    handoff_partial_progress_bytes(turn_dir).is_some()
        || match probe {
            FileHookWaitUiProbe::Active {
                on_target_thread: true,
                has_stop,
                cur_turns,
                ..
            } => {
                *has_stop
                    || matches!(
                        (baseline_turns, *cur_turns),
                        (Some(b), Some(c)) if c > b
                    )
            }
            FileHookWaitUiProbe::ActiveWithSidebar {
                on_target_thread,
                has_stop,
                cur_turns,
                target_task_state,
                ..
            } => {
                *target_task_state == Some(SidebarTaskState::InProgress)
                    || (*on_target_thread
                        && (*has_stop
                            || matches!(
                                (baseline_turns, *cur_turns),
                                (Some(b), Some(c)) if c > b
                            )))
            }
            _ => false,
        }
}

fn merge_diag_opt(
    a: Option<DiagLifecycleSignal>,
    b: Option<DiagLifecycleSignal>,
) -> Option<DiagLifecycleSignal> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

/// Post-click confirmation loop (holding `lock`, direct writes only, zero nested locks) followed
/// by lock release and handoff into `wait_for_file_hook_report_with_tri_wakeup`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn confirm_and_wait_gemini_app_submission(
    lock: BrowserLockGuard,
    cfg: &WebConfig,
    req: &WebReviewRequest,
    spath: &Path,
    turn_dir: &Path,
    wid: &str,
    cu_session: &str,
    mount_folder_name: &str,
    effective_model: &str,
    thread_tag: &str,
    tier: ReviewTier,
    session_url: String,
    page_id: String,
    mut inflight_state: SessionState,
    mut handoff_meta: HandoffStateMeta,
    mut tri_watcher: TriSourceWakeupWatcher,
) -> Result<WebReviewOutcome, WebDriverError> {
    let fast_mode = cfg.poll_interval_ms <= 200;
    let confirm_deadline = Instant::now()
        + if fast_mode {
            Duration::from_millis(200)
        } else {
            Duration::from_secs(10)
        };
    let confirm_sleep = Duration::from_millis(cfg.poll_interval_ms.clamp(20, 200));

    let has_complete_report = || {
        matches!(
            try_harvest_verified_handoff_file(
                turn_dir,
                &handoff_meta.turn_token,
                DEFAULT_HANDOFF_REPORT_MAX_BYTES,
            ),
            Ok(Some(ParsedHandoffReport::Complete { .. }))
        )
    };

    let mut confirmed = false;
    let mut confirmed_probe: Option<FileHookWaitUiProbe> = None;
    let mut saw_proc_exit = false;
    let mut buffered_diag_signal: Option<DiagLifecycleSignal> = None;
    let mut last_confirm_window_missing = false;
    let slot_thread = extract_gemini_app_thread_slug(&session_url)
        .unwrap_or(&req.project)
        .to_string();

    loop {
        if has_complete_report() {
            confirmed = true;
            break;
        }
        if let Ok(wake) = tri_watcher.poll_nonblocking() {
            saw_proc_exit |= wake.process_exited;
            buffered_diag_signal = merge_diag_opt(buffered_diag_signal, wake.diag_signal);
        }

        let probe =
            probe_gemini_app_ui_once(cfg, &slot_thread, mount_folder_name, Some(wid), cu_session);
        if let Some(banner) = probe_approval_reason(&probe) {
            inflight_state.archive_action = None;
            inflight_state.updated_at_epoch_secs = now_epoch_secs();
            handoff_meta.phase = HandoffPhase::ApprovalRequired;
            write_session_state_with_handoff(
                spath,
                &inflight_state,
                Some(effective_model),
                HandoffMetaAction::Set(handoff_meta),
            )
            .map_err(|e| {
                WebDriverError::new("GEMINI_APP_STATE_WRITE_ERROR", e).with_session(
                    WebSessionState::FailedVerified,
                    Some(session_url.clone()),
                    Some(page_id.clone()),
                )
            })?;
            return Err(WebDriverError::new(
                "WEB_INTERACTIVE_APPROVAL_REQUIRED",
                format!(
                    "Gemini.app requires manual approval ('{banner}'); approve in Gemini.app then run `ar-route web-wait --project {} --task {}`",
                    req.project, req.task
                ),
            )
            .with_session(
                WebSessionState::FailedVerified,
                Some(session_url),
                Some(page_id),
            ));
        }

        if matches!(probe, FileHookWaitUiProbe::WindowNotFound) {
            last_confirm_window_missing = true;
            if has_complete_report() {
                confirmed = true;
                break;
            }
            if saw_proc_exit {
                handoff_meta.phase = HandoffPhase::SendUnconfirmed;
                inflight_state.archive_action = Some("send_unconfirmed".to_string());
                inflight_state.updated_at_epoch_secs = now_epoch_secs();
                let _ = write_session_state_with_handoff(
                    spath,
                    &inflight_state,
                    Some(effective_model),
                    HandoffMetaAction::Set(handoff_meta),
                );
                return Err(WebDriverError::new(
                    "GEMINI_APP_WINDOW_NOT_FOUND",
                    "Gemini.app exited while confirming Submit click; preserving unconfirmed state, lease, and turn_dir",
                )
                .with_session(
                    WebSessionState::FailedVerified,
                    Some(session_url),
                    Some(page_id),
                ));
            }
        } else {
            last_confirm_window_missing = false;
            if probe_confirms_submission(&probe, turn_dir, handoff_meta.baseline_turns) {
                confirmed_probe = Some(probe);
                confirmed = true;
                break;
            }
        }

        if Instant::now() >= confirm_deadline {
            break;
        }
        let rem = confirm_deadline.saturating_duration_since(Instant::now());
        if let Ok(wake) = tri_watcher.wait_next(confirm_sleep.min(rem)) {
            saw_proc_exit |= wake.process_exited;
            buffered_diag_signal = merge_diag_opt(buffered_diag_signal, wake.diag_signal);
        }
    }

    if !confirmed && has_complete_report() {
        confirmed = true;
    }

    if !confirmed {
        handoff_meta.phase = HandoffPhase::SendUnconfirmed;
        inflight_state.archive_action = Some("send_unconfirmed".to_string());
        inflight_state.updated_at_epoch_secs = now_epoch_secs();
        let _ = write_session_state_with_handoff(
            spath,
            &inflight_state,
            Some(effective_model),
            HandoffMetaAction::Set(handoff_meta),
        );
        if saw_proc_exit || last_confirm_window_missing {
            return Err(WebDriverError::new(
                "GEMINI_APP_WINDOW_NOT_FOUND",
                "Gemini.app window disappeared before Submit could be confirmed; preserving unconfirmed state, lease, and turn_dir",
            )
            .with_session(
                WebSessionState::FailedVerified,
                Some(session_url),
                Some(page_id),
            ));
        }
        return Err(WebDriverError::new(
            "GEMINI_APP_SEND_UNCONFIRMED",
            "clicked Submit in Gemini.app but submission was not confirmed within timeout; inspect Gemini.app or run `web-wait` before retrying",
        )
        .with_session(
            WebSessionState::FailedVerified,
            Some(session_url),
            Some(page_id),
        ));
    }

    handoff_meta.phase = HandoffPhase::SubmittedWaiting;
    inflight_state.archive_action = None;
    inflight_state.updated_at_epoch_secs = now_epoch_secs();
    write_session_state_with_handoff(
        spath,
        &inflight_state,
        Some(effective_model),
        HandoffMetaAction::Set(handoff_meta.clone()),
    )
    .map_err(|e| {
        WebDriverError::new("GEMINI_APP_STATE_WRITE_ERROR", e).with_session(
            WebSessionState::FailedVerified,
            Some(session_url),
            Some(page_id),
        )
    })?;
    drop(lock);

    tri_watcher.restore_buffered_events(saw_proc_exit, buffered_diag_signal);

    let ctx = FileHookWaitContext {
        project: &req.project,
        task: &req.task,
        round: &req.round,
        tier,
        thread_tag,
        bundle_path: inflight_state.bundle_path.clone(),
        last_model: Some(effective_model),
    };
    wait_for_file_hook_report_with_tri_wakeup(
        cfg,
        spath,
        &ctx,
        &handoff_meta,
        Some(tri_watcher),
        confirmed_probe,
        None,
        || probe_gemini_app_ui_once(cfg, &slot_thread, mount_folder_name, Some(wid), cu_session),
    )
}

/// Top-level `web-review` orchestration entry for `BrowserDriver::GeminiApp`: builds the
/// sanitized local snapshot (zero Drive writes), validates `mount_root`, drives or recovers the
/// turn, and routes failures through lock-safe pre-submit marking (never marking recovery exits).
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_gemini_app_web_review_request_with_pool_options(
    cfg: &WebConfig,
    req: &WebReviewRequest,
    overrides: &WebReviewOverrides,
    pool_opts: GeminiAppPoolOptions,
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
    match drive_gemini_app_review_with_pool_options(
        cfg,
        req,
        overrides,
        pool_opts,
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
