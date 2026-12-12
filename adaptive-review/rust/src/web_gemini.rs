//! Web Gemini (`Carbon (medium) + Chat` + `@adaptive-review`) review orchestrator, liveness guard, and session state manager.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use crate::bundle::{
    BundleError, BundleOutcome, BundleRequest, DEFAULT_MAX_BUNDLE_BYTES,
    build_review_bundle_from_loaded,
};
use crate::chrome_driver::{
    archive_chrome_sidebar_thread, drive_chrome_hybrid_review, wait_chrome_review_session,
};
use crate::config::{BrowserDriver, WebConfig, atomic_write_private, validate_slug};
use crate::diff::{DiffSource, load_diff_with_raw};
use crate::orca_browser::{
    BrowserLockGuard, GEMINI_APP_URL, InFlightProbe, ResponseBaseline, WebDriverError,
    archive_sidebar_thread, capture_response_baseline, ensure_gemini_tab, fill_and_submit_prompt,
    find_existing_gemini_tab, goto_url, is_auth_or_captcha_blocked, is_reusable_thread_url,
    poll_gemini_response, prepare_r1_new_chat, probe_inflight_turn_once, select_gemini_mode,
    select_gemini_model, select_gemini_thinking_for_level, snapshot_interactive,
    upload_bundle_to_page,
};
use crate::orca_exec::WebSessionState;
use crate::orca_snapshot::is_gemini_origin;
use crate::router::{ReviewTier, route_diff};
use crate::scanner::scan_static_flags;
use crate::web_state::{
    SessionState, build_gemini_prompt, mark_r1_reuse_ineligible, now_epoch_secs,
    read_session_state, state_file_path, sweep_stale_sessions, write_session_state,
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
        max_bundle_bytes: DEFAULT_MAX_BUNDLE_BYTES,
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

    sweep_stale_sessions(cfg, &req.project, &req.task);

    let drive_res = match cfg.driver {
        BrowserDriver::OrcaBrowser => drive_orca_browser_review(cfg, req, &bundle),
        BrowserDriver::Chrome => drive_chrome_hybrid_review(cfg, req, &bundle),
    };

    match drive_res {
        Ok(outcome) => Ok(outcome),
        Err(err) => {
            if req.round.eq_ignore_ascii_case("R1")
                && err.session_state != WebSessionState::StillRunning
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

    let is_chrome_session = cfg.driver == BrowserDriver::Chrome
        || state
            .browser_page_id
            .as_deref()
            .is_some_and(|p| p.starts_with("chrome:"));

    if is_chrome_session {
        return match wait_chrome_review_session(cfg, &spath, &mut state, &round, tier) {
            Ok(out) => Ok(out),
            Err(err) => {
                handle_web_failure(cfg, req.allow_local_fallback, tier, state.bundle_path, err)
            }
        };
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

        match poll_gemini_response(cfg, &page_id, &baseline) {
            Ok((final_url, raw_text, parsed_json)) => finalize_web_success(
                cfg,
                &spath,
                &req.project,
                &req.task,
                &round,
                tier,
                &state.thread_tag,
                page_id,
                final_url,
                raw_text,
                parsed_json,
                &baseline,
                state.bundle_path.clone(),
            ),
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
    if state.archived {
        return Ok(ArchiveOutcome {
            project: project.to_string(),
            task: task.to_string(),
            action: "already_archived".to_string(),
            session_url: Some(state.session_url),
        });
    }

    let is_chrome_session = cfg.driver == BrowserDriver::Chrome
        || state
            .browser_page_id
            .as_deref()
            .is_some_and(|p| p.starts_with("chrome:"));

    let action = if is_chrome_session {
        archive_chrome_sidebar_thread(cfg, &state)?
    } else {
        archive_sidebar_thread(
            cfg,
            &state.thread_tag,
            &state.session_url,
            &state.project,
            &state.task,
        )?
    };

    if matches!(
        action.as_str(),
        "archived" | "deleted" | "already_absent_from_sidebar"
    ) {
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

fn handle_web_failure(
    cfg: &WebConfig,
    allow_local_fallback: bool,
    tier: ReviewTier,
    bundle_path: Option<PathBuf>,
    err: WebDriverError,
) -> Result<WebReviewOutcome, Box<WebFailureOutcome>> {
    // Hard invariant: NEVER downgrade to local review while the browser Gemini session is still actively running.
    if err.session_state == WebSessionState::StillRunning {
        return Err(Box::new(WebFailureOutcome {
            exit_code: 5,
            mode: "web_still_running",
            tier: Some(tier),
            error_code: Some(err.code.to_string()),
            session_state: Some(WebSessionState::StillRunning),
            session_url: err.session_url,
            browser_page_id: err.browser_page_id,
            bundle_path,
            requires_main_session_confirmation: false,
            message: format!("{}: {}", err.code, err.message),
        }));
    }

    if cfg.fallback_on_web_error || allow_local_fallback {
        Ok(WebReviewOutcome {
            mode: WebReviewMode::FallbackLocal,
            tier,
            session_url: err.session_url,
            raw_report_path: None,
            bundle_path,
            review_decision: None,
            error_code: Some(err.code.to_string()),
            warning: Some(format!(
                "[Web Gemini fallback -> local review ({})]: {}",
                err.code, err.message
            )),
        })
    } else {
        Err(Box::new(WebFailureOutcome {
            exit_code: 4,
            mode: "web_failed_pending_confirmation",
            tier: Some(tier),
            error_code: Some(err.code.to_string()),
            session_state: Some(err.session_state),
            session_url: err.session_url,
            browser_page_id: err.browser_page_id,
            bundle_path,
            requires_main_session_confirmation: true,
            message: format!(
                "{}: {} (verified web failure; ask main session to confirm Gemini browser state before passing --allow-local-fallback)",
                err.code, err.message
            ),
        }))
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn finalize_web_success(
    cfg: &WebConfig,
    spath: &Path,
    project: &str,
    task: &str,
    round: &str,
    tier: ReviewTier,
    thread_tag: &str,
    page_id: String,
    final_url: String,
    raw_text: String,
    parsed_json: Value,
    baseline: &ResponseBaseline,
    bundle_path: Option<PathBuf>,
) -> Result<WebReviewOutcome, WebDriverError> {
    let decision_str = parsed_json
        .get("decision")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    let report_path = cfg
        .state_dir
        .join(format!("{project}-{task}-{round}-gemini.md"));
    atomic_write_private(&report_path, raw_text.as_bytes())
        .map_err(|e| WebDriverError::new("STATE_WRITE_ERROR", e))?;

    let saved_url = if is_reusable_thread_url(&final_url) {
        final_url
    } else {
        GEMINI_APP_URL.to_string()
    };

    let state = SessionState {
        project: project.to_string(),
        task: task.to_string(),
        session_url: saved_url.clone(),
        thread_tag: thread_tag.to_string(),
        browser_page_id: Some(page_id),
        last_round: round.to_string(),
        updated_at_epoch_secs: now_epoch_secs(),
        archived: false,
        archive_action: None,
        in_progress: false,
        last_round_succeeded: true,
        baseline_count: baseline.count,
        baseline_last_text: baseline.last_text.clone(),
        tier: Some(tier.as_str().to_string()),
        bundle_path: bundle_path.clone(),
    };
    write_session_state(spath, &state).map_err(|e| WebDriverError::new("STATE_WRITE_ERROR", e))?;

    Ok(WebReviewOutcome {
        mode: WebReviewMode::WebCompleted,
        tier,
        session_url: Some(saved_url),
        raw_report_path: Some(report_path),
        bundle_path,
        review_decision: decision_str,
        error_code: None,
        warning: None,
    })
}

fn drive_orca_browser_review(
    cfg: &WebConfig,
    req: &WebReviewRequest,
    bundle: &BundleOutcome,
) -> Result<WebReviewOutcome, WebDriverError> {
    let target_thinking = cfg
        .resolve_thinking_for_tier(bundle.tier)
        .map_err(|msg| WebDriverError::new("WEB_THINKING_INVALID", msg))?;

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
        && let Ok(Some((tab_id, tab_url))) = find_existing_gemini_tab(
            cfg,
            prior.browser_page_id.as_deref(),
            Some(&prior.session_url),
        )
        && is_gemini_origin(&tab_url)
    {
        let same_target = if is_reusable_thread_url(&prior.session_url) {
            tab_url.trim().trim_end_matches('/') == prior.session_url.trim().trim_end_matches('/')
        } else {
            prior.browser_page_id.as_deref() == Some(tab_id.as_str())
        };
        if same_target {
            let prior_base = ResponseBaseline {
                count: prior.baseline_count,
                last_text: prior.baseline_last_text.clone(),
            };
            match probe_inflight_turn_once(cfg, &tab_id, &prior_base)? {
                InFlightProbe::Completed {
                    url,
                    text,
                    parsed_json,
                } => {
                    return finalize_web_success(
                        cfg,
                        &spath,
                        &req.project,
                        &req.task,
                        &req.round,
                        bundle.tier,
                        &thread_tag,
                        tab_id,
                        url,
                        text,
                        parsed_json,
                        &prior_base,
                        Some(bundle.state_bundle_path.clone()),
                    );
                }
                InFlightProbe::ActiveGenerating { .. } => {
                    match poll_gemini_response(cfg, &tab_id, &prior_base) {
                        Ok((final_url, raw_text, parsed_json)) => {
                            return finalize_web_success(
                                cfg,
                                &spath,
                                &req.project,
                                &req.task,
                                &req.round,
                                bundle.tier,
                                &thread_tag,
                                tab_id,
                                final_url,
                                raw_text,
                                parsed_json,
                                &prior_base,
                                Some(bundle.state_bundle_path.clone()),
                            );
                        }
                        Err(err) => {
                            if let Some(ref u) = err.session_url
                                && is_reusable_thread_url(u)
                            {
                                prior.session_url = u.clone();
                            }
                            prior.in_progress = err.session_state == WebSessionState::StillRunning;
                            if !prior.in_progress {
                                prior.last_round_succeeded = false;
                            }
                            prior.updated_at_epoch_secs = now_epoch_secs();
                            let _ = write_session_state(&spath, &prior);
                            return Err(err);
                        }
                    }
                }
                InFlightProbe::AuthBlocked | InFlightProbe::IdleOrNotRunning => {}
            }
        }
    }

    let (page_id, current_tab_url) = ensure_gemini_tab(cfg)?;

    let reuse_url = if !req.round.eq_ignore_ascii_case("R1") && spath.exists() {
        read_session_state(&spath)
            .ok()
            .filter(|s| {
                !s.archived && s.last_round_succeeded && is_reusable_thread_url(&s.session_url)
            })
            .map(|s| s.session_url)
    } else {
        None
    };

    let (mut snap_url, mut cur_snap, baseline) = if let Some(ref target_url) = reuse_url {
        if current_tab_url.trim().trim_end_matches('/') != target_url.trim().trim_end_matches('/') {
            goto_url(cfg, &page_id, target_url)?;
        }
        let (u, s) = snapshot_interactive(cfg, &page_id)?;
        if is_auth_or_captcha_blocked(&u, &s) {
            return Err(WebDriverError::new(
                "WEB_AUTH_OR_CAPTCHA",
                "Orca browser is not signed in to Gemini or encountered a verification challenge; please sign in manually in Orca browser",
            )
            .with_session(WebSessionState::AuthBlocked, Some(u), Some(page_id)));
        }
        let b = capture_response_baseline(cfg, &page_id)?;
        (u, s, b)
    } else {
        let (mut u, mut s, b) = prepare_r1_new_chat(cfg, &page_id, &current_tab_url)?;
        if select_gemini_model(cfg, &page_id, &s)? {
            (u, s) = snapshot_interactive(cfg, &page_id)?;
        }
        if select_gemini_thinking_for_level(cfg, &page_id, &s, target_thinking)? {
            (u, s) = snapshot_interactive(cfg, &page_id)?;
        }
        if select_gemini_mode(cfg, &page_id, &s)? {
            (u, s) = snapshot_interactive(cfg, &page_id)?;
        }
        (u, s, b)
    };

    if upload_bundle_to_page(cfg, &page_id, &cur_snap, &bundle.state_bundle_path)? {
        (snap_url, cur_snap) = snapshot_interactive(cfg, &page_id)?;
    }

    let prompt = build_gemini_prompt(cfg, req, bundle, &thread_tag, reuse_url.is_some());
    fill_and_submit_prompt(cfg, &page_id, &cur_snap, &prompt)?;

    // Persist `in_progress: true` immediately after submission so long-thinking turns can always be re-attached.
    let initial_session_url = if is_reusable_thread_url(&snap_url) {
        snap_url
    } else {
        reuse_url.unwrap_or_else(|| GEMINI_APP_URL.to_string())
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
    };
    write_session_state(&spath, &inflight_state)
        .map_err(|e| WebDriverError::new("STATE_WRITE_ERROR", e))?;

    match poll_gemini_response(cfg, &page_id, &baseline) {
        Ok((final_url, raw_text, parsed_json)) => finalize_web_success(
            cfg,
            &spath,
            &req.project,
            &req.task,
            &req.round,
            bundle.tier,
            &thread_tag,
            page_id,
            final_url,
            raw_text,
            parsed_json,
            &baseline,
            Some(bundle.state_bundle_path.clone()),
        ),
        Err(err) => {
            if let Some(ref u) = err.session_url
                && is_reusable_thread_url(u)
            {
                inflight_state.session_url = u.clone();
            }
            inflight_state.in_progress = err.session_state == WebSessionState::StillRunning;
            inflight_state.updated_at_epoch_secs = now_epoch_secs();
            let _ = write_session_state(&spath, &inflight_state);
            Err(err)
        }
    }
}
