//! Cross-driver session classification, unlocked archival dispatch, and conservative
//! in-flight / R2 cross-driver guards preventing duplicate submission across browsers.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use crate::chrome_driver::{
    archive_chrome_sidebar_thread_unlocked, probe_or_wait_chrome_inflight_unlocked,
};
use crate::chrome_jxa::resolve_configured_profile;
use crate::config::{BrowserDriver, WebConfig};
use crate::gemini_app_wait::{
    read_consistent_session_and_handoff_unlocked,
    wait_gemini_app_review_session_with_meta_and_log_dir,
};
use crate::orca_browser::{find_existing_gemini_tab, is_reusable_thread_url};
use crate::orca_exec::{BrowserLockGuard, WebDriverError, WebSessionState};
use crate::orca_poll::{
    InFlightProbe, ResponseBaseline, poll_gemini_response_for_turn,
    probe_inflight_turn_once_for_turn,
};
use crate::orca_snapshot::{extract_url_slug, is_gemini_origin, is_reusable_app_thread_url};
use crate::router::ReviewTier;
use crate::safari_driver::{
    archive_safari_sidebar_thread_unlocked, probe_or_wait_safari_inflight_unlocked,
};
use crate::web_gemini::{WebReviewOutcome, WebReviewRequest};
use crate::web_state::{
    SessionState, archive_sidebar_thread_unlocked, finalize_web_success, now_epoch_secs,
    state_file_path, write_session_state,
};
use crate::web_state_handoff::is_reusable_gemini_app_url;

#[derive(Debug, Clone)]
pub struct InflightBundleMeta {
    pub tier: ReviewTier,
    pub bundle_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionDriverKind {
    OrcaBrowser,
    Chrome,
    Safari,
    GeminiApp,
}

impl SessionDriverKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OrcaBrowser => "orca-browser",
            Self::Chrome => "chrome",
            Self::Safari => "safari",
            Self::GeminiApp => "gemini-app",
        }
    }
}

pub fn current_driver_kind(cfg: &WebConfig) -> SessionDriverKind {
    match &cfg.driver {
        BrowserDriver::OrcaBrowser => SessionDriverKind::OrcaBrowser,
        BrowserDriver::Chrome => SessionDriverKind::Chrome,
        BrowserDriver::Safari(_) => SessionDriverKind::Safari,
        BrowserDriver::GeminiApp => SessionDriverKind::GeminiApp,
    }
}

pub fn classify_session_driver(cfg: &WebConfig, state: &SessionState) -> SessionDriverKind {
    match state
        .browser_page_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(pid) if pid.starts_with("safari:") => SessionDriverKind::Safari,
        Some(pid) if pid.starts_with("chrome:") => SessionDriverKind::Chrome,
        Some(pid) if pid.starts_with("gemini-app:") => SessionDriverKind::GeminiApp,
        Some(_) => SessionDriverKind::OrcaBrowser,
        None => {
            if state.session_url.starts_with("gemini-app://") {
                SessionDriverKind::GeminiApp
            } else if state.safari_app_url.is_some() || state.safari_account.is_some() {
                SessionDriverKind::Safari
            } else {
                current_driver_kind(cfg)
            }
        }
    }
}

/// Dispatch archival for a prior session while the caller already holds `BrowserLockGuard`.
pub(crate) fn archive_prior_session_unlocked(
    cfg: &WebConfig,
    old: &SessionState,
) -> Result<String, String> {
    match classify_session_driver(cfg, old) {
        SessionDriverKind::Safari => archive_safari_sidebar_thread_unlocked(cfg, old),
        SessionDriverKind::Chrome => resolve_configured_profile(cfg)
            .map_err(|e| format!("{}: {}", e.code, e.message))
            .and_then(|p| archive_chrome_sidebar_thread_unlocked(cfg, old, p.as_ref())),
        SessionDriverKind::OrcaBrowser => archive_sidebar_thread_unlocked(
            cfg,
            &old.thread_tag,
            &old.session_url,
            &old.project,
            &old.task,
        ),
        SessionDriverKind::GeminiApp => Ok("skipped_pinned_or_tasks_thread".to_string()),
    }
}

/// Shared pre-dispatch guard (runs BEFORE bundling or creating `turn_dir`):
/// 1. Strict `handoff_v1` integrity check (`WEB_STATE_CORRUPT`).
/// 2. Same-task different-round `in_progress` -> `WEB_INFLIGHT_UNCONFIRMED`.
/// 3. Cross-driver same-round `in_progress` -> strictly read-only probe/wait on the original driver.
/// 4. Bidirectional cross-driver R2 involving `Safari` or `GeminiApp` -> `WEB_DRIVER_MISMATCH`.
pub(crate) fn guard_cross_driver_inflight_or_r2(
    cfg: &WebConfig,
    req: &WebReviewRequest,
    meta: &InflightBundleMeta,
    gemini_app_log_dir_override: Option<&Path>,
) -> Result<Option<WebReviewOutcome>, WebDriverError> {
    let spath = state_file_path(&cfg.state_dir, &req.project, &req.task);
    if !spath.exists() {
        return Ok(None);
    }

    let _lock = BrowserLockGuard::acquire(&cfg.state_dir, Duration::from_secs(60))?;
    let Some((mut prior, handoff_meta)) =
        read_consistent_session_and_handoff_unlocked(&spath, &req.project, &req.task)?
    else {
        return Ok(None);
    };
    if prior.archived {
        return Ok(None);
    }

    let prior_kind = classify_session_driver(cfg, &prior);
    let cur_kind = current_driver_kind(cfg);

    // Reject same-task different-round in-flight regardless of driver.
    if prior.in_progress && !prior.last_round.eq_ignore_ascii_case(&req.round) {
        return Err(WebDriverError::new(
            "WEB_INFLIGHT_UNCONFIRMED",
            format!(
                "task '{}/{}' already has an in-progress turn for round '{}'; harvest it via `web-wait` before starting '{}'",
                req.project, req.task, prior.last_round, req.round
            ),
        )
        .with_session(
            WebSessionState::FailedVerified,
            Some(prior.session_url.clone()),
            prior.browser_page_id.clone(),
        ));
    }

    // Same-round in-flight Gemini.app handoff (both same-driver AND cross-driver) recovers
    // immediately from the lock-consistent snapshot before requiring --mount-root or bundling!
    if prior.in_progress
        && prior.last_round.eq_ignore_ascii_case(&req.round)
        && (handoff_meta.is_some() || prior_kind == SessionDriverKind::GeminiApp)
    {
        let Some(hm) = handoff_meta else {
            return Err(WebDriverError::new(
                "WEB_STATE_CORRUPT",
                "in-progress Gemini.app session state is missing required handoff_v1 metadata",
            )
            .with_session(
                WebSessionState::FailedVerified,
                Some(prior.session_url.clone()),
                prior.browser_page_id.clone(),
            ));
        };
        drop(_lock);
        let res = wait_gemini_app_review_session_with_meta_and_log_dir(
            cfg,
            &spath,
            &mut prior,
            &req.round,
            meta.tier,
            &hm,
            gemini_app_log_dir_override,
        )?;
        return Ok(Some(res));
    }

    if prior_kind == cur_kind {
        return Ok(None);
    }

    // 1) Cross-driver same-round in-flight: strictly read-only resume on original driver.
    if prior.in_progress && prior.last_round.eq_ignore_ascii_case(&req.round) {
        let inflight_meta = InflightBundleMeta {
            tier: meta.tier,
            bundle_path: meta
                .bundle_path
                .clone()
                .or_else(|| prior.bundle_path.clone()),
        };
        return match prior_kind {
            SessionDriverKind::Safari => probe_or_wait_safari_inflight_unlocked(
                cfg,
                &spath,
                &mut prior,
                req,
                &inflight_meta,
                true,
            ),
            SessionDriverKind::Chrome => {
                probe_or_wait_chrome_inflight_unlocked(cfg, &spath, &mut prior, req, &inflight_meta)
            }
            SessionDriverKind::OrcaBrowser => {
                probe_or_wait_orca_inflight_unlocked(cfg, &spath, &mut prior, req, &inflight_meta)
            }
            SessionDriverKind::GeminiApp => Ok(None),
        };
    }

    // 2) Bidirectional cross-driver R2 involving Safari or GeminiApp -> reject conservatively.
    let prior_reusable = is_reusable_app_thread_url(&prior.session_url)
        || is_reusable_gemini_app_url(&prior.session_url);
    if !req.round.trim().eq_ignore_ascii_case("R1")
        && prior_reusable
        && (prior.last_round_succeeded || !prior.last_round.eq_ignore_ascii_case("R1"))
        && (matches!(
            prior_kind,
            SessionDriverKind::Safari | SessionDriverKind::GeminiApp
        ) || cur_kind == SessionDriverKind::GeminiApp)
    {
        return Err(WebDriverError::new(
            "WEB_DRIVER_MISMATCH",
            format!(
                "cannot run {} on '{}' for a session created in '{}'; switch driver back to '{}' or run a fresh task",
                req.round,
                cur_kind.as_str(),
                prior_kind.as_str(),
                prior_kind.as_str()
            ),
        )
        .with_session(
            WebSessionState::NotStarted,
            Some(prior.session_url.clone()),
            prior.browser_page_id.clone(),
        ));
    }

    Ok(None)
}

/// Shared 4-state in-flight probe finisher across Orca, Chrome, and Safari drivers.
/// When `strict_cross_driver` is `true`, preserves `prior` untouched on disk on any non-success
/// outcome and turns `IdleOrNotRunning` into `WEB_INFLIGHT_UNCONFIRMED` (never re-submitting).
#[allow(clippy::too_many_arguments)]
pub(crate) fn finish_inflight_probe_unlocked<F>(
    cfg: &WebConfig,
    spath: &Path,
    prior: &mut SessionState,
    req: &WebReviewRequest,
    meta: &InflightBundleMeta,
    driver_label: &str,
    page_id: String,
    tab_url: String,
    probe: InFlightProbe,
    strict_cross_driver: bool,
    poll_fn: F,
) -> Result<Option<WebReviewOutcome>, WebDriverError>
where
    F: FnOnce(&ResponseBaseline, Option<&str>) -> Result<(String, String, Value), WebDriverError>,
{
    let thread_tag = format!("[Review:{}:{}]", req.project, req.task);
    let prior_base = ResponseBaseline {
        count: prior.baseline_count,
        last_text: prior.baseline_last_text.clone(),
    };
    let saved_slug = is_reusable_app_thread_url(&prior.session_url)
        .then(|| extract_url_slug(&prior.session_url));
    let drifted = |probe_url: &str| -> bool {
        saved_slug.as_ref().is_some_and(|want| {
            !is_reusable_app_thread_url(probe_url) || extract_url_slug(probe_url) != *want
        })
    };
    let mark_failed = |p: &mut SessionState| {
        if !strict_cross_driver && !p.is_send_unconfirmed() {
            p.in_progress = false;
            p.last_round_succeeded = false;
            p.updated_at_epoch_secs = now_epoch_secs();
            let _ = write_session_state(spath, p);
        }
    };

    let is_settlement = matches!(probe, InFlightProbe::NeedsTrackerSettlement { .. });
    match probe {
        InFlightProbe::Completed {
            url,
            text,
            parsed_json,
        } => {
            if drifted(&url) {
                if prior.is_send_unconfirmed() {
                    return Err(WebDriverError::new(
                        "SAFARI_SEND_UNCONFIRMED",
                        "post-click submission unconfirmed (WEB_TAB_URL_DRIFTED: tab drifted during in-flight probe)",
                    )
                    .with_session(
                        WebSessionState::FailedVerified,
                        Some(prior.session_url.clone()),
                        Some(page_id),
                    ));
                }
                mark_failed(prior);
                return Err(WebDriverError::new(
                    "WEB_TAB_URL_DRIFTED",
                    format!(
                        "{driver_label} tab drifted away from saved thread during in-flight probe"
                    ),
                )
                .with_session(
                    WebSessionState::FailedVerified,
                    Some(prior.session_url.clone()),
                    Some(page_id),
                ));
            }
            match finalize_web_success(
                cfg,
                spath,
                &req.project,
                &req.task,
                &req.round,
                meta.tier,
                &thread_tag,
                page_id,
                url,
                text,
                parsed_json,
                &prior_base,
                meta.bundle_path.clone(),
                prior.last_mode.clone(),
            ) {
                Ok(out) => Ok(Some(out)),
                Err(err) => {
                    mark_failed(prior);
                    Err(err)
                }
            }
        }
        InFlightProbe::ActiveGenerating { url: live_url }
        | InFlightProbe::NeedsTrackerSettlement { url: live_url } => {
            if is_settlement && prior.is_send_unconfirmed() {
                return Err(WebDriverError::new(
                    "SAFARI_SEND_UNCONFIRMED",
                    "previous submission click was unconfirmed and tab reported non-ready turn state; refusing to clear unconfirmed guard or duplicate click",
                )
                .with_session(
                    WebSessionState::FailedVerified,
                    Some(prior.session_url.clone()),
                    Some(page_id),
                ));
            }
            if drifted(&live_url) {
                if prior.is_send_unconfirmed() {
                    return Err(WebDriverError::new(
                        "SAFARI_SEND_UNCONFIRMED",
                        "post-click submission unconfirmed (WEB_TAB_URL_DRIFTED: tab drifted during in-flight probe)",
                    )
                    .with_session(
                        WebSessionState::FailedVerified,
                        Some(prior.session_url.clone()),
                        Some(page_id),
                    ));
                }
                mark_failed(prior);
                return Err(WebDriverError::new(
                    "WEB_TAB_URL_DRIFTED",
                    format!(
                        "{driver_label} tab drifted away from saved thread during in-flight probe"
                    ),
                )
                .with_session(
                    WebSessionState::FailedVerified,
                    Some(prior.session_url.clone()),
                    Some(page_id),
                ));
            }
            if prior.is_send_unconfirmed() {
                prior.archive_action = None;
                let _ = write_session_state(spath, prior);
            }
            let exp_url = if is_reusable_app_thread_url(&prior.session_url) {
                Some(prior.session_url.as_str())
            } else if is_reusable_app_thread_url(&live_url) {
                Some(live_url.as_str())
            } else {
                None
            };
            let res =
                poll_fn(&prior_base, exp_url).and_then(|(final_url, raw_text, parsed_json)| {
                    finalize_web_success(
                        cfg,
                        spath,
                        &req.project,
                        &req.task,
                        &req.round,
                        meta.tier,
                        &thread_tag,
                        page_id.clone(),
                        final_url,
                        raw_text,
                        parsed_json,
                        &prior_base,
                        meta.bundle_path.clone(),
                        prior.last_mode.clone(),
                    )
                });
            match res {
                Ok(out) => Ok(Some(out)),
                Err(err) => {
                    if !strict_cross_driver {
                        if err.code != "WEB_TAB_URL_DRIFTED"
                            && let Some(ref u) = err.session_url
                            && is_reusable_thread_url(u)
                        {
                            prior.session_url = u.clone();
                        }
                        prior.in_progress = err.session_state == WebSessionState::StillRunning;
                        if !prior.in_progress {
                            prior.last_round_succeeded = false;
                        }
                        prior.updated_at_epoch_secs = now_epoch_secs();
                        let _ = write_session_state(spath, prior);
                    }
                    Err(err)
                }
            }
        }
        InFlightProbe::AuthBlocked => {
            mark_failed(prior);
            Err(WebDriverError::new(
                "WEB_AUTH_OR_CAPTCHA",
                format!(
                    "{driver_label} Gemini session encountered a sign-in or verification challenge"
                ),
            )
            .with_session(WebSessionState::AuthBlocked, Some(tab_url), Some(page_id)))
        }
        InFlightProbe::IdleOrNotRunning => {
            if prior.is_send_unconfirmed() {
                Err(WebDriverError::new(
                    "SAFARI_SEND_UNCONFIRMED",
                    "previous submission click was unconfirmed and window now appears idle; refusing to duplicate click",
                )
                .with_session(
                    WebSessionState::FailedVerified,
                    Some(prior.session_url.clone()),
                    Some(page_id),
                ))
            } else if strict_cross_driver {
                Err(WebDriverError::new(
                    "WEB_INFLIGHT_UNCONFIRMED",
                    format!("in-flight {driver_label} session reported idle without output; refusing to duplicate submit on switched driver"),
                )
                .with_session(
                    WebSessionState::FailedVerified,
                    Some(prior.session_url.clone()),
                    Some(page_id),
                ))
            } else {
                Ok(None)
            }
        }
    }
}

pub(crate) fn probe_or_wait_orca_inflight_unlocked(
    cfg: &WebConfig,
    spath: &Path,
    prior: &mut SessionState,
    req: &WebReviewRequest,
    meta: &InflightBundleMeta,
) -> Result<Option<WebReviewOutcome>, WebDriverError> {
    probe_or_wait_orca_inflight_inner(cfg, spath, prior, req, meta, true)
}

pub(crate) fn probe_or_wait_orca_inflight_inner(
    cfg: &WebConfig,
    spath: &Path,
    prior: &mut SessionState,
    req: &WebReviewRequest,
    meta: &InflightBundleMeta,
    strict_cross_driver: bool,
) -> Result<Option<WebReviewOutcome>, WebDriverError> {
    let found = find_existing_gemini_tab(
        cfg,
        prior.browser_page_id.as_deref(),
        Some(&prior.session_url),
    );
    let (tab_id, tab_url) = match found {
        Ok(Some((id, url))) if is_gemini_origin(&url) => (id, url),
        Ok(_) => {
            if strict_cross_driver {
                return Err(WebDriverError::new(
                    "WEB_TAB_NOT_FOUND",
                    "original in-flight Orca Gemini tab not found; refusing to re-submit on switched driver",
                )
                .with_session(
                    WebSessionState::FailedVerified,
                    Some(prior.session_url.clone()),
                    prior.browser_page_id.clone(),
                ));
            }
            return Ok(None);
        }
        Err(e) => {
            return if strict_cross_driver {
                Err(e)
            } else {
                Ok(None)
            };
        }
    };

    let same_target = if is_reusable_thread_url(&prior.session_url) {
        tab_url.trim().trim_end_matches('/') == prior.session_url.trim().trim_end_matches('/')
    } else {
        prior.browser_page_id.as_deref() == Some(tab_id.as_str())
    };
    if !same_target {
        if strict_cross_driver {
            return Err(WebDriverError::new(
                "WEB_TAB_URL_DRIFTED",
                "original in-flight Orca tab drifted away from saved thread; refusing to re-submit on switched driver",
            )
            .with_session(
                WebSessionState::FailedVerified,
                Some(prior.session_url.clone()),
                Some(tab_id),
            ));
        }
        return Ok(None);
    }

    let prior_base = ResponseBaseline {
        count: prior.baseline_count,
        last_text: prior.baseline_last_text.clone(),
    };
    let probe =
        probe_inflight_turn_once_for_turn(cfg, &tab_id, &prior_base, Some(&prior.thread_tag))?;
    let poll_tab = tab_id.clone();
    let tag = prior.thread_tag.clone();
    finish_inflight_probe_unlocked(
        cfg,
        spath,
        prior,
        req,
        meta,
        "Orca browser",
        tab_id,
        tab_url,
        probe,
        strict_cross_driver,
        |base, exp_url| poll_gemini_response_for_turn(cfg, &poll_tab, base, exp_url, Some(&tag)),
    )
}
