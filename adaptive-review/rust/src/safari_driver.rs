//! Hybrid native macOS Safari driver (`orca computer` 1:1 `--window-id` AX clicks + Safari JXA `doJavaScript`).

use std::path::Path;
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

use crate::bundle::BundleOutcome;
use crate::chrome_driver::parse_send_button_index;
use crate::config::{BrowserDriver, SafariDriverConfig, WebConfig, normalize_gemini_app_url};
use crate::orca_browser::is_reusable_thread_url;
use crate::orca_exec::{BrowserLockGuard, WebDriverError, WebSessionState, run_orca_json};
use crate::orca_poll::{InFlightProbe, PollStepOutcome, ResponseBaseline, TurnPollTracker};
use crate::orca_snapshot::{extract_review_json, extract_url_slug, is_reusable_app_thread_url};
use crate::router::ReviewTier;
use crate::safari_jxa::{
    SafariTabTarget, ensure_safari_gemini_tab, find_existing_safari_gemini_tab,
    safari_jxa_archive_thread, safari_jxa_capture_baseline, safari_jxa_click_send_fallback,
    safari_jxa_goto_and_wait_history, safari_jxa_insert_prompt, safari_jxa_poll_turn_once,
    safari_jxa_prepare_new_chat, safari_jxa_reload_tab, safari_jxa_set_thinking_in_thread,
    safari_jxa_upload_bundle_datatransfer, safari_jxa_verify_sent, safari_jxa_verify_target,
};
use crate::web_driver_routing::{archive_prior_session_unlocked, finish_inflight_probe_unlocked};
use crate::web_gemini::{WebReviewOutcome, WebReviewRequest};
use crate::web_state::{
    SessionState, build_gemini_prompt, finalize_web_success, map_profile_config_error,
    maybe_archive_prior_before_r1, now_epoch_secs, read_session_state, resolve_turn_session_plan,
    state_file_path, write_session_state,
};

pub fn is_safari_session_state(cfg: &WebConfig, state: &SessionState) -> bool {
    match state
        .browser_page_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(pid) => pid.starts_with("safari:"),
        None => {
            state.safari_app_url.is_some()
                || state.safari_account.is_some()
                || matches!(cfg.driver, BrowserDriver::Safari(_))
        }
    }
}

fn rewrite_thread_url_for_safari_app_url(thread_url: &str, app_url: &str) -> String {
    let slug = extract_url_slug(thread_url);
    if !slug.is_empty() {
        format!("{}/{slug}", app_url.trim_end_matches('/'))
    } else {
        thread_url.to_string()
    }
}

pub fn drive_safari_hybrid_review(
    cfg: &WebConfig,
    req: &WebReviewRequest,
    bundle: &BundleOutcome,
    raw_scfg: &SafariDriverConfig,
) -> Result<WebReviewOutcome, WebDriverError> {
    let _ = cfg
        .resolve_profile_for_turn(bundle.tier, &req.round)
        .map_err(map_profile_config_error)?;
    let app_url = normalize_gemini_app_url(&raw_scfg.app_url).map_err(|msg| {
        WebDriverError::new("SAFARI_CONFIG_INVALID", msg).with_session(
            WebSessionState::NotStarted,
            None,
            None,
        )
    })?;
    let scfg = SafariDriverConfig {
        app_url,
        account_selector: raw_scfg
            .account_selector
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
    };

    let _lock = BrowserLockGuard::acquire(&cfg.state_dir, Duration::from_secs(60))?;
    let spath = state_file_path(&cfg.state_dir, &req.project, &req.task);
    let thread_tag = format!("[Review:{}:{}]", req.project, req.task);

    // Same-driver in-flight re-entry on active Safari window.
    if spath.exists()
        && let Ok(mut prior) = read_session_state(&spath)
        && prior.in_progress
        && !prior.archived
        && prior.last_round.eq_ignore_ascii_case(&req.round)
        && is_safari_session_state(cfg, &prior)
        && let Some(outcome) =
            probe_or_wait_safari_inflight_unlocked(cfg, &spath, &mut prior, req, bundle, false)?
    {
        return Ok(outcome);
    }

    let mut prior_state = if spath.exists() {
        read_session_state(&spath).ok()
    } else {
        None
    };
    let preferred_page = prior_state
        .as_ref()
        .and_then(|s| s.browser_page_id.as_deref())
        .filter(|pid| pid.starts_with("safari:"));
    let target = ensure_safari_gemini_tab(cfg, preferred_page, &scfg)?;
    let page_id = target.to_page_id();

    maybe_archive_prior_before_r1(&spath, &req.round, &mut prior_state, |old| {
        archive_prior_session_unlocked(cfg, old)
    });

    let plan = resolve_turn_session_plan(cfg, prior_state.as_ref(), bundle.tier, &req.round)?;

    let (active_url, baseline, expected_slug) = if let Some(ref reuse_url) = plan.reuse_url {
        let nav_url = rewrite_thread_url_for_safari_app_url(reuse_url, &scfg.app_url);
        let slug = extract_url_slug(&nav_url);
        let (u, hydrated_base) = safari_jxa_goto_and_wait_history(cfg, &target, &scfg, &nav_url)?;
        if plan.effective_thinking.is_some() {
            safari_jxa_set_thinking_in_thread(cfg, &target, &scfg, plan.effective_thinking, &slug)?;
        }
        let b = if hydrated_base.count > 0 && !hydrated_base.last_text.is_empty() {
            hydrated_base
        } else {
            safari_jxa_capture_baseline(cfg, &target, &scfg, &slug)?
        };
        (u, b, slug)
    } else {
        let u = safari_jxa_prepare_new_chat(
            cfg,
            &target,
            &scfg,
            plan.effective_mode,
            plan.effective_thinking,
        )?;
        let b = safari_jxa_capture_baseline(cfg, &target, &scfg, "")?;
        (u, b, String::new())
    };

    safari_jxa_upload_bundle_datatransfer(
        cfg,
        &target,
        &scfg,
        &bundle.state_bundle_path,
        &expected_slug,
    )?;

    let prompt = build_gemini_prompt(cfg, req, bundle, &thread_tag, plan.reuse_url.is_some());
    let q_before = safari_jxa_insert_prompt(cfg, &target, &scfg, &prompt, &expected_slug)?;

    submit_safari_prompt_via_orca_computer(
        cfg,
        &target,
        &scfg,
        q_before,
        &req.task,
        &expected_slug,
    )?;

    let initial_session_url = if is_reusable_thread_url(&active_url) {
        active_url
    } else {
        plan.reuse_url
            .clone()
            .unwrap_or_else(|| scfg.app_url.clone())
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
        safari_app_url: Some(scfg.app_url.clone()),
        safari_account: scfg.account_selector.clone(),
    };
    write_session_state(&spath, &inflight_state)
        .map_err(|e| WebDriverError::new("STATE_WRITE_ERROR", e))?;

    let expected_url = is_reusable_app_thread_url(&inflight_state.session_url)
        .then_some(inflight_state.session_url.as_str());
    match poll_safari_gemini_response(cfg, &target, &scfg, &baseline, expected_url) {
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
            Some(plan.effective_mode.to_string()),
        ),
        Err(err) => {
            if err.code != "WEB_TAB_URL_DRIFTED"
                && let Some(ref u) = err.session_url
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

pub(crate) fn probe_or_wait_safari_inflight_unlocked(
    cfg: &WebConfig,
    spath: &Path,
    prior: &mut SessionState,
    req: &WebReviewRequest,
    bundle: &BundleOutcome,
    strict_cross_driver: bool,
) -> Result<Option<WebReviewOutcome>, WebDriverError> {
    let scfg = cfg.effective_safari_config(Some(prior)).map_err(|msg| {
        WebDriverError::new("SAFARI_STATE_ROUTING_UNVERIFIED", msg).with_session(
            WebSessionState::FailedVerified,
            Some(prior.session_url.clone()),
            prior.browser_page_id.clone(),
        )
    })?;
    let tab_opt = find_existing_safari_gemini_tab(cfg, prior.browser_page_id.as_deref(), &scfg)?;
    let Some(tab) = tab_opt else {
        if strict_cross_driver {
            return Err(WebDriverError::new(
                "WEB_TAB_NOT_FOUND",
                "original in-flight Safari Gemini window not found; refusing to re-submit on switched driver",
            )
            .with_session(
                WebSessionState::FailedVerified,
                Some(prior.session_url.clone()),
                prior.browser_page_id.clone(),
            ));
        }
        return Ok(None);
    };
    let page_id = tab.to_page_id();
    let saved_slug = is_reusable_app_thread_url(&prior.session_url)
        .then(|| extract_url_slug(&prior.session_url));
    let same_target = if let Some(ref want) = saved_slug {
        is_reusable_app_thread_url(&tab.url) && extract_url_slug(&tab.url) == *want
    } else {
        prior.browser_page_id.as_deref() == Some(page_id.as_str())
    };
    if !same_target {
        if strict_cross_driver {
            return Err(WebDriverError::new(
                "WEB_TAB_URL_DRIFTED",
                "original in-flight Safari window drifted away from saved thread; refusing to re-submit on switched driver",
            )
            .with_session(
                WebSessionState::FailedVerified,
                Some(prior.session_url.clone()),
                Some(page_id),
            ));
        }
        return Ok(None);
    }

    let prior_base = ResponseBaseline {
        count: prior.baseline_count,
        last_text: prior.baseline_last_text.clone(),
    };
    let expected_slug = saved_slug.as_deref().unwrap_or("");
    let probe = probe_safari_inflight_once(cfg, &tab, &scfg, &prior_base, expected_slug)?;
    finish_inflight_probe_unlocked(
        cfg,
        spath,
        prior,
        req,
        bundle,
        "Safari",
        page_id,
        tab.url.clone(),
        probe,
        strict_cross_driver,
        |base, exp_url| poll_safari_gemini_response(cfg, &tab, &scfg, base, exp_url),
    )
}

pub fn wait_safari_review_session(
    cfg: &WebConfig,
    spath: &Path,
    state: &mut SessionState,
    round: &str,
    tier: ReviewTier,
) -> Result<WebReviewOutcome, WebDriverError> {
    let scfg = cfg.effective_safari_config(Some(state)).map_err(|msg| {
        WebDriverError::new("SAFARI_STATE_ROUTING_UNVERIFIED", msg).with_session(
            WebSessionState::FailedVerified,
            Some(state.session_url.clone()),
            state.browser_page_id.clone(),
        )
    })?;
    let _lock = BrowserLockGuard::acquire(&cfg.state_dir, Duration::from_secs(60))?;
    let Some(target) =
        find_existing_safari_gemini_tab(cfg, state.browser_page_id.as_deref(), &scfg)?
    else {
        return Err(WebDriverError::new(
            "WEB_TAB_NOT_FOUND",
            "no active Safari Gemini window found matching session to attach `web-wait`",
        )
        .with_session(
            WebSessionState::FailedVerified,
            Some(state.session_url.clone()),
            state.browser_page_id.clone(),
        ));
    };
    let page_id = target.to_page_id();

    if is_reusable_app_thread_url(&state.session_url) {
        let want_slug = extract_url_slug(&state.session_url);
        if extract_url_slug(&target.url) != want_slug {
            let nav_url = rewrite_thread_url_for_safari_app_url(&state.session_url, &scfg.app_url);
            let _ = safari_jxa_goto_and_wait_history(cfg, &target, &scfg, &nav_url)?;
        }
    } else if state.browser_page_id.as_deref() != Some(page_id.as_str()) {
        return Err(WebDriverError::new(
            "WEB_TAB_NOT_FOUND",
            "original in-flight Safari Gemini window is no longer open and no reusable thread URL was recorded",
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
    match poll_safari_gemini_response(cfg, &target, &scfg, &baseline, expected_url) {
        Ok((final_url, raw_text, parsed_json)) => finalize_web_success(
            cfg,
            spath,
            &state.project,
            &state.task,
            round,
            tier,
            &state.thread_tag,
            page_id,
            final_url,
            raw_text,
            parsed_json,
            &baseline,
            state.bundle_path.clone(),
            state.last_mode.clone(),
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
                let _ = write_session_state(spath, state);
            } else {
                state.in_progress = false;
                state.last_round_succeeded = false;
                state.updated_at_epoch_secs = now_epoch_secs();
                let _ = write_session_state(spath, state);
            }
            Err(err)
        }
    }
}

pub fn archive_safari_sidebar_thread(
    cfg: &WebConfig,
    state: &SessionState,
) -> Result<String, String> {
    let _lock = BrowserLockGuard::acquire(&cfg.state_dir, Duration::from_secs(60))
        .map_err(|e| format!("{}: {}", e.code, e.message))?;
    archive_safari_sidebar_thread_unlocked(cfg, state)
}

pub(crate) fn archive_safari_sidebar_thread_unlocked(
    cfg: &WebConfig,
    state: &SessionState,
) -> Result<String, String> {
    let scfg = cfg.effective_safari_config(Some(state))?;
    let target = ensure_safari_gemini_tab(cfg, state.browser_page_id.as_deref(), &scfg)
        .map_err(|e| format!("{}: {}", e.code, e.message))?;
    let slug = extract_url_slug(&state.session_url);
    safari_jxa_archive_thread(
        cfg,
        &target,
        &scfg,
        &state.thread_tag,
        &slug,
        &state.project,
    )
}

fn submit_safari_prompt_via_orca_computer(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    query_count_before: u64,
    session_label: &str,
    expected_slug: &str,
) -> Result<(), WebDriverError> {
    let fast_mode = cfg.poll_interval_ms <= 200;
    let ready_attempts = if fast_mode { 2 } else { 18 };
    let ready_sleep = if fast_mode {
        Duration::from_millis(15)
    } else {
        Duration::from_millis(450)
    };

    // Mandatory pre-click target guard before AX click (single-tab + origin + slot + account + idle).
    let _ = safari_jxa_verify_target(cfg, target, scfg, expected_slug, true)?;

    let mut clicked_via_ax = false;
    let cu_session = format!("ar-safari-{session_label}");
    'wait_enable: for attempt in 0..ready_attempts {
        for query_kw in ["发送", "Send"] {
            let Ok(state_val) = run_orca_json(
                &cfg.orca_bin,
                &[
                    "computer",
                    "get-app-state",
                    "--app",
                    "com.apple.Safari",
                    "--window-id",
                    &target.win_id,
                    "--session",
                    &cu_session,
                    "--query",
                    query_kw,
                    "--no-screenshot",
                    "--json",
                ],
                None,
            ) else {
                continue;
            };
            if let Some(send_idx) = parse_send_button_index(&state_val) {
                let idx_str = send_idx.to_string();
                if run_orca_json(
                    &cfg.orca_bin,
                    &[
                        "computer",
                        "click",
                        "--app",
                        "com.apple.Safari",
                        "--window-id",
                        &target.win_id,
                        "--session",
                        &cu_session,
                        "--element-index",
                        &idx_str,
                        "--no-screenshot",
                        "--json",
                    ],
                    None,
                )
                .is_ok()
                {
                    clicked_via_ax = true;
                    break 'wait_enable;
                }
            }
        }
        if attempt + 1 < ready_attempts {
            thread::sleep(ready_sleep);
        }
    }

    let verify_sleep = Duration::from_millis(cfg.poll_interval_ms.clamp(20, 200));
    if clicked_via_ax {
        for _ in 0..8 {
            if safari_jxa_verify_sent(cfg, target, scfg, query_count_before) {
                return Ok(());
            }
            thread::sleep(verify_sleep);
        }
    }

    // Fallback JS click (verifySafariWindowAndAccount enforced inside `click_send_fallback`).
    for attempt in 0..ready_attempts {
        if safari_jxa_click_send_fallback(cfg, target, scfg, expected_slug)? {
            for _ in 0..8 {
                if safari_jxa_verify_sent(cfg, target, scfg, query_count_before) {
                    return Ok(());
                }
                thread::sleep(verify_sleep);
            }
            break;
        }
        if attempt + 1 < ready_attempts {
            thread::sleep(ready_sleep);
        }
    }

    Err(WebDriverError::new(
        "SAFARI_SEND_CLICK_FAILED",
        "failed to confirm prompt submission in Safari via both `orca computer click` and JXA fallback",
    )
    .with_session(
        WebSessionState::NotStarted,
        Some(target.url.clone()),
        Some(target.to_page_id()),
    ))
}

fn probe_safari_inflight_once(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    baseline: &ResponseBaseline,
    expected_slug: &str,
) -> Result<InFlightProbe, WebDriverError> {
    let payload = safari_jxa_poll_turn_once(cfg, target, scfg, baseline, expected_slug)?;
    if payload
        .get("authBlocked")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Ok(InFlightProbe::AuthBlocked);
    }
    let url = payload
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or(&scfg.app_url)
        .to_string();
    if payload
        .get("ready")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let text = payload
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let parsed_json = extract_review_json(&text).unwrap_or_else(|| {
            json!({
                "decision": "UNKNOWN",
                "parse_fallback": true
            })
        });
        return Ok(InFlightProbe::Completed {
            url,
            text,
            parsed_json,
        });
    }
    if payload
        .get("isGenerating")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Ok(InFlightProbe::ActiveGenerating { url });
    }
    Ok(InFlightProbe::IdleOrNotRunning)
}

fn poll_safari_gemini_response(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    baseline: &ResponseBaseline,
    expected_url: Option<&str>,
) -> Result<(String, String, Value), WebDriverError> {
    let page_id = target.to_page_id();
    let mut tracker = TurnPollTracker::new_with_expected_url(cfg, expected_url);
    let initial_slug = expected_url
        .filter(|u| is_reusable_app_thread_url(u))
        .map(extract_url_slug)
        .unwrap_or_default();
    loop {
        let cur_slug = if is_reusable_app_thread_url(&tracker.last_url) {
            extract_url_slug(&tracker.last_url)
        } else {
            initial_slug.clone()
        };
        let payload =
            eval_safari_poll_with_retry(cfg, target, scfg, baseline, &tracker.last_url, &cur_slug)?;
        match tracker.step(cfg, &page_id, &payload) {
            PollStepOutcome::Ready {
                url,
                text,
                parsed_json,
            } => return Ok((url, text, parsed_json)),
            PollStepOutcome::ReloadOnce { url, settle_dur } => {
                let landed = safari_jxa_reload_tab(cfg, target, scfg, &url)?;
                if !is_reusable_app_thread_url(&landed)
                    || extract_url_slug(&landed) != extract_url_slug(&url)
                {
                    return Err(WebDriverError::new(
                        "WEB_TAB_URL_DRIFTED",
                        format!(
                            "Safari window drifted after reload: expected '{url}', landed '{landed}'"
                        ),
                    )
                    .with_session(
                        WebSessionState::FailedVerified,
                        Some(url),
                        Some(page_id),
                    ));
                }
                thread::sleep(settle_dur);
            }
            PollStepOutcome::Continue { sleep_dur } => {
                let effective_sleep = if cfg.poll_interval_ms <= 200 {
                    sleep_dur
                } else {
                    Duration::from_millis(cfg.poll_interval_ms.clamp(250, 2_000)).max(sleep_dur)
                };
                thread::sleep(effective_sleep);
            }
            PollStepOutcome::Failed(err) => return Err(err),
        }
    }
}

fn eval_safari_poll_with_retry(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    baseline: &ResponseBaseline,
    last_url: &str,
    expected_slug: &str,
) -> Result<Value, WebDriverError> {
    let retry_delay = if cfg.poll_interval_ms <= 200 {
        Duration::from_millis(10)
    } else {
        Duration::from_millis(350)
    };
    let page_id = target.to_page_id();
    let mut attempts = 0usize;
    loop {
        attempts += 1;
        match safari_jxa_poll_turn_once(cfg, target, scfg, baseline, expected_slug) {
            Ok(val) => return Ok(val),
            Err(err) => {
                let is_transient = matches!(
                    err.code,
                    "SAFARI_OSASCRIPT_TIMEOUT" | "SAFARI_OSASCRIPT_FAILED" | "SAFARI_INVALID_JSON"
                );
                if is_transient && attempts < 3 {
                    thread::sleep(retry_delay);
                    continue;
                }
                if is_transient {
                    return Err(err.with_session(
                        WebSessionState::StillRunning,
                        Some(last_url.to_string()),
                        Some(page_id),
                    ));
                }
                return Err(err);
            }
        }
    }
}
