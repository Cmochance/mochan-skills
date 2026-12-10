//! High-level Gemini Web page workflow (model/mode selection, upload, `@skill` chip, polling, sidebar archive).

use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::config::{ArchiveFallback, WebConfig};
use crate::orca_exec::{check_effects_for_auth_block, run_orca_json, unwrap_eval_payload};
use crate::orca_snapshot::{
    extract_url_slug, find_more_button_for_thread, find_ref_with_roles, find_thinking_option_ref,
    is_gemini_or_google_auth_origin, is_gemini_origin, line_indicates_already_active,
    model_picker_keywords_excluding, normalize_thinking_level, picker_shows_model_and_thinking,
};

pub use crate::orca_exec::{BrowserLockGuard, WebDriverError};
pub use crate::orca_snapshot::{
    REVIEW_JSON_END, REVIEW_JSON_START, extract_review_json, is_auth_or_captcha_blocked,
};

pub const GEMINI_APP_URL: &str = "https://gemini.google.com/app";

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
            if is_gemini_or_google_auth_origin(url)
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

fn click_ref(cfg: &WebConfig, page_id: &str, elem_ref: &str) -> Result<(), WebDriverError> {
    run_orca_json(
        &cfg.orca_bin,
        &["click", "--page", page_id, "--element", elem_ref, "--json"],
        None,
    )
    .map(|_| ())
}

pub fn select_gemini_model(
    cfg: &WebConfig,
    page_id: &str,
    snap_text: &str,
) -> Result<(), WebDriverError> {
    let want = cfg.gemini_model.to_ascii_lowercase();
    let item_roles = &["menuitemradio", "menuitem", "option", "radio"];

    if let Some((opt_ref, opt_line)) = find_ref_with_roles(snap_text, item_roles, &[&want]) {
        if !line_indicates_already_active(&opt_line) {
            click_ref(cfg, page_id, &opt_ref)?;
        }
        return Ok(());
    }

    let direct_want_btn = find_ref_with_roles(snap_text, &["button", "combobox"], &[&want]);
    let other_kws = model_picker_keywords_excluding(&want);
    let other_picker = find_ref_with_roles(snap_text, &["button", "combobox"], &other_kws);

    if let Some((ref want_ref, _)) = direct_want_btn {
        let same_or_no_other = match &other_picker {
            None => true,
            Some((other_ref, _)) => other_ref == want_ref,
        };
        if same_or_no_other {
            return Ok(());
        }
    }

    if let Some((picker_ref, _)) = other_picker {
        click_ref(cfg, page_id, &picker_ref)?;
        let (_, menu_snap) = snapshot_interactive(cfg, page_id)?;
        let menu_roles = &["menuitemradio", "menuitem", "option", "radio", "button"];
        if let Some((opt_ref, opt_line)) = find_ref_with_roles(&menu_snap, menu_roles, &[&want]) {
            if !line_indicates_already_active(&opt_line) {
                click_ref(cfg, page_id, &opt_ref)?;
            }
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

pub fn select_gemini_thinking(
    cfg: &WebConfig,
    page_id: &str,
    snap_text: &str,
) -> Result<(), WebDriverError> {
    let Some(raw_level) = cfg.gemini_thinking.as_deref() else {
        return Ok(());
    };
    let Some(canonical) = normalize_thinking_level(raw_level) else {
        return Err(WebDriverError::new(
            "WEB_THINKING_INVALID",
            format!("invalid gemini_thinking '{raw_level}' (expected 'high', 'medium', or 'low')"),
        ));
    };

    let want_model = cfg.gemini_model.to_ascii_lowercase();
    let picker_kws = model_picker_keywords_excluding("");
    let picker_btn = find_ref_with_roles(snap_text, &["button", "combobox"], &picker_kws);
    if let Some((_, ref picker_line)) = picker_btn
        && picker_shows_model_and_thinking(picker_line, &want_model, canonical)
    {
        return Ok(());
    }

    let mut current_snap = snap_text.to_string();
    let mut opened_menu = false;
    let submenu_kws = &["思考等级", "thinking level"];

    if find_thinking_option_ref(&current_snap, canonical).is_none()
        && find_ref_with_roles(&current_snap, &["menuitem", "button"], submenu_kws).is_none()
        && let Some((picker_ref, _)) = picker_btn
    {
        click_ref(cfg, page_id, &picker_ref)?;
        opened_menu = true;
        current_snap = snapshot_interactive(cfg, page_id)?.1;
    }

    if find_thinking_option_ref(&current_snap, canonical).is_none()
        && let Some((sub_ref, _)) =
            find_ref_with_roles(&current_snap, &["menuitem", "button"], submenu_kws)
    {
        click_ref(cfg, page_id, &sub_ref)?;
        opened_menu = true;
        current_snap = snapshot_interactive(cfg, page_id)?.1;
    }

    if let Some((opt_ref, opt_line)) = find_thinking_option_ref(&current_snap, canonical) {
        if line_indicates_already_active(&opt_line) {
            if opened_menu {
                let _ = run_orca_json(
                    &cfg.orca_bin,
                    &["keypress", "--page", page_id, "--key", "Escape", "--json"],
                    None,
                );
            }
        } else {
            click_ref(cfg, page_id, &opt_ref)?;
        }
        return Ok(());
    }

    Err(WebDriverError::new(
        "WEB_THINKING_UNAVAILABLE",
        format!("could not select thinking level '{raw_level}' in Gemini Web UI"),
    ))
}

pub fn select_gemini_mode(
    cfg: &WebConfig,
    page_id: &str,
    snap_text: &str,
) -> Result<(), WebDriverError> {
    let want = cfg.gemini_mode.to_ascii_lowercase();
    let candidates: Vec<&str> = match want.as_str() {
        "task" | "tasks" | "任务" => vec!["task", "tasks", "任务"],
        "chat" | "对话" => vec!["chat", "对话"],
        _ => vec![want.as_str()],
    };

    let mode_roles = &["tab", "radio", "button", "menuitem", "option"];
    if let Some((mode_ref, matched_line)) = find_ref_with_roles(snap_text, mode_roles, &candidates)
    {
        if !line_indicates_already_active(&matched_line) {
            click_ref(cfg, page_id, &mode_ref)?;
        }
        return Ok(());
    }

    let dropdown_triggers = &["chat", "对话", "task", "tasks", "任务"];
    if let Some((trigger_ref, _)) =
        find_ref_with_roles(snap_text, &["button", "combobox"], dropdown_triggers)
    {
        click_ref(cfg, page_id, &trigger_ref)?;
        let (_, menu_snap) = snapshot_interactive(cfg, page_id)?;
        if let Some((opt_ref, matched_line)) =
            find_ref_with_roles(&menu_snap, mode_roles, &candidates)
        {
            if !line_indicates_already_active(&matched_line) {
                click_ref(cfg, page_id, &opt_ref)?;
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
    let direct_kws = &[
        "upload files",
        "upload file",
        "add files",
        "add file",
        "上传文件",
        "添加文件",
    ];

    if let Some((up_ref, matched_line)) =
        find_ref_with_roles(snap_text, &["menuitem", "button"], direct_kws)
        && !matched_line.contains("上传和工具")
        && !matched_line
            .to_ascii_lowercase()
            .contains("upload and tools")
        && upload_to_ref(cfg, page_id, &up_ref, &file_arg).is_ok()
    {
        return Ok(());
    }

    let plus_kws = &[
        "上传和工具",
        "upload and tools",
        "open upload",
        "add content",
        "attach",
        "upload",
        "plus",
        "add",
        "添加",
        "上传",
    ];
    if let Some((plus_ref, plus_line)) = find_ref_with_roles(snap_text, &["button"], plus_kws) {
        if !plus_line.to_ascii_lowercase().contains("expanded=true") {
            let _ = click_ref(cfg, page_id, &plus_ref);
        }
        let menu_kws = &[
            "上传文件",
            "upload files",
            "upload file",
            "from device",
            "本地文件",
            "upload",
        ];
        if let Ok((_, menu_snap)) = snapshot_interactive(cfg, page_id)
            && let Some((up_ref2, _)) =
                find_ref_with_roles(&menu_snap, &["menuitem", "button"], menu_kws)
            && upload_to_ref(cfg, page_id, &up_ref2, &file_arg).is_ok()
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

fn upload_to_ref(
    cfg: &WebConfig,
    page_id: &str,
    elem_ref: &str,
    file_arg: &str,
) -> Result<(), WebDriverError> {
    run_orca_json(
        &cfg.orca_bin,
        &[
            "upload",
            "--page",
            page_id,
            "--element",
            elem_ref,
            "--files",
            file_arg,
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
  const mr = Array.from(document.querySelectorAll('model-response'));
  const nodes = mr.length > 0
    ? mr
    : Array.from(document.querySelectorAll('message-content, [data-message-author-role="model"]'));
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
    let mut parsed_str_payload = Value::Null;
    let payload = unwrap_eval_payload(&res, &mut parsed_str_payload);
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

    let mut chip_inserted = false;
    let skill_name = cfg.skill_handle.trim().trim_start_matches('@');
    if cfg.skill_handle.trim().starts_with('@')
        && !skill_name.is_empty()
        && run_orca_json(
            &cfg.orca_bin,
            &[
                "fill",
                "--page",
                page_id,
                "--element",
                &target_elem,
                "--value",
                "@",
                "--json",
            ],
            None,
        )
        .is_ok()
        && let Ok((_, at_snap)) = snapshot_interactive(cfg, page_id)
        && let Some((skill_ref, _)) =
            find_ref_with_roles(&at_snap, &["menuitem", "option"], &[skill_name])
        && run_orca_json(
            &cfg.orca_bin,
            &[
                "click",
                "--page",
                page_id,
                "--element",
                &skill_ref,
                "--json",
            ],
            None,
        )
        .is_ok()
    {
        let cleaned_prompt = prompt.replacen(cfg.skill_handle.trim(), "", 1);
        let text_to_append = format!(" {}", cleaned_prompt.trim_start());
        let text_json =
            serde_json::to_string(&text_to_append).unwrap_or_else(|_| "\"\"".to_string());
        let append_js = format!(
            r#"(() => {{
  const ed = document.querySelector('[contenteditable="true"]');
  if (!ed) return {{ ok: false }};
  ed.focus();
  const sel = window.getSelection();
  const range = document.createRange();
  range.selectNodeContents(ed);
  range.collapse(false);
  sel.removeAllRanges();
  sel.addRange(range);
  document.execCommand("insertText", false, {text_json});
  return {{ ok: true, hasChip: !!ed.querySelector('[data-at-mention-chip="true"]') }};
}})()"#
        );
        if let Ok(eval_res) = run_orca_json(
            &cfg.orca_bin,
            &[
                "eval",
                "--page",
                page_id,
                "--expression",
                &append_js,
                "--json",
            ],
            None,
        ) {
            let mut slot = Value::Null;
            let payload = unwrap_eval_payload(&eval_res, &mut slot);
            if payload.get("ok").and_then(Value::as_bool) == Some(true) {
                chip_inserted = true;
            }
        }
    }

    if !chip_inserted {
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
    }

    let send_keywords = &[
        "send message",
        "start task",
        "send",
        "submit",
        "发送",
        "提交",
    ];
    let send_wait_deadline = Instant::now() + Duration::from_secs(15);
    let wait_step = Duration::from_millis(cfg.poll_interval_ms.clamp(50, 500));
    let mut ready_send_ref: Option<String> = None;

    loop {
        let (_, post_fill_snap) = snapshot_interactive(cfg, page_id)?;
        if let Some((send_ref, send_line)) =
            find_ref_with_roles(&post_fill_snap, &["button"], send_keywords)
        {
            let is_disabled = send_line.to_ascii_lowercase().contains("disabled");
            ready_send_ref = Some(send_ref);
            if !is_disabled || Instant::now() >= send_wait_deadline {
                break;
            }
            thread::sleep(wait_step);
        } else {
            break;
        }
    }

    if let Some(send_ref) = ready_send_ref {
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
  const stopBtns = Array.from(document.querySelectorAll('button[aria-label*="Stop" i], button[aria-label*="Cancel" i], button[aria-label*="停止"]'));
  if (stopBtns.some((b) => !b.disabled && b.getClientRects().length > 0)) {{
    return {{ ready: false, authBlocked: false, url: href, text: "" }};
  }}
  const mr = Array.from(document.querySelectorAll('model-response'));
  const nodes = mr.length > 0
    ? mr
    : Array.from(document.querySelectorAll('message-content, [data-message-author-role="model"]'));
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
        let mut slot = Value::Null;
        let payload = unwrap_eval_payload(&eval_res, &mut slot);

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
            // Never stall polling once generation stopped (`activeStops == []`) and both markers arrived.
            let json_val = extract_review_json(text).unwrap_or_else(|| {
                json!({
                    "decision": "UNKNOWN",
                    "parse_fallback": true
                })
            });
            return Ok((url, text.to_string(), json_val));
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
    project_fallback: &str,
    task_fallback: &str,
) -> Result<String, String> {
    let _lock = BrowserLockGuard::acquire(&cfg.state_dir, Duration::from_secs(30))
        .map_err(|e| e.message)?;
    let page_id = ensure_gemini_tab(cfg).map_err(|e| e.message)?;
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
        let (_, confirm_snap) = snapshot_interactive(cfg, &page_id).map_err(|e| e.message)?;
        if let Some((confirm_ref, _)) = find_ref_with_roles(
            &confirm_snap,
            &["button"],
            &["confirm", "确认", "delete", "删除"],
        ) {
            run_orca_json(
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
            )
            .map_err(|e| e.message)?;
        }
        return Ok("deleted".to_string());
    }

    Ok("skipped_no_archive_menu".to_string())
}
