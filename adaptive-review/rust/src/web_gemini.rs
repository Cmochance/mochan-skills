//! Web Gemini (`Carbon (medium) + Chat` + `@adaptive-review`) review orchestrator, liveness guard, and session state manager.

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use crate::bundle::{
    BundleError, BundleOutcome, BundleRequest, DEFAULT_MAX_BUNDLE_BYTES,
    build_review_bundle_from_loaded,
};
use crate::chrome_driver::{
    archive_chrome_sidebar_thread, drive_chrome_hybrid_review_with_overrides,
    wait_chrome_review_session,
};
use crate::config::{BrowserDriver, TierModeConfig, WebConfig, validate_slug};
use crate::diff::{DiffSource, load_diff_with_raw};
use crate::orca_browser::{
    BrowserLockGuard, GEMINI_APP_URL, ResponseBaseline, WebDriverError, archive_sidebar_thread,
    capture_response_baseline, ensure_gemini_tab, fill_and_submit_prompt, find_existing_gemini_tab,
    goto_url, is_auth_or_captcha_blocked, is_reusable_thread_url, prepare_r1_new_chat,
    select_gemini_mode_for_target, select_gemini_model_for_target,
    select_gemini_thinking_for_level_and_model, snapshot_interactive, upload_bundle_to_page,
    verify_orca_mode_after_switch,
};
use crate::orca_exec::WebSessionState;
use crate::orca_poll::poll_gemini_response_for_turn;
use crate::orca_snapshot::is_reusable_app_thread_url;
use crate::project_thread::{
    build_gemini_prompt_for_turn, check_project_thread_lease_before_submit,
    is_registered_project_thread,
};
use crate::router::{ReviewTier, route_diff};
use crate::safari_driver::{
    archive_safari_sidebar_thread, drive_safari_hybrid_review_with_overrides,
    wait_safari_review_session,
};
use crate::scanner::scan_static_flags;
use crate::web_driver_routing::{
    SessionDriverKind, archive_prior_session_unlocked, classify_session_driver,
    guard_cross_driver_inflight_or_r2, probe_or_wait_orca_inflight_inner,
};
use crate::web_state::{
    SessionState, finalize_web_success, finalize_web_success_with_model, handle_web_failure,
    is_archive_terminal_action, mark_r1_reuse_ineligible, maybe_archive_prior_before_r1,
    now_epoch_secs, read_persisted_last_model, read_session_state,
    resolve_turn_session_plan_with_overrides, state_file_path, sweep_stale_sessions,
    write_session_state, write_session_state_with_meta,
};

pub use crate::orca_browser::extract_review_json;

#[derive(Debug, Clone)]
pub struct WebReviewRequest {
    pub repo: PathBuf,
    pub source: DiffSource,
    pub project: String,
    pub task: String,
    pub round: String,
    pub tier_override: Option<ReviewTier>,
    pub contract_file: Option<PathBuf>,
    pub force_web: bool,
    pub allow_local_fallback: bool,
}

#[derive(Debug, Clone)]
pub struct WebWaitRequest {
    pub project: String,
    pub task: String,
    pub round: Option<String>,
    pub allow_local_fallback: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebReviewMode {
    LocalFastPath,
    WebCompleted,
    FallbackLocal,
}

impl WebReviewMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::LocalFastPath => "local_fast_path",
            Self::WebCompleted => "web_completed",
            Self::FallbackLocal => "fallback_local",
        }
    }
}

#[derive(Debug, Clone)]
pub struct WebReviewOutcome {
    pub mode: WebReviewMode,
    pub tier: ReviewTier,
    pub session_url: Option<String>,
    pub raw_report_path: Option<PathBuf>,
    pub bundle_path: Option<PathBuf>,
    pub review_decision: Option<String>,
    pub error_code: Option<String>,
    pub warning: Option<String>,
}

#[derive(Debug, Clone)]
pub struct WebFailureOutcome {
    pub exit_code: u8,
    pub mode: &'static str,
    pub tier: Option<ReviewTier>,
    pub error_code: Option<String>,
    pub session_state: Option<WebSessionState>,
    pub session_url: Option<String>,
    pub browser_page_id: Option<String>,
    pub bundle_path: Option<PathBuf>,
    pub requires_main_session_confirmation: bool,
    pub message: String,
}

impl WebFailureOutcome {
    fn plain(exit_code: u8, message: String) -> Box<Self> {
        Box::new(Self {
            exit_code,
            mode: if exit_code == 3 {
                "secret_detected_abort"
            } else {
                "error"
            },
            tier: None,
            error_code: None,
            session_state: None,
            session_url: None,
            browser_page_id: None,
            bundle_path: None,
            requires_main_session_confirmation: false,
            message,
        })
    }
}

#[derive(Debug, Clone)]
pub struct ArchiveOutcome {
    pub project: String,
    pub task: String,
    pub action: String,
    pub session_url: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct WebReviewOverrides {
    pub model_override: Option<String>,
    pub gemini_mode_override: Option<String>,
    pub reuse_project_thread: bool,
    pub max_bundle_bytes: Option<usize>,
    pub r2_model_from_config: Option<String>,
    pub gemini_mode_by_tier: Option<TierModeConfig>,
    pub gemini_thinking_explicit_none: bool,
    pub pre_submit_timeout_ms_override: Option<u64>,
}

pub fn run_web_review(
    cfg: &WebConfig,
    req: &WebReviewRequest,
) -> Result<WebReviewOutcome, (u8, String)> {
    run_web_review_detailed(cfg, req).map_err(|f| (f.exit_code, f.message))
}

pub fn run_web_review_detailed(
    cfg: &WebConfig,
    req: &WebReviewRequest,
) -> Result<WebReviewOutcome, Box<WebFailureOutcome>> {
    run_web_review_with_overrides(cfg, req, &WebReviewOverrides::default())
}

pub fn run_web_review_with_overrides(
    cfg: &WebConfig,
    req: &WebReviewRequest,
    overrides: &WebReviewOverrides,
) -> Result<WebReviewOutcome, Box<WebFailureOutcome>> {
    validate_slug("project", &req.project).map_err(|e| WebFailureOutcome::plain(2, e))?;
    validate_slug("task", &req.task).map_err(|e| WebFailureOutcome::plain(2, e))?;
    validate_slug("round", &req.round).map_err(|e| WebFailureOutcome::plain(2, e))?;

    let repo_canon = fs::canonicalize(&req.repo).map_err(|e| {
        WebFailureOutcome::plain(
            1,
            format!(
                "failed to canonicalize repository '{}': {e}",
                req.repo.display()
            ),
        )
    })?;
    let (raw_diff, summary) =
        load_diff_with_raw(&repo_canon, &req.source).map_err(|e| WebFailureOutcome::plain(1, e))?;
    let scan = scan_static_flags(&summary);

    if scan.prod_secret_count > 0
        || scan
            .flags
            .iter()
            .any(|f| f.category == "hardcoded-secret" && !f.in_test)
    {
        return Err(WebFailureOutcome::plain(
            3,
            "hardcoded secret detected in diff; refusing review upload".to_string(),
        ));
    }

    let decision = route_diff(&summary, &scan, req.tier_override);
    if !req.force_web
        && matches!(
            decision.tier,
            ReviewTier::Empty | ReviewTier::Exempt | ReviewTier::Quick
        )
    {
        if req.round.eq_ignore_ascii_case("R1") {
            mark_r1_reuse_ineligible(&cfg.state_dir, &req.project, &req.task);
        }
        return Ok(WebReviewOutcome {
            mode: WebReviewMode::LocalFastPath,
            tier: decision.tier,
            session_url: None,
            raw_report_path: None,
            bundle_path: None,
            review_decision: None,
            error_code: None,
            warning: None,
        });
    }

    let bundle_req = BundleRequest {
        repo: repo_canon.clone(),
        source: req.source.clone(),
        project: req.project.clone(),
        task: req.task.clone(),
        round: req.round.clone(),
        tier_override: req.tier_override,
        contract_file: req.contract_file.clone(),
        max_bundle_bytes: overrides
            .max_bundle_bytes
            .unwrap_or(DEFAULT_MAX_BUNDLE_BYTES),
    };

    let bundle = match build_review_bundle_from_loaded(
        &bundle_req,
        &repo_canon,
        &raw_diff,
        &summary,
        &scan,
        &cfg.state_dir,
        &cfg.drive_root,
    ) {
        Ok(b) => b,
        Err(BundleError::SecretDetected { details }) => {
            return Err(WebFailureOutcome::plain(
                3,
                format!(
                    "hardcoded secret detected; aborting upload: {}",
                    details.join("; ")
                ),
            ));
        }
        Err(BundleError::Other(msg)) => return Err(WebFailureOutcome::plain(1, msg)),
    };

    if let BrowserDriver::Safari(ref scfg) = cfg.driver {
        let spath = state_file_path(&cfg.state_dir, &req.project, &req.task);
        let prior_state = if spath.exists() {
            read_session_state(&spath).ok()
        } else {
            None
        };
        let is_same_round_inflight = prior_state.as_ref().is_some_and(|st| {
            st.in_progress && !st.archived && st.last_round.eq_ignore_ascii_case(&req.round)
        });
        if !is_same_round_inflight {
            let prior_last_model = read_persisted_last_model(&spath);
            let precheck_err = match resolve_turn_session_plan_with_overrides(
                cfg,
                prior_state.as_ref(),
                prior_last_model.as_deref(),
                bundle.tier,
                &req.round,
                overrides,
            ) {
                Ok(plan) if plan.using_project_thread => {
                    let check_res = (|| -> Result<(), WebDriverError> {
                        let _pre_lock =
                            BrowserLockGuard::acquire(&cfg.state_dir, Duration::from_secs(60))?;
                        let _ = check_project_thread_lease_before_submit(
                            &cfg.state_dir,
                            &req.project,
                            &req.task,
                            &req.round,
                            scfg,
                        )?;
                        Ok(())
                    })();
                    check_res.err()
                }
                Err(err) => Some(err),
                Ok(_) => None,
            };
            if let Some(err) = precheck_err {
                return handle_web_failure(
                    cfg,
                    req.allow_local_fallback,
                    bundle.tier,
                    Some(bundle.state_bundle_path),
                    err,
                );
            }
        }
    }

    sweep_stale_sessions(cfg, &req.project, &req.task);

    let drive_res = match guard_cross_driver_inflight_or_r2(cfg, req, &bundle) {
        Ok(Some(outcome)) => Ok(outcome),
        Err(err) => Err(err),
        Ok(None) => match &cfg.driver {
            BrowserDriver::OrcaBrowser => drive_orca_browser_review(cfg, req, &bundle, overrides),
            BrowserDriver::Chrome => {
                drive_chrome_hybrid_review_with_overrides(cfg, req, &bundle, overrides)
            }
            BrowserDriver::Safari(scfg) => {
                drive_safari_hybrid_review_with_overrides(cfg, req, &bundle, scfg, overrides)
            }
        },
    };

    match drive_res {
        Ok(outcome) => Ok(outcome),
        Err(err) => {
            if req.round.eq_ignore_ascii_case("R1")
                && err.session_state != WebSessionState::StillRunning
                && err.code != "SAFARI_SEND_UNCONFIRMED"
            {
                mark_r1_reuse_ineligible(&cfg.state_dir, &req.project, &req.task);
            }
            handle_web_failure(
                cfg,
                req.allow_local_fallback,
                bundle.tier,
                Some(bundle.state_bundle_path),
                err,
            )
        }
    }
}

pub fn wait_web_review(
    cfg: &WebConfig,
    req: &WebWaitRequest,
) -> Result<WebReviewOutcome, (u8, String)> {
    wait_web_review_detailed(cfg, req).map_err(|f| (f.exit_code, f.message))
}

pub fn wait_web_review_detailed(
    cfg: &WebConfig,
    req: &WebWaitRequest,
) -> Result<WebReviewOutcome, Box<WebFailureOutcome>> {
    validate_slug("project", &req.project).map_err(|e| WebFailureOutcome::plain(2, e))?;
    validate_slug("task", &req.task).map_err(|e| WebFailureOutcome::plain(2, e))?;
    if let Some(ref r) = req.round {
        validate_slug("round", r).map_err(|e| WebFailureOutcome::plain(2, e))?;
    }

    let spath = state_file_path(&cfg.state_dir, &req.project, &req.task);
    if !spath.exists() {
        return Err(WebFailureOutcome::plain(
            1,
            format!(
                "no saved Web Gemini session state found at '{}'",
                spath.display()
            ),
        ));
    }
    let mut state = read_session_state(&spath).map_err(|e| WebFailureOutcome::plain(1, e))?;
    if state.archived {
        return Err(WebFailureOutcome::plain(
            1,
            format!(
                "Web Gemini session for '{}/{}' is already archived",
                req.project, req.task
            ),
        ));
    }
    if let Some(ref want_round) = req.round
        && !want_round.eq_ignore_ascii_case(&state.last_round)
    {
        return Err(WebFailureOutcome::plain(
            1,
            format!(
                "cannot `web-wait` for round '{}' when last submitted round in state is '{}'",
                want_round, state.last_round
            ),
        ));
    }
    let round = req
        .round
        .clone()
        .unwrap_or_else(|| state.last_round.clone());
    let tier = state
        .tier
        .as_deref()
        .and_then(ReviewTier::parse_override)
        .unwrap_or(ReviewTier::Standard);

    match classify_session_driver(cfg, &state) {
        SessionDriverKind::Safari => {
            return match wait_safari_review_session(cfg, &spath, &mut state, &round, tier) {
                Ok(out) => Ok(out),
                Err(err) => {
                    handle_web_failure(cfg, req.allow_local_fallback, tier, state.bundle_path, err)
                }
            };
        }
        SessionDriverKind::Chrome => {
            return match wait_chrome_review_session(cfg, &spath, &mut state, &round, tier) {
                Ok(out) => Ok(out),
                Err(err) => {
                    handle_web_failure(cfg, req.allow_local_fallback, tier, state.bundle_path, err)
                }
            };
        }
        SessionDriverKind::OrcaBrowser => {}
    }

    let mut wait_inner = || -> Result<WebReviewOutcome, WebDriverError> {
        let _lock = BrowserLockGuard::acquire(&cfg.state_dir, Duration::from_secs(60))?;
        let Some((page_id, tab_url)) = find_existing_gemini_tab(
            cfg,
            state.browser_page_id.as_deref(),
            Some(&state.session_url),
        )?
        else {
            return Err(WebDriverError::new(
                "WEB_TAB_NOT_FOUND",
                "no active Gemini browser tab found in Orca to attach `web-wait`",
            )
            .with_session(
                WebSessionState::FailedVerified,
                Some(state.session_url.clone()),
                state.browser_page_id.clone(),
            ));
        };

        if is_reusable_thread_url(&state.session_url) {
            if tab_url.trim().trim_end_matches('/')
                != state.session_url.trim().trim_end_matches('/')
            {
                goto_url(cfg, &page_id, &state.session_url)?;
            }
        } else if state.browser_page_id.as_deref() != Some(page_id.as_str()) {
            return Err(WebDriverError::new(
                "WEB_TAB_NOT_FOUND",
                "original in-flight Gemini browser page is no longer open and no reusable thread URL was recorded",
            )
            .with_session(
                WebSessionState::FailedVerified,
                Some(state.session_url.clone()),
                state.browser_page_id.clone(),
            ));
        }

        let baseline = ResponseBaseline {
            count: state.baseline_count,
            last_text: state.baseline_last_text.clone(),
        };

        let expected_url =
            is_reusable_app_thread_url(&state.session_url).then_some(state.session_url.as_str());
        let res = poll_gemini_response_for_turn(
            cfg,
            &page_id,
            &baseline,
            expected_url,
            Some(&state.thread_tag),
        )
        .and_then(|(final_url, raw_text, parsed_json)| {
            finalize_web_success(
                cfg,
                &spath,
                &req.project,
                &req.task,
                &round,
                tier,
                &state.thread_tag,
                page_id.clone(),
                final_url,
                raw_text,
                parsed_json,
                &baseline,
                state.bundle_path.clone(),
                state.last_mode.clone(),
            )
        });
        match res {
            Ok(out) => Ok(out),
            Err(err) => {
                if err.session_state == WebSessionState::StillRunning {
                    if let Some(ref u) = err.session_url
                        && is_reusable_thread_url(u)
                    {
                        state.session_url = u.clone();
                    }
                    state.browser_page_id = Some(page_id);
                    state.in_progress = true;
                    state.updated_at_epoch_secs = now_epoch_secs();
                    let _ = write_session_state(&spath, &state);
                } else {
                    state.in_progress = false;
                    state.last_round_succeeded = false;
                    state.updated_at_epoch_secs = now_epoch_secs();
                    let _ = write_session_state(&spath, &state);
                }
                Err(err)
            }
        }
    };

    match wait_inner() {
        Ok(out) => Ok(out),
        Err(err) => handle_web_failure(cfg, req.allow_local_fallback, tier, state.bundle_path, err),
    }
}

pub fn archive_web_session(
    cfg: &WebConfig,
    project: &str,
    task: &str,
) -> Result<ArchiveOutcome, String> {
    validate_slug("project", project)?;
    validate_slug("task", task)?;

    let spath = state_file_path(&cfg.state_dir, project, task);
    if !spath.exists() {
        return Ok(ArchiveOutcome {
            project: project.to_string(),
            task: task.to_string(),
            action: "no_web_session".to_string(),
            session_url: None,
        });
    }

    let mut state = read_session_state(&spath)?;
    if state.in_progress {
        return Err(
            "cannot archive an in-progress Web Gemini session; harvest or finish it via `web-wait` first"
                .to_string(),
        );
    }
    if state.archived {
        return Ok(ArchiveOutcome {
            project: project.to_string(),
            task: task.to_string(),
            action: "already_archived".to_string(),
            session_url: Some(state.session_url),
        });
    }
    if state
        .last_mode
        .as_deref()
        .is_some_and(|m| m.eq_ignore_ascii_case("Tasks"))
        || is_registered_project_thread(&cfg.state_dir, project, &state.session_url)
    {
        state.archive_action = Some("protected_tasks_or_project_thread".to_string());
        write_session_state(&spath, &state)?;
        return Ok(ArchiveOutcome {
            project: project.to_string(),
            task: task.to_string(),
            action: "skipped_pinned_or_tasks_thread".to_string(),
            session_url: Some(state.session_url),
        });
    }

    let action = match classify_session_driver(cfg, &state) {
        SessionDriverKind::Safari => archive_safari_sidebar_thread(cfg, &state)?,
        SessionDriverKind::Chrome => archive_chrome_sidebar_thread(cfg, &state)?,
        SessionDriverKind::OrcaBrowser => archive_sidebar_thread(
            cfg,
            &state.thread_tag,
            &state.session_url,
            &state.project,
            &state.task,
        )?,
    };

    if is_archive_terminal_action(&action) {
        state.archived = true;
        state.in_progress = false;
        state.archive_action = Some(action.clone());
        state.updated_at_epoch_secs = now_epoch_secs();
        write_session_state(&spath, &state)?;
    }

    Ok(ArchiveOutcome {
        project: project.to_string(),
        task: task.to_string(),
        action,
        session_url: Some(state.session_url),
    })
}

fn drive_orca_browser_review(
    cfg: &WebConfig,
    req: &WebReviewRequest,
    bundle: &BundleOutcome,
    overrides: &WebReviewOverrides,
) -> Result<WebReviewOutcome, WebDriverError> {
    let _lock = BrowserLockGuard::acquire(&cfg.state_dir, Duration::from_secs(60))?;
    let spath = state_file_path(&cfg.state_dir, &req.project, &req.task);
    let thread_tag = format!("[Review:{}:{}]", req.project, req.task);

    // Seamless in-flight re-entry: if the exact same `(project, task, round)` is still running or
    // just completed in an existing Gemini tab, attach and harvest without reloading or re-uploading.
    if spath.exists()
        && let Ok(mut prior) = read_session_state(&spath)
        && prior.in_progress
        && !prior.archived
        && prior.last_round.eq_ignore_ascii_case(&req.round)
        && let Some(outcome) =
            probe_or_wait_orca_inflight_inner(cfg, &spath, &mut prior, req, bundle, false)?
    {
        return Ok(outcome);
    }

    let mut prior_state = if spath.exists() {
        read_session_state(&spath).ok()
    } else {
        None
    };
    let prior_last_model = read_persisted_last_model(&spath);
    let plan = resolve_turn_session_plan_with_overrides(
        cfg,
        prior_state.as_ref(),
        prior_last_model.as_deref(),
        bundle.tier,
        &req.round,
        overrides,
    )?;

    maybe_archive_prior_before_r1(cfg, &spath, &req.round, false, &mut prior_state, |old| {
        archive_prior_session_unlocked(cfg, old)
    });

    let (page_id, current_tab_url) = ensure_gemini_tab(cfg)?;

    let (mut snap_url, mut cur_snap, baseline) = if let Some(ref target_url) = plan.reuse_url {
        if current_tab_url.trim().trim_end_matches('/') != target_url.trim().trim_end_matches('/') {
            goto_url(cfg, &page_id, target_url)?;
        }
        let (mut u, mut s) = snapshot_interactive(cfg, &page_id)?;
        if is_auth_or_captcha_blocked(&u, &s) {
            return Err(WebDriverError::new(
                "WEB_AUTH_OR_CAPTCHA",
                "Orca browser is not signed in to Gemini or encountered a verification challenge; please sign in manually in Orca browser",
            )
            .with_session(WebSessionState::AuthBlocked, Some(u), Some(page_id)));
        }
        if plan.model_switch_needed
            && select_gemini_model_for_target(cfg, &page_id, &s, &plan.effective_model)?
        {
            (u, s) = snapshot_interactive(cfg, &page_id)?;
        }
        if plan.effective_thinking.is_some()
            && select_gemini_thinking_for_level_and_model(
                cfg,
                &page_id,
                &s,
                &plan.effective_model,
                plan.effective_thinking,
            )?
        {
            (u, s) = snapshot_interactive(cfg, &page_id)?;
        }
        let b = capture_response_baseline(cfg, &page_id)?;
        (u, s, b)
    } else {
        let (mut u, mut s, b) = prepare_r1_new_chat(cfg, &page_id, &current_tab_url)?;
        if select_gemini_mode_for_target(cfg, &page_id, &s, plan.effective_mode)? {
            (u, s) = snapshot_interactive(cfg, &page_id)?;
        }
        verify_orca_mode_after_switch(cfg, &page_id, &mut u, &mut s, plan.effective_mode)?;
        if select_gemini_model_for_target(cfg, &page_id, &s, &plan.effective_model)? {
            (u, s) = snapshot_interactive(cfg, &page_id)?;
        }
        if plan.effective_thinking.is_some()
            && select_gemini_thinking_for_level_and_model(
                cfg,
                &page_id,
                &s,
                &plan.effective_model,
                plan.effective_thinking,
            )?
        {
            (u, s) = snapshot_interactive(cfg, &page_id)?;
        }
        (u, s, b)
    };

    if upload_bundle_to_page(cfg, &page_id, &cur_snap, &bundle.state_bundle_path)? {
        (snap_url, cur_snap) = snapshot_interactive(cfg, &page_id)?;
    }

    let prompt = build_gemini_prompt_for_turn(
        cfg,
        req,
        bundle,
        &thread_tag,
        plan.reuse_url.is_some(),
        false,
    );
    fill_and_submit_prompt(cfg, &page_id, &cur_snap, &prompt)?;

    let initial_session_url = if is_reusable_thread_url(&snap_url) {
        snap_url
    } else {
        plan.reuse_url
            .clone()
            .unwrap_or_else(|| GEMINI_APP_URL.to_string())
    };
    let mut inflight_state = SessionState {
        project: req.project.clone(),
        task: req.task.clone(),
        session_url: initial_session_url,
        thread_tag: thread_tag.clone(),
        browser_page_id: Some(page_id.clone()),
        last_round: req.round.clone(),
        updated_at_epoch_secs: now_epoch_secs(),
        archived: false,
        archive_action: None,
        in_progress: true,
        last_round_succeeded: false,
        baseline_count: baseline.count,
        baseline_last_text: baseline.last_text.clone(),
        tier: Some(bundle.tier.as_str().to_string()),
        bundle_path: Some(bundle.state_bundle_path.clone()),
        last_mode: Some(plan.effective_mode.to_string()),
        safari_app_url: None,
        safari_account: None,
    };
    write_session_state_with_meta(&spath, &inflight_state, Some(&plan.effective_model))
        .map_err(|e| WebDriverError::new("STATE_WRITE_ERROR", e))?;

    let expected_url = is_reusable_app_thread_url(&inflight_state.session_url)
        .then_some(inflight_state.session_url.as_str());
    let res =
        poll_gemini_response_for_turn(cfg, &page_id, &baseline, expected_url, Some(&thread_tag))
            .and_then(|(final_url, raw_text, parsed_json)| {
                finalize_web_success_with_model(
                    cfg,
                    &spath,
                    &req.project,
                    &req.task,
                    &req.round,
                    bundle.tier,
                    &thread_tag,
                    page_id.clone(),
                    final_url,
                    raw_text,
                    parsed_json,
                    &baseline,
                    Some(bundle.state_bundle_path.clone()),
                    Some(plan.effective_mode.to_string()),
                    Some(&plan.effective_model),
                )
            });
    match res {
        Ok(out) => Ok(out),
        Err(err) => {
            if err.code != "WEB_TAB_URL_DRIFTED"
                && let Some(ref u) = err.session_url
                && is_reusable_thread_url(u)
            {
                inflight_state.session_url = u.clone();
            }
            inflight_state.in_progress = err.session_state == WebSessionState::StillRunning;
            inflight_state.updated_at_epoch_secs = now_epoch_secs();
            let _ =
                write_session_state_with_meta(&spath, &inflight_state, Some(&plan.effective_model));
            Err(err)
        }
    }
}
