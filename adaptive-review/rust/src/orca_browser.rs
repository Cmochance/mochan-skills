//! High-level Gemini Web page workflow (SPA soft-new-chat, coalesced snapshots, upload fast-path, `@skill` chip, sidebar archive).

use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::config::{WebConfig, normalize_gemini_mode};
use crate::orca_exec::{
    WebSessionState, check_effects_for_auth_block, run_orca_json, unwrap_eval_payload,
};
use crate::orca_poll::{try_wait_and_click_send_in_page, verify_attachment_mounted_fast};
use crate::orca_snapshot::{
    find_mode_ref, find_new_chat_ref, find_prompt_textbox_ref, find_ref_with_roles,
    find_thinking_option_ref, is_gemini_origin, is_reusable_app_thread_url,
    line_indicates_already_active, model_aliases_for, model_picker_keywords_excluding,
    normalize_model_keyword, normalize_thinking_level, picker_shows_model_and_thinking,
    snapshot_has_active_stop_button, snapshot_is_pure_chat_without_mode_switcher,
};

pub use crate::orca_exec::{
    BrowserLockGuard, WebDriverError, ensure_gemini_tab, find_existing_gemini_tab, goto_url,
};
pub use crate::orca_poll::{
    GEMINI_APP_URL, InFlightProbe, ResponseBaseline, capture_response_baseline,
    poll_gemini_response, probe_inflight_turn_once,
};
pub use crate::orca_snapshot::{
    REVIEW_JSON_END, REVIEW_JSON_START, extract_review_json, is_auth_or_captcha_blocked,
};
pub use crate::web_state::archive_sidebar_thread;

pub fn is_reusable_thread_url(url: &str) -> bool {
    is_reusable_app_thread_url(url)
}

/// Prepare a clean new R1 Gemini conversation, preferring SPA "New chat" / clean `/app` reuse over cold `goto`.
pub fn prepare_r1_new_chat(
    cfg: &WebConfig,
    page_id: &str,
    initial_tab_url: &str,
) -> Result<(String, String, ResponseBaseline), WebDriverError> {
    let auth_err = |u: String| {
        WebDriverError::new(
            "WEB_AUTH_OR_CAPTCHA",
            "Orca browser is not signed in to Gemini or encountered a verification challenge; please sign in manually in Orca browser",
        )
        .with_session(WebSessionState::AuthBlocked, Some(u), Some(page_id.to_string()))
    };

    if !is_gemini_origin(initial_tab_url) {
        if is_auth_or_captcha_blocked(initial_tab_url, "") {
            let (snap_url, snap_text) = snapshot_interactive(cfg, page_id)?;
            if is_auth_or_captcha_blocked(&snap_url, &snap_text) {
                return Err(auth_err(snap_url));
            }
        }
        goto_url(cfg, page_id, GEMINI_APP_URL)?;
        let (snap_url, snap_text) = snapshot_interactive(cfg, page_id)?;
        if is_auth_or_captcha_blocked(&snap_url, &snap_text) {
            return Err(auth_err(snap_url));
        }
        let baseline = capture_response_baseline(cfg, page_id)?;
        return Ok((snap_url, snap_text, baseline));
    }

    let (snap_url, snap_text) = snapshot_interactive(cfg, page_id)?;
    if is_auth_or_captcha_blocked(&snap_url, &snap_text) {
        return Err(auth_err(snap_url));
    }

    // Tab is on an existing thread (`/app/<slug>`) or shows active generation from a previous task:
    // attempt <150ms SPA "New chat" soft reset first, falling back to `goto` if still on old thread.
    if is_reusable_thread_url(&snap_url) || snapshot_has_active_stop_button(&snap_text) {
        if let Some((new_ref, _)) = find_new_chat_ref(&snap_text)
            && click_ref(cfg, page_id, &new_ref).is_ok()
        {
            let (after_url, after_snap) = snapshot_interactive(cfg, page_id)?;
            if is_auth_or_captcha_blocked(&after_url, &after_snap) {
                return Err(auth_err(after_url));
            }
            if !is_reusable_thread_url(&after_url) && !snapshot_has_active_stop_button(&after_snap)
            {
                let baseline = capture_response_baseline(cfg, page_id)?;
                return Ok((after_url, after_snap, baseline));
            }
        }
        goto_url(cfg, page_id, GEMINI_APP_URL)?;
        let (fresh_url, fresh_snap) = snapshot_interactive(cfg, page_id)?;
        if is_auth_or_captcha_blocked(&fresh_url, &fresh_snap) {
            return Err(auth_err(fresh_url));
        }
        let baseline = capture_response_baseline(cfg, page_id)?;
        return Ok((fresh_url, fresh_snap, baseline));
    }

    // Already on `/app`: verify whether `/app` is genuinely empty (`baseline.count == 0`).
    let baseline = capture_response_baseline(cfg, page_id)?;
    if baseline.count == 0 {
        return Ok((snap_url, snap_text, baseline));
    }

    if let Some((new_ref, _)) = find_new_chat_ref(&snap_text)
        && click_ref(cfg, page_id, &new_ref).is_ok()
    {
        let (after_url, after_snap) = snapshot_interactive(cfg, page_id)?;
        if is_auth_or_captcha_blocked(&after_url, &after_snap) {
            return Err(auth_err(after_url));
        }
        if is_gemini_origin(&after_url) && !is_reusable_thread_url(&after_url) {
            let after_base = capture_response_baseline(cfg, page_id)?;
            if after_base.count == 0 {
                return Ok((after_url, after_snap, after_base));
            }
        }
    }

    goto_url(cfg, page_id, GEMINI_APP_URL)?;
    let (fresh_url, fresh_snap) = snapshot_interactive(cfg, page_id)?;
    if is_auth_or_captcha_blocked(&fresh_url, &fresh_snap) {
        return Err(auth_err(fresh_url));
    }
    let fresh_base = capture_response_baseline(cfg, page_id)?;
    Ok((fresh_url, fresh_snap, fresh_base))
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

fn dismiss_open_menus(cfg: &WebConfig, page_id: &str, count: usize) -> Result<(), WebDriverError> {
    for _ in 0..count {
        run_orca_json(
            &cfg.orca_bin,
            &["keypress", "--page", page_id, "--key", "Escape", "--json"],
            None,
        )?;
    }
    Ok(())
}

/// Returns `Ok(true)` when a model option was clicked (requiring snapshot refresh), `Ok(false)` when already active.
pub fn select_gemini_model(
    cfg: &WebConfig,
    page_id: &str,
    snap_text: &str,
) -> Result<bool, WebDriverError> {
    select_gemini_model_for_target(cfg, page_id, snap_text, &cfg.gemini_model)
}

/// Select `target_model` (supporting bilingual aliases like `Carbon`/`碳`, `Neon`/`氖`, `Helium`/`氦`).
pub fn select_gemini_model_for_target(
    cfg: &WebConfig,
    page_id: &str,
    snap_text: &str,
    target_model: &str,
) -> Result<bool, WebDriverError> {
    let want = normalize_model_keyword(target_model);
    let aliases = model_aliases_for(&want);
    let want_kws: Vec<&str> = if aliases.is_empty() {
        vec![want.as_str()]
    } else {
        aliases.to_vec()
    };
    let item_roles = &["menuitemradio", "menuitem", "option", "radio"];

    if let Some((opt_ref, opt_line)) = find_ref_with_roles(snap_text, item_roles, &want_kws) {
        if line_indicates_already_active(&opt_line) {
            dismiss_open_menus(cfg, page_id, 1)?;
            return Ok(true);
        }
        click_ref(cfg, page_id, &opt_ref)?;
        return Ok(true);
    }

    let direct_want_btn = find_ref_with_roles(snap_text, &["button", "combobox"], &want_kws);
    let other_kws = model_picker_keywords_excluding(&want);
    let other_picker = find_ref_with_roles(snap_text, &["button", "combobox"], &other_kws);

    if let Some((ref want_ref, _)) = direct_want_btn
        && other_picker
            .as_ref()
            .is_none_or(|(other_ref, _)| other_ref == want_ref)
    {
        return Ok(false);
    }

    if let Some((picker_ref, _)) = other_picker {
        click_ref(cfg, page_id, &picker_ref)?;
        let (_, menu_snap) = snapshot_interactive(cfg, page_id)?;
        let menu_roles = &["menuitemradio", "menuitem", "option", "radio", "button"];
        if let Some((opt_ref, opt_line)) = find_ref_with_roles(&menu_snap, menu_roles, &want_kws) {
            if line_indicates_already_active(&opt_line) {
                dismiss_open_menus(cfg, page_id, 1)?;
            } else {
                click_ref(cfg, page_id, &opt_ref)?;
            }
            return Ok(true);
        }
        let _ = dismiss_open_menus(cfg, page_id, 1);
    }

    Err(WebDriverError::new(
        "WEB_MODEL_UNAVAILABLE",
        format!("could not select model '{target_model}' in Gemini Web UI"),
    ))
}

/// Select `target_thinking` (`Some("high"|"medium"|"low")` or `None`). Returns `Ok(true)` if DOM changed.
pub fn select_gemini_thinking_for_level(
    cfg: &WebConfig,
    page_id: &str,
    snap_text: &str,
    target_thinking: Option<&str>,
) -> Result<bool, WebDriverError> {
    select_gemini_thinking_for_level_and_model(
        cfg,
        page_id,
        snap_text,
        &cfg.gemini_model,
        target_thinking,
    )
}

/// Select `target_thinking` relative to `target_model` (supporting per-round model overrides).
pub fn select_gemini_thinking_for_level_and_model(
    cfg: &WebConfig,
    page_id: &str,
    snap_text: &str,
    target_model: &str,
    target_thinking: Option<&str>,
) -> Result<bool, WebDriverError> {
    let Some(raw_level) = target_thinking else {
        return Ok(false);
    };
    let Some(canonical) = normalize_thinking_level(raw_level) else {
        return Err(WebDriverError::new(
            "WEB_THINKING_INVALID",
            format!("invalid gemini_thinking '{raw_level}' (expected 'high', 'medium', or 'low')"),
        ));
    };

    let want_model = normalize_model_keyword(target_model);
    let picker_kws = model_picker_keywords_excluding("");
    let picker_btn = find_ref_with_roles(snap_text, &["button", "combobox"], &picker_kws);
    if let Some((_, ref picker_line)) = picker_btn
        && picker_shows_model_and_thinking(picker_line, &want_model, canonical)
    {
        return Ok(false);
    }

    let mut current_snap = snap_text.to_string();
    let submenu_kws = &["思考等级", "thinking level"];
    let initially_open = find_thinking_option_ref(&current_snap, canonical).is_some()
        || find_ref_with_roles(&current_snap, &["menuitem"], submenu_kws).is_some();
    let mut escape_depth = usize::from(initially_open);

    if escape_depth == 0
        && let Some((ref picker_ref, _)) = picker_btn
    {
        click_ref(cfg, page_id, picker_ref)?;
        escape_depth += 1;
        current_snap = snapshot_interactive(cfg, page_id)?.1;
    }

    if find_thinking_option_ref(&current_snap, canonical).is_none()
        && let Some((sub_ref, _)) = find_ref_with_roles(&current_snap, &["menuitem"], submenu_kws)
    {
        click_ref(cfg, page_id, &sub_ref)?;
        escape_depth += 1;
        current_snap = snapshot_interactive(cfg, page_id)?.1;
    }

    if let Some((opt_ref, opt_line)) = find_thinking_option_ref(&current_snap, canonical) {
        if line_indicates_already_active(&opt_line) {
            dismiss_open_menus(cfg, page_id, escape_depth)?;
            return Ok(escape_depth > 0);
        }
        click_ref(cfg, page_id, &opt_ref)?;
        return Ok(true);
    }

    let _ = dismiss_open_menus(cfg, page_id, escape_depth);
    Err(WebDriverError::new(
        "WEB_THINKING_UNAVAILABLE",
        format!("could not select thinking level '{raw_level}' in Gemini Web UI"),
    ))
}

pub fn select_gemini_thinking(
    cfg: &WebConfig,
    page_id: &str,
    snap_text: &str,
) -> Result<bool, WebDriverError> {
    select_gemini_thinking_for_level(cfg, page_id, snap_text, cfg.gemini_thinking.as_deref())
}

/// Select an explicit concrete Gemini mode (`"Chat"` or `"Tasks"`). Returns `Ok(true)` if a click occurred.
pub fn select_gemini_mode_for_target(
    cfg: &WebConfig,
    page_id: &str,
    snap_text: &str,
    target_mode: &str,
) -> Result<bool, WebDriverError> {
    let canonical = match normalize_gemini_mode(target_mode) {
        Some("Chat") => "Chat",
        Some("Tasks") => "Tasks",
        _ => {
            return Err(WebDriverError::new(
                "WEB_MODE_UNAVAILABLE",
                format!("unsupported Gemini mode '{target_mode}' (expected 'Chat' or 'Tasks')"),
            ));
        }
    };
    let is_chat_want = canonical == "Chat";
    let candidates: &[&str] = if is_chat_want {
        &["chat", "对话"]
    } else {
        &["task", "tasks", "任务"]
    };

    let mode_roles = &["tab", "radio", "button", "combobox", "menuitem", "option"];
    if let Some((mode_ref, matched_line)) = find_mode_ref(snap_text, mode_roles, candidates) {
        if line_indicates_already_active(&matched_line) {
            return Ok(false);
        }
        click_ref(cfg, page_id, &mode_ref)?;
        return Ok(true);
    }

    let dropdown_triggers = &["chat", "对话", "task", "tasks", "任务"];
    if let Some((trigger_ref, _)) =
        find_mode_ref(snap_text, &["button", "combobox"], dropdown_triggers)
    {
        click_ref(cfg, page_id, &trigger_ref)?;
        let (_, menu_snap) = snapshot_interactive(cfg, page_id)?;
        if let Some((opt_ref, matched_line)) = find_mode_ref(&menu_snap, mode_roles, candidates) {
            if line_indicates_already_active(&matched_line) {
                dismiss_open_menus(cfg, page_id, 1)?;
            } else {
                click_ref(cfg, page_id, &opt_ref)?;
            }
            return Ok(true);
        }
        let _ = dismiss_open_menus(cfg, page_id, 1);
    }

    if is_chat_want && snapshot_is_pure_chat_without_mode_switcher(snap_text) {
        return Ok(false);
    }

    Err(WebDriverError::new(
        "WEB_MODE_UNAVAILABLE",
        format!("could not select mode '{target_mode}' in Gemini Web UI"),
    ))
}

/// Returns `Ok(true)` if a mode switch click occurred, `Ok(false)` if already active.
pub fn select_gemini_mode(
    cfg: &WebConfig,
    page_id: &str,
    snap_text: &str,
) -> Result<bool, WebDriverError> {
    let target = match normalize_gemini_mode(&cfg.gemini_mode) {
        Some("auto") => "Chat",
        _ => cfg.gemini_mode.as_str(),
    };
    select_gemini_mode_for_target(cfg, page_id, snap_text, target)
}

/// Detect an explicitly active Gemini mode (`"Tasks"` or `"Chat"`) in an accessibility snapshot.
/// Returns `None` when the snapshot carries no explicit active state (e.g., stateless fixtures).
pub fn detect_explicit_active_mode(snap_text: &str) -> Option<&'static str> {
    let mode_roles = &["tab", "radio", "button", "combobox", "menuitem", "option"];
    if let Some((_, line)) = find_mode_ref(snap_text, mode_roles, &["task", "tasks", "任务"])
        && line_indicates_already_active(&line)
    {
        return Some("Tasks");
    }
    if let Some((_, line)) = find_mode_ref(snap_text, mode_roles, &["chat", "对话"])
        && line_indicates_already_active(&line)
    {
        return Some("Chat");
    }
    None
}

/// Verify that the Orca snapshot does not explicitly remain on the opposite mode after a switch.
pub fn verify_orca_mode_after_switch(
    cfg: &WebConfig,
    page_id: &str,
    u: &mut String,
    s: &mut String,
    target_mode: &str,
) -> Result<(), WebDriverError> {
    let step = Duration::from_millis(cfg.poll_interval_ms.clamp(20, 200));
    for attempt in 0..=2 {
        match detect_explicit_active_mode(s) {
            Some(active) if active != target_mode => {
                if attempt < 2 {
                    thread::sleep(step);
                    let (nu, ns) = snapshot_interactive(cfg, page_id)?;
                    *u = nu;
                    *s = ns;
                } else {
                    return Err(WebDriverError::new(
                        "WEB_MODE_UNAVAILABLE",
                        format!("Gemini mode remained '{active}' after requesting '{target_mode}'"),
                    ));
                }
            }
            _ => return Ok(()),
        }
    }
    Ok(())
}

/// Upload the review bundle, returning `Ok(true)` if an upload menu was opened (mutating refs),
/// or `Ok(false)` when uploaded directly without opening menus.
pub fn upload_bundle_to_page(
    cfg: &WebConfig,
    page_id: &str,
    snap_text: &str,
    bundle_path: &Path,
) -> Result<bool, WebDriverError> {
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
        return Ok(false);
    }

    // Fast path for collapsed Chinese/English "+" toolbar: target the always-mounted document file input directly.
    if run_orca_json(
        &cfg.orca_bin,
        &[
            "upload",
            "--page",
            page_id,
            "--selector",
            "input[type=\"file\"][accept*=\".md\"]",
            "--files",
            &file_arg,
            "--json",
        ],
        None,
    )
    .is_ok()
        && verify_attachment_mounted_fast(cfg, page_id, bundle_path)
    {
        return Ok(false);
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
    let mut opened_menu = false;
    if let Some((plus_ref, plus_line)) = find_ref_with_roles(snap_text, &["button"], plus_kws) {
        opened_menu = true;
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
            return Ok(true);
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
    .map(|_| opened_menu)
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

fn find_textbox_elem(snap_text: &str) -> Option<String> {
    find_prompt_textbox_ref(snap_text).map(|(r, _)| r)
}

pub fn fill_and_submit_prompt(
    cfg: &WebConfig,
    page_id: &str,
    snap_text: &str,
    prompt: &str,
) -> Result<(), WebDriverError> {
    let mut active_snap = snap_text.to_string();
    let mut target_elem = match find_textbox_elem(&active_snap) {
        Some(r) => r,
        None => {
            active_snap = snapshot_interactive(cfg, page_id)?.1;
            find_textbox_elem(&active_snap)
                .unwrap_or_else(|| "div[contenteditable=\"true\"]".to_string())
        }
    };

    let mut chip_inserted = false;
    let mut dom_mutated_since_snap = false;
    let skill_name = cfg.skill_handle.trim().trim_start_matches('@');
    if cfg.skill_handle.trim().starts_with('@') && !skill_name.is_empty() {
        dom_mutated_since_snap = true;
        if run_orca_json(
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
        {
            active_snap = at_snap;
            if let Some(fresh_tb) = find_textbox_elem(&active_snap) {
                target_elem = fresh_tb;
            }
            if let Some((skill_ref, _)) =
                find_ref_with_roles(&active_snap, &["menuitem", "option"], &[skill_name])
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
        }
    }

    if !chip_inserted {
        let fill_res = run_orca_json(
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
        );
        if fill_res.is_err() {
            active_snap = snapshot_interactive(cfg, page_id)?.1;
            target_elem = find_textbox_elem(&active_snap)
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
        }
    }

    let send_keywords = &[
        "send message",
        "start task",
        "send",
        "submit",
        "发送",
        "提交",
    ];

    // Zero-snapshot fast path 1: existing snapshot already exposes an enabled send button ref.
    if !dom_mutated_since_snap
        && let Some((send_ref, send_line)) =
            find_ref_with_roles(&active_snap, &["button"], send_keywords)
        && !send_line.to_ascii_lowercase().contains("disabled")
        && click_ref(cfg, page_id, &send_ref).is_ok()
    {
        return Ok(());
    }

    // Zero-snapshot fast path 2: in-page async `MutationObserver` clicks send the instant it enables.
    if try_wait_and_click_send_in_page(cfg, page_id) {
        return Ok(());
    }

    // Fallback for static mocks or custom DOM without in-page button match.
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
        click_ref(cfg, page_id, &send_ref)?;
    } else {
        run_orca_json(
            &cfg.orca_bin,
            &["keypress", "--page", page_id, "--key", "Enter", "--json"],
            None,
        )?;
    }
    Ok(())
}
