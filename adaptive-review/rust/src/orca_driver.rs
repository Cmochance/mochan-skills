//! Orca embedded browser driver extracted from `web_gemini.rs` to keep orchestration modules lean.

use std::time::Duration;

use crate::bundle::BundleOutcome;
use crate::config::WebConfig;
use crate::orca_browser::{
    BrowserLockGuard, GEMINI_APP_URL, WebDriverError, capture_response_baseline, ensure_gemini_tab,
    fill_and_submit_prompt, goto_url, is_auth_or_captcha_blocked, is_reusable_thread_url,
    prepare_r1_new_chat, select_gemini_mode_for_target, select_gemini_model_for_target,
    select_gemini_thinking_for_level_and_model, snapshot_interactive, upload_bundle_to_page,
    verify_orca_mode_after_switch,
};
use crate::orca_exec::WebSessionState;
use crate::orca_poll::poll_gemini_response_for_turn;
use crate::orca_snapshot::is_reusable_app_thread_url;
use crate::project_thread::build_gemini_prompt_for_turn;
use crate::web_driver_routing::{
    InflightBundleMeta, archive_prior_session_unlocked, probe_or_wait_orca_inflight_inner,
};
use crate::web_gemini::{WebReviewOutcome, WebReviewOverrides, WebReviewRequest};
use crate::web_state::{
    SessionState, finalize_web_success_with_model, maybe_archive_prior_before_r1, now_epoch_secs,
    read_persisted_last_model, read_session_state, resolve_turn_session_plan_with_overrides,
    state_file_path, write_session_state_clearing_handoff, write_session_state_with_meta,
};

pub(crate) fn drive_orca_browser_review(
    cfg: &WebConfig,
    req: &WebReviewRequest,
    bundle: &BundleOutcome,
    overrides: &WebReviewOverrides,
) -> Result<WebReviewOutcome, WebDriverError> {
    let _lock = BrowserLockGuard::acquire(&cfg.state_dir, Duration::from_secs(60))?;
    let spath = state_file_path(&cfg.state_dir, &req.project, &req.task);
    let thread_tag = format!("[Review:{}:{}]", req.project, req.task);

    let inflight_meta = InflightBundleMeta {
        tier: bundle.tier,
        bundle_path: Some(bundle.state_bundle_path.clone()),
    };
    if spath.exists()
        && let Ok(mut prior) = read_session_state(&spath)
        && prior.in_progress
        && !prior.archived
        && prior.last_round.eq_ignore_ascii_case(&req.round)
        && let Some(outcome) =
            probe_or_wait_orca_inflight_inner(cfg, &spath, &mut prior, req, &inflight_meta, false)?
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
    write_session_state_clearing_handoff(&spath, &inflight_state, Some(&plan.effective_model))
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
