//! Project-level pinned Tasks thread registry, in-lock turn lease, positive 5-way ownership
//! verification, composer normalization, and interleaved-round prompt construction.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::bundle::BundleOutcome;
use crate::config::{
    SafariDriverConfig, WebConfig, atomic_write_private, extract_gemini_user_slot,
};
use crate::orca_browser::{REVIEW_JSON_END, REVIEW_JSON_START, ResponseBaseline};
use crate::orca_exec::{WebDriverError, WebSessionState};
use crate::orca_snapshot::{extract_url_slug, is_gemini_origin, is_reusable_app_thread_url};
use crate::web_gemini::WebReviewRequest;
use crate::web_state::{now_epoch_secs, read_session_state, state_file_path};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingProjectTurn {
    pub task: String,
    pub round: String,
    pub thread_tag: String,
    pub turn_marker: String,
    pub baseline_count: usize,
    pub submitted_at_epoch_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectThreadRecord {
    pub project: String,
    pub session_url: String,
    pub browser_page_id: Option<String>,
    pub mode: String,
    pub pinned_title: String,
    pub known_turn_count: usize,
    pub safari_app_url: String,
    pub safari_account: Option<String>,
    pub pending_turn: Option<PendingProjectTurn>,
    pub updated_at_epoch_secs: u64,
}

pub fn project_thread_file_path(state_dir: &Path, project: &str) -> PathBuf {
    state_dir.join(format!("{project}.project-thread.json"))
}

pub fn format_turn_marker(task: &str, round: &str) -> String {
    format!("[Turn:{task}:{}]", round.trim().to_ascii_uppercase())
}

pub fn read_project_thread(
    state_dir: &Path,
    project: &str,
) -> Result<Option<ProjectThreadRecord>, String> {
    let path = project_thread_file_path(state_dir, project);
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(&path)
        .map_err(|e| format!("failed to read project thread '{}': {e}", path.display()))?;
    let v: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("invalid JSON in project thread '{}': {e}", path.display()))?;
    let pending_turn =
        v.get("pending_turn")
            .and_then(Value::as_object)
            .map(|po| PendingProjectTurn {
                task: po
                    .get("task")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                round: po
                    .get("round")
                    .and_then(Value::as_str)
                    .unwrap_or("R1")
                    .to_string(),
                thread_tag: po
                    .get("thread_tag")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                turn_marker: po
                    .get("turn_marker")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                baseline_count: po
                    .get("baseline_count")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize,
                submitted_at_epoch_secs: po
                    .get("submitted_at_epoch_secs")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            });
    Ok(Some(ProjectThreadRecord {
        project: v
            .get("project")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        session_url: v
            .get("session_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        browser_page_id: v
            .get("browser_page_id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        mode: v
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or("Tasks")
            .to_string(),
        pinned_title: v
            .get("pinned_title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        known_turn_count: v
            .get("known_turn_count")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize,
        safari_app_url: v
            .get("safari_app_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        safari_account: v
            .get("safari_account")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        pending_turn,
        updated_at_epoch_secs: v
            .get("updated_at_epoch_secs")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    }))
}

pub fn write_project_thread(state_dir: &Path, rec: &ProjectThreadRecord) -> Result<(), String> {
    let path = project_thread_file_path(state_dir, &rec.project);
    let pending_json = rec.pending_turn.as_ref().map(|p| {
        json!({
            "task": p.task,
            "round": p.round,
            "thread_tag": p.thread_tag,
            "turn_marker": p.turn_marker,
            "baseline_count": p.baseline_count,
            "submitted_at_epoch_secs": p.submitted_at_epoch_secs,
        })
    });
    let val = json!({
        "project": rec.project,
        "session_url": rec.session_url,
        "browser_page_id": rec.browser_page_id,
        "mode": rec.mode,
        "pinned_title": rec.pinned_title,
        "known_turn_count": rec.known_turn_count,
        "safari_app_url": rec.safari_app_url,
        "safari_account": rec.safari_account,
        "pending_turn": pending_json,
        "updated_at_epoch_secs": rec.updated_at_epoch_secs,
    });
    let text = serde_json::to_string_pretty(&val)
        .map_err(|e| format!("failed to serialize project thread: {e}"))?;
    atomic_write_private(&path, text.as_bytes())
}

pub fn is_registered_project_thread(state_dir: &Path, project: &str, session_url: &str) -> bool {
    let Ok(Some(rec)) = read_project_thread(state_dir, project) else {
        return false;
    };
    let rec_slug = extract_url_slug(&rec.session_url);
    let cur_slug = extract_url_slug(session_url);
    if !rec_slug.is_empty() && !cur_slug.is_empty() {
        return rec_slug == cur_slug;
    }
    !session_url.trim().is_empty()
        && rec.session_url.trim().trim_end_matches('/') == session_url.trim().trim_end_matches('/')
}

pub fn project_thread_pending_owned_by(
    state_dir: &Path,
    project: &str,
    task: &str,
    round: &str,
) -> bool {
    let Ok(Some(rec)) = read_project_thread(state_dir, project) else {
        return false;
    };
    rec.pending_turn
        .as_ref()
        .is_some_and(|p| p.task == task && p.round.eq_ignore_ascii_case(round))
}

pub fn is_safari_shared_project_session(
    state_dir: &Path,
    project: &str,
    task: &str,
    round: &str,
    session_url: &str,
    last_mode: Option<&str>,
) -> bool {
    last_mode.is_some_and(|m| m.eq_ignore_ascii_case("Tasks"))
        || is_registered_project_thread(state_dir, project, session_url)
        || project_thread_pending_owned_by(state_dir, project, task, round)
}

pub(crate) fn close_safari_task_without_releasing_others(
    spath: &Path,
    state: &mut crate::web_state::SessionState,
    strict_cross_driver: bool,
) {
    if !strict_cross_driver && !state.is_send_unconfirmed() {
        state.in_progress = false;
        state.last_round_succeeded = false;
        state.updated_at_epoch_secs = now_epoch_secs();
        let _ = crate::web_state::write_session_state(spath, state);
    }
}

pub(crate) fn is_shared_ready_hydrating(
    baseline_count: usize,
    model_response_count: Option<usize>,
    last_user_query_text: Option<&str>,
) -> bool {
    let uq_empty = last_user_query_text.unwrap_or("").trim().is_empty();
    matches!(
        model_response_count,
        Some(cnt) if cnt <= baseline_count || (cnt == baseline_count + 1 && uq_empty)
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn precheck_shared_project_recovery_unlocked(
    state_dir: &Path,
    spath: &Path,
    state: &mut crate::web_state::SessionState,
    project: &str,
    task: &str,
    round: &str,
    scfg: &SafariDriverConfig,
    strict_cross_driver: bool,
) -> Result<bool, WebDriverError> {
    let is_shared = is_safari_shared_project_session(
        state_dir,
        project,
        task,
        round,
        &state.session_url,
        state.last_mode.as_deref(),
    );
    if !is_shared {
        return Ok(false);
    }
    let rec = match read_project_thread(state_dir, project) {
        Ok(Some(rec)) => rec,
        Ok(None) | Err(_) => {
            close_safari_task_without_releasing_others(spath, state, strict_cross_driver);
            return Err(WebDriverError::new(
                "WEB_PROJECT_THREAD_OWNERSHIP_LOST",
                "shared project thread recovery failed (missing_project_thread_record)",
            )
            .with_session(
                WebSessionState::FailedVerified,
                Some(state.session_url.clone()),
                state.browser_page_id.clone(),
            ));
        }
    };
    if let Err(err) = validate_project_thread_routing(&rec, project, scfg) {
        close_safari_task_without_releasing_others(spath, state, strict_cross_driver);
        return Err(err.with_session(
            WebSessionState::FailedVerified,
            Some(state.session_url.clone()),
            state.browser_page_id.clone(),
        ));
    }
    if is_reusable_app_thread_url(&state.session_url)
        && is_reusable_app_thread_url(&rec.session_url)
        && extract_url_slug(&state.session_url) != extract_url_slug(&rec.session_url)
    {
        close_safari_task_without_releasing_others(spath, state, strict_cross_driver);
        return Err(WebDriverError::new(
            "WEB_PROJECT_THREAD_OWNERSHIP_LOST",
            "shared project thread recovery failed (registered_project_slug_mismatch)",
        )
        .with_session(
            WebSessionState::FailedVerified,
            Some(state.session_url.clone()),
            state.browser_page_id.clone(),
        ));
    }
    if !is_reusable_app_thread_url(&state.session_url) {
        let owned = rec
            .pending_turn
            .as_ref()
            .is_some_and(|p| p.task == task && p.round.eq_ignore_ascii_case(round));
        if owned {
            if is_reusable_app_thread_url(&rec.session_url) {
                state.session_url = rec.session_url.clone();
                state.updated_at_epoch_secs = now_epoch_secs();
                let _ = crate::web_state::write_session_state(spath, state);
            }
        } else if !state.is_send_unconfirmed() {
            let reason = if rec.pending_turn.is_some() {
                "lease_owned_by_other_turn"
            } else {
                "missing_pending_turn_lease"
            };
            close_safari_task_without_releasing_others(spath, state, strict_cross_driver);
            return Err(WebDriverError::new(
                "WEB_PROJECT_THREAD_OWNERSHIP_LOST",
                format!("shared project thread recovery failed ({reason})"),
            )
            .with_session(
                WebSessionState::FailedVerified,
                Some(state.session_url.clone()),
                state.browser_page_id.clone(),
            ));
        }
    }
    Ok(true)
}

/// Normalize composer text identically to JS `normalizeComposerReadback` (strip `\u{feff}`,
/// strip leading `@` from `skill_handle`, collapse whitespace).
pub fn normalize_composer_readback(raw: &str, skill_handle: &str) -> String {
    let mut s = raw.replace('\u{feff}', "");
    let sh = skill_handle.trim();
    if let Some(bare) = sh.strip_prefix('@')
        && !bare.is_empty()
    {
        s = s.replace(sh, bare);
    }
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Validate that a persisted `ProjectThreadRecord` matches current project, Gemini origin,
/// BOTH `safari_app_url` and `session_url` `/u/<slot>`, and `safari_account`.
pub fn validate_project_thread_routing(
    rec: &ProjectThreadRecord,
    project: &str,
    scfg: &SafariDriverConfig,
) -> Result<(), WebDriverError> {
    let fail = |reason: &str| {
        WebDriverError::new(
            "SAFARI_ACCOUNT_MISMATCH",
            format!("registered project thread routing mismatch ({reason})"),
        )
        .with_session(WebSessionState::NotStarted, None, None)
    };
    if rec.project != project {
        return Err(fail("project_mismatch"));
    }
    if !is_gemini_origin(&rec.safari_app_url) || !is_gemini_origin(&rec.session_url) {
        return Err(fail("non_gemini_origin"));
    }
    let want_slot = extract_gemini_user_slot(&scfg.app_url);
    if extract_gemini_user_slot(&rec.safari_app_url) != want_slot {
        return Err(fail("safari_app_url_slot_mismatch"));
    }
    if extract_gemini_user_slot(&rec.session_url) != want_slot {
        return Err(fail("session_url_slot_mismatch"));
    }
    let rec_acct = rec
        .safari_account
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let want_acct = scfg
        .account_selector
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let acct_match = match (rec_acct, want_acct) {
        (None, None) => true,
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => false,
    };
    if !acct_match {
        return Err(fail("account_selector_mismatch"));
    }
    Ok(())
}

/// Positive 5-way ownership proof before harvesting a reply on a shared project thread.
#[allow(clippy::too_many_arguments)]
pub fn verify_shared_turn_ownership(
    state_dir: &Path,
    project: &str,
    task: &str,
    round: &str,
    baseline: &ResponseBaseline,
    model_response_count: Option<usize>,
    last_user_query_text: Option<&str>,
    raw_reply: &str,
    skill_handle: &str,
) -> Result<(), WebDriverError> {
    let reject = |reason: &str| {
        WebDriverError::new(
            "WEB_PROJECT_THREAD_OWNERSHIP_LOST",
            format!("shared project thread ownership verification failed ({reason})"),
        )
        .with_session(WebSessionState::FailedVerified, None, None)
    };
    let rec = read_project_thread(state_dir, project)
        .ok()
        .flatten()
        .ok_or_else(|| reject("missing_project_thread_record"))?;
    let pending = rec
        .pending_turn
        .as_ref()
        .ok_or_else(|| reject("missing_pending_turn_lease"))?;
    if pending.task != task || !pending.round.eq_ignore_ascii_case(round) {
        return Err(reject("lease_owned_by_other_turn"));
    }
    if pending.baseline_count != baseline.count {
        return Err(reject("baseline_count_mismatch"));
    }
    if model_response_count != Some(baseline.count + 1) {
        return Err(reject("model_response_count_unexpected"));
    }
    let canonical_thread_tag = format!("[Review:{project}:{task}]");
    let canonical_turn_marker = format_turn_marker(task, round);
    if pending.thread_tag.trim().is_empty()
        || pending.thread_tag != canonical_thread_tag
        || pending.turn_marker.trim().is_empty()
        || pending.turn_marker != canonical_turn_marker
    {
        return Err(reject("lease_turn_tags_invalid"));
    }
    let uq_norm = normalize_composer_readback(last_user_query_text.unwrap_or(""), skill_handle);
    if !uq_norm.contains(&canonical_thread_tag) || !uq_norm.contains(&canonical_turn_marker) {
        return Err(reject("last_user_query_missing_turn_tags"));
    }
    let trimmed = raw_reply.trim();
    if !trimmed.contains(REVIEW_JSON_START)
        || !trimmed.contains(REVIEW_JSON_END)
        || (!baseline.last_text.is_empty() && trimmed == baseline.last_text.trim())
    {
        return Err(reject("reply_markers_or_baseline_duplicate"));
    }
    Ok(())
}

/// Release `pending_turn` ONLY if the lease is currently owned by `(task, round)`.
pub fn release_project_turn_if_owned(
    state_dir: &Path,
    project: &str,
    task: &str,
    round: &str,
    new_known_count: Option<usize>,
) {
    let Ok(Some(mut rec)) = read_project_thread(state_dir, project) else {
        return;
    };
    let owned = rec
        .pending_turn
        .as_ref()
        .is_some_and(|p| p.task == task && p.round.eq_ignore_ascii_case(round));
    if !owned {
        return;
    }
    rec.pending_turn = None;
    if let Some(cnt) = new_known_count {
        rec.known_turn_count = rec.known_turn_count.max(cnt);
    }
    rec.updated_at_epoch_secs = now_epoch_secs();
    let _ = write_project_thread(state_dir, &rec);
}

/// Atomically upgrade pre-slug `session_url` to `/app/<slug>` when owned by `(task, round)`.
pub fn upgrade_project_thread_slug_if_owned(
    state_dir: &Path,
    project: &str,
    task: &str,
    round: &str,
    new_url: &str,
    page_id: &str,
) {
    if !is_reusable_app_thread_url(new_url) {
        return;
    }
    let Ok(Some(mut rec)) = read_project_thread(state_dir, project) else {
        return;
    };
    let owned = rec
        .pending_turn
        .as_ref()
        .is_some_and(|p| p.task == task && p.round.eq_ignore_ascii_case(round));
    if !owned {
        return;
    }
    if rec.session_url != new_url || rec.browser_page_id.as_deref() != Some(page_id) {
        rec.session_url = new_url.to_string();
        rec.browser_page_id = Some(page_id.to_string());
        rec.updated_at_epoch_secs = now_epoch_secs();
        let _ = write_project_thread(state_dir, &rec);
    }
}

/// Check lock-held lease exclusivity before submitting on a shared project thread.
/// Returns `Ok(Some(rec))` when an existing record is valid and free (or owned by the same `(task, round)`),
/// `Ok(None)` when no record exists yet, or `Err(WEB_PROJECT_THREAD_BUSY / SAFARI_ACCOUNT_MISMATCH)`.
pub fn check_project_thread_lease_before_submit(
    state_dir: &Path,
    project: &str,
    task: &str,
    round: &str,
    scfg: &SafariDriverConfig,
) -> Result<Option<ProjectThreadRecord>, WebDriverError> {
    let Some(mut rec) = read_project_thread(state_dir, project).map_err(|e| {
        WebDriverError::new("STATE_READ_ERROR", e).with_session(
            WebSessionState::NotStarted,
            None,
            None,
        )
    })?
    else {
        return Ok(None);
    };

    validate_project_thread_routing(&rec, project, scfg)?;

    if let Some(ref pending) = rec.pending_turn {
        let same_turn = pending.task == task && pending.round.eq_ignore_ascii_case(round);
        if !same_turn {
            let other_path = state_file_path(state_dir, project, &pending.task);
            let other_still_active = match read_session_state(&other_path) {
                Ok(st) => st.in_progress,
                Err(_) => true,
            };
            if other_still_active {
                return Err(WebDriverError::new(
                    "WEB_PROJECT_THREAD_BUSY",
                    format!(
                        "shared project thread '{project}' has unharvested in-progress turn '{}/{}'; run `ar-route web-wait --project {project} --task {}` first",
                        pending.task, pending.round, pending.task
                    ),
                )
                .with_session(
                    WebSessionState::NotStarted,
                    Some(rec.session_url.clone()),
                    rec.browser_page_id.clone(),
                ));
            }
            // Prior task state explicitly closed (`in_progress == false`): clear stale lease.
            rec.pending_turn = None;
            rec.updated_at_epoch_secs = now_epoch_secs();
            let _ = write_project_thread(state_dir, &rec);
        }
    }

    // Defensive scan of `state_dir` for any other in-progress task bound to the same slug.
    let rec_slug = extract_url_slug(&rec.session_url);
    if !rec_slug.is_empty()
        && let Ok(entries) = fs::read_dir(state_dir)
    {
        for ent in entries.flatten() {
            let p = ent.path();
            if !p
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".state.json"))
            {
                continue;
            }
            if let Ok(st) = read_session_state(&p)
                && st.project == project
                && st.task != task
                && st.in_progress
                && !st.archived
                && extract_url_slug(&st.session_url) == rec_slug
            {
                return Err(WebDriverError::new(
                    "WEB_PROJECT_THREAD_BUSY",
                    format!(
                        "shared project thread '{project}' is actively used by in-progress task '{}'; harvest it via `web-wait` first",
                        st.task
                    ),
                )
                .with_session(
                    WebSessionState::NotStarted,
                    Some(rec.session_url.clone()),
                    rec.browser_page_id.clone(),
                ));
            }
        }
    }

    Ok(Some(rec))
}

/// Check whether local `state_dir` already records a `Chat`-mode session for the given `slug`.
pub fn local_state_marks_slug_as_chat(state_dir: &Path, slug: &str) -> bool {
    if slug.is_empty() {
        return false;
    }
    let Ok(entries) = fs::read_dir(state_dir) else {
        return false;
    };
    for ent in entries.flatten() {
        let p = ent.path();
        if !p
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".state.json"))
        {
            continue;
        }
        if let Ok(st) = read_session_state(&p)
            && extract_url_slug(&st.session_url) == slug
            && st
                .last_mode
                .as_deref()
                .is_some_and(|m| m.eq_ignore_ascii_case("Chat"))
        {
            return true;
        }
    }
    false
}

/// Build the Gemini prompt with unified `[Review:<project>:<task>] [Turn:<task>:<round>]` header
/// and explicit R1 anchor when running interleaved R2 on a shared project thread.
pub fn build_gemini_prompt_for_turn(
    cfg: &WebConfig,
    req: &WebReviewRequest,
    bundle: &BundleOutcome,
    thread_tag: &str,
    has_reused_session: bool,
    using_project_thread: bool,
) -> String {
    let turn_marker = format_turn_marker(&req.task, &req.round);
    let header = format!("{thread_tag} {turn_marker} {}", cfg.skill_handle);
    let lenses = if bundle.selected_lenses.is_empty() {
        "correctness-linescan".to_string()
    } else {
        bundle.selected_lenses.join(", ")
    };
    if req.round.eq_ignore_ascii_case("R1") {
        format!(
            "{header}\n\
             请直接读取本条消息已上传的审查上下文附件（勿调用 Google Drive 扩展重复检索），\
             严格遵循本 Skill 挂载的 `adaptive-review-full.md` 规则，针对定档 `{}` 及命中维度（{}）执行全量代码审查。\n\
             要求：\n\
             1. 仅审查本次 diff 涉及文件及直接调用链，每条候选缺陷必须给出精确 `file:line`（对照包内带行号源码）、`severity`（BLOCKER/HIGH/MEDIUM/LOW）、`lens`、具体触发输入→错误行为及最小代码级修复建议。\n\
             2. 回复最末尾必须输出包裹在 `{REVIEW_JSON_START}` 与 `{REVIEW_JSON_END}` 之间的 ```json 代码块（字符串值内的双引号与反斜杠必须转义为 `\\\"` 与 `\\\\`）。",
            bundle.tier.as_str(),
            lenses
        )
    } else if using_project_thread {
        let r1_anchor = format!("{thread_tag} {}", format_turn_marker(&req.task, "R1"));
        format!(
            "{header}\n\
             本会话为项目级共享审查线程，历史消息中可能穿插了其他工单记录。请仅回溯本会话中带有 `{r1_anchor}` 标记的前序轮次，并结合本条新上传的 `{}` 增量修复附件（含包内附带的契约/修复说明）执行增量核验，严禁混入其他工单的问题清单。\n\
             要求：\n\
             1. 仅核验 `{r1_anchor}` 指出的阻断项是否均已关闭，以及本轮修复 diff 是否引入新的 `BLOCKER` 或 `HIGH` 回归；禁止对未改动旧代码发散新边角建议。\n\
             2. 回复最末尾必须输出包裹在 `{REVIEW_JSON_START}` 与 `{REVIEW_JSON_END}` 之间的 ```json 代码块（字符串值内的双引号与反斜杠必须转义为 `\\\"` 与 `\\\\`）。",
            req.round
        )
    } else if has_reused_session {
        format!(
            "{header}\n\
             请直接读取本条消息已上传的 `{}` 增量修复附件（勿调用 Google Drive 扩展重复检索），\
             对照本会话上一轮指出的阻断项执行 **R2 增量清单核验**：\n\
             1. 仅核验上一轮阻断项是否均已关闭，以及本轮修复 diff 是否引入新的 `BLOCKER` 或 `HIGH` 回归；禁止对未改动旧代码发散新边角建议。\n\
             2. 回复最末尾必须输出包裹在 `{REVIEW_JSON_START}` 与 `{REVIEW_JSON_END}` 之间的 ```json 代码块（字符串值内的双引号与反斜杠必须转义为 `\\\"` 与 `\\\\`）。",
            req.round
        )
    } else {
        format!(
            "{header}\n\
             请直接读取本条消息已上传的 `{}` 自包含增量修复审查附件（勿调用 Google Drive 扩展重复检索），\
             严格遵循 `adaptive-review-full.md` 的 **R2 增量门禁规则**：\n\
             1. 重点审查本次修复 diff（及包内附带的契约/前序说明）是否消除了高危缺陷、是否引入新的 `BLOCKER` 或 `HIGH` 回归，禁止对未改动旧代码发散边角风格意见。\n\
             2. 回复最末尾必须输出包裹在 `{REVIEW_JSON_START}` 与 `{REVIEW_JSON_END}` 之间的 ```json 代码块（字符串值内的双引号与反斜杠必须转义为 `\\\"` 与 `\\\\`）。",
            req.round
        )
    }
}
