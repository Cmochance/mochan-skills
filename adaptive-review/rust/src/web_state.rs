//! Web Gemini session state persistence, stale sweeper helpers, and sidebar conversation archival.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::bundle::BundleOutcome;
use crate::config::{WebConfig, atomic_write_private};
use crate::orca_browser::{
    GEMINI_APP_URL, REVIEW_JSON_END, REVIEW_JSON_START, ResponseBaseline, WebDriverError,
    is_reusable_thread_url,
};
use crate::orca_exec::WebSessionState;
use crate::orca_snapshot::is_reusable_app_thread_url;
use crate::router::ReviewTier;
use crate::web_gemini::{WebFailureOutcome, WebReviewMode, WebReviewOutcome, WebReviewRequest};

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

pub(crate) struct TurnSessionPlan {
    pub reuse_url: Option<String>,
    pub effective_mode: &'static str,
    pub effective_thinking: Option<&'static str>,
}

pub(crate) fn map_profile_config_error(msg: String) -> WebDriverError {
    if msg.contains("gemini_mode") {
        WebDriverError::new("WEB_MODE_UNAVAILABLE", msg)
    } else {
        WebDriverError::new("WEB_THINKING_INVALID", msg)
    }
}

pub(crate) fn resolve_turn_session_plan(
    cfg: &WebConfig,
    prior_state: Option<&SessionState>,
    tier: ReviewTier,
    round: &str,
) -> Result<TurnSessionPlan, WebDriverError> {
    let new_profile = cfg
        .resolve_profile_for_turn(tier, round)
        .map_err(map_profile_config_error)?;

    if !round.trim().eq_ignore_ascii_case("R1")
        && let Some(prior) = prior_state
        && !prior.archived
        && is_reusable_app_thread_url(&prior.session_url)
        && (prior.last_round_succeeded || !prior.last_round.eq_ignore_ascii_case("R1"))
    {
        let prior_is_tasks = prior
            .last_mode
            .as_deref()
            .is_some_and(|m| m.eq_ignore_ascii_case("Tasks"));
        if prior_is_tasks {
            return Ok(TurnSessionPlan {
                reuse_url: Some(prior.session_url.clone()),
                effective_mode: "Tasks",
                effective_thinking: None,
            });
        }
        let chat_thinking = cfg
            .resolve_chat_thinking_for_turn(tier, round)
            .map_err(map_profile_config_error)?;
        return Ok(TurnSessionPlan {
            reuse_url: Some(prior.session_url.clone()),
            effective_mode: "Chat",
            effective_thinking: chat_thinking,
        });
    }

    Ok(TurnSessionPlan {
        reuse_url: None,
        effective_mode: new_profile.mode,
        effective_thinking: new_profile.thinking,
    })
}

pub(crate) fn maybe_archive_prior_before_r1<F>(
    spath: &Path,
    round: &str,
    prior_state: &mut Option<SessionState>,
    archive_fn: F,
) where
    F: FnOnce(&SessionState) -> Result<String, String>,
{
    if round.trim().eq_ignore_ascii_case("R1")
        && let Some(old) = prior_state.as_mut()
        && !old.archived
        && !old.in_progress
        && is_reusable_app_thread_url(&old.session_url)
        && let Ok(action) = archive_fn(old)
        && is_archive_terminal_action(&action)
    {
        old.archived = true;
        old.archive_action = Some(action);
        old.updated_at_epoch_secs = now_epoch_secs();
        let _ = write_session_state(spath, old);
    }
}

pub(crate) fn handle_web_failure(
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

    // Hard invariant: missing macOS Apple Events JavaScript toggle must always exit 4 and require
    // main-session/user action rather than silently downgrading to local review.
    if matches!(
        err.code,
        "SAFARI_APPLE_EVENTS_JS_DISABLED" | "CHROME_APPLE_EVENTS_JS_DISABLED"
    ) {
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
                "{}: {} (prerequisite browser toggle is disabled; enable it before retrying)",
                err.code, err.message
            ),
        }));
    }

    // Hard invariant: canned Chat safety refusals must always exit 4 and require main-session
    // review rather than silently downgrading to local review even with fallback flags enabled.
    if err.code == "WEB_CHAT_SAFETY_REFUSAL" {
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
                "{}: {} (Chat safety refusal is non-downgradable; inspect Gemini session or confirm next step with main session)",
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

pub fn write_session_state(path: &Path, st: &SessionState) -> Result<(), String> {
    let val = json!({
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
        "safari_app_url": st.safari_app_url,
        "safari_account": st.safari_account,
    });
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
    let lenses = if bundle.selected_lenses.is_empty() {
        "correctness-linescan".to_string()
    } else {
        bundle.selected_lenses.join(", ")
    };
    if req.round.eq_ignore_ascii_case("R1") {
        format!(
            "{thread_tag} {}\n\
             请直接读取本条消息已上传的审查上下文附件（勿调用 Google Drive 扩展重复检索），\
             严格遵循本 Skill 挂载的 `adaptive-review-full.md` 规则，针对定档 `{}` 及命中维度（{}）执行全量代码审查。\n\
             要求：\n\
             1. 仅审查本次 diff 涉及文件及直接调用链，每条候选缺陷必须给出精确 `file:line`（对照包内带行号源码）、`severity`（BLOCKER/HIGH/MEDIUM/LOW）、`lens`、具体触发输入→错误行为及最小代码级修复建议。\n\
             2. 回复最末尾必须输出包裹在 `{REVIEW_JSON_START}` 与 `{REVIEW_JSON_END}` 之间的 ```json 代码块（字符串值内的双引号与反斜杠必须转义为 `\\\"` 与 `\\\\`）。",
            cfg.skill_handle,
            bundle.tier.as_str(),
            lenses
        )
    } else if has_reused_session {
        format!(
            "{thread_tag} {}\n\
             请直接读取本条消息已上传的 `{}` 增量修复附件（勿调用 Google Drive 扩展重复检索），\
             对照本会话上一轮指出的阻断项执行 **R2 增量清单核验**：\n\
             1. 仅核验上一轮阻断项是否均已关闭，以及本轮修复 diff 是否引入新的 `BLOCKER` 或 `HIGH` 回归；禁止对未改动旧代码发散新边角建议。\n\
             2. 回复最末尾必须输出包裹在 `{REVIEW_JSON_START}` 与 `{REVIEW_JSON_END}` 之间的 ```json 代码块（字符串值内的双引号与反斜杠必须转义为 `\\\"` 与 `\\\\`）。",
            cfg.skill_handle, req.round
        )
    } else {
        format!(
            "{thread_tag} {}\n\
             请直接读取本条消息已上传的 `{}` 自包含增量修复审查附件（勿调用 Google Drive 扩展重复检索），\
             严格遵循 `adaptive-review-full.md` 的 **R2 增量门禁规则**：\n\
             1. 重点审查本次修复 diff（及包内附带的契约/前序说明）是否消除了高危缺陷、是否引入新的 `BLOCKER` 或 `HIGH` 回归，禁止对未改动旧代码发散边角风格意见。\n\
             2. 回复最末尾必须输出包裹在 `{REVIEW_JSON_START}` 与 `{REVIEW_JSON_END}` 之间的 ```json 代码块（字符串值内的双引号与反斜杠必须转义为 `\\\"` 与 `\\\\`）。",
            cfg.skill_handle, req.round
        )
    }
}
