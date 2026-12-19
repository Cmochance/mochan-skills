//! Safari project-level pinned Tasks thread orchestration: lease checks, strict sidebar
//! discovery & deduplication, positive Tasks mode verification, and best-effort rename/pin.

use std::time::Instant;

use serde_json::Value;

use crate::config::{SafariDriverConfig, WebConfig};
use crate::orca_exec::{WebDriverError, WebSessionState};
use crate::orca_poll::ResponseBaseline;
use crate::orca_snapshot::{extract_url_slug, is_reusable_app_thread_url};
use crate::project_thread::{
    PendingProjectTurn, ProjectThreadRecord, check_project_thread_lease_before_submit,
    local_state_marks_slug_as_chat, read_project_thread, write_project_thread,
};
use crate::safari_jxa::{
    SafariTabTarget, check_safari_jxa_ok, json_str_or, run_safari_jxa_op_until,
    safari_jxa_capture_baseline_until, safari_jxa_goto_and_wait_history_mode,
    safari_jxa_prepare_new_chat, safari_jxa_set_model_in_thread, safari_routing_args,
};
use crate::web_gemini::WebReviewRequest;
use crate::web_state::now_epoch_secs;

pub(crate) struct PreparedSafariProjectThread {
    pub active_url: String,
    pub baseline: ResponseBaseline,
    pub expected_slug: String,
    pub is_newly_created: bool,
}

fn safari_jxa_verify_tasks_mode(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    slug: &str,
    deadline: Option<Instant>,
) -> Result<(), WebDriverError> {
    if local_state_marks_slug_as_chat(&cfg.state_dir, slug) {
        return Err(WebDriverError::new(
            "WEB_PROJECT_THREAD_MODE_MISMATCH",
            format!("local session state records slug '{slug}' as Chat mode, refusing Tasks reuse"),
        )
        .with_session(WebSessionState::NotStarted, None, Some(target.to_page_id())));
    }
    let (want_slot, want_acct) = safari_routing_args(scfg);
    let res = run_safari_jxa_op_until(
        cfg,
        &[
            "verify_tasks_mode",
            &target.win_id,
            slug,
            want_slot,
            want_acct,
        ],
        deadline,
        "SAFARI_PRE_SUBMIT_TIMEOUT",
    )?;
    check_safari_jxa_ok(
        res,
        target,
        "WEB_PROJECT_THREAD_MODE_MISMATCH",
        WebSessionState::NotStarted,
    )?;
    Ok(())
}

fn safari_jxa_find_project_thread(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    project: &str,
    deadline: Option<Instant>,
) -> Result<Option<(String, String)>, WebDriverError> {
    let (want_slot, want_acct) = safari_routing_args(scfg);
    let res = run_safari_jxa_op_until(
        cfg,
        &[
            "find_project_thread",
            &target.win_id,
            project,
            want_slot,
            want_acct,
        ],
        deadline,
        "SAFARI_PRE_SUBMIT_TIMEOUT",
    )?;
    let ok = check_safari_jxa_ok(
        res,
        target,
        "WEB_PROJECT_THREAD_NOT_FOUND",
        WebSessionState::NotStarted,
    )?;
    if ok.get("found").and_then(Value::as_bool).unwrap_or(false) {
        let slug = json_str_or(&ok, "slug", "");
        let url = json_str_or(&ok, "url", "");
        if !slug.is_empty() && !url.is_empty() {
            return Ok(Some((slug, url)));
        }
    }
    Ok(None)
}

pub(crate) fn safari_jxa_rename_and_pin_best_effort(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    slug: &str,
    project_title: &str,
) -> Option<String> {
    if slug.is_empty() {
        return None;
    }
    let (want_slot, want_acct) = safari_routing_args(scfg);
    match run_safari_jxa_op_until(
        cfg,
        &[
            "rename_pin_thread",
            &target.win_id,
            slug,
            project_title,
            want_slot,
            want_acct,
        ],
        None,
        "SAFARI_OSASCRIPT_TIMEOUT",
    ) {
        Ok(v) if v.get("ok").and_then(Value::as_bool).unwrap_or(false) => None,
        Ok(v) => Some(format!(
            "best-effort rename/pin skipped: {}",
            json_str_or(&v, "error", "unknown")
        )),
        Err(e) => Some(format!("best-effort rename/pin skipped: {}", e.message)),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_safari_project_thread_unlocked(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    req: &WebReviewRequest,
    effective_model: &str,
    explicit_reuse_required: bool,
    pre_submit_deadline: Option<Instant>,
) -> Result<PreparedSafariProjectThread, WebDriverError> {
    let prior_rec = check_project_thread_lease_before_submit(
        &cfg.state_dir,
        &req.project,
        &req.task,
        &req.round,
        scfg,
    )?;

    // Case A: Registered project thread with canonical `/app/<slug>` URL
    if let Some(ref rec) = prior_rec
        && is_reusable_app_thread_url(&rec.session_url)
    {
        let slug = extract_url_slug(&rec.session_url);
        let wait_mode = if rec.known_turn_count > 0 {
            "1"
        } else {
            "empty_ok"
        };
        let (u, hydrated) = safari_jxa_goto_and_wait_history_mode(
            cfg,
            target,
            scfg,
            &rec.session_url,
            wait_mode,
            pre_submit_deadline,
        )?;
        if !is_reusable_app_thread_url(&u) || extract_url_slug(&u) != slug {
            return Err(WebDriverError::new(
                "WEB_PROJECT_THREAD_NOT_FOUND",
                format!(
                    "registered project thread '{}' redirected away from slug '{slug}'",
                    rec.session_url
                ),
            )
            .with_session(
                WebSessionState::NotStarted,
                Some(u),
                Some(target.to_page_id()),
            ));
        }
        safari_jxa_verify_tasks_mode(cfg, target, scfg, &slug, pre_submit_deadline)?;
        safari_jxa_set_model_in_thread(
            cfg,
            target,
            scfg,
            effective_model,
            &slug,
            pre_submit_deadline,
        )?;
        let baseline = if hydrated.count > 0 && !hydrated.last_text.is_empty() {
            hydrated
        } else if rec.known_turn_count == 0 {
            safari_jxa_capture_baseline_until(cfg, target, scfg, &slug, pre_submit_deadline)?
        } else {
            return Err(WebDriverError::new(
                "SAFARI_HISTORY_HYDRATION_TIMEOUT",
                "registered project thread history failed to hydrate",
            )
            .with_session(
                WebSessionState::NotStarted,
                Some(u),
                Some(target.to_page_id()),
            ));
        };
        return Ok(PreparedSafariProjectThread {
            active_url: u,
            baseline,
            expected_slug: slug,
            is_newly_created: false,
        });
    }

    // Case B: Discover existing sidebar project thread (strict sidebar enumeration; no document.title shortcut)
    if let Some((slug, found_url)) =
        safari_jxa_find_project_thread(cfg, target, scfg, &req.project, pre_submit_deadline)?
    {
        // Existing sidebar conversation ALWAYS has >= 1 turn: force waitHistory = "1"
        let (u, baseline) = safari_jxa_goto_and_wait_history_mode(
            cfg,
            target,
            scfg,
            &found_url,
            "1",
            pre_submit_deadline,
        )?;
        if baseline.count == 0 {
            return Err(WebDriverError::new(
                "SAFARI_HISTORY_HYDRATION_TIMEOUT",
                "sidebar-discovered project thread returned 0 history nodes",
            )
            .with_session(
                WebSessionState::NotStarted,
                Some(u),
                Some(target.to_page_id()),
            ));
        }
        safari_jxa_verify_tasks_mode(cfg, target, scfg, &slug, pre_submit_deadline)?;
        safari_jxa_set_model_in_thread(
            cfg,
            target,
            scfg,
            effective_model,
            &slug,
            pre_submit_deadline,
        )?;
        let mut rec = ProjectThreadRecord {
            project: req.project.clone(),
            session_url: u.clone(),
            browser_page_id: Some(target.to_page_id()),
            mode: "Tasks".to_string(),
            pinned_title: req.project.clone(),
            known_turn_count: baseline.count,
            safari_app_url: scfg.app_url.clone(),
            safari_account: scfg.account_selector.clone(),
            pending_turn: None,
            updated_at_epoch_secs: now_epoch_secs(),
        };
        if let Some(ref existing) = prior_rec {
            rec.known_turn_count = rec.known_turn_count.max(existing.known_turn_count);
        }
        write_project_thread(&cfg.state_dir, &rec)
            .map_err(|e| WebDriverError::new("STATE_WRITE_ERROR", e))?;
        return Ok(PreparedSafariProjectThread {
            active_url: u,
            baseline,
            expected_slug: slug,
            is_newly_created: false,
        });
    }

    if explicit_reuse_required {
        return Err(WebDriverError::new(
            "WEB_PROJECT_THREAD_NOT_FOUND",
            format!(
                "no existing pinned Tasks thread named '{}' found in Safari sidebar (--reuse-project-thread requires an existing thread)",
                req.project
            ),
        )
        .with_session(
            WebSessionState::NotStarted,
            Some(target.url.clone()),
            Some(target.to_page_id()),
        ));
    }

    // Create fresh Tasks conversation for this project
    let u = safari_jxa_prepare_new_chat(
        cfg,
        target,
        scfg,
        effective_model,
        "Tasks",
        None,
        pre_submit_deadline,
    )?;
    let baseline = safari_jxa_capture_baseline_until(cfg, target, scfg, "", pre_submit_deadline)?;
    Ok(PreparedSafariProjectThread {
        active_url: u,
        baseline,
        expected_slug: String::new(),
        is_newly_created: true,
    })
}

/// Persist or reserve the in-lock `pending_turn` lease immediately on click (even pre-slug!).
#[allow(clippy::too_many_arguments)]
pub(crate) fn persist_project_thread_pending_turn(
    cfg: &WebConfig,
    scfg: &SafariDriverConfig,
    project: &str,
    session_url: &str,
    page_id: &str,
    pending: PendingProjectTurn,
) -> Result<(), WebDriverError> {
    let mut rec = read_project_thread(&cfg.state_dir, project)
        .ok()
        .flatten()
        .unwrap_or_else(|| ProjectThreadRecord {
            project: project.to_string(),
            session_url: session_url.to_string(),
            browser_page_id: Some(page_id.to_string()),
            mode: "Tasks".to_string(),
            pinned_title: project.to_string(),
            known_turn_count: pending.baseline_count,
            safari_app_url: scfg.app_url.clone(),
            safari_account: scfg.account_selector.clone(),
            pending_turn: None,
            updated_at_epoch_secs: now_epoch_secs(),
        });
    if is_reusable_app_thread_url(session_url) || !is_reusable_app_thread_url(&rec.session_url) {
        rec.session_url = session_url.to_string();
    }
    rec.browser_page_id = Some(page_id.to_string());
    rec.safari_app_url = scfg.app_url.clone();
    rec.safari_account = scfg.account_selector.clone();
    rec.known_turn_count = rec.known_turn_count.max(pending.baseline_count);
    rec.pending_turn = Some(pending);
    rec.updated_at_epoch_secs = now_epoch_secs();
    write_project_thread(&cfg.state_dir, &rec)
        .map_err(|e| WebDriverError::new("STATE_WRITE_ERROR", e))
}
