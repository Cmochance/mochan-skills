//! macOS Safari JXA (`osascript -l JavaScript`) command runner, window lifecycle, and guarded DOM helpers.

use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::chrome_jxa::{
    MAX_JXA_PIPE_BYTES, PER_JXA_TIMEOUT_SECS, spawn_pipe_reader, wait_child_with_timeout,
};
use crate::config::{SafariDriverConfig, WebConfig, extract_gemini_user_slot};
use crate::orca_exec::{WebDriverError, WebSessionState};
use crate::orca_poll::{GEMINI_APP_URL, ResponseBaseline, build_poll_turn_js};
use crate::orca_snapshot::{is_auth_or_captcha_blocked, is_reusable_app_thread_url};
use crate::safari_jxa_script::SAFARI_JXA_DISPATCH_SCRIPT;

#[derive(Debug, Clone)]
pub struct SafariTabTarget {
    pub win_id: String,
    pub url: String,
}

impl SafariTabTarget {
    pub fn to_page_id(&self) -> String {
        format!("safari:{}", self.win_id)
    }

    pub fn parse_page_id(raw: &str) -> Option<String> {
        let rest = raw.strip_prefix("safari:")?;
        if rest.is_empty() || rest.contains(':') {
            return None;
        }
        Some(rest.to_string())
    }
}

fn json_str_or(v: &Value, key: &str, default: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or(default)
        .to_string()
}

fn is_safari_apple_events_js_disabled_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    msg.contains("允许来自 Apple 事件的 JavaScript")
        || msg.contains("允许 Apple 事件中的 JavaScript")
        || lower.contains("allow javascript from apple events")
        || (lower.contains("javascript") && msg.contains("(12)"))
}

/// Execute one parameterized Safari JXA operation with bounded pipes, timeout, and redacted diagnostics.
/// Never inspects stdout keywords when the subprocess exits 0.
pub fn run_safari_jxa_op(cfg: &WebConfig, op_args: &[&str]) -> Result<Value, WebDriverError> {
    let op = op_args.first().copied().unwrap_or("");
    let mut cmd = Command::new(&cfg.chrome_runtime.osascript_bin);
    cmd.args(["-l", "JavaScript", "-e", SAFARI_JXA_DISPATCH_SCRIPT, "--"])
        .args(op_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| {
        WebDriverError::new(
            "SAFARI_OSASCRIPT_FAILED",
            format!("failed to spawn osascript for safari op '{op}': {e}"),
        )
    })?;

    let out_h = spawn_pipe_reader(child.stdout.take(), MAX_JXA_PIPE_BYTES);
    let err_h = spawn_pipe_reader(child.stderr.take(), MAX_JXA_PIPE_BYTES);

    let status = wait_child_with_timeout(
        &mut child,
        Duration::from_secs(PER_JXA_TIMEOUT_SECS),
        "SAFARI_OSASCRIPT_TIMEOUT",
        format!("safari osascript op '{op}' timed out after {PER_JXA_TIMEOUT_SECS}s"),
        "SAFARI_OSASCRIPT_FAILED",
        "failed waiting on safari osascript",
    )?;

    let stdout_bytes = out_h.and_then(|h| h.join().ok()).unwrap_or_default();
    let stderr_bytes = err_h.and_then(|h| h.join().ok()).unwrap_or_default();
    let stdout_str = String::from_utf8_lossy(&stdout_bytes).trim().to_string();
    let stderr_str = String::from_utf8_lossy(&stderr_bytes).trim().to_string();

    if !status.success() {
        if is_safari_apple_events_js_disabled_error(&stderr_str)
            || is_safari_apple_events_js_disabled_error(&stdout_str)
        {
            return Err(WebDriverError::new(
                "SAFARI_APPLE_EVENTS_JS_DISABLED",
                "Safari 'Allow JavaScript from Apple Events' is disabled; enable it once in Safari menu: 开发 (Develop) -> 允许来自 Apple 事件的 JavaScript",
            )
            .with_session(WebSessionState::NotStarted, None, None));
        }
        return Err(WebDriverError::new(
            "SAFARI_OSASCRIPT_FAILED",
            format!("safari osascript op '{op}' exited with {status} (reason: non_zero_exit)"),
        ));
    }

    serde_json::from_str::<Value>(&stdout_str).map_err(|_| {
        WebDriverError::new(
            "SAFARI_INVALID_JSON",
            format!("invalid JSON from safari osascript op '{op}' (reason: json_parse_error)"),
        )
    })
}

fn safari_routing_args(scfg: &SafariDriverConfig) -> (&str, &str) {
    let slot = extract_gemini_user_slot(&scfg.app_url).unwrap_or("");
    let acct = scfg.account_selector.as_deref().unwrap_or("");
    (slot, acct)
}

fn check_safari_jxa_ok(
    res: Value,
    target: &SafariTabTarget,
    fallback_code: &'static str,
    default_state: WebSessionState,
) -> Result<Value, WebDriverError> {
    if res.get("ok").and_then(Value::as_bool).unwrap_or(true) {
        return Ok(res);
    }
    let code = match res.get("error_code").and_then(Value::as_str) {
        Some("WEB_MODE_UNAVAILABLE") => "WEB_MODE_UNAVAILABLE",
        Some("WEB_MODEL_UNAVAILABLE") => "WEB_MODEL_UNAVAILABLE",
        Some("WEB_THINKING_UNAVAILABLE") => "WEB_THINKING_UNAVAILABLE",
        Some("WEB_TAB_URL_DRIFTED") => "WEB_TAB_URL_DRIFTED",
        Some("WEB_TAB_NOT_FOUND") => "WEB_TAB_NOT_FOUND",
        Some("WEB_AUTH_OR_CAPTCHA") => "WEB_AUTH_OR_CAPTCHA",
        Some("SAFARI_ACCOUNT_MISMATCH") => "SAFARI_ACCOUNT_MISMATCH",
        Some("SAFARI_WINDOW_BUSY") => "SAFARI_WINDOW_BUSY",
        Some("SAFARI_HISTORY_HYDRATION_TIMEOUT") => "SAFARI_HISTORY_HYDRATION_TIMEOUT",
        _ => fallback_code,
    };
    let detail = res
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("Safari JXA operation failed");
    let state = if code == "WEB_AUTH_OR_CAPTCHA"
        || res
            .get("authBlocked")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        WebSessionState::AuthBlocked
    } else if matches!(
        code,
        "SAFARI_HISTORY_HYDRATION_TIMEOUT"
            | "SAFARI_ACCOUNT_MISMATCH"
            | "SAFARI_WINDOW_BUSY"
            | "WEB_MODE_UNAVAILABLE"
            | "WEB_MODEL_UNAVAILABLE"
            | "WEB_THINKING_UNAVAILABLE"
    ) {
        WebSessionState::NotStarted
    } else {
        default_state
    };
    let mut err = WebDriverError::new(code, detail);
    err.session_state = state;
    err.browser_page_id = Some(target.to_page_id());
    if let Some(u) = res
        .get("url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        err.session_url = Some(u.to_string());
    }
    Err(err)
}

fn list_existing_safari_win_ids_csv(cfg: &WebConfig) -> String {
    run_safari_jxa_op(cfg, &["list_win_ids"])
        .ok()
        .filter(|v| v.get("ok").and_then(Value::as_bool).unwrap_or(false))
        .map(|v| {
            v.get("winIds")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .unwrap_or_default()
        })
        .unwrap_or_else(|| "__LIST_FAILED__".to_string())
}

struct SafariDiscoverOutcome {
    target: Option<SafariTabTarget>,
    reject: Option<(&'static str, String)>,
}

fn probe_safari_discover(
    cfg: &WebConfig,
    want_win: &str,
    scfg: &SafariDriverConfig,
    phase: &str,
    pre_win_csv: &str,
) -> Result<SafariDiscoverOutcome, WebDriverError> {
    let (want_slot, want_acct) = safari_routing_args(scfg);
    let res = run_safari_jxa_op(
        cfg,
        &[
            "discover_or_verify",
            want_win,
            want_slot,
            want_acct,
            phase,
            pre_win_csv,
        ],
    )?;
    if !res.get("found").and_then(Value::as_bool).unwrap_or(false) {
        let reject = res
            .get("rejectCode")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|c| {
                let code = match c {
                    "SAFARI_ACCOUNT_MISMATCH" => "SAFARI_ACCOUNT_MISMATCH",
                    "WEB_TAB_URL_DRIFTED" => "WEB_TAB_URL_DRIFTED",
                    "SAFARI_WINDOW_BUSY" => "SAFARI_WINDOW_BUSY",
                    _ => "SAFARI_WINDOW_OPEN_TIMEOUT",
                };
                (code, json_str_or(&res, "rejectError", "window_rejected"))
            });
        return Ok(SafariDiscoverOutcome {
            target: None,
            reject,
        });
    }
    let target = SafariTabTarget {
        win_id: json_str_or(&res, "winId", ""),
        url: json_str_or(&res, "url", &scfg.app_url),
    };
    if res
        .get("authBlocked")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || is_auth_or_captcha_blocked(&target.url, "")
    {
        let page_id = target.to_page_id();
        return Err(WebDriverError::new(
            "WEB_AUTH_OR_CAPTCHA",
            "Safari is not signed in to Gemini or encountered a verification challenge",
        )
        .with_session(
            WebSessionState::AuthBlocked,
            Some(target.url),
            Some(page_id),
        ));
    }
    Ok(SafariDiscoverOutcome {
        target: Some(target),
        reject: None,
    })
}

pub fn launch_background_safari_window(
    cfg: &WebConfig,
    scfg: &SafariDriverConfig,
) -> Result<Option<String>, WebDriverError> {
    let mut cmd = Command::new(&cfg.chrome_runtime.open_bin);
    cmd.args(["-g", "-a", "Safari"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| {
        WebDriverError::new(
            "SAFARI_LAUNCH_FAILED",
            format!(
                "failed launching Safari via '{}': {e}",
                cfg.chrome_runtime.open_bin.display()
            ),
        )
        .with_session(WebSessionState::NotStarted, None, None)
    })?;
    let err_h = spawn_pipe_reader(child.stderr.take(), 64 * 1024);
    let status = wait_child_with_timeout(
        &mut child,
        Duration::from_secs(15),
        "SAFARI_LAUNCH_TIMEOUT",
        "timed out waiting for `open -g -a Safari` after 15s".to_string(),
        "SAFARI_LAUNCH_FAILED",
        "failed waiting on open Safari",
    )
    .map_err(|e| e.with_session(WebSessionState::NotStarted, None, None))?;
    let _ = err_h.and_then(|h| h.join().ok());
    if !status.success() {
        return Err(WebDriverError::new(
            "SAFARI_LAUNCH_FAILED",
            format!("open Safari exited with {status}"),
        )
        .with_session(WebSessionState::NotStarted, None, None));
    }

    let opened = run_safari_jxa_op(cfg, &["open_window", &scfg.app_url])?;
    let win_id = opened
        .get("winId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    Ok(win_id)
}

pub fn ensure_safari_gemini_tab(
    cfg: &WebConfig,
    preferred_page_id: Option<&str>,
    scfg: &SafariDriverConfig,
) -> Result<SafariTabTarget, WebDriverError> {
    let _ = run_safari_jxa_op(cfg, &["preflight"])?;
    let want_win = preferred_page_id
        .and_then(SafariTabTarget::parse_page_id)
        .unwrap_or_default();

    if let Some(found) = probe_safari_discover(cfg, &want_win, scfg, "pre", "")?.target {
        return Ok(found);
    }

    let pre_win_csv = list_existing_safari_win_ids_csv(cfg);
    let opened_win = launch_background_safari_window(cfg, scfg)?.unwrap_or_default();

    let wait_deadline = Instant::now() + Duration::from_secs(15);
    let step_sleep = Duration::from_millis(cfg.poll_interval_ms.clamp(25, 350));
    let mut last_reject: Option<(&'static str, String)> = None;
    loop {
        let out = probe_safari_discover(cfg, &opened_win, scfg, "post", &pre_win_csv)?;
        if let Some(target) = out.target {
            return Ok(target);
        }
        if out.reject.is_some() {
            last_reject = out.reject;
        }
        if Instant::now() >= wait_deadline {
            if let Some((code, msg)) = last_reject {
                return Err(WebDriverError::new(
                    code,
                    format!("Safari window rejected during verification: {msg}"),
                )
                .with_session(WebSessionState::NotStarted, None, None));
            }
            return Err(WebDriverError::new(
                "SAFARI_WINDOW_OPEN_TIMEOUT",
                "timed out waiting for dedicated background Safari Gemini window to finish loading",
            )
            .with_session(WebSessionState::NotStarted, None, None));
        }
        thread::sleep(step_sleep);
    }
}

pub fn find_existing_safari_gemini_tab(
    cfg: &WebConfig,
    preferred_page_id: Option<&str>,
    scfg: &SafariDriverConfig,
) -> Result<Option<SafariTabTarget>, WebDriverError> {
    let _ = run_safari_jxa_op(cfg, &["preflight"])?;
    let want_win = preferred_page_id
        .and_then(SafariTabTarget::parse_page_id)
        .unwrap_or_default();
    Ok(probe_safari_discover(cfg, &want_win, scfg, "wait", "")?.target)
}

pub fn safari_jxa_verify_target(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    expected_slug: &str,
    require_idle: bool,
) -> Result<String, WebDriverError> {
    let (want_slot, want_acct) = safari_routing_args(scfg);
    let idle_flag = if require_idle { "1" } else { "0" };
    let res = run_safari_jxa_op(
        cfg,
        &[
            "verify_target",
            &target.win_id,
            want_slot,
            want_acct,
            expected_slug,
            idle_flag,
        ],
    )?;
    let ok = check_safari_jxa_ok(
        res,
        target,
        "SAFARI_TARGET_VERIFICATION_FAILED",
        WebSessionState::NotStarted,
    )?;
    Ok(json_str_or(&ok, "url", &target.url))
}

pub fn safari_jxa_goto_and_wait_history(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    url: &str,
) -> Result<(String, ResponseBaseline), WebDriverError> {
    let (want_slot, want_acct) = safari_routing_args(scfg);
    let res = run_safari_jxa_op(
        cfg,
        &["goto_url", &target.win_id, url, want_slot, want_acct, "1"],
    )?;
    let ok = check_safari_jxa_ok(
        res,
        target,
        "SAFARI_HISTORY_HYDRATION_TIMEOUT",
        WebSessionState::NotStarted,
    )?;
    let count = ok.get("baselineCount").and_then(Value::as_u64).unwrap_or(0) as usize;
    Ok((
        json_str_or(&ok, "url", url),
        ResponseBaseline {
            count,
            last_text: json_str_or(&ok, "lastText", ""),
        },
    ))
}

pub fn safari_jxa_prepare_new_chat(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    mode: &str,
    thinking_level: Option<&str>,
) -> Result<String, WebDriverError> {
    let (want_slot, want_acct) = safari_routing_args(scfg);
    let res = run_safari_jxa_op(
        cfg,
        &[
            "prepare_chat",
            &target.win_id,
            &cfg.gemini_model,
            thinking_level.unwrap_or(""),
            mode,
            &scfg.app_url,
            want_slot,
            want_acct,
        ],
    )?;
    let ok = check_safari_jxa_ok(
        res,
        target,
        "SAFARI_PREPARE_CHAT_FAILED",
        WebSessionState::NotStarted,
    )?;
    Ok(json_str_or(&ok, "url", &scfg.app_url))
}

pub fn safari_jxa_set_thinking_in_thread(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    thinking_level: Option<&str>,
    expected_slug: &str,
) -> Result<(), WebDriverError> {
    let Some(lvl) = thinking_level else {
        return Ok(());
    };
    let (want_slot, want_acct) = safari_routing_args(scfg);
    let res = run_safari_jxa_op(
        cfg,
        &[
            "set_thinking",
            &target.win_id,
            lvl,
            want_slot,
            want_acct,
            expected_slug,
        ],
    )?;
    check_safari_jxa_ok(
        res,
        target,
        "WEB_THINKING_UNAVAILABLE",
        WebSessionState::NotStarted,
    )?;
    Ok(())
}

pub fn safari_jxa_reload_tab(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    expected_url: &str,
) -> Result<String, WebDriverError> {
    let (want_slot, want_acct) = safari_routing_args(scfg);
    let res = run_safari_jxa_op(
        cfg,
        &[
            "reload_tab",
            &target.win_id,
            expected_url,
            want_slot,
            want_acct,
        ],
    )?;
    match check_safari_jxa_ok(
        res,
        target,
        "SAFARI_RELOAD_FAILED",
        WebSessionState::FailedVerified,
    ) {
        Ok(ok) => Ok(json_str_or(&ok, "url", "")),
        Err(mut e) if e.code == "WEB_TAB_URL_DRIFTED" => {
            if let Some(observed) = e.session_url.take() {
                let sanitized = observed
                    .split('#')
                    .next()
                    .unwrap_or("")
                    .split('?')
                    .next()
                    .unwrap_or("");
                if !sanitized.is_empty() {
                    e.message = format!("{} (observed: {sanitized})", e.message);
                }
            }
            e.session_url =
                is_reusable_app_thread_url(expected_url).then(|| expected_url.to_string());
            Err(e)
        }
        Err(e) => Err(e),
    }
}

pub fn safari_jxa_capture_baseline(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    expected_slug: &str,
) -> Result<ResponseBaseline, WebDriverError> {
    let (want_slot, want_acct) = safari_routing_args(scfg);
    let res = run_safari_jxa_op(
        cfg,
        &[
            "baseline",
            &target.win_id,
            want_slot,
            want_acct,
            expected_slug,
        ],
    )?;
    let ok = check_safari_jxa_ok(
        res,
        target,
        "SAFARI_BASELINE_FAILED",
        WebSessionState::NotStarted,
    )?;
    let count = ok.get("baselineCount").and_then(Value::as_u64).unwrap_or(0) as usize;
    Ok(ResponseBaseline {
        count,
        last_text: json_str_or(&ok, "lastText", ""),
    })
}

pub fn safari_jxa_upload_bundle_datatransfer(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    bundle_path: &Path,
    expected_slug: &str,
) -> Result<(), WebDriverError> {
    let path_str = bundle_path.to_str().ok_or_else(|| {
        WebDriverError::new(
            "BUNDLE_PATH_UTF8_ERROR",
            format!("bundle path '{}' is not valid UTF-8", bundle_path.display()),
        )
    })?;
    let fname = bundle_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("review_bundle.md");
    let (want_slot, want_acct) = safari_routing_args(scfg);
    let res = run_safari_jxa_op(
        cfg,
        &[
            "upload_datatransfer",
            &target.win_id,
            path_str,
            fname,
            want_slot,
            want_acct,
            expected_slug,
        ],
    )?;
    check_safari_jxa_ok(
        res,
        target,
        "SAFARI_UPLOAD_FAILED",
        WebSessionState::NotStarted,
    )?;
    Ok(())
}

pub fn safari_jxa_insert_prompt(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    prompt: &str,
    expected_slug: &str,
) -> Result<u64, WebDriverError> {
    let (want_slot, want_acct) = safari_routing_args(scfg);
    let res = run_safari_jxa_op(
        cfg,
        &[
            "insert_prompt",
            &target.win_id,
            &cfg.skill_handle,
            prompt,
            want_slot,
            want_acct,
            expected_slug,
        ],
    )?;
    let ok = check_safari_jxa_ok(
        res,
        target,
        "SAFARI_PROMPT_INSERT_FAILED",
        WebSessionState::NotStarted,
    )?;
    Ok(ok
        .get("queryCountBefore")
        .and_then(Value::as_u64)
        .unwrap_or(0))
}

pub fn safari_jxa_verify_sent(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    query_count_before: u64,
) -> bool {
    let q_str = query_count_before.to_string();
    let (want_slot, want_acct) = safari_routing_args(scfg);
    run_safari_jxa_op(
        cfg,
        &["verify_sent", &target.win_id, &q_str, want_slot, want_acct],
    )
    .ok()
    .and_then(|v| v.get("submitted").and_then(Value::as_bool))
    .unwrap_or(false)
}

pub fn safari_jxa_poll_turn_once(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    baseline: &ResponseBaseline,
    expected_slug: &str,
) -> Result<Value, WebDriverError> {
    let js = build_poll_turn_js(baseline, 0);
    let (want_slot, want_acct) = safari_routing_args(scfg);
    let res = run_safari_jxa_op(
        cfg,
        &[
            "poll_turn",
            &target.win_id,
            &js,
            want_slot,
            want_acct,
            expected_slug,
        ],
    )?;
    if res.get("ok") == Some(&Value::Bool(false)) {
        return Err(check_safari_jxa_ok(
            res,
            target,
            "SAFARI_POLL_FAILED",
            WebSessionState::FailedVerified,
        )
        .unwrap_err());
    }
    Ok(res)
}

pub fn safari_jxa_archive_thread(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    thread_tag: &str,
    url_slug: &str,
    project: &str,
) -> Result<String, String> {
    let fb = cfg.archive_fallback.as_str();
    let (want_slot, want_acct) = safari_routing_args(scfg);
    let res = run_safari_jxa_op(
        cfg,
        &[
            "archive_thread",
            &target.win_id,
            thread_tag,
            url_slug,
            fb,
            project,
            want_slot,
            want_acct,
        ],
    )
    .map_err(|e| format!("{}: {}", e.code, e.message))?;
    if !res.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        let detail = json_str_or(&res, "error", "unknown Safari JXA archive failure");
        return Err(format!("Safari sidebar archive failed: {detail}"));
    }
    Ok(json_str_or(&res, "action", "deleted"))
}

pub fn safari_jxa_click_send_fallback(
    cfg: &WebConfig,
    target: &SafariTabTarget,
    scfg: &SafariDriverConfig,
    expected_slug: &str,
) -> Result<bool, WebDriverError> {
    let (want_slot, want_acct) = safari_routing_args(scfg);
    let res = run_safari_jxa_op(
        cfg,
        &[
            "click_send_fallback",
            &target.win_id,
            want_slot,
            want_acct,
            expected_slug,
        ],
    )?;
    if res.get("error_code").and_then(Value::as_str).is_some() {
        check_safari_jxa_ok(
            res,
            target,
            "SAFARI_SEND_CLICK_FAILED",
            WebSessionState::NotStarted,
        )?;
        return Ok(false);
    }
    Ok(res.get("clicked").and_then(Value::as_bool).unwrap_or(false))
}

pub fn safari_default_app_url() -> &'static str {
    GEMINI_APP_URL
}
