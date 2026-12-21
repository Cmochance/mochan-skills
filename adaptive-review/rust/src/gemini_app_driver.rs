//! Native macOS `Gemini.app` (`com.google.GeminiMacOS`) background AX driver with pre-click
//! dual-file `PreClick` persistence, same-frame 5-way verification, and lock-free `kqueue`
//! file-hook report harvesting.

use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use crate::bundle::VerifiedBundleMarkdown;
use crate::config::{WebConfig, atomic_write_private};
use crate::file_hook::{
    FileHookWaitContext, FileHookWaitUiProbe, cleanup_turn_dir_idempotent,
    create_exclusive_turn_dir, generate_turn_nonce_hex, handoff_partial_progress_bytes,
    validate_and_prepare_inbox_dir, wait_for_file_hook_report,
};
use crate::file_hook_kqueue::DirEventWatcher;
use crate::gemini_app_ax::{
    GeminiAppFrame, SidebarThreadLookup, find_model_option_in_popover, parse_gemini_app_frame,
};
use crate::gemini_app_wait::{
    capture_gemini_app_state, click_gemini_app_checked, find_gemini_app_window,
    probe_gemini_app_ui_once, recover_or_wait_gemini_app_handoff,
};
use crate::mount_prompt::{MountedPromptInput, build_mounted_file_hook_prompt};
use crate::orca_exec::{BrowserLockGuard, WebDriverError, WebSessionState, run_orca_json};
use crate::project_lease::{
    check_project_lease_busy_cross_driver, release_project_turn_if_owned_with_token,
    reserve_gemini_app_project_lease,
};
use crate::project_thread::{PendingProjectTurn, format_turn_marker};
use crate::router::ReviewTier;
use crate::web_gemini::{WebReviewOutcome, WebReviewOverrides, WebReviewRequest};
use crate::web_state::{
    SessionState, now_epoch_secs, read_session_state, state_file_path,
    write_session_state_with_handoff,
};
use crate::web_state_handoff::{
    HandoffMetaAction, HandoffPhase, HandoffStateMeta, gemini_app_thread_url,
    read_handoff_meta_strict,
};

pub use crate::gemini_app_wait::{GEMINI_APP_BUNDLE_ID, wait_gemini_app_review_session};

fn resolve_effective_model(cfg: &WebConfig, round: &str, overrides: &WebReviewOverrides) -> String {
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

fn verify_five_way_same_frame(
    frame: &GeminiAppFrame,
    project: &str,
    mount_folder_name: &str,
    effective_model: &str,
    page_id: &str,
    url: &str,
) -> Result<u64, WebDriverError> {
    if let Some(ref banner) = frame.approval_banner {
        return Err(WebDriverError::new(
            "WEB_INTERACTIVE_APPROVAL_REQUIRED",
            format!("Gemini.app displays an approval prompt ('{banner}') before submit"),
        )
        .with_session(
            WebSessionState::FailedVerified,
            Some(url.to_string()),
            Some(page_id.to_string()),
        ));
    }
    match &frame.sidebar_match {
        SidebarThreadLookup::Found(m) if m.is_selected => {}
        SidebarThreadLookup::Found(_) => {
            return Err(WebDriverError::new(
                "WEB_PROJECT_THREAD_OWNERSHIP_LOST",
                format!(
                    "Gemini.app sidebar project thread '{project}' is no longer selected before submit"
                ),
            )
            .with_session(
                WebSessionState::NotStarted,
                Some(url.to_string()),
                Some(page_id.to_string()),
            ));
        }
        SidebarThreadLookup::NotFound => {
            return Err(WebDriverError::new(
                "WEB_PROJECT_THREAD_NOT_FOUND",
                format!("Gemini.app sidebar project thread '{project}' disappeared before submit"),
            )
            .with_session(
                WebSessionState::NotStarted,
                Some(url.to_string()),
                Some(page_id.to_string()),
            ));
        }
        SidebarThreadLookup::Ambiguous(_) => {
            return Err(WebDriverError::new(
                "WEB_PROJECT_THREAD_AMBIGUOUS",
                format!(
                    "multiple sidebar threads named '{project}' found in Gemini.app All section"
                ),
            )
            .with_session(
                WebSessionState::NotStarted,
                Some(url.to_string()),
                Some(page_id.to_string()),
            ));
        }
    }
    if frame.mounted_folder_idx.is_none() {
        return Err(WebDriverError::new(
            "GEMINI_APP_FOLDER_NOT_MOUNTED",
            format!("mounted folder chip '{mount_folder_name}' disappeared before Submit click"),
        )
        .with_session(
            WebSessionState::NotStarted,
            Some(url.to_string()),
            Some(page_id.to_string()),
        ));
    }
    if !frame.model_matches {
        return Err(WebDriverError::new(
            "GEMINI_APP_MODEL_UNAVAILABLE",
            format!("Gemini.app model drifted away from '{effective_model}' before Submit click"),
        )
        .with_session(
            WebSessionState::NotStarted,
            Some(url.to_string()),
            Some(page_id.to_string()),
        ));
    }
    frame.submit_idx.ok_or_else(|| {
        WebDriverError::new(
            "GEMINI_APP_SEND_CLICK_FAILED",
            "Gemini.app Submit button is missing or disabled in pre-click frame",
        )
        .with_session(
            WebSessionState::NotStarted,
            Some(url.to_string()),
            Some(page_id.to_string()),
        )
    })
}

/// Drive a `Gemini.app` directory-mount `.tmp/mv` `kqueue` file-hook review turn.
#[allow(clippy::too_many_arguments)]
pub fn drive_gemini_app_review_with_overrides(
    cfg: &WebConfig,
    req: &WebReviewRequest,
    overrides: &WebReviewOverrides,
    repo_canon: &Path,
    verified_snapshot: &VerifiedBundleMarkdown,
    mount_root: &Path,
    inbox_dir: &Path,
) -> Result<WebReviewOutcome, WebDriverError> {
    let spath = state_file_path(&cfg.state_dir, &req.project, &req.task);
    let thread_tag = format!("[Review:{}:{}]", req.project, req.task);

    // 1) Same-round in-flight re-entry BEFORE creating any new directory or touching UI.
    if spath.exists() {
        let handoff_opt = read_handoff_meta_strict(&spath)?;
        if let Ok(mut prior) = read_session_state(&spath)
            && prior.in_progress
            && !prior.archived
            && prior.last_round.eq_ignore_ascii_case(&req.round)
            && let Some(meta) = handoff_opt
        {
            let tier = prior
                .tier
                .as_deref()
                .and_then(ReviewTier::parse_override)
                .unwrap_or(verified_snapshot.tier);
            return recover_or_wait_gemini_app_handoff(
                cfg, &spath, &mut prior, &req.round, tier, &meta,
            );
        }
    }

    // 2) Pre-create zero-side-effect mount_root & inbox validation.
    let (mount_root_canon, inbox_canon) =
        validate_and_prepare_inbox_dir(repo_canon, mount_root, inbox_dir)?;
    let mount_folder_name = mount_root_canon
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            WebDriverError::new(
                "WEB_MOUNT_ROOT_MISMATCH",
                format!(
                    "mount_root '{}' has no valid folder name",
                    mount_root_canon.display()
                ),
            )
            .with_session(WebSessionState::NotStarted, None, None)
        })?
        .to_string();

    let effective_model = resolve_effective_model(cfg, &req.round, overrides);
    let cu_session = format!("ar-gemini-app-{}-{}", req.project, req.task);
    let session_url = gemini_app_thread_url(&req.project);

    // 3) Lock-held UI preparation + PreClick dual-file persistence + Submit click.
    let lock = BrowserLockGuard::acquire(&cfg.state_dir, Duration::from_secs(60))?;

    if spath.exists() {
        let handoff_opt = read_handoff_meta_strict(&spath)?;
        if let Ok(mut prior) = read_session_state(&spath)
            && prior.in_progress
            && !prior.archived
            && prior.last_round.eq_ignore_ascii_case(&req.round)
            && let Some(meta) = handoff_opt
        {
            drop(lock);
            let tier = prior
                .tier
                .as_deref()
                .and_then(ReviewTier::parse_override)
                .unwrap_or(verified_snapshot.tier);
            return recover_or_wait_gemini_app_handoff(
                cfg, &spath, &mut prior, &req.round, tier, &meta,
            );
        }
    }

    let _ =
        check_project_lease_busy_cross_driver(&cfg.state_dir, &req.project, &req.task, &req.round)?;

    let wid = find_gemini_app_window(cfg, &req.project, None)?;
    let page_id = format!("gemini-app:{wid}");

    let mut snap_val = capture_gemini_app_state(cfg, &wid, &cu_session)?;
    let mut frame = parse_gemini_app_frame(
        &snap_val,
        &req.project,
        &mount_folder_name,
        &effective_model,
    );

    if let Some(ref banner) = frame.approval_banner {
        return Err(WebDriverError::new(
            "WEB_INTERACTIVE_APPROVAL_REQUIRED",
            format!("Gemini.app has a pending approval prompt ('{banner}')"),
        )
        .with_session(
            WebSessionState::FailedVerified,
            Some(session_url),
            Some(page_id),
        ));
    }

    match &frame.sidebar_match {
        SidebarThreadLookup::NotFound => {
            return Err(WebDriverError::new(
                "WEB_PROJECT_THREAD_NOT_FOUND",
                format!(
                    "no project thread named '{}' found in Gemini.app Sidebar 'All' section",
                    req.project
                ),
            )
            .with_session(
                WebSessionState::NotStarted,
                Some(session_url),
                Some(page_id),
            ));
        }
        SidebarThreadLookup::Ambiguous(ids) => {
            return Err(WebDriverError::new(
                "WEB_PROJECT_THREAD_AMBIGUOUS",
                format!(
                    "multiple threads named '{}' found in Gemini.app Sidebar 'All' section (indexes {:?})",
                    req.project, ids
                ),
            )
            .with_session(WebSessionState::NotStarted, Some(session_url), Some(page_id)));
        }
        SidebarThreadLookup::Found(m) if !m.is_selected => {
            click_gemini_app_checked(cfg, &wid, &cu_session, &snap_val, m.index)?;
            snap_val = capture_gemini_app_state(cfg, &wid, &cu_session)?;
            frame = parse_gemini_app_frame(
                &snap_val,
                &req.project,
                &mount_folder_name,
                &effective_model,
            );
            if !matches!(
                frame.sidebar_match,
                SidebarThreadLookup::Found(ref sel) if sel.is_selected
            ) {
                return Err(WebDriverError::new(
                    "WEB_PROJECT_THREAD_OWNERSHIP_LOST",
                    format!(
                        "clicked sidebar thread '{}' in Gemini.app but selection was not confirmed",
                        req.project
                    ),
                )
                .with_session(
                    WebSessionState::NotStarted,
                    Some(session_url),
                    Some(page_id),
                ));
            }
        }
        SidebarThreadLookup::Found(_) => {}
    }

    if frame.mounted_folder_idx.is_none() {
        return Err(WebDriverError::new(
            "GEMINI_APP_FOLDER_NOT_MOUNTED",
            format!(
                "Gemini.app composer is missing mounted folder chip '{mount_folder_name}'; mount '{}' in Gemini.app first",
                mount_root_canon.display()
            ),
        )
        .with_session(WebSessionState::NotStarted, Some(session_url), Some(page_id)));
    }

    if !frame.model_matches {
        let Some((picker_idx, _)) = frame.model_button else {
            return Err(WebDriverError::new(
                "GEMINI_APP_MODEL_UNAVAILABLE",
                format!("Gemini.app model picker not found while selecting '{effective_model}'"),
            )
            .with_session(
                WebSessionState::NotStarted,
                Some(session_url),
                Some(page_id),
            ));
        };
        click_gemini_app_checked(cfg, &wid, &cu_session, &snap_val, picker_idx)?;
        let pop_snap = capture_gemini_app_state(cfg, &wid, &cu_session)?;
        let Some(opt_idx) = find_model_option_in_popover(&pop_snap, &effective_model) else {
            return Err(WebDriverError::new(
                "GEMINI_APP_MODEL_UNAVAILABLE",
                format!("model '{effective_model}' not found inside Gemini.app popover menu"),
            )
            .with_session(
                WebSessionState::NotStarted,
                Some(session_url),
                Some(page_id),
            ));
        };
        click_gemini_app_checked(cfg, &wid, &cu_session, &pop_snap, opt_idx)?;
        snap_val = capture_gemini_app_state(cfg, &wid, &cu_session)?;
        frame = parse_gemini_app_frame(
            &snap_val,
            &req.project,
            &mount_folder_name,
            &effective_model,
        );
        if !frame.model_matches {
            return Err(WebDriverError::new(
                "GEMINI_APP_MODEL_UNAVAILABLE",
                format!("Gemini.app model switch to '{effective_model}' did not take effect"),
            )
            .with_session(
                WebSessionState::NotStarted,
                Some(session_url),
                Some(page_id),
            ));
        }
    }

    let baseline_turns = frame.turn_count;
    let Some(composer_idx) = frame.composer_idx else {
        return Err(WebDriverError::new(
            "GEMINI_APP_PROMPT_INSERT_FAILED",
            "no (settable) composer text area found in Gemini.app",
        )
        .with_session(
            WebSessionState::NotStarted,
            Some(session_url),
            Some(page_id),
        ));
    };

    let (turn_dir_name, turn_dir) =
        create_exclusive_turn_dir(&inbox_canon, &req.project, &req.task, &req.round)?;
    let snapshot_path = turn_dir.join("context-snapshot.md");
    let report_tmp_path = turn_dir.join("report.md.tmp");
    let report_final_path = turn_dir.join("report.md");
    if let Err(e) = atomic_write_private(&snapshot_path, verified_snapshot.markdown.as_bytes()) {
        cleanup_turn_dir_idempotent(&inbox_canon, &turn_dir_name);
        return Err(WebDriverError::new("STATE_WRITE_ERROR", e));
    }

    let turn_token = format!(
        "AR-TURN-{}-{}-{}-{}",
        req.project,
        req.task,
        req.round.to_ascii_uppercase(),
        generate_turn_nonce_hex()
    );
    let prompt = build_mounted_file_hook_prompt(&MountedPromptInput {
        project: &req.project,
        task: &req.task,
        round: &req.round,
        tier: verified_snapshot.tier,
        selected_lenses: &verified_snapshot.selected_lenses,
        turn_token: &turn_token,
        repo_canon,
        snapshot_path: &snapshot_path,
        report_tmp_path: &report_tmp_path,
        report_final_path: &report_final_path,
        snapshot_truncated: verified_snapshot.snapshot_truncated,
        skill_handle: &cfg.skill_handle,
    });

    let comp_str = composer_idx.to_string();
    if let Err(e) = run_orca_json(
        &cfg.orca_bin,
        &[
            "computer",
            "set-value",
            "--app",
            GEMINI_APP_BUNDLE_ID,
            "--window-id",
            &wid,
            "--session",
            &cu_session,
            "--element-index",
            &comp_str,
            "--value-stdin",
            "--no-screenshot",
            "--json",
        ],
        Some(prompt.as_bytes()),
    ) {
        cleanup_turn_dir_idempotent(&inbox_canon, &turn_dir_name);
        return Err(WebDriverError::new(
            "GEMINI_APP_PROMPT_INSERT_FAILED",
            format!("failed setting Gemini.app composer prompt: {}", e.message),
        )
        .with_session(
            WebSessionState::NotStarted,
            Some(session_url),
            Some(page_id),
        ));
    }

    let preclick_snap = match capture_gemini_app_state(cfg, &wid, &cu_session) {
        Ok(v) => v,
        Err(e) => {
            cleanup_turn_dir_idempotent(&inbox_canon, &turn_dir_name);
            return Err(WebDriverError::new(
                "GEMINI_APP_WINDOW_NOT_FOUND",
                format!(
                    "failed capturing pre-click verification frame: {}",
                    e.message
                ),
            )
            .with_session(
                WebSessionState::NotStarted,
                Some(session_url),
                Some(page_id),
            ));
        }
    };
    let preclick_frame = parse_gemini_app_frame(
        &preclick_snap,
        &req.project,
        &mount_folder_name,
        &effective_model,
    );
    let submit_idx = match verify_five_way_same_frame(
        &preclick_frame,
        &req.project,
        &mount_folder_name,
        &effective_model,
        &page_id,
        &session_url,
    ) {
        Ok(idx) => idx,
        Err(err) => {
            cleanup_turn_dir_idempotent(&inbox_canon, &turn_dir_name);
            return Err(err);
        }
    };

    let watcher = DirEventWatcher::new(&turn_dir).ok();

    let mut handoff_meta = HandoffStateMeta {
        turn_token: turn_token.clone(),
        phase: HandoffPhase::PreClick,
        mount_root: mount_root_canon,
        inbox_dir: inbox_canon.clone(),
        turn_dir_name: turn_dir_name.clone(),
        baseline_turns,
        driver: "gemini-app".to_string(),
        window_id: Some(wid.clone()),
        snapshot_truncated: verified_snapshot.snapshot_truncated,
    };
    let mut inflight_state = SessionState {
        project: req.project.clone(),
        task: req.task.clone(),
        session_url: session_url.clone(),
        thread_tag: thread_tag.clone(),
        browser_page_id: Some(page_id.clone()),
        last_round: req.round.clone(),
        updated_at_epoch_secs: now_epoch_secs(),
        archived: false,
        archive_action: Some("send_unconfirmed".to_string()),
        in_progress: true,
        last_round_succeeded: false,
        baseline_count: baseline_turns.unwrap_or(0),
        baseline_last_text: String::new(),
        tier: Some(verified_snapshot.tier.as_str().to_string()),
        bundle_path: Some(snapshot_path),
        last_mode: Some("Tasks".to_string()),
        safari_app_url: None,
        safari_account: None,
    };

    if let Err(e) = write_session_state_with_handoff(
        &spath,
        &inflight_state,
        Some(&effective_model),
        HandoffMetaAction::Set(handoff_meta.clone()),
    ) {
        cleanup_turn_dir_idempotent(&inbox_canon, &turn_dir_name);
        return Err(WebDriverError::new("STATE_WRITE_ERROR", e));
    }

    if let Err(err) = reserve_gemini_app_project_lease(
        &cfg.state_dir,
        &req.project,
        PendingProjectTurn {
            task: req.task.clone(),
            round: req.round.clone(),
            thread_tag: thread_tag.clone(),
            turn_marker: format_turn_marker(&req.task, &req.round),
            baseline_count: baseline_turns.unwrap_or(0),
            submitted_at_epoch_secs: now_epoch_secs(),
        },
        &turn_token,
        &page_id,
    ) {
        inflight_state.in_progress = false;
        handoff_meta.phase = HandoffPhase::FailedClosed;
        let _ = write_session_state_with_handoff(
            &spath,
            &inflight_state,
            Some(&effective_model),
            HandoffMetaAction::Set(handoff_meta),
        );
        cleanup_turn_dir_idempotent(&inbox_canon, &turn_dir_name);
        return Err(err);
    }

    if let Err(click_err) =
        click_gemini_app_checked(cfg, &wid, &cu_session, &preclick_snap, submit_idx)
        && matches!(
            click_err.code,
            "GEMINI_APP_FORBIDDEN_CLICK_TARGET" | "ORCA_EXEC_FAILED"
        )
    {
        inflight_state.in_progress = false;
        inflight_state.archive_action = None;
        handoff_meta.phase = HandoffPhase::FailedClosed;
        let _ = write_session_state_with_handoff(
            &spath,
            &inflight_state,
            Some(&effective_model),
            HandoffMetaAction::Set(handoff_meta),
        );
        release_project_turn_if_owned_with_token(
            &cfg.state_dir,
            &req.project,
            &req.task,
            &req.round,
            Some(&turn_token),
            None,
        );
        cleanup_turn_dir_idempotent(&inbox_canon, &turn_dir_name);
        return Err(click_err);
    }

    let fast_mode = cfg.poll_interval_ms <= 200;
    let confirm_deadline = Instant::now()
        + if fast_mode {
            Duration::from_millis(200)
        } else {
            Duration::from_secs(10)
        };
    let confirm_sleep = Duration::from_millis(cfg.poll_interval_ms.clamp(20, 200));

    let mut confirmed = false;
    loop {
        if handoff_partial_progress_bytes(&turn_dir).is_some() {
            confirmed = true;
            break;
        }
        match probe_gemini_app_ui_once(
            cfg,
            &req.project,
            &mount_folder_name,
            Some(&wid),
            &cu_session,
        ) {
            FileHookWaitUiProbe::Active {
                approval_banner: Some(banner),
                ..
            } => {
                inflight_state.archive_action = None;
                inflight_state.updated_at_epoch_secs = now_epoch_secs();
                handoff_meta.phase = HandoffPhase::ApprovalRequired;
                let _ = write_session_state_with_handoff(
                    &spath,
                    &inflight_state,
                    Some(&effective_model),
                    HandoffMetaAction::Set(handoff_meta),
                );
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
            FileHookWaitUiProbe::Active {
                has_stop,
                cur_turns,
                ..
            } => {
                let turns_advanced =
                    matches!((baseline_turns, cur_turns), (Some(b), Some(c)) if c > b);
                if has_stop || turns_advanced {
                    confirmed = true;
                    break;
                }
            }
            FileHookWaitUiProbe::WindowNotFound | FileHookWaitUiProbe::TransientError(_) => {}
        }
        if Instant::now() >= confirm_deadline {
            break;
        }
        thread::sleep(confirm_sleep);
    }

    if !confirmed {
        handoff_meta.phase = HandoffPhase::SendUnconfirmed;
        inflight_state.archive_action = Some("send_unconfirmed".to_string());
        inflight_state.updated_at_epoch_secs = now_epoch_secs();
        let _ = write_session_state_with_handoff(
            &spath,
            &inflight_state,
            Some(&effective_model),
            HandoffMetaAction::Set(handoff_meta),
        );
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
        &spath,
        &inflight_state,
        Some(&effective_model),
        HandoffMetaAction::Set(handoff_meta.clone()),
    )
    .map_err(|e| WebDriverError::new("STATE_WRITE_ERROR", e))?;
    drop(lock);

    let ctx = FileHookWaitContext {
        project: &req.project,
        task: &req.task,
        round: &req.round,
        tier: verified_snapshot.tier,
        thread_tag: &thread_tag,
        bundle_path: inflight_state.bundle_path.clone(),
        last_model: Some(&effective_model),
    };
    wait_for_file_hook_report(cfg, &spath, &ctx, &handoff_meta, watcher, || {
        probe_gemini_app_ui_once(
            cfg,
            &req.project,
            &mount_folder_name,
            Some(&wid),
            &cu_session,
        )
    })
}
