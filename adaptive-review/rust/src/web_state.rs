//! Web Gemini session state persistence, stale sweeper helpers, and sidebar conversation archival.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::bundle::BundleOutcome;
use crate::config::{ArchiveFallback, WebConfig, atomic_write_private};
use crate::orca_browser::{
    BrowserLockGuard, GEMINI_APP_URL, REVIEW_JSON_END, REVIEW_JSON_START, ensure_gemini_tab,
    goto_url, is_auth_or_captcha_blocked, snapshot_interactive, snapshot_interactive_with_urls,
};
use crate::orca_exec::run_orca_json;
use crate::orca_snapshot::{
    contains_keyword_bounded, extract_ref_from_line, extract_url_slug, find_ref_with_roles,
    is_gemini_origin, line_has_role,
};
use crate::web_gemini::{WebReviewRequest, archive_web_session};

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
    })
}

pub fn archive_sidebar_thread(
    cfg: &WebConfig,
    thread_tag: &str,
    session_url: &str,
    project_fallback: &str,
    task_fallback: &str,
) -> Result<String, String> {
    let _lock = BrowserLockGuard::acquire(&cfg.state_dir, Duration::from_secs(30))
        .map_err(|e| e.message)?;
    let (page_id, _) = ensure_gemini_tab(cfg).map_err(|e| e.message)?;
    let (mut snap_url, mut snap_text) =
        snapshot_interactive_with_urls(cfg, &page_id).map_err(|e| e.message)?;

    if !is_gemini_origin(&snap_url) && !is_auth_or_captcha_blocked(&snap_url, &snap_text) {
        goto_url(cfg, &page_id, GEMINI_APP_URL).map_err(|e| e.message)?;
        (snap_url, snap_text) =
            snapshot_interactive_with_urls(cfg, &page_id).map_err(|e| e.message)?;
    }

    if is_auth_or_captcha_blocked(&snap_url, &snap_text) {
        return Err(
            "Orca browser is not signed in to Gemini; cannot verify or archive sidebar thread"
                .to_string(),
        );
    }

    let tag_lower = thread_tag.to_ascii_lowercase();
    let project_lower = project_fallback.to_ascii_lowercase();
    let task_lower = task_fallback.to_ascii_lowercase();
    let url_slug = extract_url_slug(session_url);

    let Some((hover_ref, btn_ref)) = find_more_button_for_thread(
        &snap_text,
        &tag_lower,
        &url_slug,
        &project_lower,
        &task_lower,
    ) else {
        return Ok("already_absent_from_sidebar".to_string());
    };

    if let Some(href) = hover_ref {
        let _ = run_orca_json(
            &cfg.orca_bin,
            &["hover", "--page", &page_id, "--element", &href, "--json"],
            None,
        );
    }

    let click_elem = |elem_ref: &str| -> Result<(), String> {
        run_orca_json(
            &cfg.orca_bin,
            &["click", "--page", &page_id, "--element", elem_ref, "--json"],
            None,
        )
        .map(|_| ())
        .map_err(|e| e.message)
    };

    click_elem(&btn_ref)?;

    let (_, menu_snap) = snapshot_interactive(cfg, &page_id).map_err(|e| e.message)?;
    let menu_roles = &["menuitem", "option", "button"];
    if let Some((arch_ref, _)) = find_ref_with_roles(&menu_snap, menu_roles, &["archive", "归档"])
    {
        click_elem(&arch_ref)?;
        return Ok("archived".to_string());
    }

    if cfg.archive_fallback == ArchiveFallback::Delete
        && let Some((del_ref, _)) = find_ref_with_roles(&menu_snap, menu_roles, &["delete", "删除"])
    {
        click_elem(&del_ref)?;
        let (_, confirm_snap) = snapshot_interactive(cfg, &page_id).map_err(|e| e.message)?;
        if let Some((confirm_ref, _)) = find_ref_with_roles(
            &confirm_snap,
            &["button"],
            &["confirm", "确认", "delete", "删除"],
        ) {
            click_elem(&confirm_ref)?;
        }
        return Ok("deleted".to_string());
    }

    Ok("skipped_no_archive_menu".to_string())
}

pub fn sweep_stale_sessions(cfg: &WebConfig, active_project: &str, active_task: &str) {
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
            && !st.in_progress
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

/// Returns `(optional_row_hover_ref, more_button_ref)` for the target sidebar conversation.
pub fn find_more_button_for_thread(
    snap_text: &str,
    tag_lower: &str,
    url_slug: &str,
    project_lower: &str,
    task_lower: &str,
) -> Option<(Option<String>, String)> {
    let lines: Vec<&str> = snap_text.lines().collect();

    if !tag_lower.is_empty()
        && let Some(r) = scan_more_button_with(&lines, |s| s.contains(tag_lower))
    {
        return Some(r);
    }

    if !url_slug.is_empty()
        && let Some(r) = scan_more_button_with(&lines, |s| contains_keyword_bounded(s, url_slug))
    {
        return Some(r);
    }

    if !project_lower.is_empty()
        && !task_lower.is_empty()
        && let Some(r) = scan_more_button_with(&lines, |s| {
            contains_keyword_bounded(s, project_lower) && contains_keyword_bounded(s, task_lower)
        })
    {
        return Some(r);
    }

    None
}

fn scan_more_button_with<F>(lines: &[&str], pred: F) -> Option<(Option<String>, String)>
where
    F: Fn(&str) -> bool,
{
    let is_more_btn = |s: &str| -> bool {
        line_has_role(s, &["button", "menuitem"])
            && (s.contains("more") || s.contains("options") || s.contains("更多"))
    };

    for (idx, line) in lines.iter().enumerate() {
        let lower = line.to_ascii_lowercase();
        if pred(&lower)
            && is_more_btn(&lower)
            && let Some(r) = extract_ref_from_line(line)
        {
            let prev_link_ref = (1..=2).find_map(|back| {
                idx.checked_sub(back)
                    .and_then(|p| lines.get(p))
                    .filter(|l| line_has_role(&l.to_ascii_lowercase(), &["link"]))
                    .and_then(|l| extract_ref_from_line(l))
            });
            return Some((prev_link_ref, r));
        }
        if pred(&lower) {
            let row_ref = extract_ref_from_line(line);
            for offset in 1..=3 {
                if let Some(next_line) = lines.get(idx + offset) {
                    let next_lower = next_line.to_ascii_lowercase();
                    if next_lower.contains("link ") {
                        break;
                    }
                    if is_more_btn(&next_lower)
                        && let Some(r) = extract_ref_from_line(next_line)
                    {
                        return Some((row_ref, r));
                    }
                }
            }
        }
    }
    None
}
