//! Cross-driver session classification, unlocked archival dispatch, and conservative
//! in-flight / R2 cross-driver guards preventing duplicate submission across browsers.

use std::path::Path;
use std::time::Duration;

use serde_json::Value;

use crate::bundle::BundleOutcome;
use crate::chrome_driver::{
    archive_chrome_sidebar_thread_unlocked, probe_or_wait_chrome_inflight_unlocked,
};
use crate::chrome_jxa::resolve_configured_profile;
use crate::config::{BrowserDriver, WebConfig};
use crate::orca_browser::is_reusable_thread_url;
use crate::orca_exec::{BrowserLockGuard, WebDriverError, WebSessionState};
use crate::orca_poll::{InFlightProbe, ResponseBaseline};
use crate::orca_snapshot::{extract_url_slug, is_reusable_app_thread_url};
use crate::safari_driver::{
    archive_safari_sidebar_thread_unlocked, probe_or_wait_safari_inflight_unlocked,
};
use crate::web_gemini::{WebReviewOutcome, WebReviewRequest, probe_or_wait_orca_inflight_unlocked};
use crate::web_state::{
    SessionState, archive_sidebar_thread_unlocked, finalize_web_success, now_epoch_secs,
    read_session_state, state_file_path, write_session_state,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionDriverKind {
    OrcaBrowser,
    Chrome,
    Safari,
}

pub fn current_driver_kind(cfg: &WebConfig) -> SessionDriverKind {
    match &cfg.driver {
        BrowserDriver::OrcaBrowser => SessionDriverKind::OrcaBrowser,
        BrowserDriver::Chrome => SessionDriverKind::Chrome,
        BrowserDriver::Safari(_) => SessionDriverKind::Safari,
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
        Some(_) => SessionDriverKind::OrcaBrowser,
        None => {
            if state.safari_app_url.is_some() || state.safari_account.is_some() {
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
    }
}

/// Shared pre-dispatch guard under `BrowserLockGuard`:
/// 1. Cross-driver same-round `in_progress` -> strictly read-only probe/wait on the original driver;
///    missing/drifted/idle tabs preserve the saved state file untouched and return an error without
///    ever opening a new window, uploading, or re-submitting on the switched driver.
/// 2. Cross-driver completed R1 -> R2 from Safari to Chrome/Orca -> rejected immediately with
///    `WEB_DRIVER_MISMATCH` (`NotStarted`, zero upload/send, saved state preserved).
pub(crate) fn guard_cross_driver_inflight_or_r2(
    cfg: &WebConfig,
    req: &WebReviewRequest,
    bundle: &BundleOutcome,
) -> Result<Option<WebReviewOutcome>, WebDriverError> {
    let spath = state_file_path(&cfg.state_dir, &req.project, &req.task);
    if !spath.exists() {
        return Ok(None);
    }

    let _lock = BrowserLockGuard::acquire(&cfg.state_dir, Duration::from_secs(60))?;
    let Ok(mut prior) = read_session_state(&spath) else {
        return Ok(None);
    };
    if prior.archived {
        return Ok(None);
    }

    let prior_kind = classify_session_driver(cfg, &prior);
    let cur_kind = current_driver_kind(cfg);
    if prior_kind == cur_kind {
        return Ok(None);
    }

    // 1) Cross-driver same-round in-flight: strictly read-only resume on original driver.
    if prior.in_progress && prior.last_round.eq_ignore_ascii_case(&req.round) {
        return match prior_kind {
            SessionDriverKind::Safari => {
                probe_or_wait_safari_inflight_unlocked(cfg, &spath, &mut prior, req, bundle, true)
            }
            SessionDriverKind::Chrome => {
                probe_or_wait_chrome_inflight_unlocked(cfg, &spath, &mut prior, req, bundle)
            }
            SessionDriverKind::OrcaBrowser => {
                probe_or_wait_orca_inflight_unlocked(cfg, &spath, &mut prior, req, bundle)
            }
        };
    }

    // 2) Cross-driver reverse R2 (`Safari` -> `Chrome` / `OrcaBrowser`): reject conservatively.
    if !req.round.trim().eq_ignore_ascii_case("R1")
        && is_reusable_app_thread_url(&prior.session_url)
        && (prior.last_round_succeeded || !prior.last_round.eq_ignore_ascii_case("R1"))
        && prior_kind == SessionDriverKind::Safari
    {
        return Err(WebDriverError::new(
            "WEB_DRIVER_MISMATCH",
            "cannot run R2 on Chrome/Orca for an R1 session created in Safari; switch driver back to 'safari' to finish R2 or run a fresh task",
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
    bundle: &BundleOutcome,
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
        if !strict_cross_driver {
            p.in_progress = false;
            p.last_round_succeeded = false;
            p.updated_at_epoch_secs = now_epoch_secs();
            let _ = write_session_state(spath, p);
        }
    };

    match probe {
        InFlightProbe::Completed {
            url,
            text,
            parsed_json,
        } => {
            if drifted(&url) {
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
            finalize_web_success(
                cfg,
                spath,
                &req.project,
                &req.task,
                &req.round,
                bundle.tier,
                &thread_tag,
                page_id,
                url,
                text,
                parsed_json,
                &prior_base,
                Some(bundle.state_bundle_path.clone()),
                prior.last_mode.clone(),
            )
            .map(Some)
        }
        InFlightProbe::ActiveGenerating { url: live_url } => {
            if drifted(&live_url) {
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
            let exp_url = if is_reusable_app_thread_url(&prior.session_url) {
                Some(prior.session_url.as_str())
            } else if is_reusable_app_thread_url(&live_url) {
                Some(live_url.as_str())
            } else {
                None
            };
            match poll_fn(&prior_base, exp_url) {
                Ok((final_url, raw_text, parsed_json)) => finalize_web_success(
                    cfg,
                    spath,
                    &req.project,
                    &req.task,
                    &req.round,
                    bundle.tier,
                    &thread_tag,
                    page_id,
                    final_url,
                    raw_text,
                    parsed_json,
                    &prior_base,
                    Some(bundle.state_bundle_path.clone()),
                    prior.last_mode.clone(),
                )
                .map(Some),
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
            if strict_cross_driver {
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
