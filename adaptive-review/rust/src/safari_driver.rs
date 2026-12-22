//! Hybrid native macOS Safari driver (`orca computer` 1:1 `--window-id` AX input/click +
//! Safari JXA `doJavaScript`, project-level pinned Tasks thread, and positive 5-way ownership).

use std::time::{Duration, Instant};

use crate::bundle::BundleOutcome;
use crate::config::{BrowserDriver, SafariDriverConfig, WebConfig, normalize_gemini_app_url};
use crate::orca_browser::is_reusable_thread_url;
use crate::orca_exec::{BrowserLockGuard, WebDriverError, WebSessionState};
use crate::orca_snapshot::{extract_url_slug, is_reusable_app_thread_url};
use crate::project_thread::{
    PendingProjectTurn, build_gemini_prompt_for_turn, check_project_thread_lease_before_submit,
    format_turn_marker, release_project_turn_if_owned, upgrade_project_thread_slug_if_owned,
    verify_shared_turn_ownership,
};
use crate::safari_jxa::{
    SafariTabTarget, ensure_safari_gemini_tab_with_opts, safari_jxa_capture_baseline_until,
    safari_jxa_goto_and_wait_history_mode, safari_jxa_prepare_new_chat,
    safari_jxa_set_model_in_thread, safari_jxa_set_thinking_in_thread_until,
    safari_jxa_upload_bundle_datatransfer_until,
};
use crate::safari_project_thread::{
    persist_project_thread_pending_turn, prepare_safari_project_thread_unlocked,
    safari_jxa_rename_and_pin_best_effort,
};
use crate::safari_submit::{SafariSubmitOutcome, insert_and_submit_safari_prompt};
use crate::safari_wait::{SafariPollContext, poll_safari_gemini_response_with_meta};
use crate::web_driver_routing::{InflightBundleMeta, archive_prior_session_unlocked};
use crate::web_gemini::{WebReviewOutcome, WebReviewOverrides, WebReviewRequest};
use crate::web_state::{
    SessionState, finalize_web_success_with_model, maybe_archive_prior_before_r1, now_epoch_secs,
    read_persisted_last_model, read_session_state, resolve_turn_session_plan_with_overrides,
    state_file_path, write_session_state_clearing_handoff, write_session_state_with_meta,
};

pub use crate::safari_wait::{archive_safari_sidebar_thread, wait_safari_review_session};
pub(crate) use crate::safari_wait::{
    archive_safari_sidebar_thread_unlocked, probe_or_wait_safari_inflight_unlocked,
};

const DEFAULT_PRE_SUBMIT_BUDGET_MS: u64 = 120_000;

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

pub(crate) fn rewrite_thread_url_for_safari_app_url(thread_url: &str, app_url: &str) -> String {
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
    drive_safari_hybrid_review_with_overrides(
        cfg,
        req,
        bundle,
        raw_scfg,
        &WebReviewOverrides::default(),
    )
}

pub fn drive_safari_hybrid_review_with_overrides(
    cfg: &WebConfig,
    req: &WebReviewRequest,
    bundle: &BundleOutcome,
    raw_scfg: &SafariDriverConfig,
    overrides: &WebReviewOverrides,
) -> Result<WebReviewOutcome, WebDriverError> {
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

    let inflight_meta = InflightBundleMeta {
        tier: bundle.tier,
        bundle_path: Some(bundle.state_bundle_path.clone()),
    };
    // Same-driver in-flight re-entry on active Safari window (enforces send_unconfirmed non-duplicate guard).
    if spath.exists()
        && let Ok(mut prior) = read_session_state(&spath)
        && prior.in_progress
        && !prior.archived
        && prior.last_round.eq_ignore_ascii_case(&req.round)
        && is_safari_session_state(cfg, &prior)
        && let Some(outcome) = probe_or_wait_safari_inflight_unlocked(
            cfg,
            &spath,
            &mut prior,
            req,
            &inflight_meta,
            false,
        )?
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

    let pre_submit_budget_ms = overrides
        .pre_submit_timeout_ms_override
        .unwrap_or(DEFAULT_PRE_SUBMIT_BUDGET_MS);
    let pre_submit_deadline = Some(Instant::now() + Duration::from_millis(pre_submit_budget_ms));

    let prechecked_project_rec = if plan.using_project_thread {
        check_project_thread_lease_before_submit(
            &cfg.state_dir,
            &req.project,
            &req.task,
            &req.round,
            &scfg,
        )?
    } else {
        None
    };

    // Isolate failed R1 window in non-project-thread Chat mode so retries get a fresh window.
    let exclude_win = if !plan.using_project_thread
        && req.round.eq_ignore_ascii_case("R1")
        && let Some(ref st) = prior_state
        && st.last_round.eq_ignore_ascii_case("R1")
        && !st.last_round_succeeded
        && !st.in_progress
    {
        st.browser_page_id
            .as_deref()
            .and_then(SafariTabTarget::parse_page_id)
    } else {
        None
    };

    let preferred_page = prior_state
        .as_ref()
        .and_then(|s| s.browser_page_id.as_deref())
        .filter(|pid| pid.starts_with("safari:"))
        .or_else(|| {
            prechecked_project_rec
                .as_ref()
                .and_then(|r| r.browser_page_id.as_deref())
                .filter(|pid| pid.starts_with("safari:"))
        });
    let target = ensure_safari_gemini_tab_with_opts(
        cfg,
        preferred_page,
        &scfg,
        exclude_win.as_deref(),
        pre_submit_deadline,
    )?;
    let page_id = target.to_page_id();

    maybe_archive_prior_before_r1(
        cfg,
        &spath,
        &req.round,
        plan.using_project_thread,
        &mut prior_state,
        |old| archive_prior_session_unlocked(cfg, old),
    );

    let mut is_newly_created_project_thread = false;
    let (active_url, baseline, expected_slug) = if plan.using_project_thread {
        let prep = prepare_safari_project_thread_unlocked(
            cfg,
            &target,
            &scfg,
            req,
            &plan.effective_model,
            overrides.reuse_project_thread,
            pre_submit_deadline,
        )?;
        is_newly_created_project_thread = prep.is_newly_created;
        (prep.active_url, prep.baseline, prep.expected_slug)
    } else if let Some(ref reuse_url) = plan.reuse_url {
        let nav_url = rewrite_thread_url_for_safari_app_url(reuse_url, &scfg.app_url);
        let slug = extract_url_slug(&nav_url);
        let (u, hydrated_base) = safari_jxa_goto_and_wait_history_mode(
            cfg,
            &target,
            &scfg,
            &nav_url,
            "1",
            pre_submit_deadline,
        )?;
        if plan.model_switch_needed {
            safari_jxa_set_model_in_thread(
                cfg,
                &target,
                &scfg,
                &plan.effective_model,
                &slug,
                pre_submit_deadline,
            )?;
        }
        if plan.effective_thinking.is_some() {
            safari_jxa_set_thinking_in_thread_until(
                cfg,
                &target,
                &scfg,
                plan.effective_thinking,
                &slug,
                pre_submit_deadline,
            )?;
        }
        let b = if hydrated_base.count > 0 && !hydrated_base.last_text.is_empty() {
            hydrated_base
        } else {
            safari_jxa_capture_baseline_until(cfg, &target, &scfg, &slug, pre_submit_deadline)?
        };
        (u, b, slug)
    } else {
        let u = safari_jxa_prepare_new_chat(
            cfg,
            &target,
            &scfg,
            &plan.effective_model,
            plan.effective_mode,
            plan.effective_thinking,
            pre_submit_deadline,
        )?;
        let b = safari_jxa_capture_baseline_until(cfg, &target, &scfg, "", pre_submit_deadline)?;
        (u, b, String::new())
    };

    safari_jxa_upload_bundle_datatransfer_until(
        cfg,
        &target,
        &scfg,
        &bundle.state_bundle_path,
        &expected_slug,
        pre_submit_deadline,
    )?;

    let prompt = build_gemini_prompt_for_turn(
        cfg,
        req,
        bundle,
        &thread_tag,
        plan.reuse_url.is_some() || (plan.using_project_thread && !is_newly_created_project_thread),
        plan.using_project_thread,
    );
    let submit_res = insert_and_submit_safari_prompt(
        cfg,
        &target,
        &scfg,
        &prompt,
        &bundle.state_bundle_path,
        &req.task,
        &expected_slug,
        pre_submit_deadline,
    )?;

    let initial_session_url = if is_reusable_thread_url(&active_url) {
        active_url
    } else {
        plan.reuse_url
            .clone()
            .unwrap_or_else(|| scfg.app_url.clone())
    };
    let turn_marker = format_turn_marker(&req.task, &req.round);
    let is_unconfirmed = matches!(submit_res, SafariSubmitOutcome::ClickedUnconfirmed { .. });

    let mut inflight_state = SessionState {
        project: req.project.clone(),
        task: req.task.clone(),
        session_url: initial_session_url.clone(),
        thread_tag: thread_tag.clone(),
        browser_page_id: Some(page_id.clone()),
        last_round: req.round.clone(),
        updated_at_epoch_secs: now_epoch_secs(),
        archived: false,
        archive_action: is_unconfirmed.then(|| "send_unconfirmed".to_string()),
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
    write_session_state_clearing_handoff(&spath, &inflight_state, Some(&plan.effective_model))
        .map_err(|e| WebDriverError::new("STATE_WRITE_ERROR", e))?;

    // Immediately reserve project-thread lease on click (even pre-slug on bare `/u/1/app`!).
    if plan.using_project_thread {
        persist_project_thread_pending_turn(
            cfg,
            &scfg,
            &req.project,
            &initial_session_url,
            &page_id,
            PendingProjectTurn {
                task: req.task.clone(),
                round: req.round.clone(),
                thread_tag: thread_tag.clone(),
                turn_marker,
                baseline_count: baseline.count,
                submitted_at_epoch_secs: now_epoch_secs(),
            },
        )?;
    }

    if let SafariSubmitOutcome::ClickedUnconfirmed { inner_err } = submit_res {
        let detail = match inner_err {
            Some(inner) => format!(
                "post-click submission unconfirmed ({}: {})",
                inner.code, inner.message
            ),
            None => "clicked Send via orca computer but submission was not confirmed in DOM within timeout; inspect window or run `web-wait` before retrying".to_string(),
        };
        return Err(
            WebDriverError::new("SAFARI_SEND_UNCONFIRMED", detail).with_session(
                WebSessionState::FailedVerified,
                Some(initial_session_url),
                Some(page_id),
            ),
        );
    }

    let expected_url = is_reusable_app_thread_url(&inflight_state.session_url)
        .then_some(inflight_state.session_url.as_str());
    let poll_ctx = SafariPollContext {
        project: &req.project,
        task: &req.task,
        round: &req.round,
        thread_tag: &thread_tag,
        using_project_thread: plan.using_project_thread,
    };
    let res = poll_safari_gemini_response_with_meta(
        cfg,
        &target,
        &scfg,
        &baseline,
        expected_url,
        &poll_ctx,
    )
    .and_then(|(final_url, raw_text, parsed_json, mr_count, last_uq)| {
        if plan.using_project_thread {
            verify_shared_turn_ownership(
                &cfg.state_dir,
                &req.project,
                &req.task,
                &req.round,
                &baseline,
                mr_count,
                last_uq.as_deref(),
                &raw_text,
                &cfg.skill_handle,
            )?;
        }
        let mut out = finalize_web_success_with_model(
            cfg,
            &spath,
            &req.project,
            &req.task,
            &req.round,
            bundle.tier,
            &thread_tag,
            page_id.clone(),
            final_url.clone(),
            raw_text,
            parsed_json,
            &baseline,
            Some(bundle.state_bundle_path.clone()),
            Some(plan.effective_mode.to_string()),
            Some(&plan.effective_model),
        )?;
        if plan.using_project_thread {
            let new_cnt = mr_count.unwrap_or(baseline.count + 1);
            upgrade_project_thread_slug_if_owned(
                &cfg.state_dir,
                &req.project,
                &req.task,
                &req.round,
                &final_url,
                &page_id,
            );
            release_project_turn_if_owned(
                &cfg.state_dir,
                &req.project,
                &req.task,
                &req.round,
                Some(new_cnt),
            );
            if is_newly_created_project_thread {
                let slug = extract_url_slug(&final_url);
                if let Some(w) =
                    safari_jxa_rename_and_pin_best_effort(cfg, &target, &scfg, &slug, &req.project)
                {
                    out.warning = Some(w);
                }
            }
        }
        Ok(out)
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
            let keep_inflight = err.session_state == WebSessionState::StillRunning
                || err.code == "SAFARI_SEND_UNCONFIRMED";
            inflight_state.in_progress = keep_inflight;
            if !keep_inflight {
                inflight_state.last_round_succeeded = false;
                if plan.using_project_thread {
                    release_project_turn_if_owned(
                        &cfg.state_dir,
                        &req.project,
                        &req.task,
                        &req.round,
                        None,
                    );
                }
            }
            inflight_state.updated_at_epoch_secs = now_epoch_secs();
            let _ =
                write_session_state_with_meta(&spath, &inflight_state, Some(&plan.effective_model));
            Err(err)
        }
    }
}
