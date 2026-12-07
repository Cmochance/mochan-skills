//! Low-level Orca embedded browser CLI JSON driver, role-aware snapshot matcher, and auth/CAPTCHA guard.

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::config::{ArchiveFallback, WebConfig};

pub const GEMINI_APP_URL: &str = "https://gemini.google.com/app";
pub const REVIEW_JSON_START: &str = "<<<REVIEW_JSON_START>>>";
pub const REVIEW_JSON_END: &str = "<<<REVIEW_JSON_END>>>";
const PER_ORCA_CMD_TIMEOUT_SECS: u64 = 30;
const MAX_ORCA_PIPE_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct WebDriverError {
    pub code: &'static str,
    pub message: String,
}

impl WebDriverError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ResponseBaseline {
    pub count: usize,
    pub last_text: String,
}

pub fn ensure_gemini_tab(cfg: &WebConfig) -> Result<String, WebDriverError> {
    let list_val = run_orca_json(
        &cfg.orca_bin,
        &["tab", "list", "--worktree", "all", "--json"],
        None,
    )?;
    if let Some(tabs) = list_val.pointer("/result/tabs").and_then(Value::as_array) {
        for t in tabs {
            let url = t.get("url").and_then(Value::as_str).unwrap_or("");
            if (url.contains("gemini.google.com") || url.contains("accounts.google.com"))
                && let Some(id) = t.get("browserPageId").and_then(Value::as_str)
                && !id.is_empty()
            {
                return Ok(id.to_string());
            }
        }
    }

    let created = run_orca_json(
        &cfg.orca_bin,
        &["tab", "create", "--url", GEMINI_APP_URL, "--json"],
        None,
    )?;
    if let Some(id) = created
        .pointer("/result/browserPageId")
        .or_else(|| created.pointer("/result/tab/browserPageId"))
        .and_then(Value::as_str)
        && !id.is_empty()
    {
        return Ok(id.to_string());
    }
    Err(WebDriverError::new(
        "BROWSER_TAB_CREATE_FAILED",
        "orca tab create did not return a browserPageId",
    ))
}

pub fn goto_url(cfg: &WebConfig, page_id: &str, url: &str) -> Result<(), WebDriverError> {
    let res = run_orca_json(
        &cfg.orca_bin,
        &["goto", "--page", page_id, "--url", url, "--json"],
        None,
    )?;
    check_effects_for_auth_block(&res)
}

pub fn snapshot_interactive(
    cfg: &WebConfig,
    page_id: &str,
) -> Result<(String, String), WebDriverError> {
    snapshot_interactive_opts(cfg, page_id, false)
}

pub fn snapshot_interactive_with_urls(
    cfg: &WebConfig,
    page_id: &str,
) -> Result<(String, String), WebDriverError> {
    snapshot_interactive_opts(cfg, page_id, true)
}

fn snapshot_interactive_opts(
    cfg: &WebConfig,
    page_id: &str,
    include_urls: bool,
) -> Result<(String, String), WebDriverError> {
    let mut args = vec!["snapshot", "--page", page_id, "--interactive"];
    if include_urls {
        args.push("--urls");
    }
    args.push("--json");
    let val = run_orca_json(&cfg.orca_bin, &args, None)?;
    check_effects_for_auth_block(&val)?;
    let res = val.get("result").unwrap_or(&val);
    let url = res
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let snap = res
        .get("snapshot")
        .or_else(|| res.get("tree"))
        .or_else(|| res.get("treeText"))
        .or_else(|| res.get("page"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Ok((url, snap))
}

pub fn select_gemini_model(
    cfg: &WebConfig,
    page_id: &str,
    snap_text: &str,
) -> Result<(), WebDriverError> {
    let want = cfg.gemini_model.to_ascii_lowercase();

    // If an already-open menuitem/option matches `want`, click it to commit selection.
    if let Some((opt_ref, _)) =
        find_ref_with_roles(snap_text, &["menuitem", "option", "radio"], &[&want])
    {
        let _ = run_orca_json(
            &cfg.orca_bin,
            &["click", "--page", page_id, "--element", &opt_ref, "--json"],
            None,
        )?;
        return Ok(());
    }

    // If a top-level model button already shows `Neon` (and no other sibling model button like Carbon is ahead of it),
    // treat it as already active without popping open a mat-menu backdrop!
    let other_picker = find_ref_with_roles(
        snap_text,
        &["button", "combobox"],
        &[
            "gemini 4 carbon",
            "gemini 4 hydrogen",
            "gemini 4 argon",
            "carbon",
            "hydrogen",
            "argon",
            "choose model",
            "model picker",
            "thinking",
            "fast",
            "2.5",
            "2.0",
            "flash",
            "pro",
            "切换模型",
        ],
    );
    let direct_want_btn = find_ref_with_roles(snap_text, &["button", "combobox"], &[&want]);

    if direct_want_btn.is_some() && other_picker.is_none() {
        return Ok(());
    }

    if let Some((picker_ref, _)) = other_picker {
        let _ = run_orca_json(
            &cfg.orca_bin,
            &[
                "click",
                "--page",
                page_id,
                "--element",
                &picker_ref,
                "--json",
            ],
            None,
        )?;
        let (_, menu_snap) = snapshot_interactive(cfg, page_id)?;
        if let Some((opt_ref, _)) = find_ref_with_roles(
            &menu_snap,
            &["menuitem", "option", "radio", "button"],
            &[&want],
        ) {
            let _ = run_orca_json(
                &cfg.orca_bin,
                &["click", "--page", page_id, "--element", &opt_ref, "--json"],
                None,
            )?;
            return Ok(());
        }
    }

    Err(WebDriverError::new(
        "WEB_MODEL_UNAVAILABLE",
        format!(
            "could not select model '{}' in Gemini Web UI",
            cfg.gemini_model
        ),
    ))
}

pub fn select_gemini_mode(
    cfg: &WebConfig,
    page_id: &str,
    snap_text: &str,
) -> Result<(), WebDriverError> {
    let want = cfg.gemini_mode.to_ascii_lowercase();
    let candidates: Vec<&str> = if want == "task" {
        vec!["task", "tasks", "任务"]
    } else {
        vec![want.as_str()]
    };

    let mode_roles = &["tab", "radio", "button", "menuitem", "option"];
    if let Some((mode_ref, matched_line)) = find_ref_with_roles(snap_text, mode_roles, &candidates)
    {
        if !line_indicates_already_active(&matched_line) {
            let _ = run_orca_json(
                &cfg.orca_bin,
                &["click", "--page", page_id, "--element", &mode_ref, "--json"],
                None,
            )?;
        }
        return Ok(());
    }

    // Fallback: if Task is nested inside a closed "Chat / 对话" mode dropdown, open it first.
    if let Some((chat_ref, _)) =
        find_ref_with_roles(snap_text, &["button", "combobox"], &["chat", "对话"])
    {
        let _ = run_orca_json(
            &cfg.orca_bin,
            &["click", "--page", page_id, "--element", &chat_ref, "--json"],
            None,
        )?;
        let (_, menu_snap) = snapshot_interactive(cfg, page_id)?;
        if let Some((opt_ref, matched_line)) =
            find_ref_with_roles(&menu_snap, mode_roles, &candidates)
        {
            if !line_indicates_already_active(&matched_line) {
                let _ = run_orca_json(
                    &cfg.orca_bin,
                    &["click", "--page", page_id, "--element", &opt_ref, "--json"],
                    None,
                )?;
            }
            return Ok(());
        }
    }

    Err(WebDriverError::new(
        "WEB_MODE_UNAVAILABLE",
        format!(
            "could not select mode '{}' in Gemini Web UI",
            cfg.gemini_mode
        ),
    ))
}

pub fn upload_bundle_to_page(
    cfg: &WebConfig,
    page_id: &str,
    snap_text: &str,
    bundle_path: &Path,
) -> Result<(), WebDriverError> {
    let file_arg = bundle_path.to_string_lossy().into_owned();
    if let Some((up_ref, _)) = find_ref_with_roles(
        snap_text,
        &["button", "menuitem"],
        &[
            "upload files",
            "upload file",
            "add files",
            "add file",
            "attach",
            "upload",
            "上传文件",
            "添加文件",
            "上传",
        ],
    ) && run_orca_json(
        &cfg.orca_bin,
        &[
            "upload",
            "--page",
            page_id,
            "--element",
            &up_ref,
            "--files",
            &file_arg,
            "--json",
        ],
        None,
    )
    .is_ok()
    {
        return Ok(());
    }

    if let Some((plus_ref, _)) = find_ref_with_roles(
        snap_text,
        &["button"],
        &["open upload", "add content", "plus", "add", "添加"],
    ) {
        let _ = run_orca_json(
            &cfg.orca_bin,
            &["click", "--page", page_id, "--element", &plus_ref, "--json"],
            None,
        );
        if let Ok((_, menu_snap)) = snapshot_interactive(cfg, page_id)
            && let Some((up_ref2, _)) = find_ref_with_roles(
                &menu_snap,
                &["menuitem", "button"],
                &["upload files", "upload", "from device", "上传", "本地文件"],
            )
            && run_orca_json(
                &cfg.orca_bin,
                &[
                    "upload",
                    "--page",
                    page_id,
                    "--element",
                    &up_ref2,
                    "--files",
                    &file_arg,
                    "--json",
                ],
                None,
            )
            .is_ok()
        {
            return Ok(());
        }
    }

    run_orca_json(
        &cfg.orca_bin,
        &[
            "upload",
            "--page",
            page_id,
            "--selector",
            "input[type=\"file\"]",
            "--files",
            &file_arg,
            "--json",
        ],
        None,
    )
    .map(|_| ())
}

pub fn capture_response_baseline(
    cfg: &WebConfig,
    page_id: &str,
) -> Result<ResponseBaseline, WebDriverError> {
    const BASELINE_JS: &str = r#"(() => {
  const nodes = Array.from(document.querySelectorAll('model-response, message-content, [data-message-author-role="model"]'));
  const last = nodes.length > 0 ? ((nodes[nodes.length - 1].innerText || "").trim()) : "";
  return { baselineCount: nodes.length, lastText: last };
})()"#;
    let res = run_orca_json(
        &cfg.orca_bin,
        &[
            "eval",
            "--page",
            page_id,
            "--expression",
            BASELINE_JS,
            "--json",
        ],
        None,
    )?;
    let payload = res
        .pointer("/result/value")
        .or_else(|| res.pointer("/result/result"))
        .or_else(|| res.get("result"))
        .unwrap_or(&res);

    // Note: if mock `orca` returns `{ready: true, ...}` without `baselineCount`, default to `0 / ""`.
    let count = payload
        .get("baselineCount")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let last_text = payload
        .get("lastText")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Ok(ResponseBaseline { count, last_text })
}

pub fn fill_and_submit_prompt(
    cfg: &WebConfig,
    page_id: &str,
    snap_text: &str,
    prompt: &str,
) -> Result<(), WebDriverError> {
    let target_elem = find_ref_with_roles(
        snap_text,
        &["textbox", "searchbox"],
        &[
            "ask gemini",
            "describe a task",
            "enter a prompt",
            "问问 gemini",
            "描述任务",
            "输入提示",
            "textbox",
        ],
    )
    .map(|(r, _)| r)
    .unwrap_or_else(|| "div[contenteditable=\"true\"]".to_string());

    run_orca_json(
        &cfg.orca_bin,
        &[
            "fill",
            "--page",
            page_id,
            "--element",
            &target_elem,
            "--value-stdin",
            "--json",
        ],
        Some(prompt.as_bytes()),
    )?;

    let (_, post_fill_snap) = snapshot_interactive(cfg, page_id)?;
    if let Some((send_ref, _)) = find_ref_with_roles(
        &post_fill_snap,
        &["button"],
        &[
            "send message",
            "start task",
            "send",
            "submit",
            "发送",
            "提交",
        ],
    ) {
        run_orca_json(
            &cfg.orca_bin,
            &["click", "--page", page_id, "--element", &send_ref, "--json"],
            None,
        )?;
    } else {
        run_orca_json(
            &cfg.orca_bin,
            &["keypress", "--page", page_id, "--key", "Enter", "--json"],
            None,
        )?;
    }
    Ok(())
}

pub fn poll_gemini_response(
    cfg: &WebConfig,
    page_id: &str,
    baseline: &ResponseBaseline,
) -> Result<(String, String, Value), WebDriverError> {
    let base_text_json =
        serde_json::to_string(&baseline.last_text).unwrap_or_else(|_| "\"\"".to_string());
    let dom_extract_js = format!(
        r#"(() => {{
  const baseCount = {base_count};
  const baseLast = {base_last};
  const href = location.href || "";
  const host = location.hostname || "";
  const bodyText = (document.body && document.body.innerText) || "";
  if (host.includes("accounts.google.com") || /unusual traffic|verify it's you|recaptcha/i.test(bodyText)) {{
    return {{ ready: false, authBlocked: true, url: href, text: "" }};
  }}
  const stopBtn = document.querySelector('button[aria-label*="Stop" i], button[aria-label*="Cancel" i], button[aria-label*="停止"]');
  if (stopBtn && !stopBtn.disabled) {{
    return {{ ready: false, authBlocked: false, url: href, text: "" }};
  }}
  const nodes = Array.from(document.querySelectorAll('model-response, message-content, [data-message-author-role="model"]'));
  if (nodes.length === 0) {{
    return {{ ready: false, authBlocked: false, url: href, text: "" }};
  }}
  const latest = (nodes[nodes.length - 1].innerText || "").trim();
  const isNewTurn = (nodes.length > baseCount) || (latest !== baseLast);
  if (isNewTurn && latest.includes("<<<REVIEW_JSON_START>>>") && latest.includes("<<<REVIEW_JSON_END>>>") && !latest.startsWith("[Review:")) {{
    return {{ ready: true, authBlocked: false, url: href, text: latest }};
  }}
  return {{ ready: false, authBlocked: false, url: href, text: "" }};
}})()"#,
        base_count = baseline.count,
        base_last = base_text_json
    );

    let deadline = Instant::now() + Duration::from_secs(cfg.task_timeout_secs);
    let interval = Duration::from_millis(cfg.poll_interval_ms);

    while Instant::now() < deadline {
        let eval_res = run_orca_json(
            &cfg.orca_bin,
            &[
                "eval",
                "--page",
                page_id,
                "--expression",
                &dom_extract_js,
                "--json",
            ],
            None,
        )?;
        let payload = eval_res
            .pointer("/result/value")
            .or_else(|| eval_res.pointer("/result/result"))
            .or_else(|| eval_res.get("result"))
            .unwrap_or(&eval_res);

        if payload
            .get("authBlocked")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return Err(WebDriverError::new(
                "WEB_AUTH_OR_CAPTCHA",
                "Gemini Web redirected to login or challenge during task execution",
            ));
        }

        if payload
            .get("ready")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            let url = payload
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or(GEMINI_APP_URL)
                .to_string();
            if let Some(json_val) = extract_review_json(text) {
                return Ok((url, text.to_string(), json_val));
            }
        }
        thread::sleep(interval);
    }

    Err(WebDriverError::new(
        "WEB_REVIEW_TIMEOUT",
        format!(
            "timed out after {}s waiting for Gemini Task review output",
            cfg.task_timeout_secs
        ),
    ))
}

pub fn archive_sidebar_thread(
    cfg: &WebConfig,
    thread_tag: &str,
    session_url: &str,
    task_fallback: &str,
) -> Result<String, String> {
    let page_id = ensure_gemini_tab(cfg).map_err(|e| e.message)?;
    let (snap_url, snap_text) =
        snapshot_interactive_with_urls(cfg, &page_id).map_err(|e| e.message)?;

    if is_auth_or_captcha_blocked(&snap_url, &snap_text) {
        return Err(
            "Orca browser is not signed in to Gemini; cannot verify or archive sidebar thread"
                .to_string(),
        );
    }

    let tag_lower = thread_tag.to_ascii_lowercase();
    let task_lower = task_fallback.to_ascii_lowercase();
    let url_slug = session_url
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty() && *s != "app")
        .unwrap_or("")
        .to_ascii_lowercase();

    let Some(btn_ref) = find_more_button_for_thread(&snap_text, &tag_lower, &url_slug, &task_lower)
    else {
        return Ok("already_absent_from_sidebar".to_string());
    };

    run_orca_json(
        &cfg.orca_bin,
        &["click", "--page", &page_id, "--element", &btn_ref, "--json"],
        None,
    )
    .map_err(|e| e.message)?;

    let (_, menu_snap) = snapshot_interactive(cfg, &page_id).map_err(|e| e.message)?;
    let menu_roles = &["menuitem", "option", "button"];
    if let Some((arch_ref, _)) = find_ref_with_roles(&menu_snap, menu_roles, &["archive", "归档"])
    {
        run_orca_json(
            &cfg.orca_bin,
            &[
                "click",
                "--page",
                &page_id,
                "--element",
                &arch_ref,
                "--json",
            ],
            None,
        )
        .map_err(|e| e.message)?;
        return Ok("archived".to_string());
    }

    if cfg.archive_fallback == ArchiveFallback::Delete
        && let Some((del_ref, _)) = find_ref_with_roles(&menu_snap, menu_roles, &["delete", "删除"])
    {
        run_orca_json(
            &cfg.orca_bin,
            &["click", "--page", &page_id, "--element", &del_ref, "--json"],
            None,
        )
        .map_err(|e| e.message)?;
        if let Ok((_, confirm_snap)) = snapshot_interactive(cfg, &page_id)
            && let Some((confirm_ref, _)) = find_ref_with_roles(
                &confirm_snap,
                &["button", "menuitem"],
                &["delete", "confirm", "删除", "确认"],
            )
        {
            let _ = run_orca_json(
                &cfg.orca_bin,
                &[
                    "click",
                    "--page",
                    &page_id,
                    "--element",
                    &confirm_ref,
                    "--json",
                ],
                None,
            );
        }
        return Ok("deleted".to_string());
    }

    Ok("skipped_no_archive_menu".to_string())
}

pub fn extract_review_json(text: &str) -> Option<Value> {
    let start_idx = text.rfind(REVIEW_JSON_START)? + REVIEW_JSON_START.len();
    let rest = &text[start_idx..];
    let end_idx = rest.find(REVIEW_JSON_END)?;
    let raw_block = rest[..end_idx].trim();
    let cleaned = raw_block
        .strip_prefix("```json")
        .or_else(|| raw_block.strip_prefix("```"))
        .unwrap_or(raw_block)
        .trim();
    let cleaned = cleaned.strip_suffix("```").unwrap_or(cleaned).trim();
    serde_json::from_str::<Value>(cleaned).ok()
}

pub fn is_auth_or_captcha_blocked(url: &str, snap_text: &str) -> bool {
    let url_l = url.to_ascii_lowercase();
    if url_l.contains("accounts.google.com")
        || url_l.contains("/servicelogin")
        || url_l.contains("/signin")
        || url_l.contains("/challenge/")
    {
        return true;
    }
    let snap_l = snap_text.to_ascii_lowercase();
    if snap_l.contains("recaptcha")
        || snap_l.contains("unusual traffic")
        || snap_l.contains("verify it's you")
        || snap_l.contains("sign in to continue")
    {
        return true;
    }
    snap_text.lines().any(|line| {
        let l = line.to_ascii_lowercase();
        (l.contains("button") || l.contains("link"))
            && (l.contains("\"sign in\"") || l.contains("\"登录\""))
    })
}

fn find_more_button_for_thread(
    snap_text: &str,
    tag_lower: &str,
    url_slug: &str,
    task_lower: &str,
) -> Option<String> {
    let matches_thread = |s: &str| -> bool {
        (!tag_lower.is_empty() && s.contains(tag_lower))
            || (!url_slug.is_empty() && s.contains(url_slug))
            || (!task_lower.is_empty() && contains_keyword_bounded(s, task_lower))
    };
    let is_more_btn = |s: &str| -> bool {
        line_has_role(s, &["button", "menuitem"])
            && (s.contains("more") || s.contains("options") || s.contains("更多"))
    };

    let lines: Vec<&str> = snap_text.lines().collect();
    for (idx, line) in lines.iter().enumerate() {
        let lower = line.to_ascii_lowercase();
        if matches_thread(&lower)
            && is_more_btn(&lower)
            && let Some(r) = extract_ref_from_line(line)
        {
            return Some(r);
        }
        if matches_thread(&lower)
            && let Some(next_line) = lines.get(idx + 1)
        {
            let next_lower = next_line.to_ascii_lowercase();
            if is_more_btn(&next_lower)
                && let Some(r) = extract_ref_from_line(next_line)
            {
                return Some(r);
            }
        }
    }
    None
}

/// Specificity-first, ARIA-role-filtered snapshot lookup.
fn find_ref_with_roles(
    snap_text: &str,
    allowed_roles: &[&str],
    keywords: &[&str],
) -> Option<(String, String)> {
    let lines: Vec<&str> = snap_text.lines().collect();
    for kw in keywords {
        let kw_l = kw.to_ascii_lowercase();
        for line in &lines {
            let lower = line.to_ascii_lowercase();
            if line_has_role(&lower, allowed_roles)
                && contains_keyword_bounded(&lower, &kw_l)
                && let Some(r) = extract_ref_from_line(line)
            {
                return Some((r, (*line).to_string()));
            }
        }
    }
    None
}

fn line_has_role(line_lower: &str, allowed_roles: &[&str]) -> bool {
    if allowed_roles.is_empty() {
        return true;
    }
    for tok in line_lower.split_whitespace() {
        let clean = tok.trim_matches(|c: char| matches!(c, '-' | ':' | '[' | ']' | '(' | ')'));
        if clean.starts_with("@e") || clean.starts_with("ref=") {
            continue;
        }
        if clean.starts_with('"') {
            break;
        }
        if allowed_roles.contains(&clean) {
            return true;
        }
    }
    false
}

fn contains_keyword_bounded(haystack_lower: &str, kw_lower: &str) -> bool {
    if kw_lower.is_empty() {
        return false;
    }
    // Non-ASCII (e.g. Chinese UI labels) or multi-word phrases use direct substring match.
    if !kw_lower.is_ascii() || kw_lower.contains(' ') {
        return haystack_lower.contains(kw_lower);
    }
    let bytes = haystack_lower.as_bytes();
    let kbytes = kw_lower.as_bytes();
    let mut start = 0;
    while let Some(pos) = haystack_lower[start..].find(kw_lower) {
        let abs = start + pos;
        let end = abs + kbytes.len();
        let left_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();
        let right_ok = end >= bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn line_indicates_already_active(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("[pressed]")
        || lower.contains("pressed=true")
        || lower.contains("aria-pressed=\"true\"")
        || lower.contains("[selected]")
        || lower.contains("selected=true")
        || lower.contains("[checked]")
}

fn extract_ref_from_line(line: &str) -> Option<String> {
    for tok in line.split_whitespace() {
        let trimmed = tok.trim_matches(|c: char| matches!(c, '[' | ']' | ',' | ':' | '(' | ')'));
        if let Some(rest) = trimmed.strip_prefix("@e")
            && !rest.is_empty()
            && rest.bytes().all(|b| b.is_ascii_digit())
        {
            return Some(format!("@e{rest}"));
        }
        if let Some(rest) = trimmed.strip_prefix("ref=@e")
            && !rest.is_empty()
            && rest.bytes().all(|b| b.is_ascii_digit())
        {
            return Some(format!("@e{rest}"));
        }
        if let Some(rest) = trimmed.strip_prefix("ref=e")
            && !rest.is_empty()
            && rest.bytes().all(|b| b.is_ascii_digit())
        {
            return Some(format!("@e{rest}"));
        }
    }
    None
}

fn check_effects_for_auth_block(val: &Value) -> Result<(), WebDriverError> {
    if val
        .pointer("/result/effects/passkeyRequest")
        .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
    {
        return Err(WebDriverError::new(
            "WEB_AUTH_OR_CAPTCHA",
            "passkey prompt active in Orca browser; human sign-in required",
        ));
    }
    if let Some(url) = val.pointer("/result/effects/url").and_then(Value::as_str)
        && is_auth_or_captcha_blocked(url, "")
    {
        return Err(WebDriverError::new(
            "WEB_AUTH_OR_CAPTCHA",
            format!("redirected to sign-in/challenge URL: {url}"),
        ));
    }
    Ok(())
}

fn run_orca_json(
    orca_bin: &Path,
    args: &[&str],
    stdin_bytes: Option<&[u8]>,
) -> Result<Value, WebDriverError> {
    let mut cmd = Command::new(orca_bin);
    cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    if stdin_bytes.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }

    let mut child = cmd.spawn().map_err(|e| {
        WebDriverError::new(
            "ORCA_EXEC_FAILED",
            format!("failed to execute '{}': {e}", orca_bin.display()),
        )
    })?;

    // Background stdin writer prevents pipe-buffer deadlock and ignores BrokenPipe if child exits early.
    let stdin_handle = match (stdin_bytes, child.stdin.take()) {
        (Some(bytes), Some(mut sin)) => {
            let owned = bytes.to_vec();
            Some(thread::spawn(move || {
                let _ = sin.write_all(&owned);
            }))
        }
        _ => None,
    };

    let stdout_handle = child.stdout.take().map(|out_pipe| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = out_pipe.take(MAX_ORCA_PIPE_BYTES).read_to_end(&mut buf);
            buf
        })
    });
    let stderr_handle = child.stderr.take().map(|err_pipe| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = err_pipe.take(MAX_ORCA_PIPE_BYTES).read_to_end(&mut buf);
            buf
        })
    });

    let deadline = Instant::now() + Duration::from_secs(PER_ORCA_CMD_TIMEOUT_SECS);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(WebDriverError::new(
                        "ORCA_COMMAND_TIMEOUT",
                        format!(
                            "orca {:?} timed out after {}s",
                            args.first().unwrap_or(&""),
                            PER_ORCA_CMD_TIMEOUT_SECS
                        ),
                    ));
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(WebDriverError::new(
                    "ORCA_WAIT_FAILED",
                    format!("failed waiting on orca: {e}"),
                ));
            }
        }
    };

    if let Some(h) = stdin_handle {
        let _ = h.join();
    }
    let out_bytes = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let err_bytes = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    let stdout_str = String::from_utf8_lossy(&out_bytes);
    let stderr_str = String::from_utf8_lossy(&err_bytes);
    if !status.success() {
        return Err(WebDriverError::new(
            "ORCA_COMMAND_FAILED",
            format!(
                "orca {:?} exited with {}: {}",
                args.first().unwrap_or(&""),
                status,
                stderr_str.trim()
            ),
        ));
    }

    let parsed: Value = serde_json::from_str(stdout_str.trim()).map_err(|e| {
        WebDriverError::new(
            "ORCA_INVALID_JSON",
            format!("failed parsing orca JSON output: {e}"),
        )
    })?;

    if parsed.get("ok").and_then(Value::as_bool) == Some(false) {
        let msg = parsed
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or("orca returned ok=false");
        return Err(WebDriverError::new("ORCA_API_ERROR", msg));
    }

    Ok(parsed)
}
