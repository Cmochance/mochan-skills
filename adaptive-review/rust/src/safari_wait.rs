//! Safari in-flight probe, `web-wait` re-attachment, response polling, and sidebar archive helpers.

use std::path::Path;
use std::thread;
use std::time::Duration;

use serde_json::Value;

use crate::bundle::BundleOutcome;
use crate::config::{SafariDriverConfig, WebConfig};
use crate::orca_browser::is_reusable_thread_url;
use crate::orca_exec::{BrowserLockGuard, WebDriverError, WebSessionState};
use crate::orca_poll::{
    InFlightProbe, PollStepOutcome, ResponseBaseline, TurnPollTracker,
    classify_inflight_poll_payload,
};
use crate::orca_snapshot::{extract_url_slug, is_reusable_app_thread_url};
use crate::project_thread::{
    close_safari_task_without_releasing_others, is_shared_ready_hydrating,
    precheck_shared_project_recovery_unlocked, project_thread_pending_owned_by,
    release_project_turn_if_owned, upgrade_project_thread_slug_if_owned,
    verify_shared_turn_ownership,
};
use crate::router::ReviewTier;
use crate::safari_driver::rewrite_thread_url_for_safari_app_url;
use crate::safari_jxa::{
    SafariTabTarget, ensure_safari_gemini_tab, find_existing_safari_gemini_tab,
    safari_jxa_archive_thread, safari_jxa_goto_and_wait_history,
    safari_jxa_poll_turn_once_for_turn, safari_jxa_reload_tab,
};
use crate::web_driver_routing::finish_inflight_probe_unlocked;
use crate::web_gemini::{WebReviewOutcome, WebReviewRequest};
use crate::web_state::{
    SessionState, finalize_web_success_with_model, now_epoch_secs, read_persisted_last_model,
    write_session_state,
};

pub(crate) struct SafariPollContext<'a> {
    pub project: &'a str,
    pub task: &'a str,
    pub round: &'a str,
    pub thread_tag: &'a str,
    pub using_project_thread: bool,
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
    let is_shared = precheck_shared_project_recovery_unlocked(
        &cfg.state_dir,
        spath,
        prior,
        &req.project,
        &req.task,
        &req.round,
        &scfg,
        strict_cross_driver,
    )?;
    let tab_opt = find_existing_safari_gemini_tab(cfg, prior.browser_page_id.as_deref(), &scfg)?;
    let Some(tab) = tab_opt else {
        if prior.is_send_unconfirmed() {
            return Err(WebDriverError::new(
                "SAFARI_SEND_UNCONFIRMED",
                "original Safari window for unconfirmed submission not found; refusing to duplicate click",
            )
            .with_session(
                WebSessionState::FailedVerified,
                Some(prior.session_url.clone()),
                prior.browser_page_id.clone(),
            ));
        }
        if is_shared {
            if !strict_cross_driver {
                close_safari_task_without_releasing_others(spath, prior, false);
                release_project_turn_if_owned(
                    &cfg.state_dir,
                    &req.project,
                    &req.task,
                    &req.round,
                    None,
                );
            }
            return Err(WebDriverError::new(
                "WEB_TAB_NOT_FOUND",
                "original in-flight Safari shared project window not found; refusing to re-submit",
            )
            .with_session(
                WebSessionState::FailedVerified,
                Some(prior.session_url.clone()),
                prior.browser_page_id.clone(),
            ));
        }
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
        if prior.is_send_unconfirmed() {
            return Err(WebDriverError::new(
                "SAFARI_SEND_UNCONFIRMED",
                "post-click submission unconfirmed (WEB_TAB_URL_DRIFTED: Safari window drifted away from saved target)",
            )
            .with_session(
                WebSessionState::FailedVerified,
                Some(prior.session_url.clone()),
                Some(page_id),
            ));
        }
        if is_shared {
            if !strict_cross_driver {
                close_safari_task_without_releasing_others(spath, prior, false);
                release_project_turn_if_owned(
                    &cfg.state_dir,
                    &req.project,
                    &req.task,
                    &req.round,
                    None,
                );
            }
            return Err(WebDriverError::new(
                "WEB_TAB_URL_DRIFTED",
                "original in-flight Safari shared project window drifted away from saved thread; refusing to re-submit",
            )
            .with_session(
                WebSessionState::FailedVerified,
                Some(prior.session_url.clone()),
                Some(page_id),
            ));
        }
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
    let (probe, probe_mr_cnt, probe_uq) = probe_safari_inflight_once(
        cfg,
        &tab,
        &scfg,
        &prior_base,
        expected_slug,
        Some(&prior.thread_tag),
        is_shared,
    )?;
    if is_shared
        && let InFlightProbe::Completed { ref text, .. } = probe
        && let Err(err) = verify_shared_turn_ownership(
            &cfg.state_dir,
            &req.project,
            &req.task,
            &req.round,
            &prior_base,
            probe_mr_cnt,
            probe_uq.as_deref(),
            text,
            &cfg.skill_handle,
        )
    {
        if !strict_cross_driver && !prior.is_send_unconfirmed() {
            close_safari_task_without_releasing_others(spath, prior, false);
            release_project_turn_if_owned(
                &cfg.state_dir,
                &req.project,
                &req.task,
                &req.round,
                None,
            );
        }
        return Err(err.with_session(
            WebSessionState::FailedVerified,
            Some(prior.session_url.clone()),
            Some(page_id),
        ));
    }
    if is_shared
        && !prior.is_send_unconfirmed()
        && matches!(probe, InFlightProbe::IdleOrNotRunning)
        && (strict_cross_driver
            || !project_thread_pending_owned_by(
                &cfg.state_dir,
                &req.project,
                &req.task,
                &req.round,
            ))
    {
        close_safari_task_without_releasing_others(spath, prior, strict_cross_driver);
        return Err(WebDriverError::new(
            "WEB_PROJECT_THREAD_OWNERSHIP_LOST",
            "shared project thread reported idle without active ownership lease; refusing to re-submit",
        )
        .with_session(
            WebSessionState::FailedVerified,
            Some(prior.session_url.clone()),
            Some(page_id),
        ));
    }

    let tag = prior.thread_tag.clone();
    let res = finish_inflight_probe_unlocked(
        cfg,
        spath,
        prior,
        req,
        bundle,
        "Safari",
        page_id.clone(),
        tab.url.clone(),
        probe,
        strict_cross_driver,
        |base, exp_url| {
            let poll_ctx = SafariPollContext {
                project: &req.project,
                task: &req.task,
                round: &req.round,
                thread_tag: &tag,
                using_project_thread: is_shared,
            };
            let (u, t, j, mr, uq) =
                poll_safari_gemini_response_with_meta(cfg, &tab, &scfg, base, exp_url, &poll_ctx)?;
            if is_shared {
                verify_shared_turn_ownership(
                    &cfg.state_dir,
                    &req.project,
                    &req.task,
                    &req.round,
                    base,
                    mr,
                    uq.as_deref(),
                    &t,
                    &cfg.skill_handle,
                )?;
            }
            Ok((u, t, j))
        },
    );
    if is_shared {
        match &res {
            Ok(Some(out)) => {
                if let Some(ref u) = out.session_url {
                    upgrade_project_thread_slug_if_owned(
                        &cfg.state_dir,
                        &req.project,
                        &req.task,
                        &req.round,
                        u,
                        &page_id,
                    );
                }
                release_project_turn_if_owned(
                    &cfg.state_dir,
                    &req.project,
                    &req.task,
                    &req.round,
                    Some(prior_base.count + 1),
                );
            }
            Err(e)
                if e.session_state != WebSessionState::StillRunning
                    && e.code != "SAFARI_SEND_UNCONFIRMED"
                    && !strict_cross_driver =>
            {
                release_project_turn_if_owned(
                    &cfg.state_dir,
                    &req.project,
                    &req.task,
                    &req.round,
                    None,
                );
            }
            _ => {}
        }
    }
    res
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
    let project_owned = state.project.clone();
    let task_owned = state.task.clone();
    let is_shared = precheck_shared_project_recovery_unlocked(
        &cfg.state_dir,
        spath,
        state,
        &project_owned,
        &task_owned,
        round,
        &scfg,
        false,
    )?;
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
            if is_shared {
                close_safari_task_without_releasing_others(spath, state, false);
                release_project_turn_if_owned(
                    &cfg.state_dir,
                    &state.project,
                    &state.task,
                    round,
                    None,
                );
                return Err(WebDriverError::new(
                    "WEB_TAB_URL_DRIFTED",
                    format!(
                        "Safari shared project window drifted from '{}' to '{}'; refusing to navigate during `web-wait`",
                        state.session_url, target.url
                    ),
                )
                .with_session(
                    WebSessionState::FailedVerified,
                    Some(state.session_url.clone()),
                    Some(page_id),
                ));
            }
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
    let poll_ctx = SafariPollContext {
        project: &state.project,
        task: &state.task,
        round,
        thread_tag: &state.thread_tag,
        using_project_thread: is_shared,
    };
    let last_model = read_persisted_last_model(spath);
    let res = poll_safari_gemini_response_with_meta(
        cfg,
        &target,
        &scfg,
        &baseline,
        expected_url,
        &poll_ctx,
    )
    .and_then(|(final_url, raw_text, parsed_json, mr_count, last_uq)| {
        if is_shared {
            verify_shared_turn_ownership(
                &cfg.state_dir,
                &state.project,
                &state.task,
                round,
                &baseline,
                mr_count,
                last_uq.as_deref(),
                &raw_text,
                &cfg.skill_handle,
            )?;
        }
        let out = finalize_web_success_with_model(
            cfg,
            spath,
            &state.project,
            &state.task,
            round,
            tier,
            &state.thread_tag,
            page_id.clone(),
            final_url.clone(),
            raw_text,
            parsed_json,
            &baseline,
            state.bundle_path.clone(),
            state.last_mode.clone(),
            last_model.as_deref(),
        )?;
        if is_shared {
            upgrade_project_thread_slug_if_owned(
                &cfg.state_dir,
                &state.project,
                &state.task,
                round,
                &final_url,
                &page_id,
            );
            release_project_turn_if_owned(
                &cfg.state_dir,
                &state.project,
                &state.task,
                round,
                Some(mr_count.unwrap_or(baseline.count + 1)),
            );
        }
        Ok(out)
    });

    match res {
        Ok(out) => Ok(out),
        Err(err) => {
            let keep_inflight = err.session_state == WebSessionState::StillRunning;
            if keep_inflight {
                if let Some(ref u) = err.session_url
                    && is_reusable_thread_url(u)
                {
                    state.session_url = u.clone();
                }
                state.browser_page_id = Some(page_id);
                state.in_progress = true;
            } else {
                state.in_progress = false;
                state.last_round_succeeded = false;
                if is_shared {
                    release_project_turn_if_owned(
                        &cfg.state_dir,
                        &state.project,
                        &state.task,
                        round,
                        None,
                    );
                }
            }
            state.updated_at_epoch_secs = now_epoch_secs();
            let _ = write_session_state(spath, state);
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

#[allow(clippy::too_many_arguments)]
fn probe_safari_inflight_once(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    baseline: &ResponseBaseline,
    expected_slug: &str,
    expected_tag: Option<&str>,
    using_project_thread: bool,
) -> Result<(InFlightProbe, Option<usize>, Option<String>), WebDriverError> {
    let payload = safari_jxa_poll_turn_once_for_turn(
        cfg,
        target,
        scfg,
        baseline,
        expected_slug,
        expected_tag,
    )?;
    let mr_cnt = payload
        .get("modelResponseCount")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    let last_uq = payload
        .get("lastUserQueryText")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let mut probe = classify_inflight_poll_payload(&payload, &scfg.app_url);
    if using_project_thread
        && let InFlightProbe::Completed { ref url, .. } = probe
        && is_shared_ready_hydrating(baseline.count, mr_cnt, last_uq.as_deref())
    {
        probe = InFlightProbe::NeedsTrackerSettlement { url: url.clone() };
    }
    Ok((probe, mr_cnt, last_uq))
}

#[allow(clippy::type_complexity)]
pub(crate) fn poll_safari_gemini_response_with_meta(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    baseline: &ResponseBaseline,
    expected_url: Option<&str>,
    ctx: &SafariPollContext<'_>,
) -> Result<(String, String, Value, Option<usize>, Option<String>), WebDriverError> {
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
        let payload = eval_safari_poll_with_retry(
            cfg,
            target,
            scfg,
            baseline,
            &tracker.last_url,
            &cur_slug,
            Some(ctx.thread_tag),
        )?;
        let step = tracker.step(cfg, &page_id, &payload);
        if ctx.using_project_thread && is_reusable_app_thread_url(&tracker.last_url) {
            upgrade_project_thread_slug_if_owned(
                &cfg.state_dir,
                ctx.project,
                ctx.task,
                ctx.round,
                &tracker.last_url,
                &page_id,
            );
        }
        match step {
            PollStepOutcome::Ready {
                url,
                text,
                parsed_json,
            } => {
                if ctx.using_project_thread
                    && is_shared_ready_hydrating(
                        baseline.count,
                        tracker.last_model_response_count,
                        tracker.last_user_query_text.as_deref(),
                    )
                {
                    if let Some(rem) = tracker.remaining_hydration_budget() {
                        let poll_wait = if cfg.poll_interval_ms <= 200 {
                            Duration::from_millis(cfg.poll_interval_ms.max(10))
                        } else {
                            Duration::from_millis(cfg.poll_interval_ms.clamp(250, 2_000))
                        };
                        thread::sleep(poll_wait.min(rem));
                        continue;
                    }
                    return Err(WebDriverError::new(
                        "WEB_PROJECT_THREAD_OWNERSHIP_LOST",
                        "shared project thread ownership hydration timed out before turn metadata appeared",
                    )
                    .with_session(
                        WebSessionState::FailedVerified,
                        Some(url),
                        Some(page_id),
                    ));
                }
                return Ok((
                    url,
                    text,
                    parsed_json,
                    tracker.last_model_response_count,
                    tracker.last_user_query_text.clone(),
                ));
            }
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
    expected_tag: Option<&str>,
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
        match safari_jxa_poll_turn_once_for_turn(
            cfg,
            target,
            scfg,
            baseline,
            expected_slug,
            expected_tag,
        ) {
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
