//! Web Gemini (`Carbon (high) + Chat` + `@adaptive-review`) review orchestrator and session state manager.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::bundle::{
    BundleError, BundleOutcome, BundleRequest, DEFAULT_MAX_BUNDLE_BYTES,
    build_review_bundle_from_loaded,
};
use crate::config::{BrowserDriver, WebConfig, atomic_write_private, validate_slug};
use crate::diff::{DiffSource, load_diff_with_raw};
use crate::orca_browser::{
    BrowserLockGuard, GEMINI_APP_URL, REVIEW_JSON_END, REVIEW_JSON_START, WebDriverError,
    archive_sidebar_thread, capture_response_baseline, ensure_gemini_tab, fill_and_submit_prompt,
    goto_url, is_auth_or_captcha_blocked, poll_gemini_response, select_gemini_mode,
    select_gemini_model, select_gemini_thinking, snapshot_interactive, upload_bundle_to_page,
};
use crate::router::{ReviewTier, route_diff};
use crate::scanner::scan_static_flags;

pub use crate::orca_browser::extract_review_json;

#[derive(Debug, Clone)]
pub struct WebReviewRequest {
    pub repo: PathBuf,
    pub source: DiffSource,
    pub project: String,
    pub task: String,
    pub round: String,
    pub tier_override: Option<ReviewTier>,
    pub contract_file: Option<PathBuf>,
    pub force_web: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebReviewMode {
    LocalFastPath,
    WebCompleted,
    FallbackLocal,
}

impl WebReviewMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::LocalFastPath => "local_fast_path",
            Self::WebCompleted => "web_completed",
            Self::FallbackLocal => "fallback_local",
        }
    }
}

#[derive(Debug, Clone)]
pub struct WebReviewOutcome {
    pub mode: WebReviewMode,
    pub tier: ReviewTier,
    pub session_url: Option<String>,
    pub raw_report_path: Option<PathBuf>,
    pub bundle_path: Option<PathBuf>,
    pub review_decision: Option<String>,
    pub error_code: Option<String>,
    pub warning: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ArchiveOutcome {
    pub project: String,
    pub task: String,
    pub action: String,
    pub session_url: Option<String>,
}

#[derive(Debug, Clone)]
struct SessionState {
    project: String,
    task: String,
    session_url: String,
    thread_tag: String,
    browser_page_id: Option<String>,
    last_round: String,
    updated_at_epoch_secs: u64,
    archived: bool,
    archive_action: Option<String>,
}

pub fn run_web_review(
    cfg: &WebConfig,
    req: &WebReviewRequest,
) -> Result<WebReviewOutcome, (u8, String)> {
    validate_slug("project", &req.project).map_err(|e| (2, e))?;
    validate_slug("task", &req.task).map_err(|e| (2, e))?;
    validate_slug("round", &req.round).map_err(|e| (2, e))?;

    let repo_canon = fs::canonicalize(&req.repo).map_err(|e| {
        (
            1,
            format!(
                "failed to canonicalize repository '{}': {e}",
                req.repo.display()
            ),
        )
    })?;
    let (raw_diff, summary) = load_diff_with_raw(&repo_canon, &req.source).map_err(|e| (1, e))?;
    let scan = scan_static_flags(&summary);

    if scan.prod_secret_count > 0
        || scan
            .flags
            .iter()
            .any(|f| f.category == "hardcoded-secret" && !f.in_test)
    {
        return Err((
            3,
            "hardcoded secret detected in diff; refusing review upload".to_string(),
        ));
    }

    let decision = route_diff(&summary, &scan, req.tier_override);
    if !req.force_web
        && matches!(
            decision.tier,
            ReviewTier::Empty | ReviewTier::Exempt | ReviewTier::Quick
        )
    {
        if req.round.eq_ignore_ascii_case("R1") {
            invalidate_prior_unarchived_state(&cfg.state_dir, &req.project, &req.task);
        }
        return Ok(WebReviewOutcome {
            mode: WebReviewMode::LocalFastPath,
            tier: decision.tier,
            session_url: None,
            raw_report_path: None,
            bundle_path: None,
            review_decision: None,
            error_code: None,
            warning: None,
        });
    }

    let bundle_req = BundleRequest {
        repo: repo_canon.clone(),
        source: req.source.clone(),
        project: req.project.clone(),
        task: req.task.clone(),
        round: req.round.clone(),
        tier_override: req.tier_override,
        contract_file: req.contract_file.clone(),
        max_bundle_bytes: DEFAULT_MAX_BUNDLE_BYTES,
    };

    let bundle = match build_review_bundle_from_loaded(
        &bundle_req,
        &repo_canon,
        &raw_diff,
        &summary,
        &scan,
        &cfg.state_dir,
        &cfg.drive_root,
    ) {
        Ok(b) => b,
        Err(BundleError::SecretDetected { details }) => {
            return Err((
                3,
                format!(
                    "hardcoded secret detected; aborting upload: {}",
                    details.join("; ")
                ),
            ));
        }
        Err(BundleError::Other(msg)) => return Err((1, msg)),
    };

    sweep_stale_sessions(cfg, &req.project, &req.task);

    let drive_res = match cfg.driver {
        BrowserDriver::OrcaBrowser => drive_orca_browser_review(cfg, req, &bundle),
        BrowserDriver::Chrome => drive_chrome_computer_review(cfg, req, &bundle),
    };

    match drive_res {
        Ok(outcome) => Ok(outcome),
        Err(err) => {
            if req.round.eq_ignore_ascii_case("R1") {
                invalidate_prior_unarchived_state(&cfg.state_dir, &req.project, &req.task);
            }
            handle_web_failure(cfg, bundle.tier, bundle.state_bundle_path, err)
        }
    }
}

pub fn archive_web_session(
    cfg: &WebConfig,
    project: &str,
    task: &str,
) -> Result<ArchiveOutcome, String> {
    validate_slug("project", project)?;
    validate_slug("task", task)?;

    let spath = state_file_path(&cfg.state_dir, project, task);
    if !spath.exists() {
        return Ok(ArchiveOutcome {
            project: project.to_string(),
            task: task.to_string(),
            action: "no_web_session".to_string(),
            session_url: None,
        });
    }

    let mut state = read_session_state(&spath)?;
    if state.archived {
        return Ok(ArchiveOutcome {
            project: project.to_string(),
            task: task.to_string(),
            action: "already_archived".to_string(),
            session_url: Some(state.session_url),
        });
    }

    let action = match cfg.driver {
        BrowserDriver::OrcaBrowser => archive_sidebar_thread(
            cfg,
            &state.thread_tag,
            &state.session_url,
            &state.project,
            &state.task,
        )?,
        BrowserDriver::Chrome => "skipped_chrome_manual".to_string(),
    };

    if matches!(
        action.as_str(),
        "archived" | "deleted" | "already_absent_from_sidebar"
    ) {
        state.archived = true;
        state.archive_action = Some(action.clone());
        state.updated_at_epoch_secs = now_epoch_secs();
        write_session_state(&spath, &state)?;
    }

    Ok(ArchiveOutcome {
        project: project.to_string(),
        task: task.to_string(),
        action,
        session_url: Some(state.session_url),
    })
}

fn handle_web_failure(
    cfg: &WebConfig,
    tier: ReviewTier,
    bundle_path: PathBuf,
    err: WebDriverError,
) -> Result<WebReviewOutcome, (u8, String)> {
    if cfg.fallback_on_web_error {
        Ok(WebReviewOutcome {
            mode: WebReviewMode::FallbackLocal,
            tier,
            session_url: None,
            raw_report_path: None,
            bundle_path: Some(bundle_path),
            review_decision: None,
            error_code: Some(err.code.to_string()),
            warning: Some(format!(
                "[Web Gemini fallback -> local review ({})]: {}",
                err.code, err.message
            )),
        })
    } else {
        Err((4, format!("{}: {}", err.code, err.message)))
    }
}

fn is_reusable_thread_url(url: &str) -> bool {
    let trimmed = url.trim().trim_end_matches('/');
    trimmed.starts_with("https://gemini.google.com/")
        && trimmed != "https://gemini.google.com"
        && trimmed != "https://gemini.google.com/app"
}

fn drive_orca_browser_review(
    cfg: &WebConfig,
    req: &WebReviewRequest,
    bundle: &BundleOutcome,
) -> Result<WebReviewOutcome, WebDriverError> {
    let _lock = BrowserLockGuard::acquire(&cfg.state_dir, Duration::from_secs(60))?;
    let page_id = ensure_gemini_tab(cfg)?;

    let spath = state_file_path(&cfg.state_dir, &req.project, &req.task);
    let reuse_url = if !req.round.eq_ignore_ascii_case("R1") && spath.exists() {
        read_session_state(&spath)
            .ok()
            .filter(|s| !s.archived && is_reusable_thread_url(&s.session_url))
            .map(|s| s.session_url)
    } else {
        None
    };

    let target_url = reuse_url.as_deref().unwrap_or(GEMINI_APP_URL);
    goto_url(cfg, &page_id, target_url)?;

    let (snap_url, snap_text) = snapshot_interactive(cfg, &page_id)?;
    if is_auth_or_captcha_blocked(&snap_url, &snap_text) {
        return Err(WebDriverError::new(
            "WEB_AUTH_OR_CAPTCHA",
            "Orca browser is not signed in to Gemini or encountered a verification challenge; please sign in manually in Orca browser",
        ));
    }

    if reuse_url.is_none() {
        select_gemini_model(cfg, &page_id, &snap_text)?;
        let (_, after_model_snap) = snapshot_interactive(cfg, &page_id)?;
        select_gemini_thinking(cfg, &page_id, &after_model_snap)?;
        let (_, after_thinking_snap) = snapshot_interactive(cfg, &page_id)?;
        select_gemini_mode(cfg, &page_id, &after_thinking_snap)?;
    }

    // Capture baseline count/text BEFORE uploading & submitting so R2 never reads R1's stale DOM response.
    let baseline = capture_response_baseline(cfg, &page_id)?;

    let (_, pre_upload_snap) = snapshot_interactive(cfg, &page_id)?;
    upload_bundle_to_page(cfg, &page_id, &pre_upload_snap, &bundle.state_bundle_path)?;

    let (_, pre_fill_snap) = snapshot_interactive(cfg, &page_id)?;
    let thread_tag = format!("[Review:{}:{}]", req.project, req.task);
    let prompt = build_gemini_prompt(cfg, req, bundle, &thread_tag, reuse_url.is_some());
    fill_and_submit_prompt(cfg, &page_id, &pre_fill_snap, &prompt)?;

    let (final_url, raw_text, parsed_json) = poll_gemini_response(cfg, &page_id, &baseline)?;
    let decision_str = parsed_json
        .get("decision")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    let report_path = cfg.state_dir.join(format!(
        "{}-{}-{}-gemini.md",
        req.project, req.task, req.round
    ));
    atomic_write_private(&report_path, raw_text.as_bytes())
        .map_err(|e| WebDriverError::new("STATE_WRITE_ERROR", e))?;

    let state = SessionState {
        project: req.project.clone(),
        task: req.task.clone(),
        session_url: if is_reusable_thread_url(&final_url) {
            final_url
        } else {
            GEMINI_APP_URL.to_string()
        },
        thread_tag,
        browser_page_id: Some(page_id),
        last_round: req.round.clone(),
        updated_at_epoch_secs: now_epoch_secs(),
        archived: false,
        archive_action: None,
    };
    write_session_state(&spath, &state).map_err(|e| WebDriverError::new("STATE_WRITE_ERROR", e))?;

    Ok(WebReviewOutcome {
        mode: WebReviewMode::WebCompleted,
        tier: bundle.tier,
        session_url: Some(state.session_url),
        raw_report_path: Some(report_path),
        bundle_path: Some(bundle.state_bundle_path.clone()),
        review_decision: decision_str,
        error_code: None,
        warning: None,
    })
}

fn drive_chrome_computer_review(
    _cfg: &WebConfig,
    _req: &WebReviewRequest,
    bundle: &BundleOutcome,
) -> Result<WebReviewOutcome, WebDriverError> {
    Err(WebDriverError::new(
        "CHROME_DRIVER_MANUAL_SYNC",
        format!(
            "Chrome driver selected; bundle synced to Drive at '{}', falling back to local verifier",
            bundle.drive_bundle_path.display()
        ),
    ))
}

fn build_gemini_prompt(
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
             请读取本次上传的审查上下文包（同步备份于 Google Drive `OrcaSync/{}/{}/{}_review_bundle.md`），\
             严格遵循本 Skill 挂载的 `adaptive-review-full.md` 规则，针对定档 `{}` 及命中维度（{}）执行全量代码审查。\n\
             要求：\n\
             1. 仅审查本次 diff 涉及文件及直接调用链，每条候选缺陷必须给出精确 `file:line`（对照包内带行号源码）、`severity`（BLOCKER/HIGH/MEDIUM/LOW）、`lens`、具体触发输入→错误行为及最小代码级修复建议。\n\
             2. 回复最末尾必须输出包裹在 `{REVIEW_JSON_START}` 与 `{REVIEW_JSON_END}` 之间的 ```json 代码块（字符串值内的双引号与反斜杠必须转义为 `\\\"` 与 `\\\\`）。",
            cfg.skill_handle,
            req.project,
            req.task,
            req.round,
            bundle.tier.as_str(),
            lenses
        )
    } else if has_reused_session {
        format!(
            "{thread_tag} {}\n\
             请读取本次上传的 `{}` 增量修复包（同步备份于 Google Drive `OrcaSync/{}/{}/{}_review_bundle.md`），\
             对照本会话上一轮指出的阻断项执行 **R2 增量清单核验**：\n\
             1. 仅核验上一轮阻断项是否均已关闭，以及本轮修复 diff 是否引入新的 `BLOCKER` 或 `HIGH` 回归；禁止对未改动旧代码发散新边角建议。\n\
             2. 回复最末尾必须输出包裹在 `{REVIEW_JSON_START}` 与 `{REVIEW_JSON_END}` 之间的 ```json 代码块（字符串值内的双引号与反斜杠必须转义为 `\\\"` 与 `\\\\`）。",
            cfg.skill_handle, req.round, req.project, req.task, req.round
        )
    } else {
        format!(
            "{thread_tag} {}\n\
             请读取本次上传的 `{}` 自包含增量修复审查包（同步备份于 Google Drive `OrcaSync/{}/{}/{}_review_bundle.md`），\
             严格遵循 `adaptive-review-full.md` 的 **R2 增量门禁规则**：\n\
             1. 重点审查本次修复 diff（及包内附带的契约/前序说明）是否消除了高危缺陷、是否引入新的 `BLOCKER` 或 `HIGH` 回归，禁止对未改动旧代码发散边角风格意见。\n\
             2. 回复最末尾必须输出包裹在 `{REVIEW_JSON_START}` 与 `{REVIEW_JSON_END}` 之间的 ```json 代码块（字符串值内的双引号与反斜杠必须转义为 `\\\"` 与 `\\\\`）。",
            cfg.skill_handle, req.round, req.project, req.task, req.round
        )
    }
}

fn invalidate_prior_unarchived_state(state_dir: &Path, project: &str, task: &str) {
    let spath = state_file_path(state_dir, project, task);
    if let Ok(mut st) = read_session_state(&spath)
        && !st.archived
    {
        st.archived = true;
        st.archive_action = Some("invalidated_by_local_r1".to_string());
        st.updated_at_epoch_secs = now_epoch_secs();
        let _ = write_session_state(&spath, &st);
    }
}

fn state_file_path(state_dir: &Path, project: &str, task: &str) -> PathBuf {
    state_dir.join(format!("{project}-{task}.state.json"))
}

fn write_session_state(path: &Path, st: &SessionState) -> Result<(), String> {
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
    });
    let text = serde_json::to_string_pretty(&val)
        .map_err(|e| format!("failed to serialize session state: {e}"))?;
    atomic_write_private(path, text.as_bytes())
}

fn read_session_state(path: &Path) -> Result<SessionState, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed to read state file '{}': {e}", path.display()))?;
    let v: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("invalid JSON in state file '{}': {e}", path.display()))?;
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
        archived: v.get("archived").and_then(Value::as_bool).unwrap_or(false),
        archive_action: v
            .get("archive_action")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
    })
}

fn sweep_stale_sessions(cfg: &WebConfig, active_project: &str, active_task: &str) {
    if cfg.stale_archive_days == 0 || !cfg.state_dir.is_dir() {
        return;
    }
    let cutoff = now_epoch_secs().saturating_sub(cfg.stale_archive_days.saturating_mul(86_400));
    let Ok(entries) = fs::read_dir(&cfg.state_dir) else {
        return;
    };
    for ent in entries.flatten() {
        let path = ent.path();
        if !path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".state.json"))
        {
            continue;
        }
        if let Ok(st) = read_session_state(&path)
            && !st.archived
            && st.updated_at_epoch_secs > 0
            && st.updated_at_epoch_secs < cutoff
            && !st.project.is_empty()
            && !st.task.is_empty()
            && !(st.project == active_project && st.task == active_task)
            && archive_web_session(cfg, &st.project, &st.task).is_err()
        {
            break;
        }
    }
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
