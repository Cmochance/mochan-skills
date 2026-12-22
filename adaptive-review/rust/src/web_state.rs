//! Web Gemini session state persistence, per-round session planning, non-downgradable failure
//! matrix, and sidebar conversation archival re-exports.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::bundle::BundleOutcome;
use crate::config::{BrowserDriver, WebConfig, atomic_write_private, normalize_gemini_mode};
use crate::orca_browser::{
    GEMINI_APP_URL, ResponseBaseline, WebDriverError, is_reusable_thread_url,
};
use crate::orca_exec::WebSessionState;
use crate::orca_snapshot::{is_reusable_app_thread_url, normalize_model_keyword};
use crate::project_thread::is_registered_project_thread;
use crate::router::ReviewTier;
use crate::web_driver_routing::{classify_session_driver, current_driver_kind};
use crate::web_gemini::{
    WebFailureOutcome, WebReviewMode, WebReviewOutcome, WebReviewOverrides, WebReviewRequest,
};
use crate::web_state_handoff::{
    HandoffMetaAction, HandoffPhase, handoff_meta_to_json, is_reusable_gemini_app_url,
    read_raw_handoff_v1_value, take_injected_approval_write_fault,
};

pub use crate::web_notebook::*;

#[derive(Debug, Clone)]
pub struct SessionState {
    pub project: String,
    pub task: String,
    pub session_url: String,
    pub thread_tag: String,
    pub browser_page_id: Option<String>,
    pub last_round: String,
    pub updated_at_epoch_secs: u64,
    pub archived: bool,
    pub archive_action: Option<String>,
    pub in_progress: bool,
    pub last_round_succeeded: bool,
    pub baseline_count: usize,
    pub baseline_last_text: String,
    pub tier: Option<String>,
    pub bundle_path: Option<PathBuf>,
    pub last_mode: Option<String>,
    pub safari_app_url: Option<String>,
    pub safari_account: Option<String>,
}

impl SessionState {
    pub fn is_send_unconfirmed(&self) -> bool {
        self.in_progress && self.archive_action.as_deref() == Some("send_unconfirmed")
    }
}

pub(crate) struct TurnSessionPlan {
    pub reuse_url: Option<String>,
    pub effective_mode: &'static str,
    pub effective_model: String,
    pub effective_thinking: Option<&'static str>,
    pub model_switch_needed: bool,
    pub using_project_thread: bool,
}

pub(crate) fn map_profile_config_error(msg: String) -> WebDriverError {
    if msg.contains("gemini_mode") || msg.starts_with("WEB_MODE_UNAVAILABLE:") {
        WebDriverError::new("WEB_MODE_UNAVAILABLE", msg)
    } else {
        WebDriverError::new("WEB_THINKING_INVALID", msg)
    }
}

pub(crate) fn resolve_turn_session_plan_with_overrides(
    cfg: &WebConfig,
    prior_state: Option<&SessionState>,
    prior_last_model: Option<&str>,
    tier: ReviewTier,
    round: &str,
    overrides: &WebReviewOverrides,
) -> Result<TurnSessionPlan, WebDriverError> {
    let is_r1 = round.trim().is_empty() || round.trim().eq_ignore_ascii_case("R1");
    let cli_mode = match overrides.gemini_mode_override.as_deref() {
        Some(raw) => Some(normalize_gemini_mode(raw).ok_or_else(|| {
            WebDriverError::new(
                "WEB_MODE_UNAVAILABLE",
                format!("invalid --gemini-mode '{raw}' (expected 'auto', 'Chat', or 'Tasks')"),
            )
            .with_session(WebSessionState::NotStarted, None, None)
        })?),
        None => None,
    };

    // 1) Mutually exclusive CLI conflict: --reuse-project-thread + --gemini-mode Chat
    if overrides.reuse_project_thread && cli_mode == Some("Chat") {
        return Err(WebDriverError::new(
            "WEB_MODE_UNAVAILABLE",
            "--reuse-project-thread requires Tasks mode and cannot be combined with Chat mode",
        )
        .with_session(WebSessionState::NotStarted, None, None));
    }

    // 2) Driver boundary for explicit --reuse-project-thread
    let is_safari = matches!(cfg.driver, BrowserDriver::Safari(_));
    if overrides.reuse_project_thread && !is_safari {
        return Err(WebDriverError::new(
            "WEB_PROJECT_THREAD_UNSUPPORTED_DRIVER",
            "--reuse-project-thread is only supported with driver 'safari'",
        )
        .with_session(WebSessionState::NotStarted, None, None));
    }

    // Effective model precedence: CLI --model > R2 config gemini_r2_model > cfg.gemini_model
    let effective_model = overrides
        .model_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            if !is_r1 {
                overrides
                    .r2_model_from_config
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
            } else {
                None
            }
        })
        .unwrap_or_else(|| cfg.gemini_model.clone());

    let cfg_mode_norm = normalize_gemini_mode(&cfg.gemini_mode).ok_or_else(|| {
        WebDriverError::new(
            "WEB_MODE_UNAVAILABLE",
            format!("invalid 'gemini_mode' value '{}'", cfg.gemini_mode),
        )
        .with_session(WebSessionState::NotStarted, None, None)
    })?;

    let tier_mode_override = overrides.gemini_mode_by_tier.as_ref().and_then(|m| {
        let raw = match tier {
            ReviewTier::Thorough => m.thorough.as_deref(),
            _ => m.standard.as_deref(),
        }?;
        normalize_gemini_mode(raw).filter(|v| *v != "auto")
    });

    let requested_mode: &'static str = match cli_mode {
        Some("Chat") => "Chat",
        Some("Tasks") => "Tasks",
        _ => {
            if overrides.reuse_project_thread {
                "Tasks"
            } else if let Some(tm) = tier_mode_override {
                tm
            } else if cfg_mode_norm == "Tasks" {
                "Tasks"
            } else {
                "Chat"
            }
        }
    };

    let using_project_thread =
        is_safari && (overrides.reuse_project_thread || requested_mode == "Tasks");

    if using_project_thread {
        return Ok(TurnSessionPlan {
            reuse_url: None,
            effective_mode: "Tasks",
            effective_model,
            effective_thinking: None,
            model_switch_needed: true,
            using_project_thread: true,
        });
    }

    // Non-project-thread R2 reuse: inherit prior_state.last_mode when reusable.
    if !is_r1
        && let Some(prior) = prior_state
        && !prior.archived
        && is_reusable_app_thread_url(&prior.session_url)
        && (prior.last_round_succeeded || !prior.last_round.eq_ignore_ascii_case("R1"))
    {
        let prior_is_tasks = prior
            .last_mode
            .as_deref()
            .is_some_and(|m| m.eq_ignore_ascii_case("Tasks"));
        let model_changed_from_prior = prior_last_model.is_some_and(|prev| {
            normalize_model_keyword(prev) != normalize_model_keyword(&effective_model)
        });
        let model_switch_needed = overrides.model_override.is_some()
            || overrides.r2_model_from_config.is_some()
            || model_changed_from_prior;

        if prior_is_tasks {
            return Ok(TurnSessionPlan {
                reuse_url: Some(prior.session_url.clone()),
                effective_mode: "Tasks",
                effective_model,
                effective_thinking: None,
                model_switch_needed,
                using_project_thread: false,
            });
        }
        let chat_thinking = cfg
            .resolve_chat_thinking_for_model_and_turn(
                tier,
                round,
                &effective_model,
                overrides.gemini_thinking_explicit_none,
            )
            .map_err(map_profile_config_error)?;
        return Ok(TurnSessionPlan {
            reuse_url: Some(prior.session_url.clone()),
            effective_mode: "Chat",
            effective_model,
            effective_thinking: chat_thinking,
            model_switch_needed,
            using_project_thread: false,
        });
    }

    let effective_thinking = if requested_mode == "Tasks" {
        None
    } else {
        cfg.resolve_chat_thinking_for_model_and_turn(
            tier,
            round,
            &effective_model,
            overrides.gemini_thinking_explicit_none,
        )
        .map_err(map_profile_config_error)?
    };

    Ok(TurnSessionPlan {
        reuse_url: None,
        effective_mode: requested_mode,
        effective_model,
        effective_thinking,
        model_switch_needed: false,
        using_project_thread: false,
    })
}

pub(crate) fn maybe_archive_prior_before_r1<F>(
    cfg: &WebConfig,
    spath: &Path,
    round: &str,
    using_project_thread: bool,
    prior_state: &mut Option<SessionState>,
    archive_fn: F,
) where
    F: FnOnce(&SessionState) -> Result<String, String>,
{
    if using_project_thread || !round.trim().eq_ignore_ascii_case("R1") {
        return;
    }
    let Some(old) = prior_state.as_mut() else {
        return;
    };
    if old.archived || old.in_progress || !is_reusable_app_thread_url(&old.session_url) {
        return;
    }
    if old
        .last_mode
        .as_deref()
        .is_some_and(|m| m.eq_ignore_ascii_case("Tasks"))
        || is_registered_project_thread(&cfg.state_dir, &old.project, &old.session_url)
    {
        old.archive_action = Some("protected_tasks_or_project_thread".to_string());
        let _ = write_session_state(spath, old);
        return;
    }
    if classify_session_driver(cfg, old) != current_driver_kind(cfg) {
        old.archive_action = Some(format!(
            "skipped_cross_driver:{}",
            current_driver_kind(cfg).as_str()
        ));
        let _ = write_session_state(spath, old);
        return;
    }
    if let Ok(action) = archive_fn(old)
        && is_archive_terminal_action(&action)
    {
        old.archived = true;
        old.archive_action = Some(action);
        old.updated_at_epoch_secs = now_epoch_secs();
        let _ = write_session_state(spath, old);
    }
}

/// Complete list of integrity, safety, Safari, project-thread, and Gemini.app file-hook error
/// codes that MUST ALWAYS exit 4 (`requires_main_session_confirmation: true`) and never downgrade
/// to local fallback.
pub fn is_non_downgradable_web_error_code(code: &str) -> bool {
    matches!(
        code,
        "SAFARI_APPLE_EVENTS_JS_DISABLED"
            | "CHROME_APPLE_EVENTS_JS_DISABLED"
            | "WEB_CHAT_SAFETY_REFUSAL"
            | "WEB_TURN_WITHDRAWN"
            | "WEB_STALE_ROUND_HARVESTED"
            | "WEB_INFLIGHT_UNCONFIRMED"
            | "WEB_DRIVER_MISMATCH"
            | "WEB_DRIVER_INVALID"
            | "WEB_DELIVERY_INVALID"
            | "WEB_STATE_CORRUPT"
            | "WEB_MOUNT_ROOT_MISMATCH"
            | "WEB_HANDOFF_INBOX_INVALID"
            | "WEB_INTERACTIVE_APPROVAL_REQUIRED"
            | "WEB_HANDOFF_INCOMPLETE"
            | "WEB_HANDOFF_FILE_MISSING"
            | "GEMINI_APP_WINDOW_NOT_FOUND"
            | "GEMINI_APP_FOLDER_NOT_MOUNTED"
            | "GEMINI_APP_SEND_UNCONFIRMED"
            | "GEMINI_APP_SEND_CLICK_FAILED"
            | "GEMINI_APP_PROMPT_INSERT_FAILED"
            | "GEMINI_APP_FORBIDDEN_CLICK_TARGET"
            | "GEMINI_APP_MODEL_UNAVAILABLE"
            | "GEMINI_APP_STATE_WRITE_ERROR"
            | "SAFARI_ACCOUNT_MISMATCH"
            | "SAFARI_HISTORY_HYDRATION_TIMEOUT"
            | "SAFARI_PROMPT_INSERT_FAILED"
            | "SAFARI_ATTACHMENT_LOST"
            | "SAFARI_COMPOSER_DIRTY"
            | "SAFARI_SEND_CLICK_FAILED"
            | "SAFARI_SEND_UNCONFIRMED"
            | "SAFARI_PRE_SUBMIT_TIMEOUT"
            | "WEB_PROJECT_THREAD_NOT_FOUND"
            | "WEB_PROJECT_THREAD_AMBIGUOUS"
            | "WEB_PROJECT_THREAD_BUSY"
            | "WEB_PROJECT_THREAD_OWNERSHIP_LOST"
            | "WEB_PROJECT_THREAD_MODE_MISMATCH"
            | "WEB_PROJECT_THREAD_UNSUPPORTED_DRIVER"
    )
}

pub(crate) fn handle_web_failure(
    cfg: &WebConfig,
    allow_local_fallback: bool,
    tier: ReviewTier,
    bundle_path: Option<PathBuf>,
    err: WebDriverError,
) -> Result<WebReviewOutcome, Box<WebFailureOutcome>> {
    // Hard invariant 1: NEVER downgrade while browser Gemini is still actively running.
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

    // Hard invariant 2: All 20 non-downgradable error codes always exit 4 even with fallback flags on.
    if is_non_downgradable_web_error_code(err.code) {
        return Err(Box::new(WebFailureOutcome {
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
                "{}: {} (non-downgradable web review error; inspect browser or confirm with main session)",
                err.code, err.message
            ),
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

pub(crate) fn is_archive_terminal_action(action: &str) -> bool {
    matches!(
        action,
        "moved_to_notebook" | "archived" | "deleted" | "already_absent_from_sidebar"
    )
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
    last_mode: Option<String>,
) -> Result<WebReviewOutcome, WebDriverError> {
    let existing_model = read_persisted_last_model(spath);
    finalize_web_success_with_model(
        cfg,
        spath,
        project,
        task,
        round,
        tier,
        thread_tag,
        page_id,
        final_url,
        raw_text,
        parsed_json,
        baseline,
        bundle_path,
        last_mode,
        existing_model.as_deref(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn finalize_web_success_with_model(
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
    last_mode: Option<String>,
    last_model: Option<&str>,
) -> Result<WebReviewOutcome, WebDriverError> {
    if !baseline.last_text.is_empty() && raw_text.trim() == baseline.last_text.trim() {
        return Err(WebDriverError::new(
            "WEB_STALE_ROUND_HARVESTED",
            "harvested response text is identical to prior round baseline text",
        )
        .with_session(
            WebSessionState::FailedVerified,
            Some(final_url),
            Some(page_id),
        ));
    }

    let decision_str = parsed_json
        .get("decision")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    let report_path = cfg
        .state_dir
        .join(format!("{project}-{task}-{round}-gemini.md"));
    atomic_write_private(&report_path, raw_text.as_bytes())
        .map_err(|e| WebDriverError::new("STATE_WRITE_ERROR", e))?;

    let saved_url = if is_reusable_thread_url(&final_url) || is_reusable_gemini_app_url(&final_url)
    {
        final_url
    } else {
        GEMINI_APP_URL.to_string()
    };

    let (safari_app_url, safari_account) = if page_id.starts_with("safari:") {
        let prior = read_session_state(spath).ok();
        match cfg.effective_safari_config(prior.as_ref()) {
            Ok(scfg) => (Some(scfg.app_url), scfg.account_selector),
            Err(_) => (
                prior.as_ref().and_then(|p| p.safari_app_url.clone()),
                prior.as_ref().and_then(|p| p.safari_account.clone()),
            ),
        }
    } else {
        (None, None)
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
        last_mode,
        safari_app_url,
        safari_account,
    };
    write_session_state_with_meta(spath, &state, last_model)
        .map_err(|e| WebDriverError::new("STATE_WRITE_ERROR", e))?;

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

pub fn state_file_path(state_dir: &Path, project: &str, task: &str) -> PathBuf {
    state_dir.join(format!("{project}-{task}.state.json"))
}

pub fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn mark_r1_reuse_ineligible(state_dir: &Path, project: &str, task: &str) {
    let spath = state_file_path(state_dir, project, task);
    if let Ok(mut st) = read_session_state(&spath)
        && !st.in_progress
    {
        st.last_round_succeeded = false;
        st.updated_at_epoch_secs = now_epoch_secs();
        let _ = write_session_state(&spath, &st);
    }
}

pub fn read_persisted_last_model(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    v.get("last_model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

pub fn write_session_state(path: &Path, st: &SessionState) -> Result<(), String> {
    let prev_model = read_persisted_last_model(path);
    write_session_state_with_handoff(path, st, prev_model.as_deref(), HandoffMetaAction::Preserve)
}

pub fn write_session_state_with_meta(
    path: &Path,
    st: &SessionState,
    last_model: Option<&str>,
) -> Result<(), String> {
    write_session_state_with_handoff(path, st, last_model, HandoffMetaAction::Preserve)
}

pub fn write_session_state_clearing_handoff(
    path: &Path,
    st: &SessionState,
    last_model: Option<&str>,
) -> Result<(), String> {
    write_session_state_with_handoff(path, st, last_model, HandoffMetaAction::Clear)
}

pub fn write_session_state_with_handoff(
    path: &Path,
    st: &SessionState,
    last_model: Option<&str>,
    handoff_action: HandoffMetaAction,
) -> Result<(), String> {
    if matches!(
        handoff_action,
        HandoffMetaAction::Set(ref m) if m.phase == HandoffPhase::ApprovalRequired
    ) && take_injected_approval_write_fault(path)
    {
        return Err("injected approval state write I/O fault".to_string());
    }
    let handoff_val: Option<Value> = match handoff_action {
        HandoffMetaAction::Preserve => read_raw_handoff_v1_value(path),
        HandoffMetaAction::Set(meta) => Some(handoff_meta_to_json(&meta)),
        HandoffMetaAction::Clear => None,
    };
    let mut val = json!({
        "project": st.project,
        "task": st.task,
        "session_url": st.session_url,
        "thread_tag": st.thread_tag,
        "browser_page_id": st.browser_page_id,
        "last_round": st.last_round,
        "updated_at_epoch_secs": st.updated_at_epoch_secs,
        "archived": st.archived,
        "archive_action": st.archive_action,
        "in_progress": st.in_progress,
        "last_round_succeeded": st.last_round_succeeded,
        "baseline_count": st.baseline_count,
        "baseline_last_text": st.baseline_last_text,
        "tier": st.tier,
        "bundle_path": st.bundle_path,
        "last_mode": st.last_mode,
        "last_model": last_model,
        "safari_app_url": st.safari_app_url,
        "safari_account": st.safari_account,
    });
    if let Some(hv) = handoff_val
        && let Some(obj) = val.as_object_mut()
    {
        obj.insert("handoff_v1".to_string(), hv);
    }
    let text = serde_json::to_string_pretty(&val)
        .map_err(|e| format!("failed to serialize session state: {e}"))?;
    atomic_write_private(path, text.as_bytes())
}

pub fn read_session_state(path: &Path) -> Result<SessionState, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed to read state file '{}': {e}", path.display()))?;
    let v: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("invalid JSON in state file '{}': {e}", path.display()))?;
    let archived = v.get("archived").and_then(Value::as_bool).unwrap_or(false);
    let in_progress = v
        .get("in_progress")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let last_round_succeeded = v
        .get("last_round_succeeded")
        .and_then(Value::as_bool)
        .unwrap_or(!archived && !in_progress);
    Ok(SessionState {
        project: v
            .get("project")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        task: v
            .get("task")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        session_url: v
            .get("session_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        thread_tag: v
            .get("thread_tag")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        browser_page_id: v
            .get("browser_page_id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        last_round: v
            .get("last_round")
            .and_then(Value::as_str)
            .unwrap_or("R1")
            .to_string(),
        updated_at_epoch_secs: v
            .get("updated_at_epoch_secs")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        archived,
        archive_action: v
            .get("archive_action")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        in_progress,
        last_round_succeeded,
        baseline_count: v.get("baseline_count").and_then(Value::as_u64).unwrap_or(0) as usize,
        baseline_last_text: v
            .get("baseline_last_text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        tier: v.get("tier").and_then(Value::as_str).map(ToOwned::to_owned),
        bundle_path: v
            .get("bundle_path")
            .and_then(Value::as_str)
            .map(PathBuf::from),
        last_mode: v
            .get("last_mode")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        safari_app_url: v
            .get("safari_app_url")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        safari_account: v
            .get("safari_account")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
    })
}

pub fn build_gemini_prompt(
    cfg: &WebConfig,
    req: &WebReviewRequest,
    bundle: &BundleOutcome,
    thread_tag: &str,
    has_reused_session: bool,
) -> String {
    crate::project_thread::build_gemini_prompt_for_turn(
        cfg,
        req,
        bundle,
        thread_tag,
        has_reused_session,
        false,
    )
}
