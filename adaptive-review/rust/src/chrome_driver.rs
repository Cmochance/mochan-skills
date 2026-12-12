//! Hybrid local Google Chrome driver (`orca computer` native AX clicks + Chrome JXA `DataTransfer` & sync polling).

use std::collections::HashSet;
use std::path::Path;
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

use crate::bundle::BundleOutcome;
use crate::chrome_jxa::{
    ChromeTabTarget, ResolvedChromeProfile, ensure_chrome_gemini_tab,
    find_existing_chrome_gemini_tab, jxa_archive_thread, jxa_capture_baseline, jxa_goto_url,
    jxa_insert_prompt, jxa_poll_turn_once, jxa_prepare_new_chat, jxa_reload_tab,
    jxa_set_thinking_in_thread, jxa_upload_bundle_datatransfer, jxa_verify_sent,
    next_window_tag_nonce, resolve_configured_profile, run_jxa_op,
};
use crate::config::{BrowserDriver, WebConfig};
use crate::orca_browser::is_reusable_thread_url;
use crate::orca_exec::{BrowserLockGuard, WebDriverError, WebSessionState, run_orca_json};
use crate::orca_poll::{
    GEMINI_APP_URL, InFlightProbe, PollStepOutcome, ResponseBaseline, TurnPollTracker,
};
use crate::orca_snapshot::{extract_review_json, extract_url_slug, is_reusable_app_thread_url};
use crate::router::ReviewTier;
use crate::web_gemini::{WebReviewOutcome, WebReviewRequest};
use crate::web_state::{
    SessionState, archive_sidebar_thread_unlocked, build_gemini_prompt, finalize_web_success,
    map_profile_config_error, maybe_archive_prior_before_r1, now_epoch_secs, read_session_state,
    resolve_turn_session_plan, state_file_path, write_session_state,
};

struct TitleTagGuard<'a> {
    cfg: &'a WebConfig,
    win_id: String,
    tab_id: String,
    tag: String,
}

impl Drop for TitleTagGuard<'_> {
    fn drop(&mut self) {
        let _ = run_jxa_op(
            self.cfg,
            &["untag_title", &self.win_id, &self.tab_id, &self.tag],
        );
    }
}

pub fn is_chrome_session_state(cfg: &WebConfig, state: &SessionState) -> bool {
    match state
        .browser_page_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(pid) => pid.starts_with("chrome:"),
        None => cfg.driver == BrowserDriver::Chrome,
    }
}

pub fn drive_chrome_hybrid_review(
    cfg: &WebConfig,
    req: &WebReviewRequest,
    bundle: &BundleOutcome,
) -> Result<WebReviewOutcome, WebDriverError> {
    let _ = cfg
        .resolve_profile_for_turn(bundle.tier, &req.round)
        .map_err(map_profile_config_error)?;
    let profile = resolve_configured_profile(cfg)?;

    let _lock = BrowserLockGuard::acquire(&cfg.state_dir, Duration::from_secs(60))?;
    let spath = state_file_path(&cfg.state_dir, &req.project, &req.task);
    let thread_tag = format!("[Review:{}:{}]", req.project, req.task);

    // Seamless in-flight re-entry for same (project, task, round) on an active Chrome tab.
    if spath.exists()
        && let Ok(mut prior) = read_session_state(&spath)
        && prior.in_progress
        && !prior.archived
        && prior.last_round.eq_ignore_ascii_case(&req.round)
        && let Ok(Some(tab)) =
            find_existing_chrome_gemini_tab(cfg, prior.browser_page_id.as_deref(), profile.as_ref())
    {
        let page_id = tab.to_page_id();
        let same_target = if is_reusable_thread_url(&prior.session_url) {
            tab.url.trim().trim_end_matches('/') == prior.session_url.trim().trim_end_matches('/')
        } else {
            prior.browser_page_id.as_deref() == Some(page_id.as_str())
        };
        if same_target {
            let prior_base = ResponseBaseline {
                count: prior.baseline_count,
                last_text: prior.baseline_last_text.clone(),
            };
            let saved_slug = is_reusable_app_thread_url(&prior.session_url)
                .then(|| extract_url_slug(&prior.session_url));
            let check_inflight_drift = |probe_url: &str| -> bool {
                if let Some(ref want) = saved_slug {
                    !is_reusable_app_thread_url(probe_url) || extract_url_slug(probe_url) != *want
                } else {
                    false
                }
            };
            match probe_chrome_inflight_once(cfg, &tab, &prior_base)? {
                InFlightProbe::Completed {
                    url,
                    text,
                    parsed_json,
                } => {
                    if check_inflight_drift(&url) {
                        prior.in_progress = false;
                        prior.last_round_succeeded = false;
                        prior.updated_at_epoch_secs = now_epoch_secs();
                        let _ = write_session_state(&spath, &prior);
                        return Err(WebDriverError::new(
                            "WEB_TAB_URL_DRIFTED",
                            "tab drifted away from saved thread during in-flight probe",
                        )
                        .with_session(
                            WebSessionState::FailedVerified,
                            Some(prior.session_url.clone()),
                            Some(page_id),
                        ));
                    }
                    return finalize_web_success(
                        cfg,
                        &spath,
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
                    );
                }
                InFlightProbe::ActiveGenerating { url: live_url } => {
                    if check_inflight_drift(&live_url) {
                        prior.in_progress = false;
                        prior.last_round_succeeded = false;
                        prior.updated_at_epoch_secs = now_epoch_secs();
                        let _ = write_session_state(&spath, &prior);
                        return Err(WebDriverError::new(
                            "WEB_TAB_URL_DRIFTED",
                            "tab drifted away from saved thread during in-flight probe",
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
                    match poll_chrome_gemini_response(cfg, &tab, &prior_base, exp_url) {
                        Ok((final_url, raw_text, parsed_json)) => {
                            return finalize_web_success(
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
                                &prior_base,
                                Some(bundle.state_bundle_path.clone()),
                                prior.last_mode.clone(),
                            );
                        }
                        Err(err) => {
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
                            let _ = write_session_state(&spath, &prior);
                            return Err(err);
                        }
                    }
                }
                InFlightProbe::AuthBlocked => {
                    prior.in_progress = false;
                    prior.last_round_succeeded = false;
                    prior.updated_at_epoch_secs = now_epoch_secs();
                    let _ = write_session_state(&spath, &prior);
                    return Err(WebDriverError::new(
                        "WEB_AUTH_OR_CAPTCHA",
                        "Chrome Gemini session encountered a sign-in or verification challenge",
                    )
                    .with_session(
                        WebSessionState::AuthBlocked,
                        Some(tab.url),
                        Some(page_id),
                    ));
                }
                InFlightProbe::IdleOrNotRunning => {}
            }
        }
    }

    let mut prior_state = if spath.exists() {
        read_session_state(&spath).ok()
    } else {
        None
    };
    let preferred_page = prior_state
        .as_ref()
        .and_then(|s| s.browser_page_id.as_deref());
    let target = ensure_chrome_gemini_tab(cfg, preferred_page, profile.as_ref())?;
    let page_id = target.to_page_id();

    maybe_archive_prior_before_r1(&spath, &req.round, &mut prior_state, |old| {
        if is_chrome_session_state(cfg, old) {
            let slug = extract_url_slug(&old.session_url);
            jxa_archive_thread(cfg, &target, &old.thread_tag, &slug, &old.project)
        } else {
            archive_sidebar_thread_unlocked(
                cfg,
                &old.thread_tag,
                &old.session_url,
                &old.project,
                &old.task,
            )
        }
    });

    let plan = resolve_turn_session_plan(cfg, prior_state.as_ref(), bundle.tier, &req.round)?;

    let (active_url, baseline) = if let Some(ref target_url) = plan.reuse_url {
        let u =
            if target.url.trim().trim_end_matches('/') != target_url.trim().trim_end_matches('/') {
                jxa_goto_url(cfg, &target, target_url)?
            } else {
                target.url.clone()
            };
        jxa_set_thinking_in_thread(cfg, &target, plan.effective_thinking)?;
        let b = jxa_capture_baseline(cfg, &target)?;
        (u, b)
    } else {
        let u = jxa_prepare_new_chat(cfg, &target, plan.effective_mode, plan.effective_thinking)?;
        let b = jxa_capture_baseline(cfg, &target)?;
        (u, b)
    };

    jxa_upload_bundle_datatransfer(cfg, &target, &bundle.state_bundle_path)?;

    let prompt = build_gemini_prompt(cfg, req, bundle, &thread_tag, plan.reuse_url.is_some());
    let q_before = jxa_insert_prompt(cfg, &target, &prompt)?;

    submit_prompt_via_orca_computer(cfg, &target, q_before, &req.task)?;

    let initial_session_url = if is_reusable_thread_url(&active_url) {
        active_url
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
    };
    write_session_state(&spath, &inflight_state)
        .map_err(|e| WebDriverError::new("STATE_WRITE_ERROR", e))?;

    let expected_url = is_reusable_app_thread_url(&inflight_state.session_url)
        .then_some(inflight_state.session_url.as_str());
    match poll_chrome_gemini_response(cfg, &target, &baseline, expected_url) {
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

pub fn wait_chrome_review_session(
    cfg: &WebConfig,
    spath: &Path,
    state: &mut SessionState,
    round: &str,
    tier: ReviewTier,
) -> Result<WebReviewOutcome, WebDriverError> {
    let profile = resolve_configured_profile(cfg)?;
    let _lock = BrowserLockGuard::acquire(&cfg.state_dir, Duration::from_secs(60))?;
    let Some(target) =
        find_existing_chrome_gemini_tab(cfg, state.browser_page_id.as_deref(), profile.as_ref())?
    else {
        return Err(WebDriverError::new(
            "WEB_TAB_NOT_FOUND",
            "no active Chrome Gemini window/tab found matching session to attach `web-wait`",
        )
        .with_session(
            WebSessionState::FailedVerified,
            Some(state.session_url.clone()),
            state.browser_page_id.clone(),
        ));
    };
    let page_id = target.to_page_id();

    if is_reusable_thread_url(&state.session_url) {
        if target.url.trim().trim_end_matches('/') != state.session_url.trim().trim_end_matches('/')
        {
            let _ = jxa_goto_url(cfg, &target, &state.session_url)?;
        }
    } else if state.browser_page_id.as_deref() != Some(page_id.as_str()) {
        return Err(WebDriverError::new(
            "WEB_TAB_NOT_FOUND",
            "original in-flight Chrome Gemini tab is no longer open and no reusable thread URL was recorded",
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
    match poll_chrome_gemini_response(cfg, &target, &baseline, expected_url) {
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

pub fn archive_chrome_sidebar_thread(
    cfg: &WebConfig,
    state: &SessionState,
) -> Result<String, String> {
    let profile =
        resolve_configured_profile(cfg).map_err(|e| format!("{}: {}", e.code, e.message))?;
    let _lock = BrowserLockGuard::acquire(&cfg.state_dir, Duration::from_secs(60))
        .map_err(|e| format!("{}: {}", e.code, e.message))?;
    archive_chrome_sidebar_thread_unlocked(cfg, state, profile.as_ref())
}

pub(crate) fn archive_chrome_sidebar_thread_unlocked(
    cfg: &WebConfig,
    state: &SessionState,
    profile: Option<&ResolvedChromeProfile>,
) -> Result<String, String> {
    let target = ensure_chrome_gemini_tab(cfg, state.browser_page_id.as_deref(), profile)
        .map_err(|e| format!("{}: {}", e.code, e.message))?;
    let slug = extract_url_slug(&state.session_url);
    jxa_archive_thread(cfg, &target, &state.thread_tag, &slug, &state.project)
}

fn submit_prompt_via_orca_computer(
    cfg: &WebConfig,
    target: &ChromeTabTarget,
    query_count_before: u64,
    session_label: &str,
) -> Result<(), WebDriverError> {
    let fast_mode = cfg.poll_interval_ms <= 200;
    let ready_attempts = if fast_mode { 2 } else { 18 };
    let ready_sleep = if fast_mode {
        Duration::from_millis(15)
    } else {
        Duration::from_millis(450)
    };

    let mut clicked_via_ax = false;
    if let Ok(Some(cg_wid)) = correlate_cg_window_id(cfg, target) {
        let wid_str = cg_wid.to_string();
        let cu_session = format!("ar-chrome-{session_label}");
        'wait_enable: for attempt in 0..ready_attempts {
            for query_kw in ["发送", "Send"] {
                let Ok(state_val) = run_orca_json(
                    &cfg.orca_bin,
                    &[
                        "computer",
                        "get-app-state",
                        "--app",
                        "com.google.Chrome",
                        "--window-id",
                        &wid_str,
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
                            "com.google.Chrome",
                            "--window-id",
                            &wid_str,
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
    }

    let verify_sleep = Duration::from_millis(cfg.poll_interval_ms.clamp(20, 200));
    if clicked_via_ax {
        for _ in 0..8 {
            if jxa_verify_sent(cfg, target, query_count_before) {
                return Ok(());
            }
            thread::sleep(verify_sleep);
        }
    }

    // Fallback when background Chrome window is minimized/off-Space and AX click did not fire
    for attempt in 0..ready_attempts {
        let fb = run_jxa_op(
            cfg,
            &["click_send_fallback", &target.win_id, &target.tab_id],
        )?;
        if fb.get("clicked").and_then(Value::as_bool).unwrap_or(false) {
            for _ in 0..8 {
                if jxa_verify_sent(cfg, target, query_count_before) {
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
        "CHROME_SEND_CLICK_FAILED",
        "failed to submit prompt in Chrome via both `orca computer click` and JXA fallback",
    )
    .with_session(
        WebSessionState::FailedVerified,
        Some(target.url.clone()),
        Some(target.to_page_id()),
    ))
}

fn correlate_cg_window_id(
    cfg: &WebConfig,
    target: &ChromeTabTarget,
) -> Result<Option<u64>, WebDriverError> {
    let tag = next_window_tag_nonce();
    run_jxa_op(cfg, &["tag_title", &target.win_id, &target.tab_id, &tag])?;
    let _guard = TitleTagGuard {
        cfg,
        win_id: target.win_id.clone(),
        tab_id: target.tab_id.clone(),
        tag: tag.clone(),
    };

    let max_attempts = if cfg.poll_interval_ms <= 200 { 2 } else { 4 };
    for attempt in 0..max_attempts {
        let list_val = run_orca_json(
            &cfg.orca_bin,
            &[
                "computer",
                "list-windows",
                "--app",
                "com.google.Chrome",
                "--json",
            ],
            None,
        )?;

        if let Some(arr) = list_val
            .pointer("/result/windows")
            .and_then(Value::as_array)
        {
            for w in arr {
                let title = w.get("title").and_then(Value::as_str).unwrap_or("");
                if title.contains(&tag) {
                    return Ok(w.get("id").and_then(Value::as_u64));
                }
            }
        }
        if attempt + 1 < max_attempts {
            thread::sleep(Duration::from_millis(35));
        }
    }
    Ok(None)
}

fn parse_send_button_index(state_val: &Value) -> Option<u64> {
    let disabled: HashSet<u64> = state_val
        .pointer("/result/snapshot/disabledElementIndexes")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_u64).collect())
        .unwrap_or_default();
    let tree = state_val
        .pointer("/result/snapshot/treeText")
        .and_then(Value::as_str)?;

    for raw_line in tree.lines() {
        let trimmed = raw_line.trim();
        let Some((idx_tok, rest)) = trimmed.split_once(char::is_whitespace) else {
            continue;
        };
        let Ok(idx) = idx_tok.parse::<u64>() else {
            continue;
        };
        if disabled.contains(&idx) {
            continue;
        }
        let rest_lower = rest.trim().to_ascii_lowercase();
        if rest_lower.contains("(disabled)")
            || rest.contains("更多选项")
            || rest_lower.contains("more options")
        {
            continue;
        }
        if let Some(label) = rest.trim().strip_prefix("button ") {
            let lbl = label.trim();
            let lbl_lower = lbl.to_ascii_lowercase();
            if lbl == "发送"
                || lbl == "提交"
                || lbl.starts_with("发送消息")
                || lbl_lower == "send"
                || lbl_lower == "submit"
                || lbl_lower.starts_with("send message")
            {
                return Some(idx);
            }
        }
    }
    None
}

fn probe_chrome_inflight_once(
    cfg: &WebConfig,
    target: &ChromeTabTarget,
    baseline: &ResponseBaseline,
) -> Result<InFlightProbe, WebDriverError> {
    let payload = jxa_poll_turn_once(cfg, target, baseline)?;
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
        .unwrap_or(GEMINI_APP_URL)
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

fn poll_chrome_gemini_response(
    cfg: &WebConfig,
    target: &ChromeTabTarget,
    baseline: &ResponseBaseline,
    expected_url: Option<&str>,
) -> Result<(String, String, Value), WebDriverError> {
    let page_id = target.to_page_id();
    let mut tracker = TurnPollTracker::new_with_expected_url(cfg, expected_url);
    loop {
        let payload = eval_chrome_poll_with_retry(cfg, target, baseline, &tracker.last_url)?;
        match tracker.step(cfg, &page_id, &payload) {
            PollStepOutcome::Ready {
                url,
                text,
                parsed_json,
            } => return Ok((url, text, parsed_json)),
            PollStepOutcome::ReloadOnce { url, settle_dur } => {
                let landed = jxa_reload_tab(cfg, target, &url)?;
                if !is_reusable_app_thread_url(&landed)
                    || extract_url_slug(&landed) != extract_url_slug(&url)
                {
                    return Err(WebDriverError::new(
                        "WEB_TAB_URL_DRIFTED",
                        format!(
                            "Chrome tab drifted after reload: expected '{url}', landed '{landed}'"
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

fn eval_chrome_poll_with_retry(
    cfg: &WebConfig,
    target: &ChromeTabTarget,
    baseline: &ResponseBaseline,
    last_url: &str,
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
        match jxa_poll_turn_once(cfg, target, baseline) {
            Ok(val) => return Ok(val),
            Err(err) => {
                let is_transient = matches!(
                    err.code,
                    "CHROME_OSASCRIPT_TIMEOUT" | "CHROME_OSASCRIPT_FAILED" | "CHROME_INVALID_JSON"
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
